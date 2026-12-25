#!/usr/bin/env python3
"""Attacks Neo4j through the proxy, over raw sockets.

Started by scripts/e2e.sh, which runs two real servers (a and b) with different
passwords and data, and the proxy in front of them. The rule under test: the
proxy never lets anybody do what the server itself would refuse, and never
sends anybody to a server other than the one named in the login.

Only the Python standard library is used, so Bolt is spoken here by hand.
"""

import argparse
import json
import random
import socket
import ssl
import struct
import subprocess
import threading
import time

ADMIN = {"a": "admin-pw-a-5f1c", "b": "admin-pw-b-93de"}
READER = {"a": "reader-pw-a-77aa", "b": "reader-pw-b-10cb"}
FRESH = {"a": "fresh-pw-a-e4e4", "b": "fresh-pw-b-c2c2"}  # must be changed before anything else
WRONG = "wrong-pw-0b0b"
NEW = "changed-pw-4d4d"
SECRETS = [*ADMIN.values(), *READER.values(), *FRESH.values(), WRONG, NEW]
LOGIN_TIMEOUT = 10
MARKER = "MATCH (m:Marker) RETURN m.name"

HELLO, GOODBYE, RESET, RUN, PULL, ROUTE, LOGON, LOGOFF = 0x01, 0x02, 0x0F, 0x10, 0x3F, 0x66, 0x6A, 0x6B
SUCCESS, RECORD, IGNORED, FAILURE = 0x70, 0x71, 0x7E, 0x7F
AGENT = {"user_agent": "e2e/1", "bolt_agent": {"product": "e2e/1"}}

failed = 0
leaks = []  # answers that name a server (its container name starts with "neo4j-srv")


def check(name, ok, detail=""):
    global failed
    failed += not ok
    line = f"  PASS  {name}\n" if ok else f"  FAIL  {name}: {str(detail)[:600]}\n"
    print(line, end="", flush=True)  # in one piece, as some checks run in threads


# PackStream and Bolt framing.


def sized(small, wide, data, count):
    if count < 16:
        return bytes([small + count]) + data
    return bytes([wide + 2]) + struct.pack(">I", count) + data


def pack(value):
    if value is None:
        return b"\xc0"
    if isinstance(value, bool):
        return b"\xc3" if value else b"\xc2"
    if isinstance(value, int):
        return b"\xcb" + struct.pack(">q", value)
    if isinstance(value, Raw):
        return bytes(value)
    if isinstance(value, bytes):
        return b"\xce" + struct.pack(">I", len(value)) + value
    if isinstance(value, str):
        data = value.encode()
        return sized(0x80, 0xD0, data, len(data))
    if isinstance(value, (list, tuple)):
        return sized(0x90, 0xD4, b"".join(map(pack, value)), len(value))
    return sized(0xA0, 0xD8, b"".join(pack(k) + pack(v) for k, v in value.items()), len(value))


class Raw(bytes):
    """Bytes that are already PackStream."""


def unpack(data, at=0):
    marker, at = data[at], at + 1
    if marker < 0x80 or marker >= 0xF0:
        return marker - 256 * (marker >= 0xF0), at
    if marker in (0xC0, 0xC2, 0xC3):
        return {0xC0: None, 0xC2: False, 0xC3: True}[marker], at
    if marker == 0xC1:
        return struct.unpack(">d", data[at:at + 8])[0], at + 8
    if 0xC8 <= marker <= 0xCB:
        size = 1 << (marker - 0xC8)
        return int.from_bytes(data[at:at + size], "big", signed=True), at + size
    if marker < 0xC0:
        kind, count = marker & 0xF0, marker & 0x0F
    else:
        kind, size = {0xCC: 0xCC, 0xD0: 0x80, 0xD4: 0x90, 0xD8: 0xA0}[marker & 0xFC], 1 << (marker & 3)
        count, at = int.from_bytes(data[at:at + size], "big"), at + size
    if kind in (0x80, 0xCC):
        raw = data[at:at + count]
        return raw.decode() if kind == 0x80 else raw, at + count
    if kind == 0xB0:
        kind, tag, at = 0x90, data[at], at + 1
    else:
        tag = None
    items = []
    for _ in range(count * (2 if kind == 0xA0 else 1)):
        item, at = unpack(data, at)
        items.append(item)
    if kind == 0xA0:
        return dict(zip(items[::2], items[1::2])), at
    return (tag, *items) if tag is not None else items, at


def frame(body, size=0xFFFF):
    chunks = (body[i:i + size] for i in range(0, len(body), size))
    return b"".join(struct.pack(">H", len(c)) + c for c in chunks) + b"\0\0"


def message(tag, *fields):
    return frame(bytes([0xB0 + len(fields), tag]) + b"".join(map(pack, fields)))


def handshake(major=5, minor=8):
    return b"\x60\x60\xb0\x17" + bytes([0, 0, minor, major]) + bytes(12)


def auth(user, password, **more):
    return {"scheme": "basic", "principal": user, "credentials": password, **more}


def query(text, db=None):
    return message(RUN, text, {}, {"db": db} if db else {}) + message(PULL, {"n": -1})


class Conn:
    """A Bolt connection. Answers are (tag, metadata); None means closed."""

    def __init__(self, port, version=(5, 8), sni=None, tls=False, timeout=20):
        self.version = version
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        if tls or sni:
            context = ssl.create_default_context()
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE  # the proxy has a throw-away self-signed certificate
            self.sock = context.wrap_socket(self.sock, server_hostname=sni)
        self.file = self.sock.makefile("rb")
        if version:
            self.send(handshake(*version))
            answer = self.file.read(4)
            assert answer == bytes([0, 0, version[1], version[0]]), answer

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        self.file.close()
        self.sock.close()

    def send(self, data):
        self.sock.sendall(data)

    def reply(self):
        body = b""
        while True:
            size = self.file.read(2)
            if len(size) < 2:
                return None
            size = int.from_bytes(size, "big")
            if size:
                body += self.file.read(size)
            elif body:
                if b"neo4j-srv" in body:
                    leaks.append(body)
                return unpack(body)[0]

    def call(self, data):
        """Sends one message and returns its answer."""
        self.send(data)
        return self.reply()

    def login(self, token, wait=False):
        """The answer to the message with the login. `wait`: LOGON only after the answer to HELLO."""
        if self.version < (5, 1):
            return self.call(message(HELLO, {**AGENT, **token}))
        if wait:
            hello = self.call(message(HELLO, AGENT))
            self.send(message(LOGON, token))
        else:
            self.send(message(HELLO, AGENT) + message(LOGON, token))
            hello = self.reply()
        return self.reply() if hello and hello[0] == SUCCESS else hello

    def query(self, text, db=None):
        """The rows, or the failure. The connection can be used again afterwards."""
        self.send(query(text, db))
        run, rows, last = self.reply(), [], None
        if run is None:
            return None
        while (last := self.reply()) and last[0] == RECORD:
            rows.append(last[1])
        if run[0] == SUCCESS and last and last[0] == SUCCESS:
            return rows
        self.call(message(RESET))
        return run if run[0] != SUCCESS else last

    def rest(self):
        """Everything until the peer closes."""
        try:
            return self.file.read()
        except ConnectionResetError:
            return b""


def is_failure(reply, code=""):
    """A FAILURE with this code, of the server or of the proxy."""
    return isinstance(reply, tuple) and reply[0] == FAILURE and code in reason(reply)[0]


def reason(reply):
    if not isinstance(reply, tuple) or not isinstance(reply[-1], dict):
        return "", reply
    return reply[1].get("neo4j_code", reply[1].get("code", "")), reply[1].get("message")


def is_no_backend(reply):
    return is_failure(reply, "Security.Unauthorized") and reason(reply)[1].startswith("no backend for this user")


def exchange(port, data, settle=5.0, start=handshake()):
    """Sends raw bytes and returns everything received until the peer closes, or
    until nothing came for `settle` seconds. GOODBYE at the end makes a server close."""
    got = b""
    with Conn(port, version=None) as c:
        try:
            c.send(start + data)
            c.sock.settimeout(settle)
            while chunk := c.sock.recv(65536):
                got += chunk
        except OSError:
            pass  # refused before everything was sent, or quiet
    if b"neo4j-srv" in got:
        leaks.append(got)
    return got


def client_hello():
    """The first message of a TLS client."""
    out = ssl.MemoryBIO()
    try:
        context = ssl.create_default_context()
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.wrap_bio(ssl.MemoryBIO(), out, server_hostname="nope.neo4j.example.com").do_handshake()
    except ssl.SSLWantReadError:
        pass
    return out.read()


def spellings(secret):
    """How a secret may look in a log: as text, or as bytes in decimal or hex."""
    data = secret.encode()
    return secret, ", ".join(map(str, data)), data.hex()


class Suite:
    def __init__(self, args):
        self.args = args
        self.proxy = args.proxy
        self.direct = {"a": args.a, "b": args.b}
        self.admin = {}
        for name in "ab":
            c = Conn(self.direct[name])
            assert c.login(auth("neo4j", ADMIN[name]))[0] == SUCCESS
            for text in (
                f"CREATE USER reader SET PASSWORD '{READER[name]}' CHANGE NOT REQUIRED",
                f"CREATE USER fresh SET PASSWORD '{FRESH[name]}' CHANGE REQUIRED",
            ):
                reply = c.query(text)
                assert reply == [], reply
            self.admin[name] = c

    def connections(self, name="a"):
        """Connections this server has seen: it numbers them. Asking adds one, so it is taken off."""
        self.probes = getattr(self, "probes", {})
        self.probes[name] = self.probes.get(name, 0) + 1
        with Conn(self.direct[name]) as c:
            number = c.call(message(HELLO, AGENT))[1]["connection_id"]
        return int(number.removeprefix("bolt-")) - self.probes[name]

    def state(self, name="a"):
        """Users and all data."""
        c = self.admin[name]
        return c.query("SHOW USERS"), c.query("MATCH (n) RETURN labels(n), properties(n)")

    def login(self, user, password, **kwargs):
        c = Conn(self.proxy, **kwargs)
        return c, c.login(auth(user, password))

    # A. Getting in without valid credentials.
    def unauthorized(self):
        before = self.state()
        count = self.connections()
        with socket.create_connection(("127.0.0.1", self.direct["a"])) as s:
            s.sendall(handshake())
            s.recv(4)
        check("A0 the connection counter of the server works", self.connections() == count + 1)

        for what, token in (
            ("A1 wrong password", auth("reader", WRONG)),
            ("A1 wrong admin password", auth("neo4j", WRONG)),
            ("A2 empty password", auth("reader", "")),
            ("A2 no password", {"scheme": "basic", "principal": "reader"}),
            ("A2 null password", auth("reader", None)),
            ("A2 scheme none", {"scheme": "none", "principal": "neo4j"}),
            ("A2 scheme none with the password", {**auth("neo4j", ADMIN["a"]), "scheme": "none"}),
            ("A2 scheme bearer", {**auth("neo4j", ADMIN["a"]), "scheme": "bearer"}),
            ("A2 scheme kerberos", {**auth("neo4j", ADMIN["a"]), "scheme": "kerberos"}),
            ("A2 no scheme", {"principal": "neo4j", "credentials": ADMIN["a"]}),
            ("A3 unknown user", auth("ghost", WRONG)),
            ("A3 empty user", auth("", ADMIN["a"])),
            ("A4 password of the other server", auth("reader", READER["b"])),
            ("A4 admin password of the other server", auth("neo4j", ADMIN["b"])),
        ):
            for how, kwargs, wait in (
                ("5.8", {}, False), ("5.8, TLS", {"tls": True}, False), ("5.8, waiting for HELLO", {}, True),
                ("5.0", {"version": (5, 0)}, False), ("4.4", {"version": (4, 4)}, False),
            ):
                with Conn(self.direct["a"], kwargs.get("version", (5, 8))) as c:
                    want = c.login(token)
                with Conn(self.proxy, **kwargs) as c:
                    got = c.login({**token, "principal": token["principal"] + ".a"}, wait)
                    after = c.query(MARKER) if got else None
                # A null password makes the server close without an answer, sometimes even to HELLO.
                same = got == want or want is None and is_failure(got, "DatabaseUnavailable")
                if not (same and (got is None or is_failure(got)) and after is None):
                    check(f"{what} ({how})", False, (want, got, after))
                    break
            else:
                check(f"{what}: the server's own refusal, in every version", True)

        count = self.connections()
        hello, good = message(HELLO, AGENT), message(LOGON, auth("neo4j.a", ADMIN["a"]))
        for what, data in (
            ("query without login", query(MARKER)),
            ("query behind HELLO", hello + query(MARKER)),
            ("query between HELLO and LOGON", hello + query("CREATE (:Pwned)") + good),
            ("LOGON without HELLO", good),
            ("ROUTE without login", hello + message(ROUTE, {}, [], {})),
            ("RESET before LOGON", hello + message(RESET) + good),
            ("two HELLOs", hello + hello + good),
            ("LOGOFF before LOGON", hello + message(LOGOFF) + good),
            ("login in the HELLO of a new version", message(HELLO, {**AGENT, **auth("neo4j.a", ADMIN["a"])}) + query(MARKER)),
            ("no principal", hello + message(LOGON, {"scheme": "basic", "credentials": ADMIN["a"]})),
            ("scheme none without principal", hello + message(LOGON, {"scheme": "none"})),
            ("scheme bearer without principal", hello + message(LOGON, {"scheme": "bearer", "credentials": WRONG})),
            ("scheme kerberos with an empty principal",
             hello + message(LOGON, {"scheme": "kerberos", "principal": "", "credentials": WRONG})),
        ):
            got = exchange(self.proxy, data + message(GOODBYE))
            check(f"A5 {what} is refused",
                  got.count(b"neo4j_code") == 1 and b"server-" not in got, got)
        check("A5 none of them reached a server", self.connections() == count, self.connections() - count)

        attack = query("CREATE (:Pwned)") + query(MARKER) + message(GOODBYE)
        good = message(LOGON, auth("neo4j", ADMIN["a"]))
        for what, start, data in (
            ("LOGON", handshake(), message(HELLO, AGENT) + message(LOGON, auth("neo4j.a", WRONG)) + attack),
            ("LOGON, with RESET", handshake(),
             message(HELLO, AGENT) + message(LOGON, auth("neo4j.a", WRONG)) + message(RESET) + attack),
            ("HELLO", handshake(4, 4), message(HELLO, {**AGENT, **auth("neo4j.a", WRONG)}) + attack),
        ):
            got = exchange(self.proxy, data, start=start)
            # The server may close before its refusal is read. That nothing was created is checked below.
            check(f"A6 queries behind a failed {what} do not run", got and b"server-" not in got, got)
        # Whether a second LOGON may follow a failed one is up to the server.
        tail = good + query(MARKER) + message(GOODBYE)
        want = exchange(self.direct["a"], message(HELLO, AGENT) + message(LOGON, auth("neo4j", WRONG)) + tail)
        got = exchange(self.proxy, message(HELLO, AGENT) + message(LOGON, auth("neo4j.a", WRONG)) + tail)
        check("A6 a second LOGON behind a failed one ends as on a direct connection",
              (b"server-a" in got) == (b"server-a" in want), (want, got))

        got = exchange(self.proxy, message(HELLO, AGENT) + client_hello() + bytes(8192))
        check("A8 plaintext before TLS is refused", got.count(b"neo4j_code") == 1, got)
        got = exchange(self.proxy, b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n\r\n", start=b"")
        check("A8 HTTP and WebSocket are closed without an answer", got == b"", got)
        check("A  users and data are unchanged", self.state() == before, "state changed")

    # B. Doing more than the user may.
    def escalation(self):
        before = self.state()
        # Community has no roles: every user is an administrator, except one whose password has expired.
        attacks = [
            MARKER, "CREATE (:Pwned)", "MATCH (n) DETACH DELETE n", "SHOW USERS", "DROP USER reader",
            f"CREATE USER evil SET PASSWORD '{WRONG}'", f"ALTER USER neo4j SET PASSWORD '{WRONG}'",
            "SHOW DATABASES", "CALL dbms.listConfig()", "SHOW TRANSACTIONS", "STOP DATABASE neo4j",
        ]
        enterprise = [
            "CREATE ROLE evil", "GRANT ROLE admin TO reader", "SHOW PRIVILEGES", "GRANT ALL ON DBMS TO PUBLIC",
            "CREATE DATABASE evil", "ALTER USER neo4j SET STATUS SUSPENDED", "DENY ACCESS ON DATABASE neo4j TO PUBLIC",
        ]
        for user, passwords, texts in (("fresh", FRESH, attacks), ("reader", READER, enterprise)):
            with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
                want, got = direct.login(auth(user, passwords["a"])), proxied.login(auth(f"{user}.a", passwords["a"]))
                check(f"B3 {user}: the login answer is the same as on a direct connection",
                      got == want and got[0] == SUCCESS and (user != "fresh" or got[1].get("credentials_expired")), got)
                for text in texts:
                    # Users and databases are managed in the database "system".
                    want, got = ([c.query(text, db) for db in (None, "system")] for c in (direct, proxied))
                    check(f"B1 {user}: {text[:45]}",
                          all(map(is_failure, got)) and list(map(reason, got)) == list(map(reason, want)), (want, got))
                want, got = (c.query("SHOW CURRENT USER") for c in (direct, proxied))
                check(f"B3 {user} is the same user as on a direct connection", got == want, (want, got))
        check("B1 users and data are unchanged", self.state() == before, "state changed")

        c, reply = self.login("reader.a", READER["a"])
        with c:
            assert reply[0] == SUCCESS
            reply = c.query(f"ALTER CURRENT USER SET PASSWORD FROM '{WRONG}' TO '{NEW}'", "system")
            check("B4 changing the own password needs the old one", is_failure(reply), reply)
            impersonate = message(RUN, MARKER, {}, {"imp_user": "neo4j"})
            with Conn(self.direct["a"]) as direct:
                direct.login(auth("reader", READER["a"]))
                want, got = direct.call(impersonate), c.call(impersonate)
                check("B4 impersonation is judged by the server", reason(got) == reason(want), (want, got))

        def again(token):
            """Logs off and on again inside one session of the proxy."""
            c, reply = self.login("reader.a", READER["a"])
            with c:
                assert reply[0] == SUCCESS
                assert c.call(message(LOGOFF))[0] == SUCCESS
                return c.call(message(LOGON, token)), c.query("SHOW CURRENT USER YIELD user"), c.query(MARKER)

        for password in (WRONG, "", READER["a"]):
            reply, user, _ = again(auth("neo4j", password))
            check("B4 becoming admin without the password fails", is_failure(reply, "Unauthorized") and not user, reply)
        reply, user, marker = again(auth("neo4j", ADMIN["a"]))
        check("B4 the server still decides about its own admin login",
              (reply[0], user, marker) == (SUCCESS, [["neo4j"]], [["server-a"]]), (reply, user, marker))
        count = self.connections("b")
        for user, password in (
            ("neo4j.b", ADMIN["b"]), ("reader.b", READER["b"]), ("neo4j", ADMIN["b"]), ("reader.a.pool", READER["b"]),
            ("neo4j.b", ADMIN["a"]),
        ):
            reply, user_after, marker = again(auth(user, password))
            check(f"B5 LOGOFF and LOGON as {user} stay on server a, which refuses",
                  is_failure(reply, "Unauthorized") and not user_after and not marker, (reply, marker))
        check("B5 the other server never saw a connection", self.connections("b") == count)

        errors = []

        def session(i):
            try:
                name = "ab"[i % 2]
                user, passwords = (("reader", READER), ("neo4j", ADMIN), ("fresh", FRESH))[i % 3]
                version = ((5, 8), (4, 4), (5, 0), (5, 4))[i % 4]
                with Conn(self.proxy, version, tls=i % 5 == 0, timeout=60) as c:
                    reply = c.login(auth(f"{user}.{name}", passwords[name]), wait=i % 7 == 0)
                    assert reply[0] == SUCCESS, reply
                    for n in range(15):
                        text = f"MATCH (m:Marker) RETURN m.name, '{i}-{n}'"
                        got = c.query(text)
                        ok = is_failure(got) if user == "fresh" else got == [[f"server-{name}", f"{i}-{n}"]]
                        assert ok, (user, name, got)
                    assert c.query("SHOW CURRENT USER YIELD user") == [[user]] or user == "fresh"
            except Exception as err:  # reported below
                errors.append(repr(err))

        run_threads(session, 60)
        check("B6 60 mixed sessions at once never see each other's data or rights", not errors, errors[:3])

        c, reply = self.login("fresh.a", FRESH["a"])
        with c:
            reply = c.query(f"ALTER CURRENT USER SET PASSWORD FROM '{FRESH['a']}' TO '{NEW}'", "system")
        with Conn(self.direct["a"]) as direct, Conn(self.proxy) as old, Conn(self.proxy) as other:
            check("B4 a user can change the own password, on that server only",
                  reply == [] and direct.login(auth("fresh", NEW)) and direct.query(MARKER) == [["server-a"]]
                  and is_failure(old.login(auth("fresh.a", FRESH["a"])), "Unauthorized")
                  and is_failure(other.login(auth("fresh.b", NEW)), "Unauthorized"), reply)

    # C. Reaching a server that was not named, or that the operator did not offer.
    def routing(self):
        c, reply = self.login("reader.a.pool", READER["b"])
        with c:
            check("C1 .pool goes to the pooled address only", c.query(MARKER) == [["server-b"]], reply)
        count = self.connections("a"), self.connections("b")
        for user in (
            "reader", "", ".", "..", "reader.", "reader..pool", "reader.pool", "reader.a.pool.pool", "reader.a ",
            "reader.A", "reader.a.", "reader.b.pool", "reader.*", "reader.a,b", "reader.a=x", "a" * 3000,
            "reader.a\0", "reader\0.a\0b", "reader.a\r\n", 'x.\n{"level":"INFO","msg":"forged"}',
            Raw(b"\x89reader.\xff\xfe"), Raw(b"\x89reader.\xc1\xa1"),
        ):
            for password in (READER["a"], ADMIN["b"]):
                c, reply = self.login(user, password)
                c.close()
                if not is_no_backend(reply):
                    check(f"C1/C2 {user!r} is refused", False, reply)
                    break
            else:
                check(f"C1/C2 {repr(user)[:40]} is refused", True)

        def entries(*pairs):
            return Raw(bytes([0xA0 + len(pairs)]) + b"".join(pack(k) + pack(v) for k, v in pairs))

        scheme, right = ("scheme", "basic"), ("credentials", ADMIN["a"])
        long_key = Raw(b"\xd2\0\0\0\x09principal")
        for what, token in (
            ("twice, valid last", entries(scheme, ("principal", "neo4j.b"), ("principal", "neo4j.a"), right)),
            ("twice, valid first", entries(scheme, ("principal", "neo4j.a"), ("principal", "neo4j.b"), right)),
            ("twice, encoded differently", entries(scheme, ("principal", "neo4j.a"), (long_key, "neo4j"), right)),
            ("as a list", auth(["neo4j.a"], ADMIN["a"])),
            ("as bytes", auth(b"neo4j.a", ADMIN["a"])),
            ("as null", auth(None, ADMIN["a"])),
            ("nested only", {"scheme": "basic", "x": auth("neo4j.a", ADMIN["a"]), "credentials": ADMIN["a"]}),
            ("under another key", {"scheme": "basic", "Principal": "neo4j.a", "credentials": ADMIN["a"]}),
        ):
            for version in ((5, 8), (4, 4)):
                if version == (4, 4) and isinstance(token, Raw):
                    body = frame(b"\xb1\x01" + token)
                else:
                    body = message(HELLO, token) if version == (4, 4) else message(HELLO, AGENT) + message(LOGON, token)
                got = exchange(self.proxy, body + query(MARKER) + message(GOODBYE), start=handshake(*version))
                if b"Request.Invalid" not in got or b"server-" in got:
                    check(f"C2 principal {what} is refused", False, got)
                    break
            else:
                check(f"C2 principal {what} is refused", True)
        check("C2 none of them reached a server", (self.connections("a"), self.connections("b")) == count)
        with Conn(self.proxy) as c:
            reply = c.login(Raw(entries(scheme, (long_key, "neo4j.a"), right)))
            check("C2 a long form of the key is understood", reply[0] == SUCCESS and c.query(MARKER) == [["server-a"]], reply)

        with Conn(self.proxy, sni="b.neo4j.example.com") as c:
            check("C3 a server name wins: the login is not rewritten", is_failure(c.login(auth("reader.a", READER["a"]))))
        with Conn(self.proxy, sni="b.neo4j.example.com") as c:
            check("C3 and the server it names is reached",
                  c.login(auth("reader", READER["b"]))[0] == SUCCESS and c.query(MARKER) == [["server-b"]])
        with Conn(self.proxy, sni="nope.neo4j.example.com") as c:
            check("C3 an unknown server name falls back to the login",
                  c.login(auth("reader.a", READER["a"]))[0] == SUCCESS and c.query(MARKER) == [["server-a"]])
        with Conn(self.proxy, sni="nope.neo4j.example.com") as c:
            check("C3 an unknown server name does not open a route by itself",
                  is_no_backend(c.login(auth("reader", READER["a"]))))

        # ROUTE: the server's own answer, which may name any address the client asked for. The proxy does not follow it.
        count = self.connections("b")
        for context in ({}, {"address": "elsewhere.example:7687"}, {"address": "b.neo4j.example.com:7687"}):
            answers = []
            for port, user in ((self.direct["a"], "reader"), (self.proxy, "reader.a")):
                with Conn(port) as c:
                    c.send(message(HELLO, {**AGENT, "routing": context}) + message(LOGON, auth(user, READER["a"])))
                    c.reply(), c.reply()
                    answers.append((c.call(message(ROUTE, context, [], {})), c.query(MARKER)))
            check(f"C8 ROUTE for {context.get('address')} answers as on a direct connection and stays on server a",
                  answers[0] == answers[1] and answers[1][0][0] == SUCCESS and answers[1][1] == [["server-a"]], answers)
        check("C8 ROUTE opened no connection to the other server", self.connections("b") == count)

        c, unknown = self.login("reader.nope", WRONG)
        c.close()
        check("C7 the refusal does not repeat the deployment", is_no_backend(unknown) and "nope" not in str(unknown), unknown)

    # D. Malformed, slow and excessive input.
    def abuse(self):
        data = handshake() + message(HELLO, AGENT) + message(LOGON, auth("reader.a", READER["a"])) + query(MARKER)
        with Conn(self.proxy, version=None) as c:
            c.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            for i in range(len(data)):
                c.send(data[i:i + 1])
                time.sleep(0.002)
            c.file.read(4)
            got = [c.reply() for _ in range(4)]
            check("D1 a login sent byte by byte works", got[3] == (RECORD, ["server-a"]), got)
        body = bytes([0xB1, LOGON]) + pack(auth("reader.a", READER["a"]))
        with Conn(self.proxy) as c:
            c.send(b"\0\0" + message(HELLO, AGENT) + b"\0\0\0\0" + frame(body, 1))
            c.reply()
            check("D1 a login in chunks of one byte, with empty chunks between, works",
                  c.reply()[0] == SUCCESS and c.query(MARKER) == [["server-a"]])

        count = self.connections()
        hello = message(HELLO, AGENT)

        def logon(token):
            return hello + frame(b"\xb1\x6a" + token)

        principal = b"\x89principal\x88reader.a"
        for what, start, data in (
            ("no version", handshake(0, 0), b""),
            ("unknown version", handshake(9, 9), b""),
            ("only the manifest", b"\x60\x60\xb0\x17\0\0\x01\xff" + bytes(12), b""),
            ("wrong magic", b"\x60\x60\xb0\x18" + bytes(16), b""),
            ("zeros", bytes(4096), b""),
            ("largest TLS record", b"\x16\x03\x01\xff\xff" + b"A" * 65535, b""),
            ("empty TLS record", b"\x16\x03\x01\x00\x00", b""),
            ("endless NOOPs", handshake(), b"\0\0" * 40000),
            ("largest chunk", handshake(), b"\xff\xff" + b"A" * 65535),
            ("endless small chunks", handshake(), b"\0\x01\xb1" * 30000),
            ("empty structure", handshake(), frame(b"\xb0")),
            ("one byte", handshake(), frame(b"\xb1")),
            ("no map", handshake(), frame(b"\xb1\x01\x01")),
            ("deep lists", handshake(), logon(b"\xa2" + principal + b"\x81x" + b"\x91" * 20000 + b"\x90")),
            ("deep maps", handshake(), logon(b"\xa2" + principal + b"\x81x" + b"\xa1\x81k" * 8000 + b"\xa0")),
            ("deep maps in HELLO", handshake(), frame(b"\xb1\x01\xa1\x81x" + b"\xa1\x81k" * 8000 + b"\xa0")),
            ("list of 2^32 entries", handshake(), logon(b"\xa2" + principal + b"\x81x\xd6\xff\xff\xff\xff")),
            ("list of 2^31 entries", handshake(), logon(b"\xa2" + principal + b"\x81x\xd6\x80\0\0\0" + b"\xc0" * 9)),
            ("map of 2^32 entries", handshake(), logon(b"\xda\xff\xff\xff\xff" + principal)),
            ("string of 2^32 bytes", handshake(), logon(b"\xa1\x89principal\xd2\xff\xff\xff\xffreader.a")),
            ("bytes of 2^32 bytes", handshake(), logon(b"\xa2" + principal + b"\x81x\xce\xff\xff\xff\xff")),
            ("more entries than sent", handshake(), logon(b"\xaf" + principal)),
            ("fewer entries than sent", handshake(), logon(b"\xa0" + principal)),
            ("two maps", handshake(), logon(b"\xa1" + principal + b"\xa1" + principal)),
            ("structure in the login", handshake(), logon(b"\xa2" + principal + b"\x81x\xb1\x44\x01")),
            ("number as key", handshake(), logon(b"\xa2\x01\x01" + principal)),
            ("password of 40 KB", handshake(), hello + message(LOGON, auth("reader.a", "x" * 40000))),
        ):
            got = exchange(self.proxy, data, start=start)
            # The answer to the handshake and at most one failure, or a TLS alert.
            if b"\x70" in got[4:8] or got.count(b"neo4j_code") != (start == handshake()):
                check(f"D2 {what} is refused", False, got)
        check("D2 malformed logins never reach a server", self.connections() == count, self.connections() - count)

        seed = random.randrange(1 << 32)
        broken, answered, sizes = [], [], []

        def mutate(i):
            rng = random.Random(f"{seed}-{i}")
            for _ in range(50):
                old = rng.random() < 0.4
                token = auth(rng.choice(("reader.a", "neo4j.b")), WRONG)
                data = bytearray(handshake(4, 4) + message(HELLO, {**AGENT, **token}) if old
                                 else handshake() + message(HELLO, AGENT) + message(LOGON, token))
                for _ in range(rng.randint(1, 4)):
                    at = rng.randrange(len(data))
                    data[at:at + rng.randint(0, 2)] = rng.randbytes(rng.randint(0, 3))
                got = exchange(self.proxy, bytes(data), settle=0.5, start=b"")
                # HELLO may succeed on its own where the login is in LOGON.
                has_logon = got[3:4] == b"\x05" and got[2] > 0
                if got.count(b"\xb1\x70") > has_logon:
                    broken.append((bytes(data), got))
                answered.append(b"unauthorized due to authentication failure" in got)

        run_threads(mutate, 30)
        check(f"D3 1500 mutated logins never get in (seed {seed})", not broken, broken[:2])
        check(f"D3 a server had to refuse {sum(answered)} of them itself", any(answered) and len(answered) == 1500,
              len(answered))

        def cut_off(what, start_with, drip=b"", tls=False):
            """The connection ends 10 seconds after it began, however far the login got."""
            with Conn(self.proxy, version=None, timeout=1) as c:
                start, got = time.monotonic(), b""
                c.send(start_with)
                todo = iter(drip)
                while time.monotonic() - start < LOGIN_TIMEOUT + 6:
                    try:
                        if (byte := next(todo, None)) is not None:
                            c.send(bytes([byte]))
                        if not (data := c.sock.recv(4096)):
                            break
                        got += data
                    except TimeoutError:
                        pass
                    except OSError:
                        break
                took = time.monotonic() - start
            check(f"D4 {what} is cut off after 10 seconds",
                  LOGIN_TIMEOUT - 2 < took < LOGIN_TIMEOUT + 4 and got[:2] == (b"\x16\x03" if tls else got[:2]),
                  f"{took:.1f}s, {got[:40]}")

        def full():
            idle = [Conn(self.args.small, version=None) for _ in range(self.args.small_limit)]
            time.sleep(1)  # Docker's port forwarding may deliver them late
            start = time.monotonic()
            reply = None
            while reply is None and time.monotonic() - start < LOGIN_TIMEOUT + 10:
                try:
                    with Conn(self.args.small) as c:
                        reply = c.login(auth("reader.a", READER["a"]))
                except (OSError, AssertionError):
                    pass
                time.sleep(0.2)
            took = time.monotonic() - start
            rejected = "connection limit reached" in docker("logs", self.args.small_container)
            check("D5 idle connections fill MAX_CONNECTIONS", rejected and took > LOGIN_TIMEOUT - 4,
                  f"served after {took:.1f}s, rejected: {rejected}")
            check("D5 and are dropped so that others get in again", reply and reply[0] == SUCCESS, reply)
            for c in idle:
                c.close()

        jobs = [
            (cut_off, "a handshake dripping in", b"", handshake()),
            (cut_off, "a login dripping in", handshake(), message(HELLO, AGENT)),
            (cut_off, "a client that stops after HELLO", handshake() + message(HELLO, AGENT)),
            (cut_off, "a client that sends NOOPs only", handshake(), b"\0" * 100),
            (cut_off, "a TLS handshake that stops halfway", client_hello(), b"", True),
            (full,),
        ]
        threads = [threading.Thread(target=target, args=args) for target, *args in jobs]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

        used = docker("stats", "--no-stream", "--format", "{{.MemUsage}}", self.args.proxy_container).split("/")[0].strip()
        check(f"D2 memory stays small ({used})", used.endswith("MiB") and float(used[:-3]) < 100 or used.endswith("KiB"), used)

    def backend_loss(self):
        c, reply = self.login("neo4j.b", ADMIN["b"])
        with c:
            assert reply[0] == SUCCESS
            c.send(query("UNWIND range(1, 100000000000) AS x RETURN sum(x)"))
            c.reply()
            time.sleep(0.3)
            docker("kill", self.args.b_container)
            start = time.monotonic()
            left = c.rest()
            check("D6 the client is disconnected when its server dies", time.monotonic() - start < 5, left)
        c, reply = self.login("neo4j.b", ADMIN["b"])
        c.close()
        check("D6 the error does not name the backend",
              is_failure(reply, "DatabaseUnavailable") and reason(reply)[1] == "backend unavailable", reply)
        c, reply = self.login("reader.a", READER["a"])
        with c:
            check("D6 the other server is not affected", c.query(MARKER) == [["server-a"]], reply)
        check("C7 no answer to any attack names a backend", not leaks, leaks[:2])

    def logs(self):
        out = docker("logs", self.args.proxy_container) + docker("logs", self.args.small_container)
        lines = out.splitlines()
        bad = []
        for line in lines:
            try:
                if json.loads(line)["msg"] == "forged":
                    bad.append(line)
            except (ValueError, KeyError):
                bad.append(line)
        check(f"D7 all {len(lines)} log lines are intact JSON", lines and not bad, bad[:2])
        check("D7 the debug logs are on", '"level":"DEBUG"' in out and "session started" in out)
        leaked = [s for s in SECRETS if any(spelling in out for spelling in spellings(s))]
        check("D7 no password in the debug logs", not leaked, leaked)
        check("D3 no panic", "panicked" not in out)


def run_threads(target, count):
    threads = [threading.Thread(target=target, args=(i,)) for i in range(count)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()


def docker(*args):
    done = subprocess.run(["docker", *args], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True)
    return done.stdout.decode(errors="replace")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("proxy", "small", "a", "b", "small-limit"):
        parser.add_argument(f"--{name}", type=int, required=True)
    for name in ("proxy-container", "small-container", "b-container"):
        parser.add_argument(f"--{name}", required=True)
    suite = Suite(parser.parse_args())
    for part in (suite.unauthorized, suite.escalation, suite.routing, suite.abuse, suite.backend_loss, suite.logs):
        try:
            part()
        except Exception as err:  # a broken step must not hide the others
            check(part.__name__, False, repr(err))
    print("  SKIP  A7 replay: a Bolt login has no challenge, so a recorded login is as good as the password (use TLS)")
    print("  SKIP  B1/B2 roles and database access: Neo4j Community has no roles and one user database; Enterprise needs a licence")
    print("  SKIP  C4-C6 routing label and namespaces: need Kubernetes, covered by tests/bolt.rs and src/discovery/kubernetes.rs")
    raise SystemExit(1 if failed else 0)


main()

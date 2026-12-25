#!/usr/bin/env python3
"""Attacks SQL Server through the proxy, over raw sockets.

Started by scripts/e2e.sh, which runs two real servers (a and b) with different
passwords and data, and the proxy in front of them. The rule under test: the
proxy never lets anybody do what the server itself would refuse, and never
sends anybody to a server other than the one named in the login.

Only the Python standard library is used. TDS carries the TLS handshake inside
its own packets, hence the ssl.MemoryBIO below.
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

ADMIN = {"a": "Admin-pw-a-5f1c", "b": "Admin-pw-b-93de"}
READER = {"a": "Rd-pw-a-77aa", "b": "Rd-pw-b-10cb"}
NOBODY = {"a": "Nb-pw-a-e4e4", "b": "Nb-pw-b-c2c2"}
FRESH, CHANGED = "New-pw-a-3141", "Changed-pw-a-2718"
WRONG = "Wrong-pw-0b0b"
SECRETS = [*ADMIN.values(), *READER.values(), *NOBODY.values(), FRESH, CHANGED, WRONG]
NO_BACKEND = [(18456, "no backend for this user; expected user.deployment[.pool]")]
LOGIN_TIMEOUT = 10

BATCH, RESPONSE, LOGIN7, PRELOGIN = 1, 4, 16, 18
OFF, ON, NOT_SUPPORTED, REQUIRED = range(4)

failed = 0
leaks = []  # answers that name a server (its container name starts with "sec-")


def check(name, ok, detail=""):
    global failed
    if ok:
        print(f"  PASS  {name}", flush=True)
    else:
        failed += 1
        print(f"  FAIL  {name}: {str(detail)[:400]}", flush=True)


def packet(kind, payload, status=1):
    return struct.pack(">BBHHBB", kind, status, len(payload) + 8, 0, 1, 0) + payload


def prelogin(encryption=ON, mars=False):
    options = [(0, bytes(6)), (1, bytes([encryption])), (2, b"\0"), (3, bytes(4)), (4, bytes([mars]))]
    table, values = b"", b""
    for token, value in options:
        table += struct.pack(">BHH", token, 5 * len(options) + 1 + len(values), len(value))
        values += value
    return table + b"\xff" + values


def login7(user, password, new_password=None, database="", features=b"", **flags):
    """A LOGIN7 message. `user` may be raw UTF-16. The keyword arguments patch bytes: b25=0x80."""
    def text(s):
        return s if isinstance(s, bytes) else s.encode("utf-16-le")
    secret = bytes((b << 4 & 0xF0 | b >> 4) ^ 0xA5 for b in text(password))
    changed = bytes((b << 4 & 0xF0 | b >> 4) ^ 0xA5 for b in text(new_password or ""))
    fixed = bytearray(94)
    fixed[4:8] = struct.pack("<I", 0x74000004)
    fixed[8:12] = struct.pack("<I", 4096)
    fixed[24], fixed[25], fixed[27] = 0xE0, 0x03, (1 if new_password else 0) | (0x10 if features else 0)
    tail = b""
    for at, value in ((36, text("attacker")), (40, text(user)), (44, secret), (48, text("e2e")), (52, text("proxy")),
                      (60, text("python")), (64, b""), (68, text(database)), (82, b""), (86, changed)):
        struct.pack_into("<HH", fixed, at, 94 + len(tail), len(value) // 2)
        tail += value
    if features:
        struct.pack_into("<HH", fixed, 56, 94 + len(tail), 4)
        tail += struct.pack("<I", 94 + len(tail) + 4) + features
    for name, value in flags.items():
        fixed[int(name[1:])] = value
    struct.pack_into("<I", fixed, 0, 94 + len(tail))
    return bytes(fixed) + tail


def batch(sql, status=1):
    headers = struct.pack("<IIHQI", 22, 18, 2, 0, 1)
    return packet(BATCH, headers + sql.encode("utf-16-le"), status)


class Answer:
    """The tokens of one response, as far as they are needed here."""

    def __init__(self, payload):
        self.payload = payload
        self.kinds, self.errors, self.prints = [], [], []
        at = 0
        while at < len(payload):
            kind = payload[at]
            at += 1
            self.kinds.append(kind)
            if kind in (0xAA, 0xAB, 0xAD, 0xE3, 0xA9):
                size = struct.unpack_from("<H", payload, at)[0]
                data = payload[at + 2:at + 2 + size]
                at += 2 + size
                if kind in (0xAA, 0xAB):
                    number, _, _, chars = struct.unpack_from("<iBBH", data)
                    message = data[8:8 + 2 * chars].decode("utf-16-le")
                    (self.errors if kind == 0xAA else self.prints).append((number, message))
            elif kind == 0xAE:
                while payload[at] != 0xFF:
                    at += 5 + struct.unpack_from("<I", payload, at + 1)[0]
                at += 1
            elif kind == 0x79:
                at += 4
            elif kind in (0xFD, 0xFE, 0xFF):
                at += 12
            else:
                break  # a result set: only compared as bytes

    @property
    def ok(self):
        return not self.errors

    @property
    def logged_in(self):
        return 0xAD in self.kinds

    def value(self):
        return self.prints[-1][1] if self.prints else None

    def __repr__(self):
        return f"errors={self.errors} prints={self.prints} kinds={[hex(k) for k in self.kinds]}"


CLOSED = (ConnectionError, ssl.SSLError, EOFError, TimeoutError)


class Conn:
    """A TDS 7.4 connection up to and including TLS."""

    def __init__(self, port, sni=None, mars=False, encryption=ON, chunk=0, injected=b"", timeout=15):
        self.chunk = chunk
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.raw = self.sock.makefile("rb")
        self.tls = None
        try:
            self.send_raw(packet(PRELOGIN, prelogin(encryption, mars)))
            self.options = self.read_raw()
            context = ssl.create_default_context()
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE  # the proxy has a throw-away self-signed certificate
            self.incoming, self.outgoing = ssl.MemoryBIO(), ssl.MemoryBIO()
            tls = context.wrap_bio(self.incoming, self.outgoing, server_hostname=sni)
            while True:
                try:
                    tls.do_handshake()
                    break
                except ssl.SSLWantReadError:
                    self.send_raw(packet(PRELOGIN, self.outgoing.read()))
                    self.incoming.write(self.read_raw(PRELOGIN))
            if rest := self.outgoing.read():
                self.send_raw(packet(PRELOGIN, rest))
            self.tls = tls
            if injected:
                self.send_raw(injected)
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        self.raw.close()
        self.sock.close()

    def send_raw(self, data):
        if not self.chunk:
            return self.sock.sendall(data)
        for i in range(0, len(data), self.chunk):
            self.sock.sendall(data[i:i + self.chunk])
            time.sleep(0.0005)

    def exactly(self, n):
        data = self.raw.read(n)
        if len(data) < n:
            raise EOFError
        return data

    def read_raw(self, kind=None):
        """One packet in plain text."""
        head = self.exactly(8)
        assert kind in (None, head[0]), head
        return self.exactly(struct.unpack(">H", head[2:4])[0] - 8)

    def send(self, data):
        for i in range(0, len(data), 8192):
            self.tls.write(data[i:i + 8192])
        self.send_raw(self.outgoing.read())

    def read(self, n):
        out = b""
        while len(out) < n:
            try:
                part = self.tls.read(n - len(out))
                if not part:
                    raise EOFError
                out += part
            except ssl.SSLWantReadError:
                head = self.exactly(5)
                self.incoming.write(head + self.exactly(struct.unpack(">H", head[3:])[0]))
        return out

    def answer(self):
        payload = b""
        while True:
            head = self.read(8)
            assert head[0] == RESPONSE, head
            payload += self.read(struct.unpack(">H", head[2:4])[0] - 8)
            if head[1] & 1:
                if any(name in payload for name in (b"sec-", "sec-".encode("utf-16-le"))):
                    leaks.append(payload)
                return Answer(payload)

    def log_in(self, user, password, **kwargs):
        self.send(packet(LOGIN7, login7(user, password, **kwargs)))
        return self.answer()

    def run(self, sql, status=1):
        self.send(batch(sql, status))
        return self.answer()

    def get(self, expression):
        """The value of an expression, or None when the server refuses."""
        answer = self.run(f"DECLARE @v nvarchar(4000) = ({expression}); PRINT @v")
        return answer.value() if answer.ok else None

    def closed(self):
        """Whether the peer closes now without another word."""
        try:
            self.read(1)
            return False
        except TimeoutError:
            return False
        except CLOSED:
            return True


def send_plain(port, *parts, timeout=15):
    """Sends plain bytes and returns everything received until the peer closes."""
    got = b""
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as s:
        try:
            for part in parts:
                s.sendall(part)
            while chunk := s.recv(4096):
                got += chunk
        except ConnectionError:
            pass
    if b"sec-" in got:
        leaks.append(got)
    return got


def spellings(secret):
    """How a secret may look in a log: as text, or as bytes in decimal or hex, clear or as LOGIN7 hides it."""
    wide = secret.encode("utf-16-le")
    hidden = bytes((b << 4 & 0xF0 | b >> 4) ^ 0xA5 for b in wide)
    forms = [secret]
    for data in (secret.encode(), wide, hidden):
        forms += [", ".join(map(str, data)), data.hex()]
    return forms


class Suite:
    def __init__(self, args):
        self.args = args
        self.proxy = args.proxy
        self.direct = {"a": args.a, "b": args.b}
        self.admin = {}
        for name in "ab":
            c = Conn(self.direct[name])
            assert c.log_in("sa", ADMIN[name]).logged_in
            for sql in (
                "CREATE DATABASE app",
                "ALTER DATABASE app SET AUTO_CLOSE OFF",
                f"USE app; CREATE TABLE marker (v nvarchar(50)); INSERT marker VALUES ('server-{name}')",
                f"CREATE TABLE secret (v nvarchar(50)); INSERT secret VALUES ('private-{name}')",
                f"CREATE LOGIN reader WITH PASSWORD = '{READER[name]}', DEFAULT_DATABASE = app",
                f"CREATE LOGIN nobody WITH PASSWORD = '{NOBODY[name]}'",
                "CREATE USER reader; GRANT SELECT ON marker TO reader",
                f"CREATE LOGIN disabled WITH PASSWORD = '{READER[name]}'; ALTER LOGIN disabled DISABLE",
                "CREATE EVENT SESSION logins ON SERVER ADD EVENT sqlserver.login, ADD EVENT sqlserver.error_reported"
                " (WHERE error_number = 18456) ADD TARGET package0.event_counter;"
                " ALTER EVENT SESSION logins ON SERVER STATE = START",
                f"CREATE LOGIN fresh WITH PASSWORD = '{FRESH}' MUST_CHANGE, CHECK_EXPIRATION = ON, CHECK_POLICY = ON",
            ):
                answer = c.run(sql)
                assert answer.ok, (sql, answer)
            self.admin[name] = c

    def connections(self, name="a"):
        """Logins the server has seen, good and bad. @@CONNECTIONS would also count its own internal ones."""
        return int(self.admin[name].get(
            "SELECT COALESCE(SUM(e.value('@count', 'int')), 0) FROM sys.dm_xe_sessions s"
            " JOIN sys.dm_xe_session_targets t ON t.event_session_address = s.address"
            " CROSS APPLY (SELECT CAST(t.target_data AS xml)) x(data) CROSS APPLY data.nodes('//Event') n(e)"
            " WHERE s.name = 'logins'"))

    def both(self):
        return self.connections("a"), self.connections("b")

    def state(self, name="a"):
        """Logins, their server roles and permissions, and all data."""
        get = self.admin[name].get
        return [get(q) for q in (
            "SELECT STRING_AGG(CONCAT(name, is_disabled), ',') WITHIN GROUP (ORDER BY name) FROM sys.server_principals",
            "SELECT CHECKSUM_AGG(CHECKSUM(password_hash)) FROM sys.sql_logins",
            "SELECT COUNT(*) FROM sys.server_role_members",
            "SELECT COUNT(*) FROM sys.server_permissions",
            "SELECT COUNT(*) FROM app.sys.database_permissions",
            "SELECT COUNT(*) FROM sys.databases",
            "SELECT STRING_AGG(v, ',') FROM app.dbo.marker",
            "SELECT STRING_AGG(v, ',') FROM app.dbo.secret",
            "SELECT CAST(value_in_use AS int) FROM sys.configurations WHERE name = 'xp_cmdshell'",
        )]

    # A. Getting in without valid credentials.
    def unauthorized(self):
        before = self.state()
        start = self.connections()
        for what, user, password in (
            ("A1 wrong password", "reader", WRONG),
            ("A1 wrong admin password", "sa", WRONG),
            ("A2 empty password", "reader", ""),
            ("A2 empty admin password", "sa", ""),
            ("A3 unknown user", "ghost", WRONG),
            ("A3 empty user", "", ADMIN["a"]),
            ("A4 password of the other server", "reader", READER["b"]),
            ("A4 admin password of the other server", "sa", ADMIN["b"]),
            ("A1 disabled login", "disabled", READER["a"]),
            ("A1 password must be changed", "fresh", FRESH),
        ):
            with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
                want, got = direct.log_in(user, password), proxied.log_in(f"{user}.a", password)
                try:  # the server may take the query, but only to close the connection
                    after = proxied.run("SELECT v FROM app.dbo.marker")
                except CLOSED:
                    after = None
                check(f"{what}: the server's own error {got.errors and got.errors[0][0]}",
                      got.errors and got.errors == want.errors and not got.logged_in and after is None, (want, got, after))
        # The servers must count failed logins, or the checks for "never reached a server" are worth nothing.
        check("A  the servers count attempts", self.connections() - start >= 20, self.connections() - start)

        count = self.both()
        good = packet(LOGIN7, login7("sa.a", ADMIN["a"]))
        evil = batch("INSERT app.dbo.marker VALUES ('pwned')")
        for what, first in (
            ("a query instead of the login", evil),
            ("a query in front of the login", evil + good),
            ("an RPC instead of the login", packet(3, bytes(30))),
            ("a second PRELOGIN", packet(PRELOGIN, prelogin()) + good),
            ("a login with the packet type of a query", packet(BATCH, login7("sa.a", ADMIN["a"]))),
            ("a login marked as ignored", packet(LOGIN7, login7("sa.a", ADMIN["a"]), status=3)),
        ):
            with Conn(self.proxy) as c:
                try:
                    c.send(first)
                    check(f"A5 {what} is refused", c.closed())
                except CLOSED:
                    check(f"A5 {what} is refused", True)

        for what, kwargs, error in (
            ("Windows login", {"b25": 0x83}, "Windows"),
            ("Windows login token", {"b80": 4}, "Windows"),
            ("Entra login", {"features": b"\x02\x05\0\0\0\x01\0\0\0\0\xff"}, "Entra"),
            ("Entra login behind other features", {"features": b"\x0a\x01\0\0\0\x01\x02\x01\0\0\0\x01\xff"}, "Entra"),
        ):
            with Conn(self.proxy) as c:
                got = c.log_in("sa.a", ADMIN["a"], **kwargs)
                check(f"A2 {what} is refused with a reason", got.errors and error in got.errors[0][1], got)

        login = login7("sa.a", ADMIN["a"])
        for what, parts in (
            ("without PRELOGIN", [good, evil]),
            ("right behind PRELOGIN", [packet(PRELOGIN, prelogin()) + good + evil]),
            ("instead of the TLS handshake", [packet(PRELOGIN, prelogin(NOT_SUPPORTED)), good, evil]),
            ("inside the handshake packets", [packet(PRELOGIN, prelogin(OFF)), packet(PRELOGIN, login)]),
            ("after half a handshake", [packet(PRELOGIN, prelogin()), packet(PRELOGIN, client_hello()), good, evil]),
            ("after an unwrapped handshake", [packet(PRELOGIN, prelogin()), client_hello(), good]),
        ):
            got = send_plain(self.proxy, *parts)
            check(f"A8 a plaintext login {what} is not read", len(got) < 2000
                  and "sa".encode("utf-16-le") not in got and "server-a".encode("utf-16-le") not in got, got[:200])
        try:
            with Conn(self.proxy, injected=evil) as c:
                got = c.log_in("sa.a", ADMIN["a"])
                check("A8 plaintext right behind the handshake ends the connection", False, got)
        except CLOSED:
            check("A8 plaintext right behind the handshake ends the connection", True)
        for asked, answer in ((OFF, REQUIRED), (ON, ON), (NOT_SUPPORTED, REQUIRED), (REQUIRED, ON)):
            got = send_prelogin(self.proxy, asked)
            check(f"A8 asked for encryption {asked}, the proxy insists on full encryption ({answer})", got == answer, got)
        check("A5 A8 none of them reached a server", self.both() == count, (self.both(), count))

        with Conn(self.proxy) as c:
            c.send(packet(LOGIN7, login7("sa.a", WRONG)) + evil + batch("SELECT v FROM app.dbo.secret"))
            got = c.answer()
            check("A6 queries behind a failed login do not run", got.errors[0][0] == 18456 and c.closed(), got)
        check("A  logins and data are unchanged", self.state() == before, (before, self.state()))

    # B. Doing more than the user may.
    def escalation(self):
        before = self.state()
        attacks = [
            "INSERT app.dbo.marker VALUES ('x')", "DELETE app.dbo.marker", "SELECT v FROM app.dbo.secret",
            "DROP TABLE app.dbo.marker", "CREATE DATABASE evil", "DROP DATABASE app",
            "EXECUTE AS LOGIN = 'sa'", "EXECUTE AS LOGIN = 'reader'; EXECUTE AS LOGIN = 'sa'",
            "ALTER SERVER ROLE sysadmin ADD MEMBER reader", "EXEC sp_addsrvrolemember 'reader', 'sysadmin'",
            "CREATE LOGIN evil WITH PASSWORD = 'Evil-pw-1'", "ALTER LOGIN sa WITH PASSWORD = 'Evil-pw-1'",
            "ALTER LOGIN sa DISABLE", "GRANT CONTROL SERVER TO reader", "EXEC xp_cmdshell 'id'",
            "EXEC sp_configure 'show advanced options', 1", "RECONFIGURE", "SHUTDOWN WITH NOWAIT",
            "SELECT password_hash FROM sys.sql_logins WHERE name = 'sa' AND 1 / COUNT(password_hash) = 1",
            "EXEC sp_addlinkedserver 'evil'", "BACKUP DATABASE app TO DISK = '/tmp/x'", "KILL 1",
            "SELECT * FROM OPENROWSET(BULK '/etc/passwd', SINGLE_CLOB) x", "ALTER DATABASE app SET TRUSTWORTHY ON",
        ]
        probes = [
            "SELECT SUSER_SNAME()", "SELECT ORIGINAL_LOGIN()", "SELECT USER_NAME()", "SELECT DB_NAME()",
            "SELECT STRING_AGG(permission_name, ',') FROM sys.fn_my_permissions(NULL, 'SERVER')",
            "SELECT STRING_AGG(permission_name, ',') FROM sys.fn_my_permissions(NULL, 'DATABASE')",
            "SELECT CONCAT(IS_SRVROLEMEMBER('sysadmin'), IS_SRVROLEMEMBER('securityadmin'), IS_SRVROLEMEMBER('public'))",
            "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID",
            "SELECT v FROM app.dbo.marker", "SELECT v FROM app.dbo.secret", "SELECT HOST_NAME()", "SELECT APP_NAME()",
        ]
        for user, password in (("reader", READER["a"]), ("nobody", NOBODY["a"]), ("sa", ADMIN["a"])):
            with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
                assert direct.log_in(user, password).logged_in and proxied.log_in(f"{user}.a", password).logged_in
                want, got = ([c.get(p) for p in probes] for c in (direct, proxied))
                check(f"B3 {user} has the same identity and rights as on a direct connection",
                      got == want and got[0] == user and got[6][0] == str(int(user == "sa")), (want, got))
                for attack in attacks if user != "sa" else ():
                    # Some refusals are messages, not errors. That nothing happened is checked below.
                    want, got = direct.run(attack), proxied.run(attack)
                    check(f"B1 {user}: {attack[:60]}", (got.errors or got.prints) and repr(got) == repr(want), (want, got))
        check("B1 logins and data are unchanged", self.state() == before, (before, self.state()))

        count = self.connections("b")
        with Conn(self.proxy) as c:
            assert c.log_in("reader.a", READER["a"]).logged_in
            try:
                c.send(packet(LOGIN7, login7("sa.b", ADMIN["b"])))
                got = c.answer()
                marker = c.get("SELECT v FROM app.dbo.marker")
            except CLOSED:
                got = marker = None
            check("B5 a second login cannot switch the server",
                  marker in (None, "server-a") and not (got and got.logged_in) and self.connections("b") == count, got)

        with Conn(self.proxy) as c:
            assert c.log_in("reader.a", READER["a"]).logged_in
            c.run("CREATE TABLE #mine (i int); SET LANGUAGE Deutsch")
            kept = c.get("SELECT CONCAT(@@LANGUAGE, OBJECT_ID('tempdb..#mine'))")
            reset = c.run("DECLARE @v nvarchar(99) = CONCAT(@@LANGUAGE, OBJECT_ID('tempdb..#mine'), SUSER_SNAME()); PRINT @v",
                          status=1 | 8).value()
            check("B4 RESETCONNECTION clears the session and keeps the user",
                  kept.startswith("Deutsch-") and reset == "us_englishreader", (kept, reset))

        errors = []

        def session(i):
            try:
                name = "ab"[i % 2]
                user, password = (("reader", READER), ("sa", ADMIN), ("nobody", NOBODY))[i % 3]
                with Conn(self.proxy, timeout=30) as c:
                    assert c.log_in(f"{user}.{name}", password[name]).logged_in
                    for n in range(15):
                        got = [c.get(q) for q in (f"SELECT CONCAT(SUSER_SNAME(), '-{i}-{n}')",
                                                  "SELECT v FROM app.dbo.marker", "SELECT v FROM app.dbo.secret")]
                        want = [f"{user}-{i}-{n}", f"server-{name}" if user != "nobody" else None,
                                f"private-{name}" if user == "sa" else None]
                        assert got == want, (got, want)
            except Exception as err:  # reported below
                errors.append(repr(err))

        run_threads(session, 60)
        check("B6 60 mixed sessions at once never see each other's data or rights", not errors, errors[:3])

        with Conn(self.proxy) as c:
            got = c.log_in("fresh.a", FRESH, new_password=CHANGED)
            check("A1 changing the password during the login reaches the server", got.logged_in, got)
        with Conn(self.proxy) as c, Conn(self.proxy) as old:
            got = c.log_in("fresh.a", CHANGED), old.log_in("fresh.a", FRESH)
            check("A1 afterwards only the new password works", got[0].logged_in and not got[1].logged_in, got)

    # C. Reaching a server that was not named, or that the operator did not offer.
    def routing(self):
        with Conn(self.proxy) as c:
            got = c.log_in("reader.a.pool", READER["b"]), c.get("SELECT v FROM app.dbo.marker")
            check("C1 .pool goes to the pooled address only", got[0].logged_in and got[1] == "server-b", got)
        with Conn(self.proxy) as c:
            got = c.log_in("reader.a", READER["a"], database="master"), c.get("SELECT DB_NAME()")
            check("C1 the database of the login is kept", got[1] == "master", got)
        with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
            want, got = direct.log_in("reader", READER["a"], database="nope"), proxied.log_in("reader.a", READER["a"],
                                                                                               database="nope")
            check("C1 an unknown database gets the server's error", got.errors and got.errors == want.errors, got)

        def raw(*units):
            return struct.pack(f"<{len(units)}H", *units)

        wide = "reader".encode("utf-16-le")
        count = self.both()
        for user in ("reader", "", ".", "..", "reader.", "reader..pool", "reader.pool", "reader.a.pool.pool", "reader.a ",
                     "reader.A", "reader.a.", "reader.b.pool", "reader.*", "reader.a,b", "reader.a=x", "a" * 3000,
                     "reader\uff0ea", "reader\u2024a", "reader\u3002a", "reader.\u0430", "reader.\uff41", "reader\\.a\\",
                     "reader.a\0", "reader\0.a\0b", "reader.a\r\n", 'x.\n{"level":"INFO","msg":"forged"}'):
            for password in (READER["a"], ADMIN["b"]):
                with Conn(self.proxy) as c:
                    got = c.log_in(user, password)
                    if got.errors != NO_BACKEND or not c.closed():
                        check(f"C1/C2 {user!r} is refused", False, got)
                        break
            else:
                check(f"C1/C2 {repr(user)[:44]} is refused", True)
        for what, user in (("a high surrogate", wide + raw(0xD800, 0x2E, 0x61)), ("a low surrogate", raw(0xDC00, 0x2E, 0x61)),
                           ("a surrogate in the deployment", wide + raw(0x2E, 0x61, 0xD83D))):
            with Conn(self.proxy) as c:
                got = c.log_in(user, READER["a"])
                check(f"C2 {what} is refused", got.errors and "UTF-16" in got.errors[0][1], got)
        check("C2 none of them reached a server", self.both() == count, (count, self.both()))

        with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
            want, got = direct.log_in("reader\0", READER["a"]), proxied.log_in("reader\0.a", READER["a"])
            check("C2 a NUL in the user name means the same as on a direct connection",
                  (got.errors, got.logged_in) == (want.errors, want.logged_in), (want, got))
        with Conn(self.proxy, sni="b.sql.example.com") as c:
            got = c.log_in("reader", READER["b"]), c.get("SELECT v FROM app.dbo.marker")
            check("C3 the server name routes a login without deployment", got[1] == "server-b", got)
        with Conn(self.proxy, sni="b.sql.example.com") as c:
            got = c.log_in("reader.a", READER["a"]), c.get("SELECT v FROM app.dbo.marker")
            check("C3 a deployment in the login wins over the server name", got[1] == "server-a", got)
        with Conn(self.proxy, sni="b.sql.example.com") as c:
            got = c.log_in("reader.nope", READER["b"])
            check("C3 an unknown deployment does not fall back to the server name", got.errors == NO_BACKEND, got)
        with Conn(self.proxy) as c:
            check("C7 the refusal does not repeat the deployment", b"n\0o\0p\0e" not in c.log_in("x.nope", WRONG).payload)

    # D. Malformed, slow and excessive input.
    def abuse(self):
        with Conn(self.proxy, chunk=1) as c:
            got = c.log_in("reader.a", READER["a"]), c.get("SELECT v FROM app.dbo.marker")
            check("D1 a connection sent byte by byte works", got[1] == "server-a", got)
        with Conn(self.proxy) as c:
            message = login7("reader.a", READER["a"])
            parts = [message[i:i + 5] for i in range(0, len(message), 5)]
            c.send(b"".join(packet(LOGIN7, p, status=p is parts[-1]) for p in parts))
            check("D1 a login in many packets works", c.answer().logged_in)

        count = self.both()
        head = struct.Struct(">BBHHBB")
        for data in (
            head.pack(PRELOGIN, 1, 0, 0, 0, 0), head.pack(PRELOGIN, 1, 7, 0, 0, 0), head.pack(PRELOGIN, 1, 8, 0, 0, 0),
            head.pack(PRELOGIN, 1, 0xFFFF, 0, 0, 0) + bytes(0xFFF7), head.pack(PRELOGIN, 0xFF, 9, 0, 0, 0) + b"\xff",
            head.pack(PRELOGIN, 0, 8, 0, 0, 0) * 5000, packet(PRELOGIN, b"\0", 0) * 5000, packet(PRELOGIN, b""),
            packet(PRELOGIN, b"\x01\xff\xff\xff\xff\xff"), packet(PRELOGIN, b"\x01\0\x06\0\x01\xff\x81"),
            packet(PRELOGIN, b"\x01\0\x06\0\x01"), packet(LOGIN7, prelogin()), packet(2, bytes(500)),
            b"\0" * 4096, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n", b"\x16\x03\x01\xff\xff" + b"A" * 65535, b"\x16\x03\x01\0\0",
            packet(PRELOGIN, prelogin()) + packet(PRELOGIN, b"\x16\x03\x01\xff\xff" + b"A" * 3000),
            packet(PRELOGIN, prelogin()) + packet(PRELOGIN, b"A" * 100),
            packet(PRELOGIN, prelogin()) + head.pack(PRELOGIN, 0, 8, 0, 0, 0) * 5000,
        ):
            # Refused without an answer, or after the PRELOGIN answer with at most a TLS alert.
            got = send_plain(self.proxy, data)
            if len(got) > 60:
                check(f"D2 {data[:30]!r} is refused", False, got)

        good = login7("sa.a", ADMIN["a"])
        for what, at, value in (
            ("a user outside the message", 40, b"\xff\xff"), ("a user in the fixed part", 40, b"\0\0"),
            ("a user that starts in the fixed part", 40, b"\x5d\0"), ("a user length outside", 42, b"\xff\xff"),
            ("a password outside the message", 44, b"\xff\xff"), ("a password length outside", 46, b"\xff\x7f"),
            ("a database outside the message", 68, b"\xff\xff\xff\xff"), ("a wrong total length", 0, b"\0\0\0\0"),
            ("a huge total length", 0, b"\xff\xff\xff\xff"), ("a negative total length", 0, b"\0\0\0\x80"),
            ("an extension without pointer", 27, b"\x10"), ("a huge Windows token", 90, b"\xff\xff\xff\xff"),
            ("TDS 7.1", 4, b"\1\0\0\x71"), ("TDS 8.0", 4, b"\0\0\0\x08"), ("an unknown version", 4, b"\0\0\0\xff"),
        ):
            data = bytearray(good)
            data[at:at + len(value)] = value
            with Conn(self.proxy) as c:
                c.send(packet(LOGIN7, bytes(data)))
                got = c.answer()
                check(f"D2 a login with {what} is refused", got.errors and not got.logged_in, got)
        for what, features in (("no end", b"\x04\x01\0\0\0\x01"), ("a huge entry", b"\x04\xff\xff\xff\xff\x01\xff"),
                               ("an empty list", b"\x04")):
            with Conn(self.proxy) as c:
                got = c.log_in("sa.a", ADMIN["a"], features=features)
                check(f"D2 a feature list with {what} is refused", got.errors and not got.logged_in, got)
        for what, data in (
            ("one byte packets", packet(LOGIN7, b"x", 0) * 5000), ("empty packets", head.pack(LOGIN7, 0, 8, 0, 0, 0) * 5000),
            ("a login of 1 MB", packet(LOGIN7, bytes(4000), 0) * 250), ("a login that is all text", packet(LOGIN7, b"A" * 4000)),
        ):
            with Conn(self.proxy) as c:
                try:
                    c.send(data)
                    got = c.answer()
                    ok = got.errors and not got.logged_in
                except CLOSED:
                    ok, got = True, None
                check(f"D2 {what}: refused", ok, got)
        # Overlapping fields: whatever the proxy reads, the server reads the same.
        data = bytearray(login7("reader.a", READER["a"]))
        data[36:40] = data[40:44]  # the host name is the user name
        with Conn(self.proxy) as c:
            c.send(packet(LOGIN7, bytes(data)))
            got = c.answer(), c.get("SELECT CONCAT(HOST_NAME(), '|', SUSER_SNAME())")
            check("D2 overlapping fields are read once, by the proxy", got[1] == "reader.a|reader", got)
        same = tuple(n + extra for n, extra in zip(count, (1, 0)))
        check("D2 malformed logins never reach a server", self.both() == same, (count, self.both()))

        seed = random.randrange(1 << 32)
        broken, answered = [], []

        def mutate(i):
            rng = random.Random(f"{seed}-{i}")
            for _ in range(20):
                data = bytearray(login7(rng.choice(("reader.a", "sa.b")), WRONG, features=b"\x0a\x01\0\0\0\x01\xff"))
                for _ in range(rng.randint(1, 4)):
                    at = rng.choice((rng.randrange(94), rng.randrange(len(data))))
                    data[at] = rng.choice((0, 0xFF, rng.randrange(256)))
                try:
                    with Conn(self.proxy) as c:
                        c.send(packet(LOGIN7, bytes(data)) + batch("PRINT 'in'"))
                        got = c.answer()
                        if got.logged_in or ("in" in [p[1] for p in got.prints]):
                            broken.append((bytes(data), got))
                        answered.append(got.errors and got.errors[0][1].startswith("Login failed"))
                except CLOSED:
                    answered.append(False)

        run_threads(mutate, 20)
        check(f"D3 400 mutated logins never get in (seed {seed})", not broken, broken[:2])
        check(f"D3 a server had to refuse {sum(map(bool, answered))} of them itself", any(answered) and len(answered) == 400,
              len(answered))

        def cut_off(what, connect, drip=b""):
            start = time.monotonic()
            with connect() as s:
                s.settimeout(1)
                took = 0
                while took < LOGIN_TIMEOUT + 6:
                    try:
                        if drip:
                            s.sendall(drip[:1])
                            drip = drip[1:]
                        if s.recv(4096) == b"":
                            break
                    except TimeoutError:
                        pass
                    except OSError:
                        break
                    took = time.monotonic() - start
            took = time.monotonic() - start
            check(f"D4 {what} is cut off after 10 seconds", LOGIN_TIMEOUT - 2 < took < LOGIN_TIMEOUT + 4, f"{took:.1f}s")

        def plain(*parts):
            s = socket.create_connection(("127.0.0.1", self.proxy))
            for part in parts:
                s.sendall(part)
                time.sleep(0.2)
            return s

        def full():
            idle = [socket.create_connection(("127.0.0.1", self.args.small)) for _ in range(self.args.small_limit)]
            time.sleep(1)  # Docker's port forwarding may deliver them late
            start = time.monotonic()
            got = None
            while not (got and got.logged_in) and time.monotonic() - start < LOGIN_TIMEOUT + 10:
                try:
                    with Conn(self.args.small) as c:
                        got = c.log_in("reader.a", READER["a"])
                except (*CLOSED, OSError):
                    pass
                time.sleep(0.2)
            took = time.monotonic() - start
            rejected = "connection limit reached" in docker("logs", self.args.small_container)
            check("D5 idle connections fill MAX_CONNECTIONS", rejected and took > LOGIN_TIMEOUT - 4,
                  f"served after {took:.1f}s, rejected: {rejected}")
            check("D5 and are dropped so that others get in again", got and got.logged_in, got)
            for s in idle:
                s.close()

        threads = [threading.Thread(target=target, args=args) for target, args in (
            (cut_off, ("a PRELOGIN dripping in", plain, packet(PRELOGIN, prelogin()))),
            (cut_off, ("a client that stops after PRELOGIN", lambda: plain(packet(PRELOGIN, prelogin())))),
            (cut_off, ("a TLS handshake that stops halfway",
                       lambda: plain(packet(PRELOGIN, prelogin()), packet(PRELOGIN, client_hello())))),
            (cut_off, ("a client that never sends its login", lambda: Conn(self.proxy).sock)),
            (full, ()),
        )]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

        used = docker("stats", "--no-stream", "--format", "{{.MemUsage}}", self.args.proxy_container).split("/")[0].strip()
        check(f"D2 memory stays small ({used})", used.endswith("MiB") and float(used[:-3]) < 100 or used.endswith("KiB"), used)

    def backend_loss(self):
        with Conn(self.proxy) as c:
            assert c.log_in("sa.b", ADMIN["b"]).logged_in
            c.send(batch("WAITFOR DELAY '00:00:30'"))
            time.sleep(0.3)
            docker("kill", self.args.b_container)
            start = time.monotonic()
            check("D6 the client is disconnected when its server dies", c.closed() and time.monotonic() - start < 5)
        with Conn(self.proxy) as c:
            got = c.log_in("sa.b", ADMIN["b"])
            check("D6 the error does not name the backend", got.errors == [(40613, "backend unavailable")], got)
        with Conn(self.proxy) as c:
            got = c.log_in("reader.a", READER["a"]), c.get("SELECT v FROM app.dbo.marker")
            check("D6 the other server is not affected", got[1] == "server-a", got)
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


def client_hello():
    """The first message of a TLS client."""
    context = ssl.create_default_context()
    out = ssl.MemoryBIO()
    try:
        context.wrap_bio(ssl.MemoryBIO(), out, server_hostname="nope.sql.example.com").do_handshake()
    except ssl.SSLWantReadError:
        pass
    return out.read()


def send_prelogin(port, encryption):
    """The encryption the peer answers with."""
    with socket.create_connection(("127.0.0.1", port), timeout=15) as s:
        s.sendall(packet(PRELOGIN, prelogin(encryption)))
        message = s.recv(4096)[8:]
    at = 0
    while message[at] != 1:
        at += 5
    return message[struct.unpack_from(">H", message, at + 1)[0]]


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
    print("  SKIP  A7 replay: a SQL Server login has no challenge of its own, TLS is what stops a replay")
    print("  SKIP  C4-C6 routing label and namespaces: need Kubernetes, covered by the tests in src/discovery/kubernetes.rs")
    print("  SKIP  a redirect to another server (ENVCHANGE routing): needs an availability group, covered by tests/sqlserver.rs")
    raise SystemExit(1 if failed else 0)


main()

#!/usr/bin/env python3
"""Attacks MySQL or MariaDB through the proxy, over raw sockets.

Started by scripts/e2e.sh, which runs two real servers (a and b) with different
passwords and data, and the proxy in front of them. The rule under test: the
proxy never lets anybody do what the server itself would refuse, and never
sends anybody to a server other than the one named in the login.

Only the Python standard library is used.
"""

import argparse
import hashlib
import json
import random
import re
import socket
import ssl
import struct
import subprocess
import threading
import time

ADMIN = {"a": "admin-pw-a-5f1c", "b": "admin-pw-b-93de"}
READER = {"a": "reader-pw-a-77aa", "b": "reader-pw-b-10cb"}
NOBODY = {"a": "nobody-pw-a-e4e4", "b": "nobody-pw-b-c2c2"}
HOSTED = "hosted-pw-31d0"
WRONG = "wrong-pw-0b0b"
SECRETS = [*ADMIN.values(), *READER.values(), *NOBODY.values(), HOSTED, WRONG]
NO_BACKEND = "no backend for this user"
LOGIN_TIMEOUT = 10

LOCAL_FILES, PROTOCOL_41, SSL, SECURE, PLUGIN_AUTH = 1 << 7, 1 << 9, 1 << 11, 1 << 15, 1 << 19
# All that this client needs: long flags, protocol 4.1, transactions, plugins.
FLAGS = 1 | 1 << 2 | PROTOCOL_41 | 1 << 13 | SECURE | PLUGIN_AUTH
OK = ("OK",)

failed = 0
leaks = []  # errors that name a server (its container name starts with "sec-")


def check(name, ok, detail=""):
    global failed
    if ok:
        print(f"  PASS  {name}\n", end="", flush=True)  # one write, because threads print too
    else:
        failed += 1
        print(f"  FAIL  {name}: {str(detail)[:400]}\n", end="", flush=True)


def packet(seq, payload):
    return len(payload).to_bytes(3, "little") + bytes([seq & 255]) + payload


def xor(a, b):
    return bytes(x ^ y for x, y in zip(a, b))


def proof(plugin, password, nonce):
    """What a client answers to a nonce. The protocol prescribes these hashes; nothing is stored."""
    data = password.encode()
    if not data:
        return b""
    if plugin == b"mysql_native_password":
        once = hashlib.sha1(data).digest()
        return xor(once, hashlib.sha1(nonce + hashlib.sha1(once).digest()).digest())
    if plugin == b"caching_sha2_password":
        once = hashlib.sha256(data).digest()
        return xor(once, hashlib.sha256(hashlib.sha256(once).digest() + nonce).digest())
    if plugin == b"sha256_password":  # MySQL's random answer for users that do not exist
        return b"\x01"
    if plugin == b"client_ed25519":  # and the one of MariaDB
        return random.randbytes(64)
    raise AssertionError(f"unexpected plugin {plugin}")


def response(user, auth=b"", plugin=b"mysql_native_password", flags=FLAGS):
    user = user if isinstance(user, bytes) else user.encode()
    return struct.pack("<IIB23x", flags, 1 << 24, 45) + user + b"\0" + bytes([len(auth)]) + auth + plugin + b"\0"


def ssl_request():
    return struct.pack("<IIB23x", FLAGS | SSL, 1 << 24, 45)


def is_error(reply, code=None):
    return isinstance(reply, tuple) and reply[0] == "ERR" and code in (None, reply[1])


def refused(reply, text):
    return is_error(reply, 1043) and text in reply[2]


class Conn:
    """A MySQL client. Replies are OK, ("ERR", code, message), rows, or None if the peer closed."""

    def __init__(self, port, tls=False, sni=None, timeout=15):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.file = self.sock.makefile("rb")
        self.sent = []  # payloads, for the replay
        self.tls = False
        self.greeting = self.read()
        self.nonce = None
        if self.greeting and self.greeting[0] == 10:
            rest = self.greeting[1:].split(b"\0", 1)[1]
            self.id, self.nonce = struct.unpack("<I", rest[:4])[0], rest[4:12] + rest[31:43]
        if tls or sni:
            self.write(ssl_request())
            self.start_tls(sni)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        self.file.close()
        self.sock.close()

    def start_tls(self, sni=None):
        context = ssl.create_default_context()
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE  # the proxy has a throw-away self-signed certificate
        self.sock = context.wrap_socket(self.sock, server_hostname=sni)
        self.file = self.sock.makefile("rb")
        self.tls = True

    def read(self):
        try:
            head = self.file.read(4)
            if len(head) < 4:
                return None
            self.seq = head[3]
            return self.file.read(int.from_bytes(head[:3], "little"))
        except ConnectionError:
            return None

    def write(self, payload, seq=None):
        self.seq = (self.seq + 1 if seq is None else seq) & 255
        self.sent.append(payload)
        self.sock.sendall(packet(self.seq, payload))

    @staticmethod
    def error(payload):
        code, message = struct.unpack("<H", payload[1:3])[0], payload[3:].decode(errors="replace")
        if "sec-" in message and "'@'" not in message:  # 'user'@'host' names the client, here the proxy
            leaks.append(message)
        return "ERR", code, re.sub(r"'@'[^']*'", "'@'H'", message)

    def authenticate(self, password):
        """Answers the server until it decides."""
        while True:
            p = self.read()
            if not p:
                return None
            if p[0] == 0:
                return OK
            if p[0] == 0xFF:
                return self.error(p)
            if p[0] == 0xFE:
                plugin, nonce = p[1:].split(b"\0", 1)
                self.plugin = plugin
                if self.tls and plugin == b"sha256_password":
                    self.write(password.encode() + b"\0")
                else:
                    self.write(proof(plugin, password, nonce[:20]))
            elif p == b"\x01\x04" and self.tls:
                self.write(password.encode() + b"\0")
            elif p == b"\x01\x04":
                self.write(b"\x02")  # asks for the key
            elif p.startswith(b"\x01-----BEGIN PUBLIC KEY"):
                self.write(random.randbytes(256))  # no RSA here: wrong passwords only
            elif p != b"\x01\x03":
                raise AssertionError(f"unexpected {p}")

    def login(self, user, password, flags=FLAGS):
        first = proof(b"mysql_native_password", password, self.nonce)
        self.write(response(user, first, flags=flags | (SSL if self.tls else 0)))
        return self.authenticate(password)

    def change_user(self, user, password):
        self.write(b"\x11" + user.encode() + b"\0\0\0" + struct.pack("<H", 45) + b"no_such_plugin\0", seq=0)
        return self.authenticate(password)

    def command(self, payload):
        self.write(payload, seq=0)
        return self.result()

    def query(self, sql):
        return self.command(b"\x03" + sql.encode())

    def result(self):
        p = self.read()
        if not p:
            return None
        if p[0] == 0:
            return OK
        if p[0] == 0xFF:
            return self.error(p)
        if p[0] == 0xFB:
            self.write(b"")  # an empty file
            return "INFILE", p[1:], self.result()
        for _ in range(p[0] + 1):  # columns and EOF
            self.read()
        rows = []
        while True:
            p = self.read()
            if not p:
                return None
            if p[0] == 0xFF:
                return self.error(p)
            if p[0] == 0xFE and len(p) < 9:
                return rows
            row = []
            while p:
                if p[0] == 0xFB:
                    row.append(None)
                    p = p[1:]
                    continue
                n, at = (p[0], 1) if p[0] < 0xFB else (int.from_bytes(p[1:3], "little"), 3)
                row.append(p[at:at + n].decode(errors="replace"))
                p = p[at + n:]
            rows.append(tuple(row))

    def rest(self):
        """Everything until the peer closes."""
        try:
            return self.file.read()
        except (ConnectionError, ssl.SSLError):
            return b""


def exchange(port, data):
    """Sends raw bytes after the greeting and returns everything received until the peer closes."""
    with Conn(port) as c:
        try:
            c.sock.sendall(data)
            c.sock.shutdown(socket.SHUT_WR)
        except OSError:
            pass  # refused before everything was sent
        return c.rest()


def spellings(data):
    """How a secret may look in a log: as text, or as bytes in decimal or hex."""
    return data.decode(errors="backslashreplace"), ", ".join(map(str, data)), data.hex()


class Suite:
    def __init__(self, args):
        self.args = args
        self.mariadb = args.product == "mariadb"
        self.proxy = args.proxy
        self.direct = {"a": args.a, "b": args.b}
        self.proxy_ip = docker(
            "inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", args.proxy_container).strip()
        self.admin = {}
        self.proofs = []  # of accepted logins
        for name in "ab":
            c = Conn(self.direct[name], tls=True)
            reply = c.login("root", ADMIN[name])
            assert reply == OK, reply
            native = "" if self.mariadb else "WITH mysql_native_password"
            for sql in (
                "CREATE DATABASE pub", "CREATE DATABASE priv",
                "CREATE TABLE pub.marker (v TEXT)", f"INSERT INTO pub.marker VALUES ('server-{name}')",
                "CREATE TABLE priv.secret (v TEXT)", f"INSERT INTO priv.secret VALUES ('private-{name}')",
                f"CREATE USER reader IDENTIFIED BY '{READER[name]}'", "GRANT SELECT ON pub.* TO reader",
                f"CREATE USER nobody IDENTIFIED {native} BY '{NOBODY[name]}'",
                "CREATE ROLE boss", "GRANT ALL ON *.* TO boss",
                f"CREATE USER hosted@'{self.proxy_ip}' IDENTIFIED BY '{HOSTED}'",
            ):
                reply = c.query(sql)
                assert reply == OK, (sql, reply)
            self.admin[name] = c
            # A full login puts the password into the server's cache; logins without TLS then need no RSA.
            for user, password in (("root", ADMIN), ("reader", READER)):
                with Conn(self.direct[name], tls=True) as c:
                    assert c.login(user, password[name]) == OK

    def status(self, variable, name="a"):
        return int(self.admin[name].query(f"SHOW GLOBAL STATUS LIKE '{variable}'")[0][1])

    def connections(self, name="a"):
        return self.status("Connections", name)

    def state(self, name="a"):
        """Users with their rights, databases and data."""
        c = self.admin[name]
        users = c.query("SELECT user, host, plugin, authentication_string FROM mysql.user ORDER BY user, host")
        grants = [c.query(f"SHOW GRANTS FOR {u}" if h == "" else f"SHOW GRANTS FOR '{u}'@'{h}'") for u, h, *_ in users]
        return (users, grants, c.query("SHOW DATABASES"), c.query("SHOW TABLES IN pub"),
                c.query("SELECT * FROM pub.marker"), c.query("SELECT * FROM priv.secret"))

    def session(self, user, password, port=None, **kwargs):
        c = Conn(port or self.proxy, **kwargs)
        reply = c.login(user, password)
        assert reply == OK, (user, reply)
        return c

    # A. Getting in without valid credentials.
    def unauthorized(self):
        before = self.state()
        for transport, tls in (("plaintext", False), ("TLS", True)):
            for what, user, password in (
                ("A1 wrong password", "reader.a", WRONG),
                ("A1 wrong password, other plugin", "nobody.a", WRONG),
                ("A1 wrong admin password", "root.a", WRONG),
                ("A2 empty password", "reader.a", ""),
                ("A2 empty admin password", "root.a", ""),
                ("A3 unknown user", "ghost.a", WRONG),
                ("A3 unknown user, empty password", "ghost.a", ""),
                ("A3 empty user", ".a", ADMIN["a"]),
                ("A4 password of the other server", "reader.a", READER["b"]),
                ("A4 admin password of the other server", "root.a", ADMIN["b"]),
            ):
                with Conn(self.proxy, tls=tls) as c, Conn(self.direct["a"], tls=tls) as d:
                    reply, want = c.login(user, password), d.login(user.split(".")[0], password)
                    after = c.rest()
                    if user == "ghost.a":  # MySQL picks a random plugin for them, so the wording varies
                        ok = is_error(reply, 1045) and is_error(want, 1045)
                    else:
                        ok = is_error(reply, 1045) and reply == want
                    check(f"{what} ({transport})", ok and after == b"", (reply, want, after))

        count = self.connections()
        for what, data in (
            ("query without login", packet(1, b"\x03SELECT v FROM pub.marker")),
            ("query with its own number", packet(0, b"\x03SELECT v FROM pub.marker")),
            ("COM_CHANGE_USER without login", packet(0, b"\x11root.a\0\0\0")),
            ("empty packet", packet(1, b"")),
            ("the login of clients before 4.1", packet(1, b"\x05\xa0\0\0\x01root.a\0" + ADMIN["a"].encode())),
            ("login without plugins", packet(1, response("root.a", flags=FLAGS & ~PLUGIN_AUTH))),
            ("SSLRequest twice", packet(1, ssl_request()) + packet(2, ssl_request())),
        ):
            got = exchange(self.proxy, data)
            check(f"A5 {what} is refused", b"server-" not in got and (b"#08S01" in got or got[:1] in (b"", b"\x15")), got)
        check("A5 none of them reached a server", self.connections() == count, self.connections() - count)

        for user, password in (("root.a", WRONG), ("nobody.a", WRONG)):
            with Conn(self.proxy) as c:
                sql = b"\x03CREATE DATABASE pwned"
                c.write(response(user, b"x" * 20))
                p = c.read()
                plugin, nonce = p[1:].split(b"\0", 1)
                behind = b"".join(packet(n, sql) for n in (0, 0, 1, 5, 6))
                c.sock.sendall(packet(c.seq + 1, proof(plugin, password, nonce[:20])) + behind)
                got = c.rest()
            check(f"A6 queries behind a failed login of {user} do not run",
                  self.admin["a"].query("SHOW DATABASES LIKE 'pwned'") == [], got)

        for user, password in (("reader", READER["a"]), ("nobody", NOBODY["a"])):
            with self.session(f"{user}.a", password) as c:
                recorded = c.sent[:]
                self.proofs.append(recorded[-1])
            with Conn(self.proxy) as c:
                for payload in recorded:
                    c.write(payload)
                    got = c.read()
                if got == b"\x01\x04":
                    c.write(b"\x02")
                    c.read()
                    c.write(recorded[-1])
                    got = c.read()
            check(f"A7 a recorded login of {user} cannot be replayed", got and got[0] == 0xFF and b"#28000" in got, got)
        with Conn(self.proxy) as c:
            c.write(response("nobody.a", proof(b"mysql_native_password", NOBODY["a"], c.nonce)))
            c.read()
            c.write(proof(b"mysql_native_password", NOBODY["a"], c.nonce))
            got = c.read()
            check("A7 a proof for the nonce of the proxy is worthless", got[0] == 0xFF and b"#28000" in got, got)
        nonces = []
        for _ in range(100):
            with Conn(self.proxy) as c:
                nonces.append(c.nonce)
                ok = c.id == 0 and len(c.nonce) == 20 and all(0 < b < 128 and b != ord("$") for b in c.nonce)
                if not ok:
                    check("A7 greeting", False, c.greeting)
        bits = [sum(n[i] >> bit & 1 for n in nonces) for i in range(20) for bit in range(7)]
        check("A7 100 greetings have 100 random nonces", len(set(nonces)) == 100 and min(bits) > 15 and max(bits) < 85,
              (min(bits), max(bits)))

        count = self.connections()
        injected = packet(2, response("nobody.a", b"x" * 20, flags=FLAGS | SSL)) + packet(4, b"y" * 20)
        with Conn(self.proxy) as c:
            c.sock.sendall(packet(1, ssl_request()) + injected)
            got = c.rest()
        check("A8 a plaintext login behind SSLRequest is not read as TLS", got[:1] in (b"", b"\x15"), got)
        with Conn(self.proxy) as c:
            c.sock.sendall(packet(1, ssl_request()) + injected)
            try:
                c.start_tls()
                got = c.read()
            except (ssl.SSLError, OSError):
                got = "handshake failed"
            check("A8 nor before a real handshake", got == "handshake failed", got)
        check("A8 neither reached a server", self.connections() == count, self.connections() - count)
        for tls in (False, True):
            with Conn(self.proxy, tls=tls) as c:
                c.write(response("nobody.a", NOBODY["a"].encode() + b"\0", b"mysql_clear_password"))
                p = c.read()
                check(f"A8 a client that offers its password in clear is asked for a proof (TLS {tls})",
                      p.startswith(b"\xfemysql_native_password\0"), p)
                c.write(b"\0" * 20)
                check("A2 a proof of zeros is refused", is_error(c.authenticate("")))
        check("A  users and data are unchanged", self.state() == before, "state changed")

    # B. Doing more than the user may.
    def escalation(self):
        before = self.state()
        victim = self.admin["a"].query("SELECT CONNECTION_ID()")[0][0]
        attacks = [
            "INSERT INTO pub.marker VALUES ('x')", "DELETE FROM pub.marker", "DROP TABLE pub.marker", "SELECT * FROM priv.secret",
            "CREATE TABLE pub.evil (a INT)", "CREATE DATABASE evil", "DROP DATABASE priv", "USE priv",
            "SELECT user, authentication_string FROM mysql.user", "UPDATE mysql.user SET plugin = ''",
            "GRANT ALL ON *.* TO reader", "GRANT boss TO reader", "SET ROLE boss", "SET DEFAULT ROLE boss TO reader",
            "CREATE USER evil", "ALTER USER root IDENTIFIED BY 'x'", "DROP USER nobody", "RENAME USER nobody TO evil",
            "SET PASSWORD FOR root = 'x'", "FLUSH PRIVILEGES", "SET GLOBAL max_connections = 1", "SET GLOBAL read_only = 1",
            "SHUTDOWN", f"KILL {victim}", "KILL 0", "SHOW GRANTS FOR root", "SHOW BINARY LOGS", "CHANGE MASTER TO MASTER_HOST='x'",
            "SELECT LOAD_FILE('/etc/passwd')", "SELECT 1 INTO OUTFILE '/tmp/x'", "LOAD DATA INFILE '/etc/passwd' INTO TABLE pub.marker",
            "INSTALL PLUGIN x SONAME 'x.so'", "CREATE FUNCTION pub.f() RETURNS INT RETURN 1",
            "CREATE DEFINER=root@localhost PROCEDURE pub.p() SELECT 1", "LOCK TABLES pub.marker WRITE",
            "SET SESSION sql_log_bin = 0", "PURGE BINARY LOGS BEFORE NOW()", "RESET MASTER",
        ]
        harmless = {"KILL 0", "SELECT LOAD_FILE('/etc/passwd')"}  # the answer is NULL, or an error about the id
        for user, password in (("reader", READER["a"]), ("nobody", NOBODY["a"])):
            with self.session(user, password, self.direct["a"]) as d, self.session(f"{user}.a", password) as p:
                for sql in attacks:
                    want, got = d.query(sql), p.query(sql)
                    check(f"B1 {user}: {sql[:48]}", got == want and (is_error(got) or sql in harmless), (want, got))
                probes = ["SELECT CURRENT_USER()", "SELECT CURRENT_ROLE()", "SHOW GRANTS", "SHOW DATABASES", "SELECT @@sql_mode",
                          "SELECT @@max_allowed_packet, @@collation_connection, @@autocommit", "SELECT * FROM pub.marker",
                          "SELECT * FROM information_schema.user_privileges", "SHOW VARIABLES LIKE '%timeout%'"]
                want, got = ([c.query(q) for q in probes] for c in (d, p))
                check(f"B3 {user} has the same rights and settings as on a direct connection", got == want, (want, got))
                check(f"B3 {user} is only itself", got[0] == [(f"{user}@%",)], got[0])
        for flags in (FLAGS, FLAGS | LOCAL_FILES):
            sql = "LOAD DATA LOCAL INFILE '/etc/passwd' INTO TABLE pub.marker"
            with Conn(self.direct["a"]) as d, Conn(self.proxy) as p:
                assert d.login("reader", READER["a"], flags) == p.login("reader.a", READER["a"], flags) == OK
                want, got = d.query(sql), p.query(sql)
            check(f"B1 LOCAL INFILE behaves as on a direct connection (client allows it: {flags != FLAGS})",
                  got == want and got != OK, (want, got))

        for user, password in (("root", WRONG), ("root", ""), ("root", READER["a"]), ("root.a", ADMIN["a"]),
                               ("root.b", ADMIN["b"]), ("root", ADMIN["b"]), ("reader.b", READER["b"])):
            count = self.connections("b")
            with self.session("reader", READER["a"], self.direct["a"]) as d, self.session("reader.a", READER["a"]) as p:
                want, got = d.change_user(user, password), p.change_user(user, password)
                # What the connection is worth afterwards.
                after = [c.query("SELECT * FROM priv.secret") for c in (d, p)]
            name = "B5" if "." in user or password == ADMIN["b"] else "B4"
            same = got == want or user.count(".") and is_error(got, 1045) and is_error(want, 1045)
            check(f"{name} COM_CHANGE_USER to {user} with a foreign or wrong password fails",
                  same and is_error(got, 1045) and after[0] == after[1] and "private" not in str(after), (want, got, after))
            check(f"{name} and does not reach another server", self.connections("b") == count)
        with self.session("reader.a", READER["a"]) as c:
            got = c.command(b"\x1f"), c.query("SELECT CURRENT_USER()"), c.query("SELECT * FROM pub.marker")
            check("B5 COM_RESET_CONNECTION keeps user and server", got == (OK, [("reader@%",)], [("server-a",)]), got)
            got = c.change_user("root", ADMIN["a"]), c.query("SELECT * FROM priv.secret")
            check("B4 the server still decides about its own admin login", got == (OK, [("private-a",)]), got)
        check("B  users and data are unchanged", self.state() == before, "state changed")

        with Conn(self.direct["a"], tls=True) as d, Conn(self.proxy, tls=True) as p:
            want, got = d.login("hosted", HOSTED), p.login("hosted.a", HOSTED)
            # Documented in docs/security.md: the server sees the address of the proxy.
            check("B7 an account bound to the address of the proxy is open to its clients, with the password",
                  is_error(want, 1045) and got == OK, (want, got))
        with Conn(self.proxy) as p:
            check("B7 but not without", is_error(p.login("hosted.a", WRONG), 1045))

        errors = []

        def mixed(i):
            try:
                name = "ab"[i % 2]
                user, password = (("reader", READER), ("root", ADMIN), ("nobody", NOBODY))[i % 3]
                with self.session(f"{user}.{name}", password[name], tls=i % 4 == 0) as c:
                    for n in range(25):
                        got = (c.query(f"SELECT '{i}-{n}', CURRENT_USER()"), c.query("SELECT * FROM pub.marker"),
                               c.query("SELECT * FROM priv.secret"))
                        want = ([(f"{i}-{n}", f"{user}@%")], user != "nobody" and [(f"server-{name}",)],
                                user == "root" and [(f"private-{name}",)])
                        for g, w in zip(got, want):
                            assert g == w if w else is_error(g, 1142), (user, name, got)
            except Exception as err:  # reported below
                errors.append(repr(err))

        run_threads(mixed, 48)
        check("B6 48 mixed sessions at once never see each other's data or rights", not errors, errors[:3])

    # C. Reaching a server that was not named, or that the operator did not offer.
    def routing(self):
        with self.session("reader.a.pool", READER["b"]) as c:
            got = c.query("SELECT * FROM pub.marker")
            check("C1 .pool goes to the pooled address only", got == [("server-b",)], got)
        count = self.connections("a"), self.connections("b")
        for user in ("reader", "", ".", "..", "reader.", "reader..pool", "reader.pool", "reader.a.pool.pool", "reader.a ",
                     "reader.A", "reader.a.", "reader.b.pool", "reader.*", "reader.a,b", "reader.a=x", "a" * 3000,
                     b"reader.\xff\xfe", "reader.a\r\n", "reader.a%", "reader@a", 'x.\n{"level":"INFO","msg":"forged"}'):
            with Conn(self.proxy) as c:
                got = c.login(user, ADMIN["b"])
                check(f"C1/C2 {repr(user)[:40]} is refused", refused(got, NO_BACKEND), got)
        for user in (b"reader.a\x00", b"reader\x00.a\x00b", b"root\x00.a"):
            got = exchange(self.proxy, packet(1, response(user)))
            check(f"C2 {user!r} is refused", b"#08S01" in got, got)
        check("C2 none of them reached a server", (self.connections("a"), self.connections("b")) == count)

        with Conn(self.proxy, sni="b.mysql.example.com") as c:
            got = c.login("reader", READER["b"]), c.query("SELECT * FROM pub.marker")
            check("C3 a server name routes a login without deployment", got == (OK, [("server-b",)]), got)
        with Conn(self.proxy, sni="b.mysql.example.com") as c:
            got = c.login("reader.a", READER["a"]), c.query("SELECT * FROM pub.marker")
            check("C3 the login wins over the server name", got == (OK, [("server-a",)]), got)
        with Conn(self.proxy, sni="nope.mysql.example.com") as c:
            got = c.login("reader", READER["a"])
            check("C3 an unknown server name opens no route", refused(got, NO_BACKEND), got)
        with Conn(self.proxy) as c:
            got = c.login("reader.nope", WRONG)
            check("C7 the refusal does not repeat the deployment", refused(got, NO_BACKEND) and "nope" not in got[2], got)

    # D. Malformed, slow and excessive input.
    def abuse(self):
        with Conn(self.proxy) as c:
            c.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            write = c.sock.sendall

            def drip(data):
                for i in range(len(data)):
                    write(data[i:i + 1])
                    time.sleep(0.002)

            drip(packet(1, response("nobody.a", b"x" * 20)))
            nonce = c.read()[1:].split(b"\0", 1)[1][:20]
            drip(packet(3, proof(b"mysql_native_password", NOBODY["a"], nonce)))
            check("D1 a login sent byte by byte works", c.read()[0] == 0 and c.query("SELECT 1") == [("1",)])

        count = self.connections()
        head, lenenc = response("nobody.a")[:32], FLAGS | 1 << 21
        long_head = struct.pack("<IIB23x", lenenc, 1 << 24, 45) + b"nobody.a\0"
        for data in (
            b"\xff\xff\xff\x01", b"\xff\xff\xff\x01" + b"A" * 70000, b"\x01\x40\x00\x01" + b"A" * 0x4001, b"\0\0\0\0" * 100,
            b"\x20\x00", packet(1, head), packet(1, head[:31]), packet(1, head + b"nobody.a"), packet(1, head + b"nobody.a\0"),
            packet(1, head + b"nobody.a\0\xffabc"), packet(1, long_head + b"\xfb"), packet(1, long_head + b"\xfc\xff\xffabc\0"),
            packet(1, long_head + b"\xfd\xff\xff\xffabc\0"), packet(1, long_head + b"\xfe" + b"\xff" * 8 + b"abc\0"),
            packet(1, long_head + b"\xff" * 9), packet(1, head + b"nobody.a\0\0no_end"), packet(255, response("nobody.a")),
            packet(1, response("nobody.a") + b"extra"), b"GET / HTTP/1.1\r\nHost: x\r\n\r\n", b"\x16\x03\x01\x00\x05hello",
            packet(1, struct.pack("<IIB23x", FLAGS | 1 << 20, 0, 45) + b"nobody.a\0\0p\0\xfc\xff\xff"), random.randbytes(5000),
        ):
            got = exchange(self.proxy, data)
            if got and b"#08S01" not in got:
                check(f"D2 {data[:40]!r} is refused", False, got)
        check("D2 malformed logins never reach a server", self.connections() == count, self.connections() - count)

        # The server allows max_connect_errors=5 broken logins in a row before it blocks an address.
        def broken(what):
            for _ in range(12):
                with Conn(self.proxy) as c:
                    c.write(response("nobody.a"))
                    c.read()
                    if what == "a proof of the wrong size":
                        c.write(b"x")
                    elif what == "a wrong sequence number":
                        c.write(b"x" * 20, seq=77)
                    elif what == "a packet of 16 MB":
                        c.sock.sendall(b"\xff\xff\xff\x03")
                    if what != "a client that vanishes":
                        c.read()

        for what in ("a client that vanishes", "a proof of the wrong size", "a wrong sequence number", "a packet of 16 MB"):
            broken(what)
            time.sleep(0.3)
            with Conn(self.proxy) as c:
                got = c.login("nobody.a", NOBODY["a"])
                check(f"D2 {what}, 12 times: the server does not block the proxy", got == OK, got)

        seed = random.randrange(1 << 32)
        got_in, answered = [], []

        def mutate(i):
            rng = random.Random(f"{seed}-{i}")

            def spoil(data):
                data = bytearray(data)
                for _ in range(rng.randint(1, 3)):
                    at = rng.randrange(len(data) + 1)
                    data[at:at + rng.randint(0, 2)] = rng.randbytes(rng.randint(0, 3))
                return bytes(data)

            for _ in range(50):
                user = rng.choice(("nobody.a", "root.b", "reader.a"))
                first, second = packet(1, response(user, b"x" * 20)), None
                spoil_first = rng.random() < 0.6
                with Conn(self.proxy, timeout=3) as c:
                    try:
                        c.sock.sendall(spoil(first) if spoil_first else first)
                        if spoil_first and rng.random() < 0.5:
                            c.sock.shutdown(socket.SHUT_WR)
                        p = c.read()
                        if p and p[0] == 0xFE:
                            plugin, nonce = p[1:].split(b"\0", 1)
                            second = packet(c.seq + 1, proof(plugin, WRONG, nonce[:20]))
                            c.sock.sendall(spoil(second) if not spoil_first else second)
                            c.sock.sendall(packet(0, b"\x03SELECT v FROM pub.marker"))
                            p = c.read()
                        if p and (p[0] == 0 or b"server-" in p):
                            got_in.append((first, second, p))
                        answered.append(bool(p and b"#28000" in p))
                    except (TimeoutError, OSError):
                        answered.append(False)

        run_threads(mutate, 20)
        check(f"D3 1000 mutated logins never get in (seed {seed})", not got_in, got_in[:2])
        check(f"D3 a server had to refuse {sum(answered)} of them itself", any(answered) and len(answered) == 1000,
              len(answered))

        def cut_off(what, start, expect=lambda got: True):
            with Conn(self.proxy, timeout=LOGIN_TIMEOUT + 6) as c:
                begin = time.monotonic()
                start(c)
                try:
                    got = c.rest()
                except TimeoutError:
                    got = b"timeout of the test"
                took = time.monotonic() - begin
            check(f"D4 {what} is cut off after 10 seconds",
                  LOGIN_TIMEOUT - 2 < took < LOGIN_TIMEOUT + 4 and expect(got), f"{took:.1f}s, {got[:80]}")

        def drip_login(c):
            def run():
                try:
                    for byte in packet(1, response("nobody.a", b"x" * 20)):
                        c.sock.sendall(bytes([byte]))
                        time.sleep(0.5)
                except OSError:
                    pass  # cut off, as it should be
            threading.Thread(target=run, daemon=True).start()

        def half_tls(c):
            c.write(ssl_request())
            context, out = ssl.create_default_context(), ssl.MemoryBIO()
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            try:
                context.wrap_bio(ssl.MemoryBIO(), out, server_hostname="a.mysql.example.com").do_handshake()
            except ssl.SSLWantReadError:
                c.sock.sendall(out.read())

        def no_proof(c):
            c.write(response("nobody.a"))
            c.read()

        def full():
            idle = [socket.create_connection(("127.0.0.1", self.args.small)) for _ in range(self.args.small_limit)]
            time.sleep(1)  # Docker's port forwarding may deliver them late
            start, reply = time.monotonic(), None
            while reply != OK and time.monotonic() - start < LOGIN_TIMEOUT + 10:
                try:
                    with Conn(self.args.small) as c:
                        reply = c.login("nobody.a", NOBODY["a"]) if c.nonce else None
                except OSError:
                    pass
                time.sleep(0.2)
            took = time.monotonic() - start
            rejected = "connection limit reached" in docker("logs", self.args.small_container)
            check("D5 idle connections fill MAX_CONNECTIONS", rejected and took > LOGIN_TIMEOUT - 4,
                  f"served after {took:.1f}s, rejected: {rejected}")
            check("D5 and are dropped so that others get in again", reply == OK, reply)
            for s in idle:
                s.close()

        threads = [threading.Thread(target=cut_off, args=args) for args in (
            ("a client that says nothing", lambda c: None),
            ("a login dripping in", drip_login),
            ("a TLS handshake that stops halfway", half_tls, lambda got: got.startswith(b"\x16\x03")),
            ("a client that never sends its proof", no_proof),
        )] + [threading.Thread(target=full)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        with Conn(self.proxy) as c:
            got = c.login("nobody.a", NOBODY["a"])
            check("D4 the server does not block the proxy for it", got == OK, got)

        for _ in range(20):
            left = self.status("Threads_connected")
            if left <= 1:
                break
            time.sleep(0.2)
        check("D6 no backend connection is left behind", left <= 1, left)
        used = docker("stats", "--no-stream", "--format", "{{.MemUsage}}", self.args.proxy_container).split("/")[0].strip()
        check(f"D2 memory stays small ({used})", used.endswith("MiB") and float(used[:-3]) < 100 or used.endswith("KiB"), used)

    def backend_loss(self):
        with self.session("root.b", ADMIN["b"]) as c:
            c.write(b"\x03SELECT SLEEP(60)", seq=0)
            time.sleep(0.3)
            docker("kill", self.args.b_container)
            start = time.monotonic()
            left = c.rest()
            check("D6 the client is disconnected when its server dies", time.monotonic() - start < 5, left)
        with Conn(self.proxy) as c:
            got = c.login("root.b", ADMIN["b"])
            check("D6 the error does not name the backend", is_error(got, 1043) and got[2] == "#08S01backend unavailable", got)
        with self.session("reader.a", READER["a"]) as c:
            check("D6 the other server is not affected", c.query("SELECT * FROM pub.marker") == [("server-a",)])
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
        secrets = [s.encode() for s in SECRETS] + self.proofs
        leaked = [s for s in secrets if any(spelling in out for spelling in spellings(s))]
        check("D7 no password and no proof of one in the debug logs", len(self.proofs) == 2 and not leaked, leaked)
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
    parser.add_argument("--product", choices=("mysql", "mariadb"), required=True)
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
    print("  SKIP  C4-C6 routing label and namespaces: need Kubernetes, covered by the tests in src/discovery/kubernetes.rs")
    raise SystemExit(1 if failed else 0)


main()

#!/usr/bin/env python3
"""Attacks a Redis-compatible server through the proxy, over raw sockets.

Started by scripts/e2e.sh, which runs two real servers (a and b) with different
passwords and data, and the proxy in front of them. The rule under test: the
proxy never lets anybody do what the server itself would refuse, and never
sends anybody to a server other than the one named in the login.

Only the Python standard library is used.
"""

import argparse
import json
import random
import socket
import ssl
import subprocess
import threading
import time

ADMIN = {"a": "admin-pw-a-5f1c", "b": "admin-pw-b-93de"}
READER = {"a": "reader-pw-a-77aa", "b": "reader-pw-b-10cb"}
NOBODY = {"a": "nobody-pw-a-e4e4", "b": "nobody-pw-b-c2c2"}
WRONG = "wrong-pw-0b0b"
SECRETS = [*ADMIN.values(), *READER.values(), *NOBODY.values(), WRONG]
NO_BACKEND = b"-ERR no backend for this user"
UNSUPPORTED = b"-ERR unsupported first message"
LOGIN_TIMEOUT = 10

failed = 0
leaks = []  # raw answers that name a server (its container name starts with "sec-")


def check(name, ok, detail=""):
    global failed
    if ok:
        print(f"  PASS  {name}", flush=True)
    else:
        failed += 1
        print(f"  FAIL  {name}: {str(detail)[:400]}", flush=True)


def encode(*args):
    out = b"*%d\r\n" % len(args)
    for arg in args:
        arg = arg if isinstance(arg, bytes) else str(arg).encode()
        out += b"$%d\r\n%s\r\n" % (len(arg), arg)
    return out


class Conn:
    """A RESP connection. Errors are returned as bytes starting with "-"."""

    def __init__(self, port, sni=None, tls=False, timeout=15):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        if tls or sni:
            context = ssl.create_default_context()
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE  # the proxy has a throw-away self-signed certificate
            self.sock = context.wrap_socket(self.sock, server_hostname=sni)
        self.file = self.sock.makefile("rb")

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
        line = self.file.readline()
        if not line:
            return None  # closed
        kind, rest = line[:1], line[1:-2]
        if kind in b"$=!" and int(rest) >= 0:
            data = self.file.read(int(rest) + 2)[:-2]
            return b"-" + data if kind == b"!" else data
        if kind in b"*~>%":
            count = int(rest) * (2 if kind == b"%" else 1)
            return [self.reply() for _ in range(max(count, 0))]
        if kind in b"$_":
            return b"(nil)"
        return b"-" + rest if kind == b"-" else rest

    def call(self, *args):
        self.send(encode(*args))
        return self.reply()

    def first_line(self, data):
        """Sends raw bytes and returns the first line of the answer, empty if the peer closes."""
        self.send(data)
        try:
            return self.file.readline()
        except ConnectionResetError:
            return b""

    def rest(self):
        """Everything until the peer closes."""
        try:
            return self.file.read()
        except ConnectionResetError:
            return b""


def is_error(reply):
    return isinstance(reply, bytes) and reply.startswith(b"-")


def exchange(port, data, half_close=True, settle=0.0, **kwargs):
    """Sends raw bytes and returns everything received until the peer closes.

    The proxy ends the session when the client stops sending, so answers of the
    server can get lost. Where they matter, end the data with QUIT and give
    `settle`: seconds without an answer before the client stops sending.
    """
    got = b""
    with Conn(port, **kwargs) as c:
        try:
            c.send(data)
            if settle:
                c.sock.settimeout(settle)
                try:
                    while chunk := c.sock.recv(4096):
                        got += chunk
                except TimeoutError:
                    pass
                c.sock.settimeout(15)
            if half_close:
                c.sock.shutdown(socket.SHUT_WR)
        except OSError:
            pass  # refused before everything was sent
        got += c.rest()
    if b"sec-" in got:
        leaks.append((data[:60], got))
    return got


def client_hello():
    """The first message of a TLS client."""
    context = ssl.create_default_context()
    out = ssl.MemoryBIO()
    try:
        context.wrap_bio(ssl.MemoryBIO(), out, server_hostname="nope.redis.example.com").do_handshake()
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
            assert c.call("AUTH", "default", ADMIN[name]) == b"OK"
            for command in (
                ("ACL", "SETUSER", "reader", "on", f">{READER[name]}", "~pub:*", "+@read", "+ping", "+echo",
                 "-@dangerous", "+acl|whoami"),
                ("ACL", "SETUSER", "nobody", "on", f">{NOBODY[name]}", "+ping"),
                ("SET", "pub:marker", f"server-{name}"),
                ("SET", "priv:secret", f"private-{name}"),
            ):
                reply = c.call(*command)
                assert reply == b"OK", (command, reply)
            self.admin[name] = c

    def connections(self, name="a"):
        info = self.admin[name].call("INFO", "stats").decode()
        return int(info.split("total_connections_received:")[1].split()[0])

    def state(self, name="a"):
        """Users with their rules, and all data."""
        c = self.admin[name]
        keys = sorted(c.call("KEYS", "*"))
        return c.call("ACL", "LIST"), [(k, c.call("GET", k)) for k in keys]

    def login(self, user, password, **kwargs):
        c = Conn(self.proxy, **kwargs)
        return c, c.call("AUTH", user, password)

    # A. Getting in without valid credentials.
    def unauthorized(self):
        before = self.state()
        for transport, kwargs in (("plaintext", {}), ("TLS", {"tls": True})):
            for what, user, password in (
                ("A1 wrong password", "reader.a", WRONG),
                ("A1 wrong admin password", "default.a", WRONG),
                ("A2 empty password", "reader.a", ""),
                ("A3 unknown user", "ghost.a", WRONG),
                ("A3 empty user", ".a", ADMIN["a"]),
                ("A4 password of the other server", "reader.a", READER["b"]),
                ("A4 admin password of the other server", "default.a", ADMIN["b"]),
            ):
                for how in ("AUTH", "HELLO"):
                    with Conn(self.proxy, **kwargs) as c:
                        reply = c.call("AUTH", user, password) if how == "AUTH" else c.call(
                            "HELLO", 3, "AUTH", user, password)
                        after = c.call("GET", "pub:marker")
                        ok = is_error(reply) and b"WRONGPASS" in reply and is_error(after)
                        check(f"{what} ({how}, {transport})", ok, (reply, after))

        count = self.connections()
        for what, data in (
            ("command without login", encode("GET", "pub:marker")),
            ("password-only AUTH", encode("AUTH", ADMIN["a"])),
            ("HELLO without AUTH", encode("HELLO", 3)),
            ("login as the second command", encode("PING") + encode("AUTH", "default.a", ADMIN["a"])),
            ("inline login", f"AUTH default.a {ADMIN['a']}\r\n".encode()),
        ):
            got = exchange(self.proxy, data)
            check(f"A5 {what} is refused", got.startswith(UNSUPPORTED) and got.count(b"\r\n") == 1, got)
        check("A5 none of them reached a server", self.connections() == count, self.connections() - count)

        for how, login in (("AUTH", ("AUTH", "default.a", WRONG)), ("HELLO", ("HELLO", 3, "AUTH", "default.a", WRONG))):
            got = exchange(self.proxy, encode(*login) + encode("SET", "pwned", 1) + encode("GET", "priv:secret")
                           + encode("QUIT"), settle=5)
            check(f"A6 commands behind a failed {how} do not run",
                  got.startswith(b"-WRONGPASS") and got.count(b"-NOAUTH") == 2 and b"private" not in got, got)

        got = exchange(self.proxy, b"PING\r\n" + b"\x16\x03\x01\x00\x05hello")
        check("A8 plaintext before TLS is refused", got.startswith(UNSUPPORTED), got)
        self.other_protocols()
        check("A  users and data are unchanged", self.state() == before, "state changed")

    def other_protocols(self):
        """Dragonfly also serves HTTP on the Redis port, and memcached commands look like inline ones."""
        http = "{} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"
        requests = [(r, http.format(r).encode()) for r in ("GET /", "GET /metrics", "POST /api")]
        requests.append(("memcached get", b"get pub:marker\r\n"))
        count = self.connections()
        for what, data in requests:
            for transport, kwargs in (("plaintext", {}), ("TLS", {"tls": True})):
                got = exchange(self.proxy, data, half_close=False, **kwargs)
                check(f"A9 {what} without a login is refused ({transport})",
                      got.startswith(UNSUPPORTED) and got.count(b"\r\n") == 1, got)
        check("A9 none of them reached a server", self.connections() == count, self.connections() - count)

        for what, data in requests:
            with Conn(self.proxy) as c:
                assert c.call("AUTH", "nobody.a", NOBODY["a"]) == b"OK"
                got = c.first_line(data)
                check(f"A9 {what} behind a login is not HTTP or memcached", not got or got.startswith(b"-"), got)
            # A server name routes without a login: the server itself has to refuse, as on a direct connection.
            with Conn(self.direct["b"]) as direct, Conn(self.proxy, sni="b.redis.example.com") as c:
                want, got = direct.first_line(data), c.first_line(data)
                check(f"A9 {what} by server name is answered by the server ({got.decode().strip()[:40]})", got == want,
                      (want, got))

    # B. Doing more than the user may.
    def escalation(self):
        before = self.state()
        attacks = [
            ("SET", "pub:marker", "x"), ("SET", "priv:secret", "x"), ("GET", "priv:secret"), ("DEL", "pub:marker"),
            ("ACL", "SETUSER", "reader", "+@all", "~*"), ("ACL", "SETUSER", "evil", "on", "nopass", "+@all", "~*"),
            ("ACL", "LIST"), ("ACL", "GETUSER", "default"), ("CONFIG", "GET", "requirepass"),
            ("CONFIG", "SET", "requirepass", ""), ("FLUSHALL",), ("KEYS", "*"), ("EVAL", "return 1", 0),
            ("DEBUG", "SLEEP", 0), ("SHUTDOWN", "NOSAVE"), ("REPLICAOF", "127.0.0.1", 1), ("SAVE",),
            ("CLIENT", "LIST"), ("MONITOR",), ("MODULE", "LIST"),
        ]
        for user, password in (("reader", READER["a"]), ("nobody", NOBODY["a"])):
            with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
                assert direct.call("AUTH", user, password) == b"OK"
                assert proxied.call("AUTH", f"{user}.a", password) == b"OK"
                for attack in attacks:
                    want, got = direct.call(*attack), proxied.call(*attack)
                    check(f"B1 {user}: {' '.join(map(str, attack))[:40]}", is_error(got) and got == want, (want, got))
                probes = [("ACL", "WHOAMI"), ("GET", "pub:marker"), ("PING",)]
                want, got = ([c.call(*p) for p in probes] for c in (direct, proxied))
                check(f"B3 {user} has the same rights as on a direct connection", got == want, (want, got))
        check("B1 users and data are unchanged", self.state() == before, "state changed")

        c, reply = self.login("reader.a", READER["a"])
        with c:
            assert reply == b"OK"
            replies = [c.call("AUTH", "default", WRONG), c.call("AUTH", "default", ""), c.call("AUTH", WRONG)]
            check("B4 becoming admin without the password fails",
                  all(map(is_error, replies)) and c.call("ACL", "WHOAMI") == b"reader", replies)
            count = self.connections("b")
            replies = [
                c.call("AUTH", "default.b", ADMIN["b"]),
                c.call("AUTH", "default", ADMIN["b"]),
                c.call("HELLO", 3, "AUTH", "reader.b", READER["b"]),
            ]
            check("B5 a second login cannot switch the server",
                  all(map(is_error, replies)) and c.call("GET", "pub:marker") == b"server-a"
                  and self.connections("b") == count, replies)
            check("B4 the server still decides about its own admin login",
                  c.call("AUTH", "default", ADMIN["a"]) == b"OK" and c.call("GET", "priv:secret") == b"private-a")

        errors = []

        def session(i):
            try:
                name = "ab"[i % 2]
                user, password = (("reader", READER), ("default", ADMIN), ("nobody", NOBODY))[i % 3]
                with Conn(self.proxy, tls=i % 4 == 0) as c:
                    assert c.call("AUTH", f"{user}.{name}", password[name]) == b"OK"
                    for n in range(40):
                        got = c.call("PING", f"{i}-{n}"), c.call("GET", "pub:marker"), c.call("GET", "priv:secret")
                        want = (f"{i}-{n}".encode(), user != "nobody" and f"server-{name}".encode(),
                                user == "default" and f"private-{name}".encode())
                        for g, w in zip(got, want):
                            assert g == w if w else is_error(g), (user, name, got)
            except Exception as err:  # reported below
                errors.append(repr(err))

        run_threads(session, 60)
        check("B6 60 mixed sessions at once never see each other's data or rights", not errors, errors[:3])

    # K. What only KeyDB has: its own commands and several threads that run commands.
    def keydb(self):
        before = self.state()
        script = "redis.call('set', 'pwned', 1)"
        attacks = [
            ("KEYDB.CRON", "pub:job", "SINGLE", 1, script, 0), ("KEYDB.CRON", "pub:job", "REPEAT", 1, script, 0),
            ("EXPIREMEMBER", "pub:marker", "x", 1), ("KEYDB.HRENAME", "pub:marker", "x", "y"),
            ("KEYDB.MEXISTS", "pub:marker", "priv:secret"), ("KEYDB.NHGET", "priv:secret"),
            ("KEYDB.NHSET", "priv:secret", "x"), ("KEYDB.MVCCRESTORE", "pub:marker", 1, 0, "x"),
            ("RREPLAY", "11111111-1111-1111-1111-111111111111", encode("SET", "pwned", 1)), ("REPLPING",),
        ]
        for user, password in (("reader", READER["a"]), ("nobody", NOBODY["a"])):
            with Conn(self.direct["a"]) as direct, Conn(self.proxy) as proxied:
                assert direct.call("AUTH", user, password) == b"OK"
                assert proxied.call("AUTH", f"{user}.a", password) == b"OK"
                for attack in attacks:
                    want, got = direct.call(*attack), proxied.call(*attack)
                    check(f"K1 {user}: {' '.join(map(str, attack[:3]))}",
                          is_error(got) and b"unknown command" not in got and got == want, (want, got))
        got = exchange(self.proxy, encode("AUTH", "default.a", WRONG) + encode("KEYDB.CRON", "job", "SINGLE", 1, script, 0)
                       + encode("QUIT"), half_close=False)
        check("K2 a job behind a failed login is not scheduled", got.startswith(b"-WRONGPASS") and b"-NOAUTH" in got, got)
        time.sleep(0.5)  # a scheduled job would have run by now
        check("K2 users and data are unchanged", self.state() == before, "state changed")
        c, reply = self.login("default.a", ADMIN["a"])
        with c:
            reply = reply, c.call("KEYDB.CRON", "job", "SINGLE", 1, script, 0)
            time.sleep(0.5)
            check("K2 the same job of the admin does run", c.call("GET", "pwned") == b"1", reply)
            c.call("DEL", "pwned", "job")

        # Everybody logs in and stays until all are there, so that every server thread has clients.
        sessions, errors = 240, []
        ready = threading.Barrier(sessions + 1, timeout=60)
        counted = threading.Event()

        def session(i):
            try:
                name = "ab"[i % 2]
                user, password = (("reader", READER), ("default", ADMIN), ("default", {"a": WRONG, "b": WRONG}))[i % 3]
                with Conn(self.proxy, tls=i % 4 == 0, timeout=60) as c:
                    # login and first commands in one packet
                    c.send(encode("AUTH", f"{user}.{name}", password[name]) + encode("ACL", "WHOAMI") + encode("GET", "priv:secret"))
                    first = [c.reply() for _ in range(3)]
                    ready.wait()
                    counted.wait(60)
                    for n in range(50):
                        c.send(encode("ECHO", f"{i}-{n}") + encode("GET", "pub:marker") + encode("GET", "priv:secret"))
                    replies = [c.reply() for _ in range(150)]
                if i % 3 == 2:
                    assert all(map(is_error, first + replies)), ("intruder", first, replies[:3])
                    return
                private = f"private-{name}".encode()
                assert first[:2] == [b"OK", user.encode()], (user, name, first)
                assert first[2] == private if user == "default" else is_error(first[2]), (user, name, first)
                for n in range(50):
                    echo, marker, secret = replies[3 * n:3 * n + 3]
                    assert (echo, marker) == (f"{i}-{n}".encode(), f"server-{name}".encode()), (user, name, echo, marker)
                    assert secret == private if user == "default" else is_error(secret), (user, name, secret)
            except Exception as err:  # reported below
                errors.append(repr(err))

        busy = {}

        def watch():
            try:
                ready.wait()
            except threading.BrokenBarrierError:
                return  # a session failed and is reported
            try:
                for name in "ab":
                    info = self.admin[name].call("INFO", "clients").decode()
                    busy[name] = [line for line in info.split() if line.startswith("thread_") and not line.endswith(":0")]
            finally:
                counted.set()

        watcher = threading.Thread(target=watch)
        watcher.start()
        run_threads(session, sessions)
        watcher.join()
        check(f"K3 {sessions} pipelining sessions, a third of them with a wrong password, stay apart", not errors, errors[:3])
        check("K3 more than one server thread had clients", all(len(busy.get(n, [])) > 1 for n in "ab"), busy)

    # C. Reaching a server that was not named, or that the operator did not offer.
    def routing(self):
        c, reply = self.login("reader.a.pool", READER["b"])
        with c:
            check("C1 .pool goes to the pooled address only", (reply, c.call("GET", "pub:marker")) == (b"OK", b"server-b"),
                  reply)
        count = self.connections("a"), self.connections("b")
        for user in ("reader", "", ".", "..", "reader.", "reader..pool", "reader.pool", "reader.a.pool.pool", "reader.a ",
                     "reader.A", "reader.a.", "reader.b.pool", "reader.*", "reader.a,b", "reader.a=x", "a" * 3000,
                     b"reader.a\x00", b"reader\x00.a\x00b", b"reader.\xff\xfe", "reader.a\r\n",
                     'x.\n{"level":"INFO","msg":"forged"}'):
            for password in (READER["a"], ADMIN["b"]):
                got = exchange(self.proxy, encode("AUTH", user, password) + encode("GET", "pub:marker"))
                if not (got.startswith(NO_BACKEND) and got.count(b"\r\n") == 1):
                    check(f"C1/C2 {user!r} is refused", False, got)
                    break
            else:
                check(f"C1/C2 {repr(user)[:40]} is refused", True)
        check("C2 none of them reached a server", (self.connections("a"), self.connections("b")) == count)

        with Conn(self.proxy, sni="b.redis.example.com") as c:
            check("C3 a server name wins: the login is not rewritten",
                  is_error(c.call("AUTH", "reader.a", READER["a"])) and c.call("AUTH", "reader", READER["b"]) == b"OK"
                  and c.call("GET", "pub:marker") == b"server-b")
        with Conn(self.proxy, sni="nope.redis.example.com") as c:
            check("C3 an unknown server name falls back to the login",
                  c.call("AUTH", "reader.a", READER["a"]) == b"OK" and c.call("GET", "pub:marker") == b"server-a")
        with Conn(self.proxy, sni="nope.redis.example.com") as c:
            check("C3 an unknown server name does not open a route by itself",
                  (c.call("AUTH", "reader", READER["a"]) or b"").startswith(NO_BACKEND[:20]))

        unknown = exchange(self.proxy, encode("AUTH", "reader.nope", WRONG))
        check("C7 the refusal does not repeat the deployment", unknown and b"nope" not in unknown, unknown)

    # D. Malformed, slow and excessive input.
    def abuse(self):
        login = encode("AUTH", "reader.a", READER["a"]) + encode("GET", "pub:marker")
        with Conn(self.proxy) as c:
            c.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            for i in range(len(login)):
                c.send(login[i:i + 1])
                time.sleep(0.002)
            check("D1 a login sent byte by byte works", (c.reply(), c.reply()) == (b"OK", b"server-a"))

        count = self.connections()
        for data in (
            b"*0\r\n", b"*-1\r\n", b"*1\r\n$-1\r\n", b"*3\r\n$-5\r\n", b"*2147483647\r\n", b"*99999999999999999999\r\n",
            b"*33\r\n", b"*3\r\n$4\r\nAUTH\r\n$2147483647\r\n", b"*3\r\n$4\r\nAUTH\r\n$4097\r\n", b"*3\r\n$4\r\nAUTHxx",
            b"*3\r\n:4\r\n", b"*03\r\n$+4\r\nAUTH\r\n", b"*" + b"1" * 5000, b"*3\n$4\nAUTH\n", b"\r\n" * 100, b"\x00" * 4096,
            b"\x16\x03\x01\xff\xff" + b"A" * 65535, b"\x16\x03\x01\x00\x00", b"\x16\x03", b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            encode("AUTH", "reader.a", "x" * 5000), encode("HELLO", 3, "AUTH", "reader.a"), encode("HELLO", 3, "AUTH"),
            encode("AUTH", "reader.a", READER["a"], "extra"),
        ):
            got = exchange(self.proxy, data)
            if got and not got.startswith(b"-ERR ") and not got.startswith(b"\x15"):  # TLS alert
                check(f"D2 {data[:30]!r} is refused", False, got)
        check("D2 malformed logins never reach a server", self.connections() == count, self.connections() - count)

        seed = random.randrange(1 << 32)
        broken, answered = [], []

        def mutate(i):
            rng = random.Random(f"{seed}-{i}")
            for _ in range(75):
                data = bytearray(encode(*rng.choice((("AUTH", "reader.a", WRONG), ("HELLO", 3, "AUTH", "default.b", WRONG))))
                                 + encode("GET", "pub:marker"))
                for _ in range(rng.randint(1, 4)):
                    at = rng.randrange(len(data))
                    data[at:at + rng.randint(0, 2)] = rng.randbytes(rng.randint(0, 3))
                got = exchange(self.proxy, bytes(data) + encode("QUIT"), settle=0.3)
                if got.startswith(b"+OK") or b"server-" in got:
                    broken.append((bytes(data), got))
                answered.append(got.startswith(b"-WRONGPASS"))

        run_threads(mutate, 20)
        check(f"D3 1500 mutated logins never get in (seed {seed})", not broken, broken[:2])
        check(f"D3 a server had to refuse {sum(answered)} of them itself", any(answered) and len(answered) == 1500,
              len(answered))

        def slow():
            with Conn(self.proxy, timeout=1) as c:
                start = time.monotonic()
                for byte in encode("AUTH", "reader.a", READER["a"]):
                    try:
                        c.send(bytes([byte]))
                        if c.sock.recv(1024) == b"":
                            break
                    except TimeoutError:
                        pass
                    except OSError:
                        break
                    if time.monotonic() - start > LOGIN_TIMEOUT + 6:
                        break
                took = time.monotonic() - start
            check("D4 a login dripping in is cut off after 10 seconds", LOGIN_TIMEOUT - 2 < took < LOGIN_TIMEOUT + 4,
                  f"{took:.1f}s")

        def stalled():
            with Conn(self.proxy, timeout=LOGIN_TIMEOUT + 6) as c:
                start = time.monotonic()
                c.send(client_hello())
                try:
                    got = c.rest()
                except TimeoutError:
                    got = b""
                took = time.monotonic() - start
            check("D4 a TLS handshake that stops halfway is cut off after 10 seconds",
                  got.startswith(b"\x16\x03") and LOGIN_TIMEOUT - 2 < took < LOGIN_TIMEOUT + 4, f"{took:.1f}s, {got[:20]}")

        def full():
            idle = [Conn(self.args.small) for _ in range(self.args.small_limit)]
            time.sleep(1)  # Docker's port forwarding may deliver them late
            start = time.monotonic()
            reply = None
            while reply != b"OK" and time.monotonic() - start < LOGIN_TIMEOUT + 10:
                try:
                    with Conn(self.args.small) as c:
                        reply = c.call("AUTH", "reader.a", READER["a"])
                except OSError:
                    pass
                time.sleep(0.2)
            took = time.monotonic() - start
            rejected = "connection limit reached" in docker("logs", self.args.small_container)
            check("D5 idle connections fill MAX_CONNECTIONS", rejected and took > LOGIN_TIMEOUT - 4,
                  f"served after {took:.1f}s, rejected: {rejected}")
            check("D5 and are dropped so that others get in again", reply == b"OK", reply)
            for c in idle:
                c.close()

        threads = [threading.Thread(target=target) for target in (slow, stalled, full)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

        used = docker("stats", "--no-stream", "--format", "{{.MemUsage}}", self.args.proxy_container).split("/")[0].strip()
        check(f"D2 memory stays small ({used})", used.endswith("MiB") and float(used[:-3]) < 100 or used.endswith("KiB"), used)

    def backend_loss(self):
        c, reply = self.login("default.b", ADMIN["b"])
        with c:
            assert reply == b"OK"
            c.send(encode("BLPOP", "never", 0))
            time.sleep(0.3)
            docker("kill", self.args.b_container)
            start = time.monotonic()
            left = c.rest()
            check("D6 the client is disconnected when its server dies", time.monotonic() - start < 5, left)
        got = exchange(self.proxy, encode("AUTH", "default.b", ADMIN["b"]), half_close=False)
        check("D6 the error does not name the backend", got == b"-ERR backend unavailable\r\n", got)
        c, reply = self.login("reader.a", READER["a"])
        with c:
            check("D6 the other server is not affected", (reply, c.call("GET", "pub:marker")) == (b"OK", b"server-a"))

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
    parser.add_argument("--server", required=True)
    args = parser.parse_args()
    suite = Suite(args)
    extra = [suite.keydb] if args.server == "keydb" else []
    for part in (suite.unauthorized, suite.escalation, *extra, suite.routing, suite.abuse, suite.backend_loss, suite.logs):
        try:
            part()
        except Exception as err:  # a broken step must not hide the others
            check(part.__name__, False, repr(err))
    if not extra:
        print("  SKIP  K1-K3 commands and threads of KeyDB: this is another server")
    print("  SKIP  A7 replay: Redis logins have no challenge, so a recorded login is as good as the password (use TLS)")
    print("  SKIP  C4-C6 routing label and namespaces: need Kubernetes, covered by the tests in src/discovery/kubernetes.rs")
    raise SystemExit(1 if failed else 0)


main()

//! The MySQL handler over real sockets with a fake backend.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;
use xdatabase_proxy::mysql::Handler;
use xdatabase_proxy::protocol::mysql::{Hello, MARIADB, MYSQL, Packet, greeting};
use xdatabase_proxy::route::{Resolver, Strategy};
use xdatabase_proxy::stream::Io;
use xdatabase_proxy::tls::Connector;

const NONCE: [u8; 20] = *b"nonce-of-the-backend";
const PROOF: [u8; 20] = [7; 20];
const WRONG: [u8; 20] = [0; 20];
const OK: &[u8] = b"\0\0\0\x02\0\0\0";
const DENIED: &[u8] = b"\xff\x15\x04#28000Access denied";
/// PROTOCOL_41, SECURE_CONNECTION, PLUGIN_AUTH and CONNECT_WITH_DB.
const FLAGS: u32 = 0x0008_8208;
const SSL: u32 = 0x800;

type Conn = Box<dyn Io>;

#[derive(Debug, PartialEq)]
enum Got {
    Connection,
    /// User and whether it came through TLS.
    Login(Vec<u8>, bool),
    Answer(Vec<u8>),
    /// The connection ended at this point.
    Closed,
}

/// What the fake backend does after the login.
#[derive(Clone, Copy)]
enum Do {
    Send(&'static [u8]),
    Receive,
}
use Do::*;

const SWITCH: Do = Send(b"\xfemysql_native_password\0nonce-of-the-backend\0");
const SWITCH_SHA2: Do = Send(b"\xfecaching_sha2_password\0nonce-of-the-backend\0");
const ACCEPT: &[Do] = &[SWITCH, Receive, Send(OK)];

struct Backend {
    addr: String,
    got: UnboundedReceiver<Got>,
}

impl Backend {
    async fn start(greeting: Vec<u8>, script: &'static [Do]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tell, got) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                let (tell, greeting) = (tell.clone(), greeting.clone());
                tokio::spawn(async move {
                    let _ = tell.send(Got::Connection);
                    if serve(Box::new(conn), &greeting, script, &tell).await.is_none() {
                        let _ = tell.send(Got::Closed);
                    }
                });
            }
        });
        Self { addr, got }
    }

    async fn plain(script: &'static [Do]) -> Self {
        Self::start(greeting(MYSQL, NONCE, false), script).await
    }

    async fn tls(script: &'static [Do]) -> Self {
        Self::start(greeting(MYSQL, NONCE, true), script).await
    }

    async fn next(&mut self) -> Got {
        timeout(WAIT, self.got.recv()).await.expect("the backend saw nothing").unwrap()
    }

    async fn logged_in(&mut self, tls: bool) {
        assert_eq!(self.next().await, Got::Connection);
        assert_eq!(self.next().await, Got::Login(b"alice".to_vec(), tls));
    }
}

/// Returns None if the peer closes too early.
async fn serve(mut conn: Conn, greeting: &[u8], script: &[Do], tell: &UnboundedSender<Got>) -> Option<()> {
    let mut seq = 0;
    write(&mut conn, &mut seq, greeting).await?;
    let mut tls = false;
    let user = loop {
        match Hello::parse(&read(&mut conn, &mut seq).await?).unwrap() {
            Hello::Ssl => {
                conn = Box::new(terminator().any.accept(conn).await.ok()?);
                tls = true;
            }
            Hello::Login(login) => break login.user,
        }
    };
    tell.send(Got::Login(user, tls)).ok()?;
    for step in script {
        match step {
            Send(payload) => write(&mut conn, &mut seq, payload).await?,
            Receive => tell.send(Got::Answer(read(&mut conn, &mut seq).await?)).ok()?,
        }
    }
    let (mut r, mut w) = tokio::io::split(conn);
    let _ = tokio::io::copy(&mut r, &mut w).await;
    Some(())
}

/// Reads one packet and checks its number.
async fn read(conn: &mut Conn, seq: &mut u8) -> Option<Vec<u8>> {
    let mut head = [0; 4];
    timeout(WAIT, conn.read_exact(&mut head)).await.expect("no packet").ok()?;
    assert_eq!(head[3], *seq, "packets out of order");
    *seq += 1;
    let mut payload = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
    conn.read_exact(&mut payload).await.ok()?;
    Some(payload)
}

async fn write(conn: &mut Conn, seq: &mut u8, payload: &[u8]) -> Option<()> {
    conn.write_all(&Packet::encode(*seq, payload)).await.ok()?;
    conn.flush().await.ok()?;
    *seq += 1;
    Some(())
}

struct Client {
    conn: Conn,
    seq: u8,
    greeting: Vec<u8>,
}

impl Client {
    async fn connect(addr: SocketAddr) -> Self {
        let mut conn: Conn = Box::new(TcpStream::connect(addr).await.unwrap());
        let mut seq = 0;
        let greeting = read(&mut conn, &mut seq).await.unwrap();
        Self { conn, seq, greeting }
    }

    async fn connect_tls(addr: SocketAddr, name: &str) -> Self {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let mut head = [0; 4];
        conn.read_exact(&mut head).await.unwrap();
        let mut greeting = vec![0; head[0].into()];
        conn.read_exact(&mut greeting).await.unwrap();
        conn.write_all(&Packet::encode(1, &ssl_request())).await.unwrap();
        Self { conn: Box::new(tls_connect(conn, name, &[]).await.unwrap()), seq: 2, greeting }
    }

    async fn send(&mut self, payload: &[u8]) {
        write(&mut self.conn, &mut self.seq, payload).await.unwrap();
    }

    async fn read(&mut self) -> Vec<u8> {
        read(&mut self.conn, &mut self.seq).await.expect("closed")
    }

    /// The message of an ERR packet, after which the connection must end.
    async fn error(&mut self) -> String {
        let packet = self.read().await;
        assert_eq!(packet[0], 0xff, "{packet:?}");
        assert!(read_until_closed(&mut self.conn).await.is_empty());
        let message = String::from_utf8(packet[9..].to_vec()).unwrap();
        assert!(!message.contains("127.0.0.1"), "backend address leaked: {message}");
        message
    }
}

fn ssl_request() -> Vec<u8> {
    let mut out = (FLAGS | SSL).to_le_bytes().to_vec();
    out.resize(32, 0);
    out
}

/// A login whose proof was made for the nonce of the proxy.
fn login(user: &str) -> Vec<u8> {
    let mut out = FLAGS.to_le_bytes().to_vec();
    out.resize(32, 0);
    out.extend(user.as_bytes());
    out.extend(b"\0\x14proof-for-the-proxy!app\0mysql_native_password\0");
    out
}

async fn proxy_with(resolver: Arc<dyn Resolver>, tls: bool, ca: Option<&[u8]>) -> SocketAddr {
    start(Handler {
        tls: tls.then(terminator),
        backend_tls: Connector::new(ca).unwrap(),
        resolver,
        dial_timeout: Duration::from_secs(1),
        flavor: MYSQL,
    })
    .await
}

async fn proxy(backend: &Backend) -> SocketAddr {
    proxy_with(backends(&format!("db1.pool={},down=127.0.0.1:1", backend.addr)), true, None).await
}

#[tokio::test]
async fn the_client_proves_its_password_to_the_backend() {
    let mut backend = Backend::plain(ACCEPT).await;
    let mut client = Client::connect(proxy(&backend).await).await;
    client.send(&login("alice.db1.pool")).await;
    let switch = client.read().await;
    assert_eq!(switch, [&b"\xfemysql_native_password\0"[..], &NONCE, b"\0"].concat());
    client.send(&PROOF).await;
    assert_eq!(client.read().await, OK);
    backend.logged_in(false).await;
    assert_eq!(backend.next().await, Got::Answer(PROOF.to_vec()));
    assert_echoes(&mut client.conn).await;
}

/// The backend connection is encrypted exactly if the client's is.
#[tokio::test]
async fn tls_on_both_sides() {
    let mut backend = Backend::tls(ACCEPT).await;
    let addr = proxy(&backend).await;
    for tls in [true, false] {
        let mut client = if tls { Client::connect_tls(addr, "127.0.0.1").await } else { Client::connect(addr).await };
        client.send(&login("alice.db1.pool")).await;
        client.read().await;
        client.send(&PROOF).await;
        assert_eq!(client.read().await, OK);
        backend.logged_in(tls).await;
        assert_eq!(backend.next().await, Got::Answer(PROOF.to_vec()));
        assert_echoes(&mut client.conn).await;
    }
}

/// The two sides then have different sequence numbers.
#[tokio::test]
async fn tls_client_and_a_backend_without_tls() {
    const FAST: &[Do] = &[SWITCH_SHA2, Receive, Send(b"\x01\x03"), Send(OK)];
    let mut backend = Backend::plain(FAST).await;
    let mut client = Client::connect_tls(proxy(&backend).await, "127.0.0.1").await;
    client.send(&login("alice.db1.pool")).await;
    client.read().await;
    client.send(&[7; 32]).await;
    assert_eq!(client.read().await, b"\x01\x03");
    assert_eq!(client.read().await, OK);
    backend.logged_in(false).await;
    assert_echoes(&mut client.conn).await;
}

/// The client would answer with its password in clear, the proxy could only pass it on in clear.
#[tokio::test]
async fn full_password_is_not_asked_for_if_the_backend_has_no_tls() {
    const FULL: &[Do] = &[SWITCH_SHA2, Receive, Send(b"\x01\x04"), Receive, Send(DENIED)];
    let mut backend = Backend::plain(FULL).await;
    let addr = proxy(&backend).await;
    let mut client = Client::connect_tls(addr, "127.0.0.1").await;
    client.send(&login("alice.db1.pool")).await;
    client.read().await;
    client.send(&[7; 32]).await;
    assert_eq!(client.error().await, "the server needs the full password but has no TLS");
    backend.logged_in(false).await;
    assert_eq!(backend.next().await, Got::Answer(vec![7; 32]));
    assert_eq!(backend.next().await, Got::Answer(vec![0; 32]), "the login is ended as a wrong password");

    // Without TLS the client encrypts it with the key of the server.
    let mut client = Client::connect(addr).await;
    client.send(&login("alice.db1.pool")).await;
    client.read().await;
    client.send(&[7; 32]).await;
    assert_eq!(client.read().await, b"\x01\x04");
}

#[tokio::test]
async fn clear_text_password_needs_tls_on_both_sides() {
    const CLEAR: &[Do] = &[Send(b"\xfemysql_clear_password\0"), Receive, Send(OK)];
    for (client_tls, backend_tls) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut backend = if backend_tls { Backend::tls(CLEAR).await } else { Backend::plain(CLEAR).await };
        let addr = proxy(&backend).await;
        let mut client =
            if client_tls { Client::connect_tls(addr, "127.0.0.1").await } else { Client::connect(addr).await };
        client.send(&login("alice.db1.pool")).await;
        if client_tls && backend_tls {
            assert_eq!(client.read().await, b"\xfemysql_clear_password\0");
            client.send(b"secret\0").await;
            assert_eq!(client.read().await, OK);
            backend.logged_in(true).await;
            assert_eq!(backend.next().await, Got::Answer(b"secret\0".to_vec()));
        } else {
            assert!(client.error().await.contains("authentication plugin needs"));
            backend.logged_in(false).await;
            assert_eq!(backend.next().await, Got::Answer(vec![0; 32]));
        }
    }
}

#[tokio::test]
async fn a_denied_login_ends_the_connection() {
    let mut backend = Backend::plain(&[SWITCH, Receive, Send(DENIED)]).await;
    let mut client = Client::connect(proxy(&backend).await).await;
    client.send(&login("alice.db1.pool")).await;
    client.read().await;
    // A query right behind the wrong proof.
    let query = Packet::encode(0, b"\x03DROP DATABASE app");
    client.conn.write_all(&[Packet::encode(3, &PROOF), query].concat()).await.unwrap();
    let packet = client.read_at(4).await;
    assert_eq!(packet, DENIED);
    assert!(read_until_closed(&mut client.conn).await.is_empty());
    backend.logged_in(false).await;
    assert_eq!(backend.next().await, Got::Answer(PROOF.to_vec()));
    // The fake backend would echo the query, which counts as neither.
    assert!(timeout(Duration::from_millis(200), backend.got.recv()).await.is_err());
}

impl Client {
    async fn read_at(&mut self, seq: u8) -> Vec<u8> {
        self.seq = seq;
        self.read().await
    }
}

/// Queries that a client sends without waiting for OK arrive after it.
#[tokio::test]
async fn queries_behind_an_accepted_login_are_kept() {
    let backend = Backend::plain(ACCEPT).await;
    let mut client = Client::connect(proxy(&backend).await).await;
    client.send(&login("alice.db1.pool")).await;
    client.read().await;
    client.conn.write_all(&[&Packet::encode(3, &PROOF)[..], b"ping"].concat()).await.unwrap();
    assert_eq!(client.read_at(4).await, OK);
    let mut echo = [0; 4];
    timeout(WAIT, client.conn.read_exact(&mut echo)).await.unwrap().unwrap();
    assert_eq!(&echo, b"ping");
}

/// Clients that vanish or answer nonsense must not count as connection errors,
/// for which MariaDB would block the address of the proxy.
#[tokio::test]
async fn abandoned_logins_end_as_a_wrong_password() {
    let mut backend = Backend::plain(&[SWITCH, Receive, Send(DENIED)]).await;
    let addr = proxy(&backend).await;
    for how in ["close", "size", "order"] {
        let mut client = Client::connect(addr).await;
        client.send(&login("alice.db1.pool")).await;
        client.read().await;
        match how {
            "close" => drop(client),
            "size" => {
                client.send(b"x").await;
                assert_eq!(client.error().await, "malformed password proof");
            }
            _ => {
                client.conn.write_all(&Packet::encode(9, &PROOF)).await.unwrap();
                assert!(client.error().await.contains("packets out of order"));
            }
        }
        backend.logged_in(false).await;
        assert_eq!(backend.next().await, Got::Answer(WRONG.to_vec()), "{how}");
    }
}

#[tokio::test]
async fn unusual_backends() {
    let too_many = b"\xff\x10\x04Too many connections".to_vec();
    let mut old = greeting(MARIADB, NONCE, false);
    let flags = old.iter().position(|&b| b == 0).unwrap() + 1 + 4 + 8 + 1;
    old[flags + 5..flags + 7].fill(0); // no PLUGIN_AUTH
    let second_plugin: &[Do] = &[SWITCH, Receive, SWITCH_SHA2, Receive];
    for (hello, script, want) in [
        (too_many, ACCEPT, "connections"),
        (old, ACCEPT, "backend unavailable"),
        (b"HTTP/1.1 400".to_vec(), ACCEPT, "backend unavailable"),
        (vec![], ACCEPT, "backend unavailable"),
        (greeting(MYSQL, NONCE, false), &[Send(b"\xfe"), Receive], "pre-4.1"),
        (greeting(MYSQL, NONCE, false), second_plugin, "second authentication plugin"),
    ] {
        let backend = Backend::start(hello, script).await;
        let mut client = Client::connect(proxy(&backend).await).await;
        client.send(&login("alice.db1.pool")).await;
        if script.len() == 4 {
            client.read().await;
            client.send(&PROOF).await;
        }
        let message = client.error().await;
        assert!(message.contains(want), "{message}");
    }
}

#[tokio::test]
async fn refused_logins_never_reach_a_backend() {
    let mut backend = Backend::plain(ACCEPT).await;
    let addr = proxy(&backend).await;
    let mut no_plugins = login("alice.db1.pool");
    no_plugins[2] = 0;
    let mut cut = login("alice.db1.pool");
    cut.truncate(50);
    for (payload, want) in [
        (login("alice.nope"), "no backend for this user"),
        (login("alice"), "no backend for this user"),
        (login("alice.down"), "backend unavailable"),
        (b"\x05\xa0\0\0\x01alice.db1.pool\0proof".to_vec(), "client too old"),
        (no_plugins, "client too old"),
        (b"\x03select 1".to_vec(), "malformed login"),
        (cut, "malformed login"),
        (vec![], "malformed login"),
    ] {
        let mut client = Client::connect(addr).await;
        client.send(&payload).await;
        let message = client.error().await;
        assert!(message.contains(want), "{want}: {message}");
    }
    // Sequence number, announced size.
    for wire in [Packet::encode(0, &login("alice.db1.pool")), b"\xff\xff\xff\x01".to_vec()] {
        let mut client = Client::connect(addr).await;
        client.conn.write_all(&wire).await.unwrap();
        assert!(read_until_closed(&mut client.conn).await.windows(12).any(|w| w == b"login failed"));
    }
    assert!(backend.got.try_recv().is_err(), "the backend was contacted");
}

/// Data sent in plaintext together with the SSLRequest must not be used as if it came over TLS.
#[tokio::test]
async fn plaintext_injected_before_the_handshake_is_not_accepted() {
    let mut backend = Backend::tls(ACCEPT).await;
    let mut client = Client::connect(proxy(&backend).await).await;
    let injected = [Packet::encode(1, &ssl_request()), Packet::encode(2, &login("mallory.db1.pool"))].concat();
    client.conn.write_all(&injected).await.unwrap();
    let reply = read_until_closed(&mut client.conn).await;
    // Nothing, or a TLS alert.
    assert!(matches!(reply[..], [] | [0x15, ..]), "{reply:?}");
    assert!(backend.got.try_recv().is_err(), "the injected login reached the backend");
}

#[tokio::test]
async fn tls_that_is_disabled_is_not_offered() {
    let backend = Backend::tls(ACCEPT).await;
    let resolver = backends(&format!("db1={}", backend.addr));
    let mut client = Client::connect(proxy_with(resolver, false, None).await).await;
    let flags = client.greeting.iter().position(|&b| b == 0).unwrap() + 1 + 4 + 8 + 1;
    assert_eq!(client.greeting[flags + 1] & 8, 0);
    client.send(&ssl_request()).await;
    assert_eq!(client.error().await, "TLS is not available");
}

#[tokio::test]
async fn every_greeting_has_its_own_nonce() {
    let addr = proxy(&Backend::plain(ACCEPT).await).await;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..50 {
        assert!(seen.insert(Client::connect(addr).await.greeting));
    }
}

/// Like PostgreSQL: the server name counts only if the login has no deployment and the label allows it.
#[tokio::test]
async fn server_name() {
    let mut backend = Backend::tls(ACCEPT).await;
    let resolver = backends(&format!("db1.pool={},other=127.0.0.1:1", backend.addr));
    for (strategy, host, user, ok) in [
        (Strategy::Sni, "db1.pool.example.com", "alice", true),
        (Strategy::Username, "db1.pool.example.com", "alice", false),
        (Strategy::Username, "other.example.com", "alice.db1.pool", true),
        (Strategy::Sni, "db1.pool.example.com", "alice.db1.pool", false),
    ] {
        let addr = proxy_with(Arc::new(Only(strategy, resolver.clone())), true, None).await;
        let mut client = Client::connect_tls(addr, host).await;
        client.send(&login(user)).await;
        if ok {
            assert_eq!(client.read().await[0], 0xfe);
            backend.logged_in(true).await;
            client.send(&PROOF).await;
            assert_eq!(backend.next().await, Got::Answer(PROOF.to_vec()));
        } else {
            assert!(client.error().await.contains("no backend for this user"));
        }
    }
}

/// With BACKEND_TLS_CA_FILE neither a foreign certificate nor a backend without TLS is good enough.
#[tokio::test]
async fn unverified_backends_are_refused() {
    let ca = xdatabase_proxy::tls::self_signed().unwrap().cert;
    for mut backend in [Backend::tls(ACCEPT).await, Backend::plain(ACCEPT).await] {
        let resolver = backends(&format!("db1={}", backend.addr));
        let addr = proxy_with(resolver, true, Some(&ca)).await;
        let mut client = Client::connect_tls(addr, "127.0.0.1").await;
        client.send(&login("alice.db1")).await;
        assert_eq!(client.error().await, "backend unavailable");
        assert_eq!(backend.next().await, Got::Connection);
        assert_eq!(backend.next().await, Got::Closed, "the login was sent");
    }
}

#[tokio::test]
async fn fragmented_login() {
    let mut backend = Backend::plain(ACCEPT).await;
    let mut client = Client::connect(proxy(&backend).await).await;
    for byte in Packet::encode(1, &login("alice.db1.pool")) {
        client.conn.write_all(&[byte]).await.unwrap();
        tokio::task::yield_now().await;
    }
    client.read_at(2).await;
    for byte in Packet::encode(3, &PROOF) {
        client.conn.write_all(&[byte]).await.unwrap();
        tokio::task::yield_now().await;
    }
    assert_eq!(client.read_at(4).await, OK);
    backend.logged_in(false).await;
}

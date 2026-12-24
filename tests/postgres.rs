//! The PostgreSQL handler over real sockets with a fake backend.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use xdatabase_proxy::postgres::Handler;
use xdatabase_proxy::protocol::Login;
use xdatabase_proxy::protocol::postgres::Startup;

const SSL_REQUEST: &[u8] = b"\0\0\0\x08\x04\xd2\x16\x2f";
const GSSENC_REQUEST: &[u8] = b"\0\0\0\x08\x04\xd2\x16\x30";
const CANCEL_REQUEST: &[u8] = b"\0\0\0\x10\x04\xd2\x16\x2e\0\0\0\x01\0\0\0\x02";

type Got = UnboundedReceiver<Vec<u8>>;

async fn proxy(tls: bool) -> (SocketAddr, Got) {
    let (backend, got) = capture_backend().await;
    let handler = Handler {
        resolver: backends(&format!("db1.pool={backend},down=127.0.0.1:1")),
        tls: tls.then(terminator),
        dial_timeout: Duration::from_secs(1),
    };
    (start(handler).await, got)
}

async fn connect(addr: SocketAddr) -> TcpStream {
    TcpStream::connect(addr).await.unwrap()
}

fn startup(user: &str, database: &str) -> Vec<u8> {
    Startup::new([("user", user), ("database", database)]).encode()
}

async fn received(got: &mut Got) -> Startup {
    Startup::parse(&first_bytes(got).await).unwrap().unwrap().0
}

async fn answer(conn: &mut TcpStream, request: &[u8]) -> u8 {
    conn.write_all(request).await.unwrap();
    conn.read_u8().await.unwrap()
}

#[tokio::test]
async fn plain() {
    let (addr, mut got) = proxy(false).await;
    let mut conn = connect(addr).await;
    conn.write_all(&startup("alice.db1.pool", "alice.db1.pool")).await.unwrap();
    assert_eq!(received(&mut got).await, Startup::new([("user", "alice"), ("database", "postgres")]));
    assert_echoes(&mut conn).await;
}

#[tokio::test]
async fn ssl_and_gss_are_declined_when_tls_is_disabled() {
    let (addr, mut got) = proxy(false).await;
    let mut conn = connect(addr).await;
    assert_eq!(answer(&mut conn, GSSENC_REQUEST).await, b'N');
    assert_eq!(answer(&mut conn, SSL_REQUEST).await, b'N');
    conn.write_all(&startup("alice.db1.pool", "app")).await.unwrap();
    assert_eq!(received(&mut got).await, Startup::new([("user", "alice"), ("database", "app")]));
    assert_echoes(&mut conn).await;
}

#[tokio::test]
async fn tls() {
    let (addr, mut got) = proxy(true).await;
    let mut conn = connect(addr).await;
    assert_eq!(answer(&mut conn, SSL_REQUEST).await, b'S');
    let mut conn = tls_connect(conn, "127.0.0.1", &[]).await.unwrap();
    conn.write_all(&startup("alice.db1.pool", "")).await.unwrap();
    assert_eq!(received(&mut got).await.user(), b"alice");
    assert_echoes(&mut conn).await;
}

/// The login has no deployment, the TLS server name decides: db1.pool.example.com -> db1 pooled.
#[tokio::test]
async fn server_name_after_ssl_request() {
    let (addr, mut got) = proxy(true).await;
    let mut conn = connect(addr).await;
    assert_eq!(answer(&mut conn, SSL_REQUEST).await, b'S');
    let mut conn = tls_connect(conn, "db1.pool.example.com", &[]).await.unwrap();
    conn.write_all(&startup("alice", "")).await.unwrap();
    assert_eq!(received(&mut got).await.user(), b"alice");
}

/// PostgreSQL 17 clients with sslnegotiation=direct start with a TLS handshake and ALPN "postgresql".
#[tokio::test]
async fn direct_tls() {
    let (addr, mut got) = proxy(true).await;
    let mut conn = tls_connect(connect(addr).await, "db1.pool.example.com", &[b"postgresql"]).await.unwrap();
    assert_eq!(conn.get_ref().1.alpn_protocol(), Some(&b"postgresql"[..]));
    conn.write_all(&startup("alice", "")).await.unwrap();
    assert_eq!(received(&mut got).await.user(), b"alice");
    assert_echoes(&mut conn).await;
}

#[tokio::test]
async fn direct_tls_is_refused_when_tls_is_disabled() {
    let (addr, _got) = proxy(false).await;
    assert!(tls_connect(connect(addr).await, "db1.pool.example.com", &[b"postgresql"]).await.is_err());
}

/// The login deployment wins over the server name.
#[tokio::test]
async fn login_wins_over_server_name() {
    let (addr, mut got) = proxy(true).await;
    let mut conn = tls_connect(connect(addr).await, "other.example.com", &[]).await.unwrap();
    conn.write_all(&startup("alice.db1.pool", "")).await.unwrap();
    assert_eq!(received(&mut got).await.user(), b"alice");
}

/// Compatible databases rely on extra startup parameters (options, application_name, ...).
#[tokio::test]
async fn extra_parameters_are_forwarded() {
    let (addr, mut got) = proxy(false).await;
    let mut conn = connect(addr).await;
    let params = |user| {
        let extra = [("application_name", "svc"), ("options", "--cluster=tenant-1"), ("client_encoding", "UTF8")];
        Startup::new([("user", user), ("database", "app")].into_iter().chain(extra))
    };
    conn.write_all(&params("alice.db1.pool").encode()).await.unwrap();
    assert_eq!(received(&mut got).await, params("alice"));
}

#[tokio::test]
async fn failures_are_reported_as_error_response() {
    let (addr, _got) = proxy(false).await;
    for (user, want) in
        [("alice.nope", "no backend for this user"), ("alice", "no backend"), ("alice.down", "backend unavailable")]
    {
        let mut conn = connect(addr).await;
        conn.write_all(&startup(user, "")).await.unwrap();
        let reply = read_until_closed(&mut conn).await;
        assert_eq!(reply[0], b'E');
        assert!(String::from_utf8_lossy(&reply).contains(want), "{user}: {reply:?}");
        assert!(!String::from_utf8_lossy(&reply).contains("127.0.0.1"), "backend address leaked");
    }
}

#[tokio::test]
async fn bad_startup_is_closed() {
    let (addr, _got) = proxy(false).await;
    for bytes in [CANCEL_REQUEST, b"GET / HTTP/1.1\r\n\r\n", &GSSENC_REQUEST.repeat(5)] {
        let mut conn = connect(addr).await;
        conn.write_all(bytes).await.unwrap();
        assert!(read_until_closed(&mut conn).await.iter().all(|&b| b == b'N'));
    }
}

/// Data sent in plaintext together with the SSLRequest must not be used as if it came over TLS.
#[tokio::test]
async fn plaintext_injected_before_the_handshake_is_not_accepted() {
    let (addr, mut got) = proxy(true).await;
    let mut conn = connect(addr).await;
    conn.write_all(&[SSL_REQUEST, &startup("mallory.db1.pool", "")].concat()).await.unwrap();
    let reply = read_until_closed(&mut conn).await;
    assert_eq!(reply[0], b'S');
    assert!(got.try_recv().is_err(), "injected startup reached the backend");
}

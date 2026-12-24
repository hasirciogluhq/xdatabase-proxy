//! Neo4j through the gateway handler, with a fake server that speaks the login phase of Bolt.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::timeout;
use xdatabase_proxy::gateway::{Handler, Login};
use xdatabase_proxy::route::{Resolver, Strategy};

const V44: [u8; 4] = [0, 0, 4, 4];
const V58: [u8; 4] = [0, 0, 8, 5];

const HELLO: &[u8] = b"\0\x0f\xb1\x01\xa1\x8auser_agent\x80\0\0";
const RUN: &[u8] = b"\0\x05\xb3\x10\x80\xa0\xa0\0\0";
const HELLO_OK: &[u8] = b"\0\x0c\xb1\x70\xa1\x86server\x81X\0\0";
const HELLO_FAILED: &[u8] = b"\0\x03\xb1\x7f\xa0\0\0";
const LOGON_OK: &[u8] = b"\0\x03\xb1\x70\xa0\0\0";

/// The message with tag 0x01 (HELLO) or 0x6a (LOGON) that logs `user` in.
fn login(tag: u8, user: &str) -> Vec<u8> {
    let mut body = vec![0xb1, tag];
    body.extend_from_slice(b"\xa3\x86scheme\x85basic\x89principal\xd0");
    body.push(user.len() as u8);
    if user.len() < 16 {
        // The shortest form, as drivers and the proxy write it.
        body.pop();
        *body.last_mut().unwrap() = 0x80 | user.len() as u8;
    }
    body.extend_from_slice(user.as_bytes());
    body.extend_from_slice(b"\x8bcredentials\x86secret");
    [&(body.len() as u16).to_be_bytes()[..], &body, &[0, 0]].concat()
}

fn hello_and_logon(user: &str) -> Vec<u8> {
    [HELLO, &login(0x6a, user)].concat()
}

fn handshake(version: [u8; 4]) -> Vec<u8> {
    [&b"\x60\x60\xb0\x17"[..], &version, &[0; 12]].concat()
}

/// Answers every handshake with `version` and the login with `answers`, then echoes.
/// Reports the handshake and the login (up to the credentials) of each connection.
async fn server(version: [u8; 4], answers: &'static [&'static [u8]]) -> (String, UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (seen, got) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut start = vec![0; 20];
                conn.read_exact(&mut start).await?;
                conn.write_all(&version).await?;
                let _ = seen.send(start);
                let mut login = Vec::new();
                while !login.ends_with(b"\x86secret\0\0") {
                    login.push(conn.read_u8().await?);
                }
                let _ = seen.send(login);
                for answer in answers {
                    conn.write_all(answer).await?;
                }
                let (mut r, mut w) = conn.split();
                tokio::io::copy(&mut r, &mut w).await
            });
        }
    });
    (addr, got)
}

fn handler(resolver: Arc<dyn Resolver>, tls: bool) -> Handler {
    let tls = tls.then(terminator);
    Handler { resolver, login: Some(Login::Neo4j), tls, terminate_sni: false, dial_timeout: Duration::from_secs(1) }
}

/// Connects and agrees on `version`.
async fn open(addr: SocketAddr, version: [u8; 4]) -> TcpStream {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(&handshake(version)).await.unwrap();
    assert_eq!(read(&mut conn, 4).await, version);
    conn
}

async fn read(conn: &mut (impl AsyncRead + Unpin), n: usize) -> Vec<u8> {
    let mut buf = vec![0; n];
    timeout(WAIT, conn.read_exact(&mut buf)).await.expect("no answer").unwrap();
    buf
}

#[tokio::test]
async fn hello_and_logon_sent_together() {
    let (backend, mut got) = server(V58, &[HELLO_OK, LOGON_OK]).await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), false)).await;
    let mut conn = open(addr, V58).await;
    conn.write_all(&[&hello_and_logon("alice.db1.pool"), RUN].concat()).await.unwrap();
    assert_eq!(first_bytes(&mut got).await, handshake(V58));
    assert_eq!(first_bytes(&mut got).await, hello_and_logon("alice"));
    // The backend's own answers, once, then the message behind the login.
    assert_eq!(read(&mut conn, HELLO_OK.len()).await, HELLO_OK);
    assert_eq!(read(&mut conn, LOGON_OK.len()).await, LOGON_OK);
    assert_eq!(read(&mut conn, RUN.len()).await, RUN);
    assert_echoes(&mut conn).await;
}

/// The client waits for the answer to HELLO, which only the proxy can give at that point.
#[tokio::test]
async fn hello_answered_before_logon() {
    let (backend, mut got) = server(V58, &[b"\0\0", HELLO_OK, LOGON_OK]).await;
    let addr = start(handler(backends(&format!("db1={backend}")), false)).await;
    let mut conn = open(addr, V58).await;
    conn.write_all(HELLO).await.unwrap();
    let len = read(&mut conn, 2).await;
    let answer = read(&mut conn, usize::from(len[1]) + 2).await;
    assert!(answer.starts_with(b"\xb1\x70\xa2\x86server\x8bNeo4j/5.0.0"), "{answer:?}");
    assert!(got.try_recv().is_err(), "backend reached before the login");

    conn.write_all(&login(0x6a, "alice.db1")).await.unwrap();
    first_bytes(&mut got).await;
    assert_eq!(first_bytes(&mut got).await, hello_and_logon("alice"));
    assert_eq!(read(&mut conn, LOGON_OK.len()).await, LOGON_OK, "the backend's answer to HELLO must be dropped");
    assert_echoes(&mut conn).await;
}

/// If the backend refuses the HELLO the proxy has answered, the client learns it with its LOGON.
#[tokio::test]
async fn hello_refused_by_the_backend() {
    let (backend, _got) = server(V58, &[HELLO_FAILED]).await;
    let addr = start(handler(backends(&format!("db1={backend}")), false)).await;
    let mut conn = open(addr, V58).await;
    conn.write_all(HELLO).await.unwrap();
    let len = read(&mut conn, 2).await;
    read(&mut conn, usize::from(len[1]) + 2).await;
    conn.write_all(&login(0x6a, "alice.db1")).await.unwrap();
    assert_eq!(read(&mut conn, HELLO_FAILED.len()).await, HELLO_FAILED);
}

#[tokio::test]
async fn login_in_hello() {
    let (backend, mut got) = server(V44, &[HELLO_OK]).await;
    let addr = start(handler(backends(&format!("db1={backend}")), false)).await;
    let mut conn = open(addr, V44).await;
    conn.write_all(&login(0x01, "alice.db1")).await.unwrap();
    assert_eq!(first_bytes(&mut got).await, handshake(V44));
    assert_eq!(first_bytes(&mut got).await, login(0x01, "alice"));
    assert_eq!(read(&mut conn, HELLO_OK.len()).await, HELLO_OK);
    assert_echoes(&mut conn).await;
}

#[tokio::test]
async fn username_over_terminated_tls_and_label() {
    let (backend, mut got) = server(V58, &[HELLO_OK, LOGON_OK]).await;
    // The label allows the username only, so the matching host name must not be used.
    let resolver = Arc::new(Only(Strategy::Username, backends(&format!("db1={backend}"))));
    let addr = start(handler(resolver, true)).await;
    for name in ["db1.example.com", "127.0.0.1"] {
        let mut conn = tls_connect(TcpStream::connect(addr).await.unwrap(), name, &[]).await.unwrap();
        conn.write_all(&handshake(V58)).await.unwrap();
        assert_eq!(read(&mut conn, 4).await, V58);
        conn.write_all(&hello_and_logon("alice.db1")).await.unwrap();
        first_bytes(&mut got).await;
        assert_eq!(first_bytes(&mut got).await, hello_and_logon("alice"));
        assert_eq!(read(&mut conn, HELLO_OK.len()).await, HELLO_OK);
        assert_eq!(read(&mut conn, LOGON_OK.len()).await, LOGON_OK);
        assert_echoes(&mut conn).await;
    }
}

#[tokio::test]
async fn sni_passthrough() {
    let addr = start(handler(backends(&format!("db1={}", tls_echo_backend().await)), true)).await;
    let conn = TcpStream::connect(addr).await.unwrap();
    assert_echoes(&mut tls_connect(conn, "db1.example.com", &[]).await.unwrap()).await;
}

#[tokio::test]
async fn username_disabled_by_label() {
    let (backend, mut got) = server(V58, &[]).await;
    let resolver = Arc::new(Only(Strategy::Sni, backends(&format!("db1={backend}"))));
    let addr = start(handler(resolver, false)).await;
    let mut conn = open(addr, V58).await;
    conn.write_all(&hello_and_logon("alice.db1")).await.unwrap();
    assert!(text(&read_until_closed(&mut conn).await).contains("no backend for this user"));
    assert!(got.try_recv().is_err());
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn refused_logins_get_a_failure() {
    let (old, mut got) = server(V44, &[]).await;
    let addr = start(handler(backends(&format!("db1=127.0.0.1:1,old={old}")), false)).await;
    let deep = [&b"\0\xc8\xb1\x6a\xa1\x81x"[..], &[0x91; 195], b"\0\0"].concat();
    for (message, code, want) in [
        (hello_and_logon("alice.nope"), "Security.Unauthorized", "no backend for this user"),
        (hello_and_logon("alice"), "Security.Unauthorized", "no backend for this user"),
        (hello_and_logon("alice.db1"), "DatabaseUnavailable", "backend unavailable"),
        (hello_and_logon("alice.old"), "DatabaseUnavailable", "does not support the Bolt version"),
        ([HELLO, RUN].concat(), "Request.Invalid", "HELLO must be followed by LOGON"),
        (login(0x6a, "alice.old"), "Request.Invalid", "first message must be HELLO"),
        ([HELLO, &deep].concat(), "Request.Invalid", "nested too deeply"),
        ([HELLO, &[0xff; 40_000]].concat(), "Request.Invalid", "too long"),
    ] {
        let mut conn = open(addr, V58).await;
        // The proxy may refuse before everything is sent.
        let _ = conn.write_all(&message).await;
        let reply = text(&read_until_closed(&mut conn).await);
        assert!(reply.contains(code) && reply.contains(want) && !reply.contains("127.0.0.1"), "{want}: {reply:?}");
        assert_eq!(reply.matches("neo4j_code").count(), 1, "{reply:?}");
    }
    // Only the version was ever tried on the old server, never the login.
    assert_eq!(first_bytes(&mut got).await, handshake(V58));
    assert!(got.try_recv().is_err());
}

#[tokio::test]
async fn no_common_version_and_other_protocols_are_closed() {
    let addr = start(handler(backends("db1=127.0.0.1:1"), false)).await;
    for (sent, want) in [
        (handshake([0, 0, 0, 3]), &[0; 4][..]),
        (handshake([0, 0, 0, 6]), &[0; 4]),
        (b"GET / HTTP/1.1\r\nUpgrade: websocket\r\n\r\n".to_vec(), b""),
    ] {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(&sent).await.unwrap();
        assert_eq!(read_until_closed(&mut conn).await, want);
    }
}

//! The gateway handler over real sockets with fake backends.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use xdatabase_proxy::gateway::{Handler, Login};
use xdatabase_proxy::route::{Resolver, Strategy};

const AUTH: &[u8] = b"*3\r\n$4\r\nAUTH\r\n$14\r\nalice.db1.pool\r\n$6\r\nsecret\r\n";
const AUTH_PLAIN: &[u8] = b"*3\r\n$4\r\nAUTH\r\n$5\r\nalice\r\n$6\r\nsecret\r\n";

fn handler(resolver: Arc<dyn Resolver>, login: Option<Login>, tls: bool) -> Handler {
    let tls = tls.then(terminator);
    Handler { resolver, login, tls, terminate_sni: false, dial_timeout: Duration::from_secs(1) }
}

async fn connect(addr: SocketAddr) -> TcpStream {
    TcpStream::connect(addr).await.unwrap()
}

#[tokio::test]
async fn sni_passthrough() {
    let backend = tls_echo_backend().await;
    let addr = start(handler(backends(&format!("db1={backend},db1.pool={backend}")), None, false)).await;
    for name in ["db1.example.com", "db1.pool.example.com"] {
        // The handshake succeeds only with the backend's certificate: the proxy has none.
        assert_echoes(&mut tls_connect(connect(addr).await, name, &[]).await.unwrap()).await;
    }
}

#[tokio::test]
async fn unknown_or_missing_server_name_is_closed() {
    let addr = start(handler(backends(&format!("db1={}", tls_echo_backend().await)), None, false)).await;
    for name in ["nope.example.com", "127.0.0.1"] {
        assert!(tls_connect(connect(addr).await, name, &[]).await.is_err(), "{name}");
    }
}

#[tokio::test]
async fn sni_only_protocol_refuses_plaintext() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), None, false)).await;
    let mut conn = connect(addr).await;
    conn.write_all(AUTH).await.unwrap();
    assert_eq!(read_until_closed(&mut conn).await, b"");
    assert!(got.try_recv().is_err());
}

#[tokio::test]
async fn redis_username_plain() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), Some(Login::Redis), false)).await;
    let mut conn = connect(addr).await;
    conn.write_all(AUTH).await.unwrap();
    assert_eq!(first_bytes(&mut got).await, AUTH_PLAIN);
    assert_echoes(&mut conn).await;
}

#[tokio::test]
async fn redis_pipelined_commands_follow_the_login() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), Some(Login::Redis), false)).await;
    let mut conn = connect(addr).await;
    conn.write_all(&[AUTH, b"*1\r\n$4\r\nPING\r\n"].concat()).await.unwrap();
    let first = first_bytes(&mut got).await;
    let rest = first.strip_prefix(AUTH_PLAIN).unwrap();
    if rest.is_empty() {
        // It arrived separately, so the backend echoed it.
        let mut echoed = [0; 14];
        tokio::io::AsyncReadExt::read_exact(&mut conn, &mut echoed).await.unwrap();
        assert_eq!(&echoed, b"*1\r\n$4\r\nPING\r\n");
    } else {
        assert_eq!(rest, b"*1\r\n$4\r\nPING\r\n");
    }
}

#[tokio::test]
async fn redis_hello_auth_plain() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1={backend}")), Some(Login::Redis), false)).await;
    let mut conn = connect(addr).await;
    conn.write_all(b"*5\r\n$5\r\nHELLO\r\n$1\r\n3\r\n$4\r\nAUTH\r\n$9\r\nalice.db1\r\n$2\r\npw\r\n").await.unwrap();
    let want = b"*5\r\n$5\r\nHELLO\r\n$1\r\n3\r\n$4\r\nAUTH\r\n$5\r\nalice\r\n$2\r\npw\r\n";
    assert_eq!(first_bytes(&mut got).await, want);
}

/// TLS client, no SNI route matches: the proxy terminates TLS and routes by the username.
#[tokio::test]
async fn redis_username_over_terminated_tls() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), Some(Login::Redis), true)).await;
    for name in ["unrelated.example.com", "127.0.0.1"] {
        let mut conn = tls_connect(connect(addr).await, name, &[]).await.unwrap();
        conn.write_all(AUTH).await.unwrap();
        assert_eq!(first_bytes(&mut got).await, AUTH_PLAIN);
        assert_echoes(&mut conn).await;
    }
}

/// The operator restricted the Service to username routing: even a matching host name must not be passed through.
#[tokio::test]
async fn sni_disabled_by_label_falls_back_to_username() {
    let (backend, mut got) = capture_backend().await;
    let resolver = Arc::new(Only(Strategy::Username, backends(&format!("db1.pool={backend}"))));
    let addr = start(handler(resolver, Some(Login::Redis), true)).await;
    let mut conn = tls_connect(connect(addr).await, "db1.pool.example.com", &[]).await.unwrap();
    conn.write_all(AUTH).await.unwrap();
    assert_eq!(first_bytes(&mut got).await, AUTH_PLAIN);
}

/// Both strategies enabled: SNI passthrough wins and the backend terminates TLS.
#[tokio::test]
async fn sni_wins_when_both_are_enabled() {
    let resolver = backends(&format!("db1.pool={}", tls_echo_backend().await));
    let addr = start(handler(resolver, Some(Login::Redis), true)).await;
    assert_echoes(&mut tls_connect(connect(addr).await, "db1.pool.example.com", &[]).await.unwrap()).await;
}

#[tokio::test]
async fn redis_failures_get_an_error_reply() {
    let addr = start(handler(backends("db1=127.0.0.1:1"), Some(Login::Redis), false)).await;
    for (command, want) in [
        (&b"*1\r\n$4\r\nPING\r\n"[..], "-ERR unsupported first message: first command must be AUTH"),
        (b"*3\r\n$4\r\nAUTH\r\n$10\r\nalice.nope\r\n$2\r\npw\r\n", "-ERR no backend for this user"),
        (b"*3\r\n$4\r\nAUTH\r\n$5\r\nalice\r\n$2\r\npw\r\n", "-ERR no backend for this user"),
        (b"*3\r\n$4\r\nAUTH\r\n$9\r\nalice.db1\r\n$2\r\npw\r\n", "-ERR backend unavailable\r\n"),
    ] {
        let mut conn = connect(addr).await;
        conn.write_all(command).await.unwrap();
        let reply = String::from_utf8(read_until_closed(&mut conn).await).unwrap();
        assert!(reply.starts_with(want), "{reply:?}");
    }
}

#[tokio::test]
async fn clickhouse_username_plain() {
    let hello = |user: &str| {
        let mut b = b"\0\x11ClickHouse client\x18\x08\xc7\xa9\x03\x07default".to_vec();
        b.push(user.len() as u8);
        b.extend_from_slice(user.as_bytes());
        b.extend_from_slice(b"\x02pw");
        b
    };
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1={backend}")), Some(Login::Clickhouse), false)).await;
    let mut conn = connect(addr).await;
    conn.write_all(&hello("alice.db1")).await.unwrap();
    assert_eq!(first_bytes(&mut got).await, hello("alice"));
    assert_echoes(&mut conn).await;

    // ClickHouse has no error reply here: the connection is just closed.
    let mut conn = connect(addr).await;
    conn.write_all(&hello("alice.nope")).await.unwrap();
    assert_eq!(read_until_closed(&mut conn).await, b"");
}

/// SNI route with TLS terminated at the proxy: the client sees the proxy's certificate, the backend gets plain TCP.
#[tokio::test]
async fn sni_terminate_talks_plain_to_the_backend() {
    let (backend, mut got) = capture_backend().await;
    let mut h = handler(backends(&format!("db1={backend}")), None, true);
    h.terminate_sni = true;
    let addr = start(h).await;
    let mut conn = tls_connect(connect(addr).await, "db1.example.com", &[]).await.unwrap();
    conn.write_all(b"hello").await.unwrap();
    assert_eq!(first_bytes(&mut got).await, b"hello");
    assert_echoes(&mut conn).await;
    assert!(tls_connect(connect(addr).await, "nope.example.com", &[]).await.is_err());
}

/// More data than all buffers hold, in both directions at once, through terminated TLS.
#[tokio::test]
async fn large_transfers_are_complete() {
    let (backend, mut got) = capture_backend().await;
    let addr = start(handler(backends(&format!("db1.pool={backend}")), Some(Login::Redis), true)).await;
    let mut conn = tls_connect(connect(addr).await, "127.0.0.1", &[]).await.unwrap();
    conn.write_all(AUTH).await.unwrap();
    first_bytes(&mut got).await;

    let sent: Vec<u8> = (0..8u32 << 20).map(|i| (i % 251) as u8).collect();
    let (mut r, mut w) = tokio::io::split(conn);
    let mut received = vec![0; sent.len()];
    let transfer = async {
        tokio::try_join!(
            async {
                w.write_all(&sent).await?;
                w.flush().await
            },
            tokio::io::AsyncReadExt::read_exact(&mut r, &mut received),
        )
    };
    tokio::time::timeout(Duration::from_secs(30), transfer).await.expect("transfer stalled").unwrap();
    assert!(received == sent);
}

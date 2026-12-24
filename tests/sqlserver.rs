//! The SQL Server handler over real sockets with fake backends.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_rustls::client::TlsStream;
use xdatabase_proxy::protocol::tds::{
    self, Encryption, HEADER_LEN, LOGIN7, Login, MAX_LOGIN, PRELOGIN, Prelogin, RESPONSE, packets,
};
use xdatabase_proxy::route::{Resolver, Strategy};
use xdatabase_proxy::sqlserver::{Handler, Handshake, read_message};
use xdatabase_proxy::tls::Connector;

/// ENVCHANGE (database), then DONE: enough of an answer to a login.
const WELCOME: &[u8] = b"\xe3\x03\0\x01\0\0\xfd\0\0\0\0\0\0\0\0\0\0\0\0";
const REDIRECT: &[u8] = b"\xe3\x03\0\x14\0\0\xfd\0\0\0\0\0\0\0\0\0\0\0\0";

fn handler(resolver: Arc<dyn Resolver>) -> Handler {
    Handler::new(terminator(), Connector::tds(None).unwrap(), resolver, Duration::from_secs(1))
}

/// A LOGIN7 message with this user, password "secret" and nothing else.
fn login(user: &str) -> Vec<u8> {
    let mut fixed = vec![0; 94];
    fixed[..4].copy_from_slice(&94u32.to_le_bytes());
    fixed[7] = 0x74;
    let password: Vec<u8> = "secret".encode_utf16().flat_map(u16::to_le_bytes).collect();
    fixed[44..48].copy_from_slice(&[94, 0, 6, 0]);
    fixed.extend(password);
    let len = fixed.len() as u32;
    fixed[..4].copy_from_slice(&len.to_le_bytes());
    Login::parse(&fixed).unwrap().encode_as(user)
}

/// Speaks TDS like a server that encrypts, answers every login with `answer`,
/// then echoes. Reports the login it got.
async fn backend(encryption: Encryption, mars: bool, answer: &'static [u8]) -> (String, UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (logins, got) = unbounded_channel();
    let acceptor = terminator().tds;
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (acceptor, logins) = (acceptor.clone(), logins.clone());
            tokio::spawn(async move {
                let asked = read_message(&mut conn, PRELOGIN, 4096).await.unwrap();
                assert_eq!(Prelogin::parse(&asked.payload).unwrap().encryption, Encryption::On);
                conn.write_all(&packets(RESPONSE, &Prelogin { encryption, mars }.encode())).await.unwrap();
                if encryption == Encryption::NotSupported {
                    // Whatever comes now is not encrypted.
                    let mut rest = Vec::new();
                    let _ = conn.read_to_end(&mut rest).await;
                    return logins.send(rest).unwrap();
                }
                let mut tls = acceptor.accept(Handshake::new(conn)).await.unwrap();
                tls.get_mut().0.finish().unwrap();
                logins.send(read_message(&mut tls, LOGIN7, MAX_LOGIN).await.unwrap().payload).unwrap();
                tls.write_all(&packets(RESPONSE, answer)).await.unwrap();
                let (mut r, mut w) = tokio::io::split(tls);
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    (addr, got)
}

async fn working_backend() -> (String, UnboundedReceiver<Vec<u8>>) {
    backend(Encryption::On, false, WELCOME).await
}

/// Sends PRELOGIN and returns the proxy's answer.
async fn prelogin(addr: SocketAddr, encryption: Encryption, mars: bool) -> (TcpStream, Prelogin) {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(&packets(PRELOGIN, &Prelogin { encryption, mars }.encode())).await.unwrap();
    let answer = read_message(&mut conn, RESPONSE, 4096).await.unwrap();
    (conn, Prelogin::parse(&answer.payload).unwrap())
}

type Tls = TlsStream<Handshake<TcpStream>>;

/// A client up to its login.
async fn connect(addr: SocketAddr, name: &str, mars: bool) -> Tls {
    let (conn, _) = prelogin(addr, Encryption::On, mars).await;
    let mut tls = tls_connect(Handshake::new(conn), name, &[]).await.unwrap();
    tls.get_mut().0.finish().unwrap();
    tls
}

async fn log_in(addr: SocketAddr, name: &str, user: &str) -> Tls {
    let mut conn = connect(addr, name, false).await;
    conn.write_all(&packets(LOGIN7, &login(user))).await.unwrap();
    conn
}

async fn assert_welcome(conn: &mut Tls) {
    assert_eq!(read_message(conn, RESPONSE, 4096).await.unwrap().payload, WELCOME);
    assert_echoes(conn).await;
}

/// The text of the error the proxy answers with before it closes.
async fn error_text(conn: &mut Tls) -> String {
    let answer = read_until_closed(conn).await;
    assert_eq!(answer.get(HEADER_LEN), Some(&0xaa), "{answer:?}");
    let len = usize::from(u16::from_le_bytes([answer[17], answer[18]])) * 2;
    let units = answer[19..19 + len].chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    char::decode_utf16(units).map(Result::unwrap).collect()
}

#[tokio::test]
async fn login_is_routed_and_rewritten() {
    let (a, mut got_a) = working_backend().await;
    let (b, mut got_b) = working_backend().await;
    let addr = start(handler(backends(&format!("db1={a},db1.pool={b}")))).await;
    for user in ["alice.db1", "al.ice.db1.pool", "ålice😀.db1"] {
        let got = if user.ends_with(".pool") { &mut got_b } else { &mut got_a };
        let mut conn = log_in(addr, "127.0.0.1", user).await;
        let plain = user.trim_end_matches(".pool").trim_end_matches(".db1");
        assert!(first_bytes(got).await == login(plain), "{user}");
        assert_welcome(&mut conn).await;
    }
    assert!(got_a.try_recv().is_err() && got_b.try_recv().is_err());
}

/// Only full encryption is offered: the login alone is not enough, and never nothing.
#[tokio::test]
async fn encryption_is_required() {
    let addr = start(handler(backends("db1=127.0.0.1:1"))).await;
    for (asked, answer) in [
        (Encryption::Off, Encryption::Required),
        (Encryption::On, Encryption::On),
        (Encryption::NotSupported, Encryption::Required),
        (Encryption::Required, Encryption::On),
    ] {
        for mars in [false, true] {
            let got = prelogin(addr, asked, mars).await.1;
            assert_eq!(got, Prelogin { encryption: answer, mars }, "{asked:?}");
        }
    }
}

#[tokio::test]
async fn plaintext_login_is_not_read() {
    let (backend, mut got) = working_backend().await;
    let addr = start(handler(backends(&format!("db1={backend}")))).await;
    let message = packets(LOGIN7, &login("alice.db1"));
    for encryption in [Encryption::Off, Encryption::NotSupported, Encryption::On] {
        let (mut conn, _) = prelogin(addr, encryption, false).await;
        conn.write_all(&message).await.unwrap();
        assert_eq!(read_until_closed(&mut conn).await, b"");
        // The same right behind the PRELOGIN, and without one.
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let hello = packets(PRELOGIN, &Prelogin { encryption, mars: false }.encode());
        conn.write_all(&[&hello[..], &message].concat()).await.unwrap();
        assert!(read_until_closed(&mut conn).await.len() <= HEADER_LEN + 40);
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(&message).await.unwrap();
        assert_eq!(read_until_closed(&mut conn).await, b"");
    }
    assert!(got.try_recv().is_err());
}

#[tokio::test]
async fn login_split_into_packets() {
    let (backend, mut got) = working_backend().await;
    let addr = start(handler(backends(&format!("db1={backend}")))).await;
    let message = login("alice.db1");
    let mut conn = connect(addr, "127.0.0.1", false).await;
    for (i, part) in message.chunks(7).enumerate() {
        let mut packet = packets(LOGIN7, part);
        packet[1] = ((i + 1) * 7 >= message.len()).into();
        conn.write_all(&packet).await.unwrap();
    }
    assert!(first_bytes(&mut got).await == login("alice"));
    assert_welcome(&mut conn).await;

    // One byte each is more packets than any client sends.
    let mut conn = connect(addr, "127.0.0.1", false).await;
    let mut packet = packets(LOGIN7, b"x");
    packet[1] = 0;
    conn.write_all(&packet.repeat(500)).await.unwrap();
    assert_eq!(read_until_closed(&mut conn).await, b"");
    assert!(got.try_recv().is_err());
}

/// The session framing depends on MARS, so both sides must agree on it.
#[tokio::test]
async fn mars_must_match() {
    for (backend_mars, ok) in [(true, true), (false, false)] {
        let (backend, mut got) = backend(Encryption::Required, backend_mars, WELCOME).await;
        let addr = start(handler(backends(&format!("db1={backend}")))).await;
        let mut conn = connect(addr, "127.0.0.1", true).await;
        conn.write_all(&packets(LOGIN7, &login("alice.db1"))).await.unwrap();
        if ok {
            assert_welcome(&mut conn).await;
        } else {
            assert_eq!(error_text(&mut conn).await, "backend unavailable");
            assert!(got.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn backend_without_encryption_gets_no_login() {
    for encryption in [Encryption::NotSupported, Encryption::Off] {
        let (backend, mut got) = backend(encryption, false, WELCOME).await;
        let addr = start(handler(backends(&format!("db1={backend}")))).await;
        let mut conn = log_in(addr, "127.0.0.1", "alice.db1").await;
        assert_eq!(error_text(&mut conn).await, "backend unavailable");
        if encryption == Encryption::NotSupported {
            assert_eq!(first_bytes(&mut got).await, b"");
        }
        assert!(got.try_recv().is_err());
    }
}

/// The client would connect to the other address itself, past the proxy.
#[tokio::test]
async fn redirect_is_not_passed_on() {
    let (backend, _got) = backend(Encryption::On, false, REDIRECT).await;
    let addr = start(handler(backends(&format!("db1={backend}")))).await;
    let mut conn = log_in(addr, "127.0.0.1", "alice.db1").await;
    assert_eq!(error_text(&mut conn).await, "backend unavailable");
}

#[tokio::test]
async fn backend_certificate_is_checked_against_the_ca() {
    let (backend, mut got) = working_backend().await;
    let other_ca = xdatabase_proxy::tls::self_signed().unwrap().cert;
    let connector = Connector::tds(Some(&other_ca)).unwrap();
    let resolver = backends(&format!("db1={backend}"));
    let addr = start(Handler::new(terminator(), connector, resolver, Duration::from_secs(1))).await;
    let mut conn = log_in(addr, "127.0.0.1", "alice.db1").await;
    assert_eq!(error_text(&mut conn).await, "backend unavailable");
    assert!(got.try_recv().is_err());
}

#[tokio::test]
async fn server_name_routes_a_login_without_deployment() {
    let (backend, mut got) = working_backend().await;
    let routes = backends(&format!("db1.pool={backend}"));
    let addr = start(handler(routes.clone())).await;
    let mut conn = log_in(addr, "db1.pool.example.com", "alice").await;
    assert!(first_bytes(&mut got).await == login("alice"));
    assert_welcome(&mut conn).await;
    // A deployment in the login wins.
    let mut conn = log_in(addr, "db1.pool.example.com", "alice.nope").await;
    assert!(error_text(&mut conn).await.starts_with("no backend for this user"));
    // The label allows one strategy only.
    let by_user = start(handler(Arc::new(Only(Strategy::Username, routes.clone())))).await;
    let mut conn = log_in(by_user, "db1.pool.example.com", "alice").await;
    assert!(error_text(&mut conn).await.starts_with("no backend for this user"));
    let by_name = start(handler(Arc::new(Only(Strategy::Sni, routes)))).await;
    let mut conn = log_in(by_name, "db1.pool.example.com", "alice.db1.pool").await;
    assert!(error_text(&mut conn).await.starts_with("no backend for this user"));
    assert!(got.try_recv().is_err());
}

/// TDS 8 starts with TLS: passed through by server name, and nothing else.
#[tokio::test]
async fn strict_connections_are_passed_through() {
    let addr = start(handler(backends(&format!("db1={}", tls_echo_backend().await)))).await;
    let connect = |name| async move { tls_connect(TcpStream::connect(addr).await.unwrap(), name, &[]).await };
    assert_echoes(&mut connect("db1.example.com").await.unwrap()).await;
    assert!(connect("nope.example.com").await.is_err());
    assert!(connect("127.0.0.1").await.is_err());
}

#[tokio::test]
async fn failures_get_an_error_the_client_shows() {
    let addr = start(handler(backends("db1=127.0.0.1:1"))).await;
    let mut windows = login("alice.db1");
    windows[25] |= 0x80;
    for (message, want) in [
        (login("alice.nope"), "no backend for this user"),
        (login("alice"), "no backend for this user"),
        (login("alice．db1"), "no backend for this user"), // a full-width dot
        (login("alice․db1"), "no backend for this user"),  // a one dot leader
        (login("alice.db1"), "backend unavailable"),
        (windows, "Windows (integrated) login is not supported"),
        (b"short".to_vec(), "login too short"),
    ] {
        let mut conn = connect(addr, "127.0.0.1", false).await;
        conn.write_all(&packets(LOGIN7, &message)).await.unwrap();
        let text = error_text(&mut conn).await;
        assert!(text.starts_with(want), "{text}");
    }
    assert_eq!((tds::LOGIN_FAILED, tds::UNAVAILABLE), (18456, 40613));
}

/// More data than all buffers hold, in both directions at once.
#[tokio::test]
async fn large_transfers_are_complete() {
    let (backend, _got) = working_backend().await;
    let addr = start(handler(backends(&format!("db1={backend}")))).await;
    let mut conn = log_in(addr, "127.0.0.1", "alice.db1").await;
    assert_welcome(&mut conn).await;
    let sent: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
    let (mut r, mut w) = tokio::io::split(conn);
    let mut received = vec![0; sent.len()];
    let transfer = async {
        tokio::try_join!(
            async {
                w.write_all(&sent).await?;
                w.flush().await
            },
            r.read_exact(&mut received)
        )
    };
    tokio::time::timeout(Duration::from_secs(30), transfer).await.expect("transfer stalled").unwrap();
    assert!(received == sent);
}

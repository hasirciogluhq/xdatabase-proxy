//! Fake backends and TLS clients shared by the integration tests.
#![allow(dead_code)] // each test binary uses a part of this

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::timeout;
use tokio_rustls::{TlsConnector, client::TlsStream};

use xdatabase_proxy::discovery::Static;
use xdatabase_proxy::route::{Key, Resolver, Strategy};
use xdatabase_proxy::server::{Handler, Server};
use xdatabase_proxy::tls::{Certificate, Terminator, self_signed};

pub const WAIT: Duration = Duration::from_secs(3);

pub fn backends(spec: &str) -> Arc<dyn Resolver> {
    Arc::new(Static::parse(spec).unwrap())
}

/// Allows one strategy only, like a Service with the label xdatabase-proxy-routing.
pub struct Only(pub Strategy, pub Arc<dyn Resolver>);

impl Resolver for Only {
    fn resolve(&self, key: &Key, via: Strategy) -> Result<String> {
        anyhow::ensure!(via == self.0, "{via} disabled by label");
        self.1.resolve(key, via)
    }
}

pub fn terminator() -> Terminator {
    Terminator::new(Certificate::from_pem(&self_signed().unwrap()).unwrap()).unwrap()
}

/// Runs a handler behind the real server and returns its address.
pub async fn start(handler: impl Handler) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Server { handler, max_connections: 0, drain_timeout: Duration::ZERO };
    tokio::spawn(server.serve(listener, std::future::pending()));
    addr
}

/// A plaintext backend that reports the first bytes of each connection, then echoes.
pub async fn capture_backend() -> (String, UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (first, got) = unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let first = first.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 32 << 10];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                buf.truncate(n);
                let _ = first.send(buf);
                echo(conn).await;
            });
        }
    });
    (addr, got)
}

/// A backend that terminates TLS itself and echoes.
pub async fn tls_echo_backend() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let acceptor = terminator().any;
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(conn) = acceptor.accept(conn).await {
                    echo(conn).await;
                }
            });
        }
    });
    addr
}

async fn echo(conn: impl AsyncRead + AsyncWrite) {
    let (mut r, mut w) = tokio::io::split(conn);
    let _ = tokio::io::copy(&mut r, &mut w).await;
}

pub async fn first_bytes(got: &mut UnboundedReceiver<Vec<u8>>) -> Vec<u8> {
    timeout(WAIT, got.recv()).await.expect("backend never received data").unwrap()
}

pub async fn assert_echoes(conn: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
    let mut buf = [0; 4];
    conn.write_all(b"ping").await.unwrap();
    timeout(WAIT, conn.read_exact(&mut buf)).await.expect("no echo").unwrap();
    assert_eq!(&buf, b"ping");
}

/// Everything the proxy sends until it closes the connection.
pub async fn read_until_closed(conn: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut buf = Vec::new();
    // A reset instead of a clean end is a close, too.
    let _ = timeout(WAIT, conn.read_to_end(&mut buf)).await.expect("connection was not closed");
    buf
}

/// TLS handshake without certificate verification. `name` may be an IP address: then no SNI is sent.
pub async fn tls_connect<S: AsyncRead + AsyncWrite + Unpin>(
    conn: S,
    name: &str,
    alpn: &[&[u8]],
) -> std::io::Result<TlsStream<S>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let name = ServerName::try_from(name.to_owned()).unwrap();
    timeout(WAIT, TlsConnector::from(Arc::new(config)).connect(name, conn)).await.expect("handshake hangs")
}

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

//! Liveness and readiness probes over HTTP, and the client for the container health check.

use std::convert::Infallible;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tracing::warn;

const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Set once clients can connect.
#[derive(Clone, Default)]
pub struct Ready(Arc<AtomicBool>);

impl Ready {
    pub fn set(&self, ready: bool) {
        self.0.store(ready, Ordering::Relaxed);
    }
}

/// Answers /health (liveness) and /ready (readiness) forever.
pub async fn serve(listener: TcpListener, ready: Ready) {
    loop {
        let conn = match listener.accept().await {
            Ok((conn, _)) => conn,
            Err(err) => {
                warn!(error = %err, "health accept failed, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let ready = ready.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let response = respond(&req, &ready);
                async move { Ok::<_, Infallible>(response) }
            });
            // A probe that hangs up early is not worth a log line.
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(conn), service)
                .await;
        });
    }
}

fn respond(req: &Request<Incoming>, ready: &Ready) -> Response<Full<Bytes>> {
    let (status, body) = match req.uri().path() {
        "/health" => (StatusCode::OK, "ok"),
        "/ready" if ready.0.load(Ordering::Relaxed) => (StatusCode::OK, "ready"),
        "/ready" => (StatusCode::SERVICE_UNAVAILABLE, "not ready\n"),
        _ => (StatusCode::NOT_FOUND, "not found\n"),
    };
    let mut response = Response::new(Full::from(body));
    *response.status_mut() = status;
    response
}

/// Requests the local /health endpoint; true if it answers 200.
pub fn probe(port: u16) -> bool {
    let request = || -> io::Result<bool> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut conn = std::net::TcpStream::connect_timeout(&addr, PROBE_TIMEOUT)?;
        conn.set_read_timeout(Some(PROBE_TIMEOUT))?;
        conn.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut status = [0; 12];
        conn.read_exact(&mut status)?;
        Ok(&status == b"HTTP/1.1 200")
    };
    request().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    async fn get(addr: SocketAddr, path: &str) -> String {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        conn.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        conn.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn endpoints() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ready = Ready::default();
        tokio::spawn(serve(listener, ready.clone()));

        let health = get(addr, "/health").await;
        assert!(health.starts_with("HTTP/1.1 200") && health.ends_with("\r\n\r\nok"));
        assert!(get(addr, "/ready").await.starts_with("HTTP/1.1 503"));
        ready.set(true);
        assert!(get(addr, "/ready?verbose").await.ends_with("\r\n\r\nready"));
        assert!(get(addr, "/").await.starts_with("HTTP/1.1 404"));
        assert!(tokio::task::spawn_blocking(move || probe(addr.port())).await.unwrap());
    }

    #[test]
    fn probe_fails_without_server() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!probe(port));
    }
}

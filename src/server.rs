//! A protocol-agnostic TCP server with a connection limit and graceful shutdown.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{error, warn};

use crate::stream::tune;

const BACKLOG: u32 = 4096;

/// Owns a connection for its whole lifetime.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, conn: TcpStream, remote: SocketAddr) -> impl Future<Output = ()> + Send;
}

/// Source of connections; a trait so tests can make `accept` fail.
pub trait Accept {
    fn accept(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>>;
}

impl Accept for TcpListener {
    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        TcpListener::accept(self).await
    }
}

/// Listens on every IPv4 and IPv6 address, or IPv4 only where the kernel has no IPv6.
pub fn listen(port: u16) -> io::Result<TcpListener> {
    let on = |socket: TcpSocket, addr: SocketAddr| {
        socket.set_reuseaddr(true)?;
        socket.bind(addr)?;
        socket.listen(BACKLOG)
    };
    match TcpSocket::new_v6().and_then(|s| on(s, (Ipv6Addr::UNSPECIFIED, port).into())) {
        Err(err) if err.kind() != io::ErrorKind::AddrInUse => {
            on(TcpSocket::new_v4()?, (Ipv4Addr::UNSPECIFIED, port).into())
        }
        result => result,
    }
}

pub struct Server<H> {
    pub handler: H,
    /// Concurrent connections; 0 means unlimited.
    pub max_connections: usize,
    /// How long sessions may continue after shutdown starts.
    pub drain_timeout: Duration,
}

impl<H: Handler> Server<H> {
    /// Runs until `shutdown` completes and the remaining sessions have ended or been cut.
    pub async fn serve(self, mut listener: impl Accept, shutdown: impl Future<Output = ()>) {
        let handler = Arc::new(self.handler);
        let slots = Arc::new(Semaphore::new(match self.max_connections {
            0 => Semaphore::MAX_PERMITS,
            n => n.min(Semaphore::MAX_PERMITS),
        }));
        let mut sessions = JoinSet::new();
        let mut delay = Duration::ZERO;
        tokio::pin!(shutdown);
        loop {
            let accepted = tokio::select! {
                () = &mut shutdown => break,
                Some(ended) = sessions.join_next() => {
                    log_panic(ended);
                    continue;
                }
                accepted = listener.accept() => accepted,
            };
            let (conn, remote) = match accepted {
                Ok((conn, remote)) => (conn, SocketAddr::new(remote.ip().to_canonical(), remote.port())),
                Err(err) => {
                    // Temporary failures such as "too many open files" must not kill the proxy:
                    // back off and keep serving the connections that already exist.
                    delay = (delay * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                    warn!(error = %err, delay = delay.as_nanos() as u64, "accept failed, retrying");
                    tokio::select! {
                        () = &mut shutdown => break,
                        () = tokio::time::sleep(delay) => continue,
                    }
                }
            };
            delay = Duration::ZERO;
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                warn!(%remote, "connection limit reached, rejecting");
                continue;
            };
            tune(&conn);
            let handler = handler.clone();
            sessions.spawn(async move {
                let _slot = slot;
                handler.handle(conn, remote).await;
            });
        }

        drop(listener);
        let drained = async {
            while let Some(ended) = sessions.join_next().await {
                log_panic(ended);
            }
        };
        if timeout(self.drain_timeout, drained).await.is_err() {
            warn!("shutdown timeout, closing remaining connections");
            sessions.shutdown().await;
        }
    }
}

fn log_panic(ended: Result<(), tokio::task::JoinError>) {
    if let Err(err) = ended {
        error!(error = %err, "session failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::*;

    #[derive(Clone, Default)]
    struct Echo(Arc<AtomicUsize>);

    struct Active(Arc<AtomicUsize>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Handler for Echo {
        async fn handle(&self, mut conn: TcpStream, _: SocketAddr) {
            self.0.fetch_add(1, Ordering::SeqCst);
            let _active = Active(self.0.clone());
            let (mut r, mut w) = conn.split();
            let mut buf = [0; 64];
            while let Ok(n @ 1..) = r.read(&mut buf).await {
                assert_ne!(&buf[..n], b"panic");
                w.write_all(&buf[..n]).await.unwrap();
            }
        }
    }

    async fn serve(max_connections: usize, drain: Duration) -> (SocketAddr, Echo, oneshot::Sender<()>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let echo = Echo::default();
        let server = Server { handler: echo.clone(), max_connections, drain_timeout: drain };
        let task = tokio::spawn(server.serve(listener, async { drop(stopped.await) }));
        (addr, echo, stop, task)
    }

    async fn echoes(conn: &mut TcpStream) -> bool {
        let mut buf = [0; 2];
        conn.write_all(b"ok").await.is_ok() && conn.read_exact(&mut buf).await.is_ok() && &buf == b"ok"
    }

    #[tokio::test]
    async fn limit_rejects_extra_connections_and_frees_slots() {
        let (addr, _, _stop, _) = serve(1, Duration::from_secs(1)).await;
        let mut first = TcpStream::connect(addr).await.unwrap();
        assert!(echoes(&mut first).await);
        assert!(!echoes(&mut TcpStream::connect(addr).await.unwrap()).await);
        drop(first);
        for _ in 0..100 {
            if echoes(&mut TcpStream::connect(addr).await.unwrap()).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("slot was not freed");
    }

    #[tokio::test]
    async fn shutdown_cuts_sessions_after_the_timeout() {
        let (addr, echo, stop, task) = serve(0, Duration::from_millis(100)).await;
        let mut conn = TcpStream::connect(addr).await.unwrap();
        assert!(echoes(&mut conn).await);
        stop.send(()).unwrap();
        timeout(Duration::from_secs(3), task).await.unwrap().unwrap();
        assert_eq!(echo.0.load(Ordering::SeqCst), 0);
        assert!(!echoes(&mut conn).await);
    }

    #[tokio::test]
    async fn shutdown_lets_sessions_finish() {
        let (addr, _, stop, task) = serve(0, Duration::from_secs(5)).await;
        let mut conn = TcpStream::connect(addr).await.unwrap();
        assert!(echoes(&mut conn).await);
        stop.send(()).unwrap();
        while TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(echoes(&mut conn).await, "existing session must survive the drain");
        drop(conn);
        timeout(Duration::from_secs(3), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_panicking_session_does_not_stop_the_server() {
        let (addr, _, _stop, _) = serve(1, Duration::from_secs(1)).await;
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"panic").await.unwrap();
        assert_eq!(conn.read(&mut [0; 1]).await.unwrap_or(0), 0);
        for _ in 0..100 {
            if echoes(&mut TcpStream::connect(addr).await.unwrap()).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("server stopped serving");
    }

    /// Fails a few times, then behaves normally.
    struct Flaky(TcpListener, u32);

    impl Accept for Flaky {
        async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
            if self.1 > 0 {
                self.1 -= 1;
                return Err(io::Error::other("too many open files"));
            }
            self.0.accept().await
        }
    }

    #[tokio::test]
    async fn accept_errors_do_not_stop_the_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Server { handler: Echo::default(), max_connections: 0, drain_timeout: Duration::ZERO };
        tokio::spawn(server.serve(Flaky(listener, 3), std::future::pending()));
        assert!(echoes(&mut TcpStream::connect(addr).await.unwrap()).await);
    }

    #[tokio::test]
    async fn listens_on_ipv4() {
        let listener = listen(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    }
}

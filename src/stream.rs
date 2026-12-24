//! Connection plumbing: a stream whose first bytes can be inspected, dialling
//! and the bidirectional pipe.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};
use tracing::Span;
use tracing::field::Empty;

use crate::protocol::{Login, Parsed};
use crate::route::{Key, Strategy};

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// A client connection, encrypted or not.
pub type Client = Peek<Box<dyn Io>>;

/// Log context of one connection. ERROR level, so its fields are present at every log level.
pub fn connection_span(remote: SocketAddr) -> Span {
    tracing::error_span!("connection", %remote, deployment = Empty, pooled = Empty, via = Empty)
}

pub fn record_route(span: &Span, key: &Key, via: Strategy) {
    span.record("deployment", &key.deployment).record("pooled", key.pooled).record("via", via.as_str());
}

/// One TLS record.
const COPY_BUFFER: usize = 16 << 10;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A stream with a buffer in front, so bytes can be parsed before anyone reads them.
pub struct Peek<S> {
    inner: S,
    /// Bytes received but not read yet.
    buffer: Vec<u8>,
}

impl<S: Io> Peek<S> {
    pub fn new(inner: S) -> Self {
        Self { inner, buffer: Vec::new() }
    }

    /// Reads until `parse` finds a complete message at the start of the
    /// stream. The bytes stay buffered. Fails if the message is invalid,
    /// longer than `max` or the client closes first.
    pub async fn peek<T>(&mut self, max: usize, parse: impl Fn(&[u8]) -> Parsed<T>) -> io::Result<T> {
        loop {
            if let Some(value) = parse(&self.buffer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))? {
                return Ok(value);
            }
            if self.buffer.len() >= max {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "first message too long"));
            }
            let mut chunk = [0; 4096];
            let limit = chunk.len().min(max - self.buffer.len());
            match self.inner.read(&mut chunk[..limit]).await? {
                0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF")),
                n => self.buffer.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// Reads one message and removes it from the stream.
    pub async fn read_message<T>(&mut self, max: usize, parse: impl Fn(&[u8]) -> Parsed<(T, usize)>) -> io::Result<T> {
        let (value, len) = self.peek(max, parse).await?;
        self.buffer.drain(..len);
        Ok(value)
    }

    pub async fn read_login<L: Login>(&mut self) -> io::Result<L> {
        self.read_message(L::MAX_LEN, L::parse).await
    }

    /// Removes and returns everything received so far.
    pub fn take_buffer(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }
}

impl<S: Io> AsyncRead for Peek<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.buffer.is_empty() {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let n = buf.remaining().min(self.buffer.len());
        buf.put_slice(&self.buffer[..n]);
        self.buffer.drain(..n);
        if self.buffer.is_empty() {
            self.buffer = Vec::new(); // not needed for the rest of the session
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: Io> AsyncWrite for Peek<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Small writes go out at once, and dead peers are noticed.
pub fn tune(socket: &TcpStream) {
    let keepalive =
        TcpKeepalive::new().with_time(Duration::from_secs(15)).with_interval(Duration::from_secs(15)).with_retries(9);
    // Best effort: a socket that refuses an option still works.
    let _ = socket.set_nodelay(true);
    let _ = SockRef::from(socket).set_tcp_keepalive(&keepalive);
}

/// Resolves and connects to `host:port` within `limit`. With several
/// addresses each gets a share of the time left, so one that swallows packets
/// does not use it all.
pub async fn dial(addr: &str, limit: Duration) -> io::Result<TcpStream> {
    let deadline = Instant::now() + limit;
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "timed out");
    let addrs: Vec<_> = timeout_at(deadline, tokio::net::lookup_host(addr)).await.map_err(|_| timed_out())??.collect();
    let mut last = io::Error::new(io::ErrorKind::NotFound, "host has no address");
    for (i, a) in addrs.iter().enumerate() {
        let share = deadline.saturating_duration_since(Instant::now()) / (addrs.len() - i) as u32;
        match timeout(share, TcpStream::connect(a)).await {
            Ok(Ok(stream)) => {
                tune(&stream);
                return Ok(stream);
            }
            Ok(Err(err)) => last = err,
            Err(_) => last = timed_out(),
        }
    }
    Err(last)
}

/// Copies data both ways until either side finishes, then closes both.
pub async fn pipe(mut a: impl Io, mut b: impl Io) {
    {
        let (a_read, a_write) = tokio::io::split(&mut a);
        let (b_read, b_write) = tokio::io::split(&mut b);
        tokio::select! {
            _ = copy(a_read, b_write) => {}
            _ = copy(b_read, a_write) => {}
        }
    }
    tokio::join!(close(&mut a), close(&mut b));
}

async fn copy(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin) -> io::Result<()> {
    let mut buf = vec![0; COPY_BUFFER];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n]).await?;
        // TLS streams may hold data back until flushed.
        to.flush().await?;
    }
}

/// Ends the stream cleanly (TLS close_notify), without waiting forever for a stuck peer.
pub async fn close(stream: &mut impl Io) {
    let _ = timeout(CLOSE_TIMEOUT, stream.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use tokio::net::TcpListener;

    use super::*;
    use crate::protocol::redis::Auth;

    const AUTH: &[u8] = b"*3\r\n$4\r\nAUTH\r\n$1\r\nu\r\n$1\r\np\r\n";

    fn block_on<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    proptest! {
        /// However the network cuts the bytes, the login is found and what follows it is kept.
        #[test]
        fn fragmentation_does_not_matter(size in 1usize..64, tail: Vec<u8>) {
            let wire = [AUTH, &tail].concat();
            let (login, rest) = block_on(async {
                let (mut client, server) = tokio::io::duplex(size);
                let sent = wire.clone();
                let writer = tokio::spawn(async move { client.write_all(&sent).await.unwrap() });
                let mut server = Peek::new(server);
                let login: Auth = server.read_login().await.unwrap();
                let mut rest = Vec::new();
                server.read_to_end(&mut rest).await.unwrap();
                writer.await.unwrap();
                (login, rest)
            });
            prop_assert_eq!(login.user(), b"u");
            prop_assert_eq!(rest, tail);
        }

        /// Endless incomplete input is cut off at the limit.
        #[test]
        fn peek_is_bounded(max in 1usize..10_000) {
            let err = block_on(async {
                let mut stream = Peek::new(tokio::io::join(tokio::io::repeat(b'x'), tokio::io::sink()));
                let result = stream.peek::<()>(max, |_| Ok(None)).await;
                assert_eq!(stream.buffer.len(), max);
                result.unwrap_err()
            });
            prop_assert!(err.to_string().contains("too long"));
        }
    }

    #[tokio::test]
    async fn early_close_is_an_error() {
        let (mut client, server) = tokio::io::duplex(64);
        client.write_all(&AUTH[..10]).await.unwrap();
        drop(client);
        let err = Peek::new(server).read_login::<Auth>().await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn pipe_closes_both_sides_when_one_ends() {
        let (mut client, a) = tokio::io::duplex(64);
        let (b, mut backend) = tokio::io::duplex(64);
        let piped = tokio::spawn(pipe(a, b));
        client.write_all(b"question").await.unwrap();
        let mut buf = [0; 8];
        backend.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"question");
        backend.write_all(b"answer").await.unwrap();
        drop(backend);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"answer");
        piped.await.unwrap();
    }

    #[tokio::test]
    async fn dial_connects_and_reports_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stream = dial(&addr, Duration::from_secs(1)).await.unwrap();
        assert!(stream.nodelay().unwrap() && SockRef::from(&stream).keepalive().unwrap());
        drop(listener);
        assert!(dial(&addr, Duration::from_secs(1)).await.is_err());
        assert!(dial("no-port", Duration::from_secs(1)).await.is_err());
    }
}

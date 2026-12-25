//! Routes SQL Server connections to a backend chosen from the username,
//! `user.deployment[.pool]`, or from the TLS server name if the login has none.
//!
//! TDS 7 starts in plain text and carries the TLS handshake inside its own
//! packets, so the proxy ends TLS on both sides: it demands encryption from the
//! client and from the backend, and copies bytes in between. "Strict"
//! connections (TDS 8) start with TLS and are passed through by server name.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_rustls::client::TlsStream;
use tracing::{Instrument, Span, debug, error, warn};

use crate::gateway;
use crate::protocol::Invalid;
use crate::protocol::tds::{self, Encryption, Header, Login, Prelogin};
use crate::route::{Resolver, Strategy, parse_host, parse_login};
use crate::server;
use crate::stream::{Client, Io, Peek, close, connection_span, dial, pipe, record_route};
use crate::tls::{Connector, Terminator};

/// For everything the client sends before a backend is asked.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// For the backend's handshake and its answer to the login.
const BACKEND_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest answer to a login, and the most packets of any message before the session starts.
const MAX_ANSWER: usize = 64 << 10;
const MAX_PACKETS: usize = 128;

pub struct Handler {
    tls: Terminator,
    backend_tls: Connector,
    resolver: Arc<dyn Resolver>,
    dial_timeout: Duration,
    /// Passes strict connections through by server name.
    strict: gateway::Handler,
}

impl Handler {
    pub fn new(tls: Terminator, backend_tls: Connector, resolver: Arc<dyn Resolver>, dial_timeout: Duration) -> Self {
        let strict =
            gateway::Handler { resolver: resolver.clone(), login: None, tls: None, terminate_sni: false, dial_timeout };
        Self { tls, backend_tls, resolver, dial_timeout, strict }
    }
}

impl server::Handler for Handler {
    async fn handle(&self, conn: TcpStream, remote: SocketAddr) {
        self.session(conn).instrument(connection_span(remote)).await;
    }
}

/// A client that has sent its login over TLS.
struct Started {
    client: Client,
    login: Vec<u8>,
    mars: bool,
    server_name: Option<String>,
}

impl Handler {
    async fn session(&self, conn: TcpStream) {
        let deadline = Instant::now() + CLIENT_TIMEOUT;
        let mut client: Client = Peek::new(Box::new(conn));
        match timeout_at(deadline, client.peek(1, |b| Ok(b.first().copied()))).await {
            Ok(Ok(0x16)) => return self.strict.session(client, deadline).await,
            Ok(Ok(_)) => {}
            _ => return,
        }
        let started = timeout_at(deadline, self.start(client)).await;
        let Started { client, login, mars, server_name } = match started.context("timed out").flatten() {
            Ok(started) => started,
            Err(err) => return debug!(error = format!("{err:#}"), "login failed"),
        };
        let login = match Login::parse(&login) {
            Ok(login) => login,
            Err(err) => {
                debug!(error = %err, "unsupported login");
                return refuse(client, tds::LOGIN_FAILED, &err.to_string()).await;
            }
        };

        let (name, mut key) = parse_login(login.user.as_bytes());
        let mut via = Strategy::Username;
        if key.deployment.is_empty()
            && let Some(host) = server_name
        {
            // No deployment in the login: use the TLS server name (db1[.pool].example.com).
            (key, via) = (parse_host(&host), Strategy::Sni);
        }
        record_route(&Span::current(), &key, via);
        let addr = match self.resolver.resolve(&key, via) {
            Ok(addr) => addr,
            Err(err) => {
                warn!(error = %err, "resolve failed");
                let msg = "no backend for this user; expected user.deployment[.pool]";
                return refuse(client, tds::LOGIN_FAILED, msg).await;
            }
        };
        let backend = match dial(&addr, self.dial_timeout).await {
            Ok(backend) => backend,
            Err(err) => {
                error!(backend = addr, error = %err, "dial failed");
                return refuse(client, tds::UNAVAILABLE, "backend unavailable").await;
            }
        };
        // `name` is a prefix of the user that ends at a dot, so it is valid UTF-8.
        let login = login.encode_as(&String::from_utf8_lossy(name));
        match timeout(BACKEND_TIMEOUT, self.log_in(&addr, backend, mars, &login)).await.context("timed out").flatten() {
            Ok((backend, answer)) => forward(client, backend, &answer, &addr).await,
            Err(err) => {
                error!(backend = addr, error = format!("{err:#}"), "backend login failed");
                refuse(client, tds::UNAVAILABLE, "backend unavailable").await;
            }
        }
    }

    /// Talks to the client up to its login: PRELOGIN, TLS, LOGIN7.
    async fn start(&self, mut client: Client) -> Result<Started> {
        let request = read_message(&mut client, tds::PRELOGIN, tds::MAX_PRELOGIN).await?;
        let Prelogin { encryption, mars } = Prelogin::parse(&request.payload)?;
        // The answer of a server that forces encryption. A client without TLS gives up on it.
        let encryption = match encryption {
            Encryption::On | Encryption::Required => Encryption::On,
            Encryption::Off | Encryption::NotSupported => Encryption::Required,
        };
        client.write_all(&tds::packets(tds::RESPONSE, &Prelogin { encryption, mars }.encode())).await?;
        client.flush().await?;

        let mut tls = self.tls.tds.accept(Handshake::new(client)).await.context("tls handshake")?;
        tls.get_mut().0.finish()?;
        let server_name = tls.get_ref().1.server_name().map(str::to_owned);
        let mut client: Client = Peek::new(Box::new(tls));
        let login = read_message(&mut client, tds::LOGIN7, tds::MAX_LOGIN).await?.payload;
        Ok(Started { client, login, mars, server_name })
    }

    /// Opens an encrypted connection to the backend, sends the login and returns the answer to it.
    async fn log_in(&self, addr: &str, mut conn: TcpStream, mars: bool, login: &[u8]) -> Result<(Backend, Vec<u8>)> {
        let request = Prelogin { encryption: Encryption::On, mars };
        conn.write_all(&tds::packets(tds::PRELOGIN, &request.encode())).await?;
        let answer = read_message(&mut conn, tds::RESPONSE, tds::MAX_PRELOGIN).await.context("PRELOGIN")?;
        let answer = Prelogin::parse(&answer.payload)?;
        // The password is only obfuscated: it must never leave without encryption.
        ensure!(matches!(answer.encryption, Encryption::On | Encryption::Required), "backend does not encrypt");
        ensure!(answer.mars == mars, "backend answered MARS differently");

        let mut tls = self.backend_tls.connect(addr, Handshake::new(conn)).await.context("tls handshake")?;
        tls.get_mut().0.finish()?;
        tls.write_all(&tds::packets(tds::LOGIN7, login)).await?;
        tls.flush().await?;
        let answer = read_message(&mut tls, tds::RESPONSE, MAX_ANSWER).await.context("answer to the login")?;
        if tds::redirects(&answer.payload)? {
            bail!("the server redirects clients to another address, which would bypass the proxy");
        }
        Ok((tls, answer.wire))
    }
}

type Backend = TlsStream<Handshake<TcpStream>>;

async fn forward(mut client: Client, backend: Backend, answer: &[u8], addr: &str) {
    if client.write_all(answer).await.is_err() || client.flush().await.is_err() {
        return;
    }
    debug!(backend = addr, "session started");
    pipe(client, backend).await;
}

async fn refuse(mut client: Client, number: i32, msg: &str) {
    // The client may be gone already; there is nobody else to tell.
    let _ = client.write_all(&tds::error_response(number, msg)).await;
    let _ = client.flush().await;
    close(&mut client).await;
}

pub struct Message {
    pub payload: Vec<u8>,
    /// The same with its packet headers.
    pub wire: Vec<u8>,
}

/// Reads one message of type `kind` and nothing behind it.
pub async fn read_message(stream: &mut (impl AsyncRead + Unpin), kind: u8, max: usize) -> io::Result<Message> {
    let mut message = Message { payload: Vec::new(), wire: Vec::new() };
    for _ in 0..MAX_PACKETS {
        let mut head = [0; tds::HEADER_LEN];
        stream.read_exact(&mut head).await?;
        let header = Header::parse(head).map_err(invalid)?;
        if header.kind != kind {
            return Err(invalid(Invalid("unexpected message type")));
        }
        let start = message.payload.len();
        if start + header.len > max {
            return Err(invalid(Invalid("message too long")));
        }
        message.payload.resize(start + header.len, 0);
        stream.read_exact(&mut message.payload[start..]).await?;
        message.wire.extend(head);
        message.wire.extend(&message.payload[start..]);
        if header.last {
            return Ok(message);
        }
    }
    Err(invalid(Invalid("too many packets")))
}

fn invalid(err: Invalid) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

/// Carries a TLS handshake inside PRELOGIN packets. After [`finish`](Self::finish) it only passes bytes on.
pub struct Handshake<S> {
    inner: S,
    done: bool,
    /// Header of the packet being read, and how much of it has arrived.
    head: [u8; tds::HEADER_LEN],
    head_len: usize,
    /// Bytes left of the packet being read.
    left: usize,
    /// Written, but not in packets yet. One flush makes one message.
    pending: Vec<u8>,
    /// Packets on their way out.
    wire: Vec<u8>,
}

impl<S: Io> Handshake<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            done: false,
            head: [0; tds::HEADER_LEN],
            head_len: 0,
            left: 0,
            pending: Vec::new(),
            wire: Vec::new(),
        }
    }

    /// Ends the wrapping. Nothing may be left over from the handshake.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.head_len + self.left + self.pending.len() + self.wire.len() > 0 {
            return Err(invalid(Invalid("data behind the TLS handshake")));
        }
        self.done = true;
        Ok(())
    }
}

impl<S: Io> AsyncRead for Handshake<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.done {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        while this.left == 0 {
            let mut head = ReadBuf::new(&mut this.head[this.head_len..]);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut head))?;
            match head.filled().len() {
                0 => return Poll::Ready(Ok(())), // end of the stream
                n => this.head_len += n,
            }
            if this.head_len == tds::HEADER_LEN {
                let header = Header::parse(this.head).map_err(invalid)?;
                if header.kind != tds::PRELOGIN {
                    return Poll::Ready(Err(invalid(Invalid("expected the TLS handshake"))));
                }
                (this.head_len, this.left) = (0, header.len);
            }
        }
        let mut chunk = [0; tds::PACKET_LEN];
        let limit = chunk.len().min(this.left).min(buf.remaining());
        let mut chunk = ReadBuf::new(&mut chunk[..limit]);
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut chunk))?;
        this.left -= chunk.filled().len();
        buf.put_slice(chunk.filled());
        Poll::Ready(Ok(()))
    }
}

impl<S: Io> AsyncWrite for Handshake<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.done {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        this.pending.extend(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.pending.is_empty() {
            this.wire.extend(tds::packets(tds::PRELOGIN, &std::mem::take(&mut this.pending)));
        }
        while !this.wire.is_empty() {
            match ready!(Pin::new(&mut this.inner).poll_write(cx, &this.wire))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                n => drop(this.wire.drain(..n)),
            }
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

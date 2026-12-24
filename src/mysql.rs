//! Routes MySQL and MariaDB client connections to a backend chosen from the
//! username, `user.deployment[.pool]`, or from the TLS server name if the
//! login has none.
//!
//! The server speaks first in this protocol and the password proof depends on
//! its random nonce. So the proxy greets the client itself, reads the user from
//! the answer, connects to the backend and lets the client prove its password
//! again, now for the nonce of the backend. The proxy only carries these
//! messages: it cannot check a password and does not decide about one.
//!
//! The backend connection is encrypted if the client's is. The server then
//! judges `REQUIRE SSL` as on a direct connection, and a password that a client
//! sends inside its TLS never travels in clear behind the proxy.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tracing::{Instrument, Span, debug, error, warn};

use crate::protocol::Invalid;
use crate::protocol::mysql::{
    Flavor, Hello, Packet, Reply, Server, allow_answer, allow_data, allow_plugin, error_packet, greeting, wrong_answer,
};
use crate::route::{Resolver, Strategy, parse_host, parse_login};
use crate::server;
use crate::stream::{Client, Peek, close, connection_span, dial, pipe, record_route};
use crate::tls::{Connector, Terminator, random};

/// Everything until the server has accepted the user must fit in this time.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
/// For the server's answer to a login that the client has given up.
const ABANDON_TIMEOUT: Duration = Duration::from_secs(1);
const NO_BACKEND: &str = "no backend for this user; expected user.deployment[.pool]";
const UNAVAILABLE: &str = "backend unavailable";

pub struct Handler {
    /// None when TLS is disabled; clients are then not offered any.
    pub tls: Option<Terminator>,
    pub backend_tls: Connector,
    pub resolver: Arc<dyn Resolver>,
    pub dial_timeout: Duration,
    pub flavor: Flavor,
}

impl server::Handler for Handler {
    async fn handle(&self, conn: TcpStream, remote: SocketAddr) {
        self.session(conn).instrument(connection_span(remote)).await;
    }
}

/// Why a login ended without a session.
enum End {
    /// The client gets this message. It never names a backend.
    Refuse(String),
    /// The server refused the login and the client knows.
    Denied,
}

impl From<Invalid> for End {
    fn from(err: Invalid) -> Self {
        Self::Refuse(err.to_string())
    }
}

impl Handler {
    async fn session(&self, conn: TcpStream) {
        let mut client = Peer::new(conn, Instant::now() + LOGIN_TIMEOUT);
        match self.login(&mut client).await {
            Ok(backend) => {
                debug!("session started");
                pipe(client.stream, backend.stream).await;
            }
            Err(end) => {
                if let End::Refuse(msg) = end {
                    debug!(reason = msg, "login refused");
                    // The client may be gone already; there is nobody else to tell.
                    let _ = client.write(&error_packet(&msg)).await;
                }
                close(&mut client.stream).await;
            }
        }
    }

    /// Returns the backend connection of an accepted login.
    async fn login(&self, client: &mut Peer) -> Result<Peer, End> {
        client.write(&greeting(self.flavor, random(), self.tls.is_some())).await.map_err(client_failed)?;
        let mut hello = Hello::parse(&client.read().await.map_err(client_failed)?)?;
        let mut server_name = None;
        if hello == Hello::Ssl {
            let tls = self.tls.as_ref().ok_or(Invalid("TLS is not available"))?;
            // Bytes that came with the request are read as part of the handshake, never as a login.
            server_name = client.accept(tls).await.map_err(client_failed)?;
            hello = Hello::parse(&client.read().await.map_err(client_failed)?)?;
        }
        let Hello::Login(login) = hello else {
            return Err(Invalid("repeated TLS request").into());
        };

        let (user, mut key) = parse_login(&login.user);
        let mut via = Strategy::Username;
        if key.deployment.is_empty()
            && let Some(host) = server_name
        {
            // No deployment in the login: use the TLS server name (db1[.pool].example.com).
            // The resolver only accepts this when the Service label enables sni.
            (key, via) = (parse_host(&host), Strategy::Sni);
        }
        record_route(&Span::current(), &key, via);
        let addr = self.resolver.resolve(&key, via).map_err(|err| {
            warn!(error = %err, "resolve failed");
            End::Refuse(NO_BACKEND.into())
        })?;

        let backend_failed = |err: anyhow::Error| {
            error!(backend = addr, error = format!("{err:#}"), "backend login failed");
            End::Refuse(UNAVAILABLE.into())
        };
        let conn = dial(&addr, self.dial_timeout).await.map_err(|err| {
            error!(backend = addr, error = %err, "dial failed");
            End::Refuse(UNAVAILABLE.into())
        })?;
        let mut backend = Peer::new(conn, client.deadline);
        let greeting = backend.read().await.map_err(|err| backend_failed(err.into()))?;
        if Reply::parse(&greeting) == Ok(Reply::Error) {
            // Too many connections, address blocked, ...
            return deny(client, &greeting).await;
        }
        let server = Server::parse(&greeting).map_err(|err| backend_failed(err.into()))?;
        if client.encrypted {
            if server.offers_tls() {
                let request = login.encode_ssl_request(server);
                backend.connect(&self.backend_tls, &addr, &request).await.map_err(backend_failed)?;
            } else if self.backend_tls.verifies {
                return Err(backend_failed(anyhow::anyhow!("no TLS, but BACKEND_TLS_CA_FILE is set")));
            }
        }
        let request = login.encode_as(user, server, backend.encrypted)?;
        backend.write(&request).await.map_err(|err| backend_failed(err.into()))?;
        authenticate(client, &mut backend, &backend_failed).await?;
        debug!(backend = addr, tls = backend.encrypted, "login accepted");
        Ok(backend)
    }
}

/// Carries the authentication messages between the two until the server decides.
async fn authenticate(
    client: &mut Peer,
    backend: &mut Peer,
    backend_failed: &impl Fn(anyhow::Error) -> End,
) -> Result<(), End> {
    let mut plugin = None;
    loop {
        let packet = backend.read().await.map_err(|err| backend_failed(err.into()))?;
        let answer = async {
            let name = plugin.as_deref().unwrap_or_default();
            let answers = match Reply::parse(&packet)? {
                Reply::Ok => {
                    client.write(&packet).await.map_err(client_failed)?;
                    return Ok(Step::Accepted);
                }
                Reply::Error => return deny(client, &packet).await,
                Reply::Switch(_) if plugin.is_some() => {
                    return Err(Invalid("the server asked for a second authentication plugin").into());
                }
                Reply::Switch(name) => {
                    allow_plugin(name, client.encrypted, backend.encrypted)?;
                    plugin = Some(name.to_vec());
                    true
                }
                Reply::Data(data) => {
                    allow_plugin(name, client.encrypted, backend.encrypted)?;
                    allow_data(name, data, client.encrypted, backend.encrypted)?
                }
            };
            client.write(&packet).await.map_err(client_failed)?;
            if !answers {
                return Ok(Step::Wait);
            }
            let answer = client.read().await.map_err(client_failed)?;
            allow_answer(plugin.as_deref().unwrap_or_default(), &answer)?;
            Ok(Step::Answer(answer))
        }
        .await;
        match answer {
            Ok(Step::Accepted) => return Ok(()),
            Ok(Step::Wait) => {}
            Ok(Step::Answer(answer)) => backend.write(&answer).await.map_err(|err| backend_failed(err.into()))?,
            Err(End::Denied) => return Err(End::Denied),
            Err(refused) => {
                backend.abandon(plugin.as_deref().unwrap_or_default()).await;
                return Err(refused);
            }
        }
    }
}

enum Step {
    Accepted,
    /// The server has more to say.
    Wait,
    Answer(Vec<u8>),
}

/// Hands the server's refusal to the client.
async fn deny<T>(client: &mut Peer, packet: &[u8]) -> Result<T, End> {
    debug!("login denied by the server");
    client.write(packet).await.map_err(client_failed)?;
    Err(End::Denied)
}

fn client_failed(err: io::Error) -> End {
    End::Refuse(format!("login failed: {err}"))
}

/// One side of a login. Both ends count the packets of the exchange, so each
/// side has its own sequence number.
struct Peer {
    stream: Client,
    /// Number of the next packet, whoever sends it.
    seq: u8,
    encrypted: bool,
    deadline: Instant,
}

impl Peer {
    fn new(conn: TcpStream, deadline: Instant) -> Self {
        Self { stream: Peek::new(Box::new(conn)), seq: 0, encrypted: false, deadline }
    }

    async fn read(&mut self) -> io::Result<Vec<u8>> {
        let packet = by(self.deadline, self.stream.read_message(Packet::MAX_LEN, Packet::parse)).await?;
        if packet.seq != self.seq {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "packets out of order"));
        }
        self.seq = self.seq.wrapping_add(1);
        Ok(packet.payload)
    }

    async fn write(&mut self, payload: &[u8]) -> io::Result<()> {
        let packet = Packet::encode(self.seq, payload);
        self.seq = self.seq.wrapping_add(1);
        by(self.deadline, async {
            self.stream.write_all(&packet).await?;
            self.stream.flush().await
        })
        .await
    }

    /// Ends the client's TLS here and returns the server name it asked for.
    async fn accept(&mut self, tls: &Terminator) -> io::Result<Option<String>> {
        let tls = by(self.deadline, tls.any.accept(self.take_stream())).await?;
        let server_name = tls.get_ref().1.server_name().map(str::to_owned);
        self.stream = Peek::new(Box::new(tls));
        self.encrypted = true;
        Ok(server_name)
    }

    /// Asks the backend for TLS and starts it.
    async fn connect(&mut self, tls: &Connector, addr: &str, request: &[u8]) -> Result<()> {
        self.write(request).await?;
        let stream = by(self.deadline, tls.connect(addr, self.take_stream())).await.context("tls")?;
        self.stream = Peek::new(Box::new(stream));
        self.encrypted = true;
        Ok(())
    }

    /// The connection, leaving a closed one. If TLS fails nothing can be said any more.
    fn take_stream(&mut self) -> Client {
        std::mem::replace(&mut self.stream, Peek::new(Box::new(tokio::io::empty())))
    }

    /// Ends a login that waits for an answer the client did not give. Just
    /// closing would count as a connection error, and MariaDB blocks an address
    /// after `max_connect_errors` of them: here the proxy, so everybody.
    async fn abandon(&mut self, plugin: &[u8]) {
        self.deadline = Instant::now() + ABANDON_TIMEOUT;
        // Best effort: the server may be gone or not waiting.
        if self.write(wrong_answer(plugin)).await.is_ok() {
            let _ = self.read().await;
        }
    }
}

async fn by<T>(deadline: Instant, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout_at(deadline, work).await.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")))
}

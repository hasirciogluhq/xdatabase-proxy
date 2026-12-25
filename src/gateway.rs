//! Routes connections of databases other than PostgreSQL.
//!
//! A TLS connection is first matched by its server name (SNI). If the operator
//! enabled that route it is passed through untouched and the backend terminates
//! TLS (or the proxy does, with `SNI_TLS_MODE=terminate`). Otherwise, when the
//! protocol has a login and the proxy has a certificate, the proxy terminates
//! TLS itself and routes by the username in the first client message.
//! Plaintext connections are routed by username only.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tracing::{Instrument, Span, debug, error, warn};

use crate::protocol::clickhouse::Hello;
use crate::protocol::redis::{Auth, error_reply};
use crate::protocol::tls;
use crate::route::{Key, Resolver, Strategy, parse_host, parse_login};
use crate::server;
use crate::stream::{Client, Peek, close, connection_span, dial, pipe, record_route};
use crate::tls::Terminator;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const NO_BACKEND: &str = "no backend for this user; expected user.deployment[.pool]";

/// A protocol whose first client message carries the username.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Redis,
    Clickhouse,
}

pub struct Handler {
    pub resolver: Arc<dyn Resolver>,
    /// Enables username routing. None means SNI routing only.
    pub login: Option<Login>,
    /// Terminates client TLS. None means the proxy never terminates TLS.
    pub tls: Option<Terminator>,
    /// Makes SNI routes terminate TLS at the proxy (needs `tls`) instead of
    /// passing the connection through to a TLS backend.
    pub terminate_sni: bool,
    pub dial_timeout: Duration,
}

impl server::Handler for Handler {
    async fn handle(&self, conn: TcpStream, remote: SocketAddr) {
        // Everything before the backend is reached must fit in this time.
        let deadline = Instant::now() + LOGIN_TIMEOUT;
        self.session(Peek::new(Box::new(conn)), deadline).instrument(connection_span(remote)).await;
    }
}

impl Handler {
    pub(crate) async fn session(&self, mut client: Client, deadline: Instant) {
        let Ok(header) = by(deadline, client.peek(tls::MAX_LEN, |b| Ok(b.first_chunk::<5>().copied()))).await else {
            return;
        };
        if tls::is_handshake(&header) {
            let hello = client.peek(tls::MAX_LEN, |b| Ok(tls::record(b)?.map(tls::server_name)));
            let Ok(server_name) = by(deadline, hello).await else {
                return;
            };
            if let Some(host) = server_name {
                let key = parse_host(&host);
                match self.resolver.resolve(&key, Strategy::Sni) {
                    Ok(addr) => {
                        record_route(&Span::current(), &key, Strategy::Sni);
                        return self.by_server_name(client, &addr, deadline).await;
                    }
                    Err(err) => debug!(host, error = %err, "sni route unavailable"),
                }
            }
            let (Some(_), Some(terminator)) = (self.login, &self.tls) else {
                return;
            };
            client = match handshake(terminator, client, deadline).await {
                Some(client) => client,
                None => return,
            };
        }
        match self.login {
            Some(login) => self.by_username(login, client, deadline).await,
            None => debug!("plaintext connection but protocol is routed by SNI only"),
        }
    }

    async fn by_username(&self, login: Login, mut client: Client, deadline: Instant) {
        let (key, first_message) = match by(deadline, login.read(&mut client)).await {
            Ok(login) => login,
            Err(err) => {
                debug!(error = %err, "login read failed");
                return login.refuse(client, &format!("unsupported first message: {err}")).await;
            }
        };
        record_route(&Span::current(), &key, Strategy::Username);
        if key.deployment.is_empty() {
            return login.refuse(client, NO_BACKEND).await;
        }
        let addr = match self.resolver.resolve(&key, Strategy::Username) {
            Ok(addr) => addr,
            Err(err) => {
                warn!(error = %err, "resolve failed");
                return login.refuse(client, NO_BACKEND).await;
            }
        };
        let mut backend = match dial(&addr, self.dial_timeout).await {
            Ok(backend) => backend,
            Err(err) => {
                error!(backend = addr, error = %err, "dial failed");
                return login.refuse(client, "backend unavailable").await;
            }
        };
        if let Err(err) = by(deadline, backend.write_all(&first_message)).await {
            error!(error = %err, "forward login failed");
            return close(&mut client).await;
        }
        debug!(backend = addr, "session started");
        pipe(client, backend).await;
    }

    /// The route was chosen by the server name: TLS is passed through, or ends here.
    async fn by_server_name(&self, mut client: Client, addr: &str, deadline: Instant) {
        let terminator = self.tls.as_ref().filter(|_| self.terminate_sni);
        if let Some(terminator) = terminator {
            client = match handshake(terminator, client, deadline).await {
                Some(client) => client,
                None => return,
            };
        }
        let mut backend = match dial(addr, self.dial_timeout).await {
            Ok(backend) => backend,
            Err(err) => {
                error!(backend = addr, error = %err, "dial failed");
                return;
            }
        };
        if terminator.is_some() {
            debug!(backend = addr, "session started (tls terminated)");
        } else {
            let client_hello = client.take_buffer();
            if let Err(err) = by(deadline, backend.write_all(&client_hello)).await {
                error!(error = %err, "forward client hello failed");
                return;
            }
            debug!(backend = addr, "session started");
        }
        pipe(client, backend).await;
    }
}

impl Login {
    /// Reads the first message. Returns the route and the message for the
    /// backend, with the routing suffix removed from the user.
    async fn read(self, client: &mut Client) -> io::Result<(Key, Vec<u8>)> {
        async fn read<L: crate::protocol::Login>(client: &mut Client) -> io::Result<(Key, Vec<u8>)> {
            let login: L = client.read_login().await?;
            let (name, key) = parse_login(login.user());
            Ok((key, login.encode_as(name)))
        }
        match self {
            Self::Redis => read::<Auth>(client).await,
            Self::Clickhouse => read::<Hello>(client).await,
        }
    }

    /// Closes the connection, with an error message if the protocol has one the client would show.
    async fn refuse(self, mut client: Client, msg: &str) {
        if self == Self::Redis {
            // The client may be gone already; there is nobody else to tell.
            let _ = client.write_all(&error_reply(msg)).await;
        }
        close(&mut client).await;
    }
}

async fn handshake(terminator: &Terminator, client: Client, deadline: Instant) -> Option<Client> {
    match by(deadline, terminator.any.accept(client)).await {
        Ok(tls) => Some(Peek::new(Box::new(tls))),
        Err(err) => {
            debug!(error = %err, "tls handshake failed");
            None
        }
    }
}

async fn by<T>(deadline: Instant, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout_at(deadline, work).await.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")))
}

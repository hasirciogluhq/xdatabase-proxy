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

use crate::bolt;
use crate::protocol::clickhouse::Hello;
use crate::protocol::redis::{Auth, error_reply};
use crate::protocol::{self, tls};
use crate::route::{Key, Resolver, Strategy, parse_host, parse_login};
use crate::server;
use crate::stream::{Client, Peek, close, connection_span, dial, pipe, record_route};
use crate::tls::Terminator;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const NO_BACKEND: &str = "no backend for this user; expected user.deployment[.pool]";
const UNAVAILABLE: &str = "backend unavailable";

/// A protocol whose login carries the username before the backend must be known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Redis,
    Clickhouse,
    Neo4j,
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
            Some(Login::Redis) => self.by_username::<Auth>(client, deadline, error_reply).await,
            // ClickHouse has no error the client would show here.
            Some(Login::Clickhouse) => self.by_username::<Hello>(client, deadline, |_| Vec::new()).await,
            Some(Login::Neo4j) => self.by_bolt_login(client, deadline).await,
            None => debug!("plaintext connection but protocol is routed by SNI only"),
        }
    }

    /// Routes by the first client message. `error` encodes the reason of a refusal.
    async fn by_username<L: protocol::Login>(
        &self,
        mut client: Client,
        deadline: Instant,
        error: impl Fn(&str) -> Vec<u8>,
    ) {
        let login: L = match by(deadline, client.read_login()).await {
            Ok(login) => login,
            Err(err) => {
                debug!(error = %err, "login read failed");
                return refuse(client, &error(&format!("unsupported first message: {err}"))).await;
            }
        };
        let (name, key) = parse_login(login.user());
        let (addr, mut backend) = match self.backend(&key).await {
            Ok(backend) => backend,
            Err(msg) => return refuse(client, &error(msg)).await,
        };
        if let Err(err) = by(deadline, backend.write_all(&login.encode_as(name))).await {
            error!(error = %err, "forward login failed");
            return close(&mut client).await;
        }
        debug!(backend = addr, "session started");
        pipe(client, backend).await;
    }

    /// Bolt agrees on a version before the login, so the proxy does that with both sides.
    async fn by_bolt_login(&self, mut client: Client, deadline: Instant) {
        let version = match by(deadline, bolt::negotiate(&mut client)).await {
            Ok(version) => version,
            Err(err) => {
                debug!(error = %err, "bolt negotiation failed");
                return close(&mut client).await;
            }
        };
        let login = match by(deadline, bolt::Login::read(&mut client, version)).await {
            Ok(login) => login,
            Err(err) => {
                debug!(error = %err, "login read failed");
                return refuse(client, &bolt::invalid(version, &format!("unsupported login: {err}"))).await;
            }
        };
        let (addr, mut backend) = match self.backend(&login.key).await {
            Ok((addr, backend)) => (addr, Peek::new(backend)),
            Err(NO_BACKEND) => return refuse(client, &bolt::unauthorized(version, NO_BACKEND)).await,
            Err(msg) => return refuse(client, &bolt::unavailable(version, msg)).await,
        };
        if let Err(err) = by(deadline, login.forward(&mut backend)).await {
            error!(backend = addr, error = %err, "forward login failed");
            let error = match err.kind() {
                // Trying again would not help.
                io::ErrorKind::Unsupported => bolt::invalid(version, bolt::VERSION_MISMATCH),
                _ => bolt::unavailable(version, UNAVAILABLE),
            };
            return refuse(client, &error).await;
        }
        debug!(backend = addr, "session started");
        pipe(client, backend).await;
    }

    /// Finds and connects to the backend a login names. The error is the reason for the client.
    async fn backend(&self, key: &Key) -> Result<(String, TcpStream), &'static str> {
        record_route(&Span::current(), key, Strategy::Username);
        if key.deployment.is_empty() {
            return Err(NO_BACKEND);
        }
        let addr = self.resolver.resolve(key, Strategy::Username).map_err(|err| {
            warn!(error = %err, "resolve failed");
            NO_BACKEND
        })?;
        match dial(&addr, self.dial_timeout).await {
            Ok(backend) => Ok((addr, backend)),
            Err(err) => {
                error!(backend = addr, error = %err, "dial failed");
                Err(UNAVAILABLE)
            }
        }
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

/// Closes the connection after telling the client why.
async fn refuse(mut client: Client, error: &[u8]) {
    // The client may be gone already; there is nobody else to tell.
    let _ = client.write_all(error).await;
    close(&mut client).await;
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

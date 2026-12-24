//! Routes PostgreSQL client connections to a backend chosen from the username,
//! `user.deployment[.pool]`, or from the TLS server name if the login has none.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{Instrument, Span, debug, error, warn};

use crate::protocol::postgres::{Request, Startup, error_response};
use crate::protocol::{Login, Parsed};
use crate::route::{Resolver, Strategy, parse_host, parse_login};
use crate::server;
use crate::stream::{Client, Peek, close, connection_span, dial, pipe, record_route};
use crate::tls::Terminator;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_NEGOTIATION: usize = 4;

pub struct Handler {
    /// None when TLS is disabled; SSLRequests are then declined.
    pub tls: Option<Terminator>,
    pub resolver: Arc<dyn Resolver>,
    pub dial_timeout: Duration,
}

impl server::Handler for Handler {
    async fn handle(&self, conn: TcpStream, remote: SocketAddr) {
        self.session(conn).instrument(connection_span(remote)).await;
    }
}

struct Started {
    client: Client,
    startup: Startup,
    server_name: Option<String>,
}

impl Handler {
    async fn session(&self, conn: TcpStream) {
        let started = timeout(STARTUP_TIMEOUT, self.startup(Peek::new(Box::new(conn)))).await;
        let Started { mut client, startup, server_name } = match started.context("timed out").flatten() {
            Ok(started) => started,
            Err(err) => return debug!(error = format!("{err:#}"), "startup failed"),
        };

        let (name, mut key) = parse_login(startup.user());
        let mut via = Strategy::Username;
        if key.deployment.is_empty()
            && let Some(host) = server_name
        {
            // No deployment in the login: use the TLS server name (db1[.pool].example.com).
            // The resolver only accepts this when the Service label enables sni.
            (key, via) = (parse_host(&host), Strategy::Sni);
        }
        record_route(&Span::current(), &key, via);

        let addr = match self.resolver.resolve(&key, via) {
            Ok(addr) => addr,
            Err(err) => {
                warn!(error = %err, "resolve failed");
                return refuse(client, "no backend for this user; expected user.deployment[.pool]").await;
            }
        };
        let mut backend = match dial(&addr, self.dial_timeout).await {
            Ok(backend) => backend,
            Err(err) => {
                error!(backend = addr, error = %err, "dial failed");
                return refuse(client, "backend unavailable").await;
            }
        };
        if let Err(err) = backend.write_all(&startup.encode_as(name)).await {
            error!(error = %err, "forward startup failed");
            return close(&mut client).await;
        }
        debug!(backend = addr, "session started");
        pipe(client, backend).await;
    }

    /// Negotiates SSL/GSS requests (and PostgreSQL 17 direct TLS) up to the StartupMessage.
    async fn startup(&self, mut client: Client) -> Result<Started> {
        let mut encrypted = false;
        let mut server_name = None;

        // A TLS record header (0x16) as first byte is a direct TLS connection (sslnegotiation=direct).
        if client.peek(1, first_byte).await? == 0x16 {
            let tls = self.tls.as_ref().context("direct TLS requested but TLS is disabled")?;
            (client, server_name) = accept(&tls.postgresql, client).await?;
            encrypted = true;
        }

        for _ in 0..MAX_NEGOTIATION {
            match client.read_message(Request::MAX_LEN, Request::parse).await? {
                Request::Ssl => match &self.tls {
                    Some(tls) if !encrypted => {
                        reply(&mut client, b'S').await?;
                        (client, server_name) = accept(&tls.any, client).await?;
                        encrypted = true;
                    }
                    _ => reply(&mut client, b'N').await?,
                },
                Request::GssEnc => reply(&mut client, b'N').await?,
                Request::Startup(startup) => return Ok(Started { client, startup, server_name }),
                Request::Cancel => bail!("CancelRequest is not supported"),
            }
        }
        bail!("too many negotiation requests")
    }
}

fn first_byte(input: &[u8]) -> Parsed<u8> {
    Ok(input.first().copied())
}

async fn accept(acceptor: &TlsAcceptor, client: Client) -> Result<(Client, Option<String>)> {
    let tls = acceptor.accept(client).await.context("tls handshake")?;
    let server_name = tls.get_ref().1.server_name().map(str::to_owned);
    Ok((Peek::new(Box::new(tls)), server_name))
}

async fn reply(client: &mut Client, answer: u8) -> std::io::Result<()> {
    client.write_all(&[answer]).await?;
    client.flush().await
}

async fn refuse(mut client: Client, msg: &str) {
    // The client may be gone already; there is nobody else to tell.
    let _ = client.write_all(&error_response(msg)).await;
    close(&mut client).await;
}

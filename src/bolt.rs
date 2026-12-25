//! The login phase of Bolt (Neo4j), between a client and a backend that is
//! only known once the login has been read.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::protocol::bolt::{self, Message, Version};
use crate::route::{Key, parse_login};
use crate::stream::{Client, Io, Peek};

pub const VERSION_MISMATCH: &str = "backend does not support the Bolt version agreed with the client";

/// How long a LOGON may stay behind its HELLO before HELLO is answered.
/// Official drivers send both at once.
const LOGON_WAIT: Duration = Duration::from_millis(100);

/// Selects one of the versions the client offers.
pub async fn negotiate(client: &mut Client) -> io::Result<Version> {
    let version = client.read_message(Version::HANDSHAKE_LEN, Version::choose).await?;
    send(client, &version.map_or([0; 4], Version::answer)).await?;
    version.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no common Bolt version"))
}

/// What the client sent up to its login, rewritten for the backend.
pub struct Login {
    pub key: Key,
    version: Version,
    messages: Vec<u8>,
    /// The client already has an answer to its HELLO.
    hello_answered: bool,
}

impl Login {
    pub async fn read(client: &mut Client, version: Version) -> io::Result<Self> {
        let (mut messages, mut hello_answered) = (Vec::new(), false);
        if version.has_logon() {
            messages = read(client).await?.hello().map_err(invalid_data)?.encode();
            // A client that waits for the answer to HELLO gets one from the proxy.
            // Otherwise the backend answers, which tells the client more.
            if timeout(LOGON_WAIT, client.peek(Message::MAX_LEN, Message::parse)).await.is_err() {
                send(client, &Message::hello_success().encode()).await?;
                hello_answered = true;
            }
        }
        let login = bolt::Login::new(read(client).await?, version).map_err(invalid_data)?;
        let (name, key) = parse_login(login.user());
        messages.extend(login.with_user(name).encode());
        Ok(Self { key, version, messages, hello_answered })
    }

    /// Agrees with the backend on the client's version and sends the login. The
    /// next bytes from the backend are then the next ones the client expects.
    pub async fn forward<S: Io>(&self, backend: &mut Peek<S>) -> io::Result<()> {
        backend.write_all(&self.version.handshake()).await?;
        let mut answer = [0; 4];
        backend.read_exact(&mut answer).await?;
        if answer != self.version.answer() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, VERSION_MISMATCH));
        }
        backend.write_all(&self.messages).await?;
        // The client must not see a second answer to HELLO. If the backend
        // refuses HELLO, that failure answers the LOGON the client waits for.
        if self.hello_answered && backend.peek(Message::MAX_LEN, Message::parse).await?.0.is_success() {
            read(backend).await?;
        }
        Ok(())
    }
}

pub fn invalid(version: Version, msg: &str) -> Vec<u8> {
    Message::failure(version, "Neo.ClientError.Request.Invalid", msg).encode()
}

pub fn unauthorized(version: Version, msg: &str) -> Vec<u8> {
    Message::failure(version, "Neo.ClientError.Security.Unauthorized", msg).encode()
}

/// An error that drivers may retry.
pub fn unavailable(version: Version, msg: &str) -> Vec<u8> {
    Message::failure(version, "Neo.TransientError.General.DatabaseUnavailable", msg).encode()
}

async fn read<S: Io>(stream: &mut Peek<S>) -> io::Result<Message> {
    stream.read_message(Message::MAX_LEN, Message::parse).await
}

async fn send(client: &mut Client, bytes: &[u8]) -> io::Result<()> {
    client.write_all(bytes).await?;
    // TLS streams may hold data back until flushed.
    client.flush().await
}

fn invalid_data(err: crate::protocol::Invalid) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

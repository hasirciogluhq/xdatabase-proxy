//! MySQL login phase: packets, the server greeting, the client's SSLRequest and
//! HandshakeResponse41, and what a server may answer. Everything after the
//! login is copied without being read.
//!
//! The greeting is sent before the backend is known, so the proxy offers only
//! capabilities that every supported server has or that do not change the
//! format of anything sent after the login.

use super::{Invalid, Parsed, need, take};

const HEADER_LEN: usize = 4;
/// Servers accept no more than `net_buffer_length` (16 KiB) before the login.
const MAX_PAYLOAD: usize = 16 << 10;
/// Capabilities, maximum packet size, character set and 23 reserved bytes.
const RESPONSE_HEAD: usize = 32;
/// utf8mb4_general_ci, which every server and client knows.
const CHARSET: u8 = 45;
const AUTOCOMMIT: u16 = 2;
const NONCE_LEN: usize = 20;

pub const NATIVE: &[u8] = b"mysql_native_password";
pub const CACHING_SHA2: &[u8] = b"caching_sha2_password";
const SHA256: &[u8] = b"sha256_password";
const ED25519: &[u8] = b"client_ed25519";
const PARSEC: &[u8] = b"parsec";

/// Capability flags.
mod cap {
    pub const LONG_PASSWORD: u32 = 1;
    pub const FOUND_ROWS: u32 = 1 << 1;
    pub const LONG_FLAG: u32 = 1 << 2;
    pub const CONNECT_WITH_DB: u32 = 1 << 3;
    pub const LOCAL_FILES: u32 = 1 << 7;
    pub const IGNORE_SPACE: u32 = 1 << 8;
    pub const PROTOCOL_41: u32 = 1 << 9;
    pub const INTERACTIVE: u32 = 1 << 10;
    pub const SSL: u32 = 1 << 11;
    pub const TRANSACTIONS: u32 = 1 << 13;
    pub const SECURE_CONNECTION: u32 = 1 << 15;
    pub const MULTI_STATEMENTS: u32 = 1 << 16;
    pub const MULTI_RESULTS: u32 = 1 << 17;
    pub const PS_MULTI_RESULTS: u32 = 1 << 18;
    pub const PLUGIN_AUTH: u32 = 1 << 19;
    pub const CONNECT_ATTRS: u32 = 1 << 20;
    pub const PLUGIN_AUTH_LENENC: u32 = 1 << 21;
    pub const EXPIRED_PASSWORDS: u32 = 1 << 22;
}

/// Without these a login cannot be handed over, so both sides must have them.
const REQUIRED: u32 = cap::PROTOCOL_41 | cap::SECURE_CONNECTION | cap::PLUGIN_AUTH;

/// What the proxy offers. Left out because they change the format of later
/// packets and some supported server lacks them: COMPRESS, SESSION_TRACK,
/// DEPRECATE_EOF, OPTIONAL_RESULTSET_METADATA, ZSTD, QUERY_ATTRIBUTES and the
/// MariaDB extensions. LONG_PASSWORD tells MariaDB clients not to look for the latter.
const OFFERED: u32 = REQUIRED
    | cap::LONG_PASSWORD
    | cap::FOUND_ROWS
    | cap::LONG_FLAG
    | cap::CONNECT_WITH_DB
    | cap::LOCAL_FILES
    | cap::IGNORE_SPACE
    | cap::INTERACTIVE
    | cap::TRANSACTIONS
    | cap::MULTI_STATEMENTS
    | cap::MULTI_RESULTS
    | cap::PS_MULTI_RESULTS
    | cap::CONNECT_ATTRS
    | cap::PLUGIN_AUTH_LENENC
    | cap::EXPIRED_PASSWORDS;

/// How the proxy introduces itself. Drivers choose queries by the version and
/// old ones refuse a default plugin they do not know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flavor {
    pub version: &'static str,
    pub plugin: &'static [u8],
}

pub const MYSQL: Flavor = Flavor { version: "8.4.0-xdatabase-proxy", plugin: CACHING_SHA2 };
/// MariaDB servers up to 10.11 put 5.5.5- in front; clients remove it.
pub const MARIADB: Flavor = Flavor { version: "5.5.5-10.6.0-MariaDB-xdatabase-proxy", plugin: NATIVE };
pub const TIDB: Flavor = Flavor { version: "8.0.11-TiDB-xdatabase-proxy", plugin: NATIVE };

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub seq: u8,
    pub payload: Vec<u8>,
}

impl Packet {
    pub const MAX_LEN: usize = HEADER_LEN + MAX_PAYLOAD;

    /// Parses the packet at the start of `input` and returns its length.
    pub fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        let mut rest = input;
        let (seq, payload) = need!(frame(&mut rest));
        Ok(Some((Self { seq, payload: payload.to_vec() }, input.len() - rest.len())))
    }

    pub fn encode(seq: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u32).to_le_bytes()[..3].to_vec();
        out.push(seq);
        out.extend_from_slice(payload);
        out
    }
}

fn frame<'a>(input: &mut &'a [u8]) -> Parsed<(u8, &'a [u8])> {
    let Some((&[a, b, c, seq], mut rest)) = input.split_first_chunk::<HEADER_LEN>() else {
        return Ok(None);
    };
    let len = u32::from_le_bytes([a, b, c, 0]) as usize;
    if len > MAX_PAYLOAD {
        return Err(Invalid("packet too long for a login"));
    }
    let payload = need!(take(&mut rest, len));
    *input = rest;
    Ok(Some((seq, payload)))
}

/// The first packet of a connection, sent by the proxy in place of a server.
///
/// The connection id is 0 because the real one is not known yet: a client that
/// cancels a query with `KILL QUERY <id>` must not hit somebody else's.
pub fn greeting(flavor: Flavor, random: [u8; NONCE_LEN], tls: bool) -> Vec<u8> {
    // Like servers do: 7 bit, neither NUL nor '$'.
    let nonce = random.map(|b| match b & 0x7f {
        b @ (0 | b'$') => b + 1,
        b => b,
    });
    let [low @ .., c, d] = (OFFERED | if tls { cap::SSL } else { 0 }).to_le_bytes();
    let mut out = vec![10];
    out.extend_from_slice(flavor.version.as_bytes());
    out.extend_from_slice(&[0; 5]);
    out.extend_from_slice(&nonce[..8]);
    out.push(0);
    out.extend_from_slice(&low);
    out.push(CHARSET);
    out.extend_from_slice(&AUTOCOMMIT.to_le_bytes());
    out.extend_from_slice(&[c, d, NONCE_LEN as u8 + 1]);
    out.extend_from_slice(&[0; 10]);
    out.extend_from_slice(&nonce[8..]);
    out.push(0);
    out.extend_from_slice(flavor.plugin);
    out.push(0);
    out
}

/// The capabilities in the greeting of a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Server(u32);

impl Server {
    pub fn parse(greeting: &[u8]) -> Result<Self, Invalid> {
        let short = Invalid("malformed server greeting");
        let Some((10, mut rest)) = greeting.split_first() else {
            return Err(Invalid("unsupported server protocol version"));
        };
        c_string(&mut rest)?;
        // Connection id, first part of the nonce, filler.
        let rest = rest.get(4 + 8 + 1..).ok_or(short)?;
        let &[a, b, _, _, _, c, d, ..] = rest else {
            return Err(short);
        };
        let server = Self(u32::from_le_bytes([a, b, c, d]));
        if server.0 & REQUIRED != REQUIRED {
            return Err(Invalid("server too old: no pluggable authentication"));
        }
        Ok(server)
    }

    pub fn offers_tls(self) -> bool {
        self.0 & cap::SSL != 0
    }
}

/// What a client may send after the greeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hello {
    Ssl,
    Login(Login),
}

/// HandshakeResponse41 without the password proof and its plugin name: they
/// belong to the nonce of the proxy and are useless to the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    /// Only flags the proxy has offered.
    capabilities: u32,
    max_packet: u32,
    charset: u8,
    pub user: Vec<u8>,
    database: Vec<u8>,
    /// Connection attributes as sent, without the length in front.
    attributes: Vec<u8>,
}

impl Hello {
    pub fn parse(payload: &[u8]) -> Result<Self, Invalid> {
        let old = Invalid("client too old: protocol 4.1 with pluggable authentication is needed");
        if payload.first_chunk().is_some_and(|&low| u32::from(u16::from_le_bytes(low)) & cap::PROTOCOL_41 == 0) {
            return Err(old);
        }
        let Some((head, mut rest)) = payload.split_first_chunk::<RESPONSE_HEAD>() else {
            return Err(Invalid("malformed login"));
        };
        let &[c0, c1, c2, c3, m0, m1, m2, m3, charset, ..] = head;
        let flags = u32::from_le_bytes([c0, c1, c2, c3]);
        if rest.is_empty() && flags & cap::SSL != 0 {
            return Ok(Self::Ssl);
        }
        let capabilities = flags & OFFERED;
        if capabilities & REQUIRED != REQUIRED {
            return Err(old);
        }
        let user = c_string(&mut rest)?;
        // The proof.
        if capabilities & cap::PLUGIN_AUTH_LENENC != 0 {
            lenenc_string(&mut rest)?;
        } else {
            let (&len, tail) = rest.split_first().ok_or(Invalid("malformed login"))?;
            rest = tail.get(len.into()..).ok_or(Invalid("malformed login"))?;
        }
        let database = if capabilities & cap::CONNECT_WITH_DB != 0 { c_string(&mut rest)? } else { b"" };
        // Servers accept a login that ends before the plugin name or the attributes.
        if !rest.is_empty() {
            c_string(&mut rest)?;
        }
        let attributes =
            if capabilities & cap::CONNECT_ATTRS != 0 && !rest.is_empty() { lenenc_string(&mut rest)? } else { b"" };
        if !rest.is_empty() {
            return Err(Invalid("malformed login"));
        }
        Ok(Self::Login(Login {
            capabilities,
            max_packet: u32::from_le_bytes([m0, m1, m2, m3]),
            charset,
            user: user.to_vec(),
            database: database.to_vec(),
            attributes: attributes.to_vec(),
        }))
    }
}

impl Login {
    /// The backend gets what the client was granted, minus what the backend
    /// does not have. None of the optional flags changes a later packet, so
    /// client and server cannot misunderstand each other.
    fn head(&self, server: Server, tls: bool) -> (u32, Vec<u8>) {
        // LONG_PASSWORD tells MariaDB servers that there are no extended capabilities.
        let flags = self.capabilities & server.0 | cap::LONG_PASSWORD | if tls { cap::SSL } else { 0 };
        let mut out = flags.to_le_bytes().to_vec();
        out.extend_from_slice(&self.max_packet.to_le_bytes());
        out.push(self.charset);
        out.resize(RESPONSE_HEAD, 0);
        (flags, out)
    }

    pub fn encode_ssl_request(&self, server: Server) -> Vec<u8> {
        self.head(server, true).1
    }

    /// The login for the backend. It has no proof and names a plugin that no
    /// server has, so every server answers with an AuthSwitchRequest carrying
    /// its own nonce and the plugin of this user. That matters because clients
    /// accept only one such request per login.
    pub fn encode_as(&self, user: &[u8], server: Server, tls: bool) -> Result<Vec<u8>, Invalid> {
        let (flags, mut out) = self.head(server, tls);
        out.extend_from_slice(user);
        out.extend_from_slice(&[0, 0]); // end of the user, empty proof
        if self.capabilities & cap::CONNECT_WITH_DB != 0 {
            if flags & cap::CONNECT_WITH_DB == 0 {
                return Err(Invalid("server cannot select a database during the login"));
            }
            out.extend_from_slice(&self.database);
            out.push(0);
        }
        out.extend_from_slice(b"xdatabase_proxy\0");
        if flags & cap::CONNECT_ATTRS != 0 {
            put_lenenc(&mut out, self.attributes.len());
            out.extend_from_slice(&self.attributes);
        }
        Ok(out)
    }
}

/// A server packet during the login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Ok,
    Error,
    /// AuthSwitchRequest: the client must start again with this plugin.
    Switch(&'a [u8]),
    /// Data for the current plugin.
    Data(&'a [u8]),
}

impl<'a> Reply<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Self, Invalid> {
        Ok(match payload {
            [] => return Err(Invalid("empty server packet")),
            [0, ..] => Self::Ok,
            [0xff, ..] => Self::Error,
            [0xfe] => return Err(Invalid("the pre-4.1 password format is not supported")),
            [0xfe, rest @ ..] => {
                let mut rest = rest;
                Self::Switch(c_string(&mut rest)?)
            }
            [1, data @ ..] | data => Self::Data(data),
        })
    }
}

/// Whether `plugin` may run over these two connections without the password
/// being readable on one of them.
pub fn allow_plugin(plugin: &[u8], client_tls: bool, backend_tls: bool) -> Result<(), Invalid> {
    match plugin {
        // The answer is a proof. The full exchange of caching_sha2 is checked by `allow_data`.
        NATIVE | CACHING_SHA2 | ED25519 | PARSEC => Ok(()),
        // The client encrypts the password itself without TLS, and sends it as is with TLS.
        SHA256 if client_tls == backend_tls => Ok(()),
        // mysql_clear_password, dialog (PAM) and everything unknown.
        _ if client_tls && backend_tls => Ok(()),
        _ if client_tls => Err(Invalid("this user's authentication plugin needs a server with TLS")),
        _ => Err(Invalid("this user's authentication plugin needs TLS")),
    }
}

/// What to do after the server has sent `data` for `plugin`: true if the
/// client answers, false if the server goes on.
pub fn allow_data(plugin: &[u8], data: &[u8], client_tls: bool, backend_tls: bool) -> Result<bool, Invalid> {
    match (plugin, data) {
        // The proof was found in the server's cache; OK follows.
        (CACHING_SHA2, [3]) => Ok(false),
        // The server wants the password itself. A client with TLS sends it as is.
        (CACHING_SHA2, _) if client_tls && !backend_tls => {
            Err(Invalid("the server needs the full password but has no TLS"))
        }
        _ => Ok(true),
    }
}

/// Whether the size of an answer is right for the plugin. MariaDB counts a
/// wrong size as a broken connection, and too many of these block the proxy's
/// address (max_connect_errors), so they must not reach it.
pub fn allow_answer(plugin: &[u8], answer: &[u8]) -> Result<(), Invalid> {
    match (plugin, answer.len()) {
        (NATIVE, 0 | 20) | (ED25519, 64) => Ok(()),
        (NATIVE | ED25519, _) => Err(Invalid("malformed password proof")),
        _ => Ok(()),
    }
}

/// An answer that every server refuses as a wrong password. Never empty: that
/// would log in a user without a password.
pub fn wrong_answer(plugin: &[u8]) -> &'static [u8] {
    match plugin {
        NATIVE => &[0; 20],
        ED25519 => &[0; 64],
        _ => &[0; 32],
    }
}

/// An ERR packet: ER_HANDSHAKE_ERROR with SQLSTATE 08S01 (communication link failure).
pub fn error_packet(msg: &str) -> Vec<u8> {
    let mut out = vec![0xff];
    out.extend_from_slice(&1043u16.to_le_bytes());
    out.extend_from_slice(b"#08S01");
    out.extend_from_slice(msg.as_bytes());
    out
}

fn c_string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Invalid> {
    let end = input.iter().position(|&b| b == 0).ok_or(Invalid("unterminated string"))?;
    let s = &input[..end];
    *input = &input[end + 1..];
    Ok(s)
}

/// A string with a length-encoded length. The packet is complete, so a length
/// beyond its end is an error.
fn lenenc_string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Invalid> {
    let bad = Invalid("invalid length in login");
    let (&first, rest) = input.split_first().ok_or(bad)?;
    let (len, rest) = match first {
        0..=0xfa => (first.into(), rest),
        // Longer lengths cannot fit into a login packet.
        0xfc => {
            let (len, rest) = rest.split_first_chunk().ok_or(bad)?;
            (u16::from_le_bytes(*len).into(), rest)
        }
        _ => return Err(bad),
    };
    let (s, rest) = rest.split_at_checked(len).ok_or(bad)?;
    *input = rest;
    Ok(s)
}

fn put_lenenc(out: &mut Vec<u8>, len: usize) {
    match len {
        0..=0xfa => out.push(len as u8),
        // At most MAX_PAYLOAD.
        _ => {
            out.push(0xfc);
            out.extend_from_slice(&(len as u16).to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use proptest_derive::Arbitrary;

    use super::*;

    /// The first login of mysql 8.4 to a server that offers what the proxy offers (attributes shortened).
    const CAPTURED: &[u8] = b"\x8d\xa2\x7f\x00\x00\x00\x00\x01\xff\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\
        root.db1\0\x03abcapp\0caching_sha2_password\0\x0c\x03_os\x07Linux64";
    /// Everything a real server may offer, with and without its MariaDB sign.
    const FULL: Server = Server(!0);

    fn login(payload: &[u8]) -> Login {
        match Hello::parse(payload) {
            Ok(Hello::Login(login)) => login,
            other => panic!("{other:?}"),
        }
    }

    /// `head` with these flags, then `tail`.
    fn response(flags: u32, tail: &[u8]) -> Vec<u8> {
        [&flags.to_le_bytes()[..], &[0, 0, 0, 1, 45], &[0; 23], tail].concat()
    }

    #[test]
    fn captured_login() {
        let l = login(CAPTURED);
        assert_eq!(
            (&l.user[..], &l.database[..], &l.attributes[..]),
            (&b"root.db1"[..], &b"app"[..], &b"\x03_os\x07Linux64"[..])
        );
        let out = l.encode_as(b"root", FULL, false).unwrap();
        assert_eq!(&out[RESPONSE_HEAD..], b"root\0\0app\0xdatabase_proxy\0\x0c\x03_os\x07Linux64");
        assert_eq!(login(&out), Login { user: b"root".to_vec(), ..l });
    }

    #[test]
    fn ssl_request() {
        let wire = response(OFFERED | cap::SSL, b"");
        assert_eq!(Hello::parse(&wire), Ok(Hello::Ssl));
        assert!(Hello::parse(&response(OFFERED, b"")).is_err(), "a login without a user");
        let ssl = login(CAPTURED).encode_ssl_request(FULL);
        assert_eq!((ssl.len(), Hello::parse(&ssl)), (RESPONSE_HEAD, Ok(Hello::Ssl)));
    }

    /// The reason for the choice of OFFERED: no flag that changes later packets.
    #[test]
    fn nothing_that_changes_the_format_is_offered() {
        for (name, flag) in [
            ("COMPRESS", 1 << 5),
            ("SESSION_TRACK", 1 << 23),
            ("DEPRECATE_EOF", 1 << 24),
            ("OPTIONAL_RESULTSET_METADATA", 1 << 25),
            ("ZSTD", 1 << 26),
            ("QUERY_ATTRIBUTES", 1 << 27),
            ("MULTI_FACTOR_AUTHENTICATION", 1 << 28),
        ] {
            assert_eq!(OFFERED & flag, 0, "{name}");
            // Not even when the client claims it was offered.
            let mut wire = CAPTURED.to_vec();
            wire[..4].copy_from_slice(&(OFFERED | flag).to_le_bytes());
            let sent = login(&wire).encode_as(b"root", FULL, false).unwrap();
            assert_eq!(u32::from_le_bytes(sent[..4].try_into().unwrap()) & flag, 0, "{name}");
        }
    }

    #[test]
    fn server_capabilities_are_respected() {
        let l = login(CAPTURED);
        let without = |flag: u32| l.encode_as(b"root", Server(!flag), false);
        assert!(!without(cap::CONNECT_ATTRS).unwrap().ends_with(b"Linux64"));
        assert!(without(cap::CONNECT_WITH_DB).is_err(), "the database would be ignored silently");
        // MariaDB shows by the missing first flag that it has more capabilities; the client must not look for them.
        assert_eq!(without(cap::LONG_PASSWORD).unwrap()[0] & 1, 1);
        assert_eq!(&without(0).unwrap()[9..RESPONSE_HEAD], [0; 23]);
    }

    #[test]
    fn greeting_is_understood() {
        for (flavor, tls) in [(MYSQL, true), (MARIADB, false), (TIDB, true)] {
            let wire = greeting(flavor, *b"\0$\xa4\x80abcdefghijklmnop", tls);
            let server = Server::parse(&wire).unwrap();
            assert_eq!(server, Server(OFFERED | if tls { cap::SSL } else { 0 }));
            assert_eq!(server.offers_tls(), tls);
            let nonce = flavor.version.len() + 2 + 4;
            assert_eq!(&wire[nonce..nonce + 9], b"\x01%%\x01abcd\0");
            assert!(wire.ends_with(&[&b"efghijklmnop\0"[..], flavor.plugin, b"\0"].concat()));
        }
        for bad in [&b""[..], b"\x09", b"\x0a8.4", b"\x0a8.4\0", b"\x0a8.4\0\0\0\0\0abcdefgh\0\xff\xff"] {
            assert!(Server::parse(bad).is_err(), "{bad:?}");
        }
        // MySQL 5.1: no upper capabilities.
        assert!(Server::parse(b"\x0a5.1\0\0\0\0\0abcdefgh\0\xff\xff\x08\x02\0\0\0\0\0").is_err());
    }

    #[test]
    fn bad_logins_are_refused() {
        let f = OFFERED;
        for (name, wire) in [
            ("empty", vec![]),
            ("HandshakeResponse320", b"\x05\xa0\0\0\x01root.db1\0proof".to_vec()),
            ("no plugins", response(f & !cap::PLUGIN_AUTH, b"u.d\0\0")),
            ("no 4.1 proof", response(f & !cap::SECURE_CONNECTION, b"u.d\0\0")),
            ("short head", response(f, b"")[..31].to_vec()),
            ("user not terminated", response(f, b"root.db1")),
            ("no proof", response(f, b"root.db1\0")),
            ("proof beyond the packet", response(f, b"root.db1\0\x14abc")),
            ("proof length NULL", response(f, b"root.db1\0\xfb\0\0")),
            ("proof length 0xfc cut", response(f, b"root.db1\0\xfc\x01")),
            ("proof length 0xfd", response(f, b"root.db1\0\xfd\0\0\0\0")),
            ("proof length 0xfe", response(f, b"root.db1\0\xfe\xff\xff\xff\xff\xff\xff\xff\xff\0")),
            ("one byte proof length", response(f & !cap::PLUGIN_AUTH_LENENC, b"root.db1\0\xffabc")),
            ("database not terminated", response(f, b"root.db1\0\0app")),
            ("plugin not terminated", response(f, b"root.db1\0\0\0plugin")),
            ("attributes beyond the packet", response(f, b"root.db1\0\0\0p\0\x05abc")),
            ("bytes after the attributes", response(f, b"root.db1\0\0\0p\0\x01ab")),
            ("NUL in the user", response(f, b"root\0.db1\0\0\0p\0\0")),
        ] {
            assert!(Hello::parse(&wire).is_err(), "{name}");
        }
        assert!(Packet::parse(b"\xff\xff\xff\x01").is_err());
        assert!(Packet::parse(b"\x01\x40\0\x01").is_err());
        assert_eq!(Packet::parse(b"\0\x40\0\x01"), Ok(None));
    }

    #[test]
    fn replies() {
        for (wire, want) in [
            (&b"\0\0\0\x02\0\0\0"[..], Reply::Ok),
            (b"\xff\x15\x04#28000no", Reply::Error),
            (b"\xfemysql_native_password\0nonce\0", Reply::Switch(NATIVE)),
            (b"\x01\x04", Reply::Data(b"\x04")),
            (b"\x04Password: ", Reply::Data(b"\x04Password: ")), // MariaDB dialog plugin
        ] {
            assert_eq!(Reply::parse(wire), Ok(want));
        }
        for bad in [&b""[..], b"\xfe", b"\xfeplugin"] {
            assert!(Reply::parse(bad).is_err());
        }
    }

    #[test]
    fn passwords_are_never_sent_in_clear() {
        for (plugin, plain, client_only, both) in [
            (NATIVE, true, true, true),
            (CACHING_SHA2, true, true, true),
            (ED25519, true, true, true),
            (PARSEC, true, true, true),
            (SHA256, true, false, true),
            (b"mysql_clear_password", false, false, true),
            (b"dialog", false, false, true),
            (b"", false, false, true),
        ] {
            let allowed = |c, b| allow_plugin(plugin, c, b).is_ok();
            assert_eq!((allowed(false, false), allowed(true, false), allowed(true, true)), (plain, client_only, both));
        }
        // caching_sha2: 3 is "found in the cache", 4 asks for the password.
        assert_eq!(allow_data(CACHING_SHA2, &[3], true, false), Ok(false));
        assert!(allow_data(CACHING_SHA2, &[4], true, false).is_err());
        assert!(allow_data(CACHING_SHA2, b"", true, false).is_err());
        assert_eq!(allow_data(CACHING_SHA2, &[4], true, true), Ok(true));
        assert_eq!(allow_data(CACHING_SHA2, &[4], false, false), Ok(true));
    }

    #[test]
    fn proof_sizes() {
        for (plugin, len, ok) in
            [(NATIVE, 0, true), (NATIVE, 20, true), (NATIVE, 1, false), (ED25519, 64, true), (ED25519, 0, false)]
        {
            assert_eq!(allow_answer(plugin, &vec![0; len]).is_ok(), ok, "{len}");
        }
        for plugin in [NATIVE, ED25519, CACHING_SHA2, b"dialog"] {
            assert!(!wrong_answer(plugin).is_empty() && allow_answer(plugin, wrong_answer(plugin)).is_ok());
        }
    }

    #[test]
    fn error_format() {
        assert_eq!(error_packet("no"), b"\xff\x13\x04#08S01no");
    }

    #[derive(Debug, Arbitrary)]
    struct Client {
        flags: u32,
        max_packet: u32,
        charset: u8,
        #[proptest(regex = "[^\0]{0,40}")]
        user: String,
        proof: [u8; 20],
        #[proptest(regex = "[^\0]{0,20}")]
        database: String,
        #[proptest(regex = "[a-z_0-9]{0,30}")]
        plugin: String,
        #[proptest(strategy = "proptest::collection::vec(proptest::num::u8::ANY, 0..600)")]
        attributes: Vec<u8>,
    }

    impl Client {
        fn encode(&self) -> Vec<u8> {
            let flags = self.flags | REQUIRED;
            let mut out = [flags.to_le_bytes(), self.max_packet.to_le_bytes()].concat();
            out.push(self.charset);
            out.resize(RESPONSE_HEAD, 0);
            out.extend([self.user.as_bytes(), b"\0\x14", &self.proof].concat());
            if flags & cap::CONNECT_WITH_DB != 0 {
                out.extend([self.database.as_bytes(), b"\0"].concat());
            }
            out.extend([self.plugin.as_bytes(), b"\0"].concat());
            if flags & cap::CONNECT_ATTRS != 0 {
                put_lenenc(&mut out, self.attributes.len());
                out.extend(&self.attributes);
            }
            out
        }
    }

    proptest! {
        #[test]
        fn round_trips(c: Client, server: u32, tls: bool, name in "[^\0]{0,20}") {
            let l = login(&c.encode());
            prop_assert_eq!(&l.user, c.user.as_bytes());
            prop_assert_eq!(l.capabilities, (c.flags | REQUIRED) & OFFERED);

            let server = Server(server | REQUIRED | cap::CONNECT_WITH_DB);
            let sent = l.encode_as(name.as_bytes(), server, tls).unwrap();
            let flags = u32::from_le_bytes(sent[..4].try_into().unwrap());
            prop_assert_eq!(flags & !(server.0 | cap::LONG_PASSWORD | cap::SSL), 0, "more than the server has");
            prop_assert_eq!(flags & !(c.flags | REQUIRED | cap::LONG_PASSWORD | cap::SSL), 0, "more than the client has");
            prop_assert_eq!(flags & cap::SSL != 0, tls);
            let got = login(&sent);
            prop_assert_eq!(got.user, name.as_bytes());
            prop_assert_eq!((got.max_packet, got.charset), (c.max_packet, c.charset));
            prop_assert_eq!(&got.database, &l.database);
            if flags & cap::CONNECT_ATTRS != 0 {
                prop_assert_eq!(&got.attributes, &c.attributes);
            }
            // The proof belongs to the nonce of the proxy.
            prop_assert!(c.proof == [0; 20] || !sent.windows(20).any(|w| w == c.proof));
        }

        /// A login cut anywhere is refused or, after the proof, one without plugin name or attributes.
        #[test]
        fn cut_logins_keep_the_user(c: Client, at: proptest::sample::Index) {
            let wire = c.encode();
            if let Ok(Hello::Login(l)) = Hello::parse(&wire[..at.index(wire.len())]) {
                prop_assert_eq!(l.user, c.user.as_bytes());
            }
        }

        #[test]
        fn packets(seq: u8, payload: Vec<u8>, pipelined: Vec<u8>) {
            let wire = Packet::encode(seq, &payload);
            for cut in 0..wire.len() {
                prop_assert_eq!(Packet::parse(&wire[..cut]), Ok(None));
            }
            let got = Packet::parse(&[&wire[..], &pipelined].concat());
            prop_assert_eq!(got, Ok(Some((Packet { seq, payload }, wire.len()))));
        }

        #[test]
        fn never_panics(input: Vec<u8>, flags: u32) {
            let _ = Packet::parse(&input);
            let _ = Hello::parse(&input);
            let _ = Hello::parse(&response(flags | REQUIRED, &input));
            let _ = Server::parse(&input);
            let _ = Server::parse(&[&[10], &input[..]].concat());
            let _ = Reply::parse(&input);
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever length is announced, framing never panics, never returns more
    /// than the limit and consumes exactly what it returns.
    #[kani::proof]
    fn framing_is_bounded() {
        let buf: [u8; 24] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match frame(&mut input) {
            Ok(Some((seq, payload))) => {
                assert!(seq == buf[3] && payload.len() <= MAX_PAYLOAD);
                assert!(HEADER_LEN + payload.len() + input.len() == len);
            }
            _ => assert!(input.len() == len),
        }
    }

    /// Forged lengths never reach beyond the packet.
    #[kani::proof]
    fn lenenc_string_is_bounded() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match lenenc_string(&mut input) {
            Ok(s) => {
                let prefix = if buf[0] == 0xfc { 3 } else { 1 };
                assert!(prefix + s.len() + input.len() == len);
            }
            Err(_) => assert!(input.len() == len),
        }
    }

    /// Any greeting of a backend is read without a panic.
    #[kani::proof]
    #[kani::unwind(28)]
    fn server_greeting_is_total() {
        let buf: [u8; 26] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        if let Ok(server) = Server::parse(&buf[..len]) {
            assert!(server.0 & REQUIRED == REQUIRED);
        }
    }

    /// No answer of a server can make a client send its password in clear:
    /// the login goes on only with a proof, or with TLS on both sides.
    #[kani::proof]
    #[kani::unwind(24)]
    fn full_password_needs_tls_on_both_sides() {
        let data: [u8; 2] = kani::any();
        let len: usize = kani::any_where(|n| *n <= data.len());
        if allow_data(CACHING_SHA2, &data[..len], true, false).is_ok() {
            assert!(data[..len] == [3]);
        }
        assert!(allow_plugin(b"mysql_clear_password", kani::any(), false).is_err());
        assert!(allow_plugin(b"mysql_clear_password", false, kani::any()).is_err());
    }
}

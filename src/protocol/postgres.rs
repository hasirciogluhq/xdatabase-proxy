//! PostgreSQL startup phase: SSLRequest, GSSENCRequest, CancelRequest and the
//! StartupMessage. Everything after it is copied without being read.

use super::{Invalid, Login, Parsed, need, take};

/// MAX_STARTUP_PACKET_LENGTH in the PostgreSQL source, without the length field.
const MAX_BODY: usize = 10_000;
const PROTOCOL_3_0: u32 = 3 << 16;
const PROTOCOL_3_2: u32 = 3 << 16 | 2;
const CANCEL_REQUEST: u32 = 1234 << 16 | 5678;
const SSL_REQUEST: u32 = 1234 << 16 | 5679;
const GSSENC_REQUEST: u32 = 1234 << 16 | 5680;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Ssl,
    GssEnc,
    Cancel,
    Startup(Startup),
}

impl Request {
    pub const MAX_LEN: usize = MAX_BODY + 4;

    /// Parses the packet at the start of `input` and returns its length.
    pub fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        let mut rest = input;
        let body = need!(body(&mut rest));
        let (code, params) = body.split_first_chunk().ok_or(Invalid("startup packet too short"))?;
        let request = match u32::from_be_bytes(*code) {
            SSL_REQUEST => Self::Ssl,
            GSSENC_REQUEST => Self::GssEnc,
            CANCEL_REQUEST => Self::Cancel,
            version @ (PROTOCOL_3_0 | PROTOCOL_3_2) => Self::Startup(parameters(version, params)?),
            _ => return Err(Invalid("unknown startup message code")),
        };
        Ok(Some((request, input.len() - rest.len())))
    }
}

/// Takes one length-prefixed packet; the length includes itself.
fn body<'a>(input: &mut &'a [u8]) -> Parsed<&'a [u8]> {
    let Some((len, mut rest)) = input.split_first_chunk() else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(*len) as usize;
    if !(8..=MAX_BODY + 4).contains(&len) {
        return Err(Invalid("invalid length of startup packet"));
    }
    let body = need!(take(&mut rest, len - 4));
    *input = rest;
    Ok(Some(body))
}

/// The StartupMessage: parameters in the order the client sent them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Startup {
    version: u32,
    params: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Startup {
    pub fn new<'a>(params: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut startup = Self { version: PROTOCOL_3_0, params: Vec::new() };
        for (k, v) in params {
            startup.set(k.as_bytes(), v.as_bytes());
        }
        startup
    }

    /// The value of a parameter, empty if absent.
    pub fn get(&self, name: &[u8]) -> &[u8] {
        self.params.iter().find(|(k, _)| k == name).map_or(b"", |(_, v)| v)
    }

    pub fn set(&mut self, name: &[u8], value: &[u8]) {
        match self.params.iter_mut().find(|(k, _)| k == name) {
            Some((_, v)) => *v = value.to_vec(),
            None => self.params.push((name.to_vec(), value.to_vec())),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 4];
        out.extend_from_slice(&self.version.to_be_bytes());
        for (k, v) in &self.params {
            for s in [k, v] {
                out.extend_from_slice(s);
                out.push(0);
            }
        }
        out.push(0);
        let len = out.len() as u32;
        out[..4].copy_from_slice(&len.to_be_bytes());
        out
    }
}

/// Reads `name\0value\0 ... \0`. A repeated name keeps its last value, as in
/// PostgreSQL, so the backend never sees a second, unrewritten user.
fn parameters(version: u32, mut input: &[u8]) -> Result<Startup, Invalid> {
    let mut startup = Startup { version, params: Vec::new() };
    while input != [0] {
        let name = c_string(&mut input)?;
        let value = c_string(&mut input)?;
        if name.is_empty() {
            // PostgreSQL stops at an empty name; anything after it is garbage.
            return Err(Invalid("malformed startup message"));
        }
        startup.set(name, value);
    }
    Ok(startup)
}

fn c_string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Invalid> {
    let end = input.iter().position(|&b| b == 0).ok_or(Invalid("malformed startup message"))?;
    let s = &input[..end];
    *input = &input[end + 1..];
    Ok(s)
}

impl Login for Startup {
    const MAX_LEN: usize = Request::MAX_LEN;

    fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        match need!(Request::parse(input)) {
            (Request::Startup(startup), len) => Ok(Some((startup, len))),
            _ => Err(Invalid("not a startup message")),
        }
    }

    fn user(&self) -> &[u8] {
        self.get(b"user")
    }

    /// psql defaults the database to the full `user.deployment` login; such a
    /// database, or none, becomes `postgres`.
    fn encode_as(&self, user: &[u8]) -> Vec<u8> {
        let mut out = self.clone();
        let database = self.get(b"database");
        if database.is_empty() || database == self.user() {
            out.set(b"database", b"postgres");
        }
        out.set(b"user", user);
        out.encode()
    }
}

/// A FATAL ErrorResponse with SQLSTATE 08001 (connection could not be established).
pub fn error_response(msg: &str) -> Vec<u8> {
    let mut out = b"E\0\0\0\0".to_vec();
    for (field, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', "08001"), (b'M', msg)] {
        out.push(field);
        out.extend_from_slice(value.replace('\0', " ").as_bytes());
        out.push(0);
    }
    out.push(0);
    let len = out.len() as u32 - 1;
    out[1..5].copy_from_slice(&len.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, prop_assume, proptest};
    use proptest_derive::Arbitrary;

    use super::*;

    fn startup(wire: &[u8]) -> Startup {
        Startup::parse(wire).unwrap().unwrap().0
    }

    fn packet(body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 4).to_be_bytes()[..], body].concat()
    }

    #[test]
    fn negotiation_requests() {
        for (wire, want) in [
            (b"\0\0\0\x08\x04\xd2\x16\x2f", Request::Ssl),
            (b"\0\0\0\x08\x04\xd2\x16\x30", Request::GssEnc),
            (b"\0\0\0\x08\x04\xd2\x16\x2e", Request::Cancel),
        ] {
            assert_eq!(Request::parse(wire), Ok(Some((want, 8))));
        }
    }

    #[test]
    fn login_and_default_database_are_rewritten() {
        for (database, want) in [("alice.db1", "postgres"), ("", "postgres"), ("app", "app")] {
            let sent = Startup::new([("user", "alice.db1"), ("database", database), ("options", "--cluster=t-1")]);
            let got = startup(&startup(&sent.encode()).encode_as(b"alice"));
            assert_eq!(got, Startup::new([("user", "alice"), ("database", want), ("options", "--cluster=t-1")]));
        }
        let got = startup(&Startup::new([("user", "alice.db1")]).encode_as(b"alice"));
        assert_eq!(got.get(b"database"), b"postgres");
    }

    #[test]
    fn repeated_user_cannot_reach_the_backend() {
        let wire = packet(b"\0\x03\0\0user\0a.db1\0user\0b.db2\0\0");
        let s = startup(&wire);
        assert_eq!(s.user(), b"b.db2");
        assert_eq!(s.encode_as(b"b").windows(4).filter(|w| w == b"user").count(), 1);
    }

    #[test]
    fn protocol_3_2_is_kept() {
        let wire = packet(b"\0\x03\0\x02user\0a.b\0\0");
        assert_eq!(startup(&wire).encode()[4..8], [0, 3, 0, 2]);
    }

    #[test]
    fn rejects_bad_input() {
        for (name, wire) in [
            ("tiny length", b"\0\0\0\x04".to_vec()),
            ("huge length", b"\0\x01\0\0".to_vec()),
            ("negative length", b"\xff\xff\xff\xff".to_vec()),
            ("protocol 2", packet(b"\0\x02\0\0\0")),
            ("no parameters", packet(b"\0\x03\0\0")),
            ("unterminated", packet(b"\0\x03\0\0user\0alice")),
            ("missing final zero", packet(b"\0\x03\0\0user\0alice\0")),
            ("bytes after the terminator", packet(b"\0\x03\0\0user\0a\0\0user\0b\0\0")),
        ] {
            assert!(Request::parse(&wire).is_err(), "{name}");
        }
    }

    #[test]
    fn error_response_format() {
        assert_eq!(error_response("no"), b"E\0\0\0\x1eSFATAL\0VFATAL\0C08001\0Mno\0\0");
    }

    #[derive(Debug, Arbitrary)]
    struct Client {
        #[proptest(regex = "[^\0]{0,20}")]
        user: String,
        #[proptest(regex = "[^\0]{0,20}")]
        database: String,
        #[proptest(regex = "[a-z_]{1,10}")]
        extra: String,
        #[proptest(regex = "[^\0]{0,20}")]
        value: String,
    }

    proptest! {
        #[test]
        fn round_trips(c: Client, pipelined: Vec<u8>) {
            prop_assume!(!["user", "database"].contains(&c.extra.as_str()));
            let sent = Startup::new([("user", &*c.user), (&*c.extra, &*c.value), ("database", &*c.database)]);
            let wire = sent.encode();
            for cut in 0..wire.len() {
                prop_assert_eq!(Startup::parse(&wire[..cut]), Ok(None));
            }
            let (got, len) = Startup::parse(&[&wire[..], &pipelined].concat()).unwrap().unwrap();
            prop_assert_eq!((&got, len), (&sent, wire.len()));

            let forwarded = startup(&got.encode_as(b"plain"));
            prop_assert_eq!(forwarded.user(), b"plain");
            prop_assert_eq!(forwarded.get(c.extra.as_bytes()), c.value.as_bytes());
        }

        #[test]
        fn never_panics(input: Vec<u8>, params: Vec<u8>) {
            for wire in [input, packet(&[&PROTOCOL_3_0.to_be_bytes()[..], &params].concat())] {
                if let Ok(Some((_, len))) = Request::parse(&wire) {
                    prop_assert!(len <= wire.len());
                }
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever length a client announces, framing never panics and never
    /// returns more than the limit.
    #[kani::proof]
    fn framing_is_bounded() {
        let buf: [u8; 24] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match body(&mut input) {
            Ok(Some(b)) => assert!(b.len() >= 4 && b.len() <= MAX_BODY && b.len() + 4 + input.len() == len),
            _ => assert!(input.len() == len),
        }
    }

    /// C strings never contain the terminator and always make progress.
    #[kani::proof]
    #[kani::unwind(10)]
    fn c_string_makes_progress() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match c_string(&mut input) {
            Ok(s) => assert!(s.len() + 1 + input.len() == len && !s.contains(&0)),
            Err(_) => assert!(!buf[..len].contains(&0)),
        }
    }
}

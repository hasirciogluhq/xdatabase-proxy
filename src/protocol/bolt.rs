//! Bolt, the protocol of Neo4j: version negotiation, message framing and the
//! message that carries the login (HELLO up to version 5.0, LOGON since 5.1).
//! Everything after the login is copied without being read.

use std::ops::Range;

use super::{Invalid, Parsed, need, take};

const MAGIC: [u8; 4] = [0x60, 0x60, 0xb0, 0x17];
const PROPOSALS: usize = 4;

const HELLO: u8 = 0x01;
const LOGON: u8 = 0x6a;
const SUCCESS: u8 = 0x70;
const FAILURE: u8 = 0x7f;

/// Drivers nest one level. The limit bounds the recursion.
const MAX_DEPTH: usize = 8;
const TRUNCATED: Invalid = Invalid("malformed Bolt message");

/// A version whose login the proxy knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    major: u8,
    minor: u8,
}

impl Version {
    /// Magic and four proposals.
    pub const HANDSHAKE_LEN: usize = MAGIC.len() + 4 * PROPOSALS;

    const fn known(self) -> bool {
        // There is no 5.5. From 5.9 on versions are only offered in the "manifest"
        // handshake, which clients skip if the answer is a plain version.
        matches!((self.major, self.minor), (4, 0..=4) | (5, 0..=4 | 6..=8))
    }

    /// Reads the client's handshake and picks a version as the server does: the
    /// first proposal that fits, and the highest version in it. None if none fits.
    pub fn choose(input: &[u8]) -> Parsed<(Option<Self>, usize)> {
        // Refuse other protocols (HTTP and WebSocket too) without waiting for more.
        if !input.iter().zip(MAGIC).all(|(a, b)| *a == b) {
            return Err(Invalid("not a Bolt connection"));
        }
        let mut rest = input;
        let proposals = &need!(take(&mut rest, Self::HANDSHAKE_LEN))[MAGIC.len()..];
        let version = proposals.as_chunks().0.iter().find_map(|&p| Self::highest(p));
        Ok(Some((version, Self::HANDSHAKE_LEN)))
    }

    /// The highest known version in `[0, range, minor, major]`: the minor and `range` below it.
    fn highest([_, range, minor, major]: [u8; 4]) -> Option<Self> {
        (minor.saturating_sub(range)..=minor).rev().map(|minor| Self { major, minor }).find(|v| v.known())
    }

    /// The answer that selects this version.
    pub const fn answer(self) -> [u8; 4] {
        [0, 0, self.minor, self.major]
    }

    /// The handshake that proposes only this version.
    pub fn handshake(self) -> [u8; Self::HANDSHAKE_LEN] {
        let mut out = [0; Self::HANDSHAKE_LEN];
        out[..4].copy_from_slice(&MAGIC);
        out[4..8].copy_from_slice(&self.answer());
        out
    }

    /// Whether the login comes in a LOGON message behind HELLO.
    pub const fn has_logon(self) -> bool {
        self.major == 5 && self.minor >= 1
    }

    /// Whether failures carry a GQL status.
    const fn has_gql_status(self) -> bool {
        self.major == 5 && self.minor >= 7
    }
}

/// A message without its framing: a structure of one tag and its fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message(Vec<u8>);

impl Message {
    /// Upper bound for the message with its framing.
    pub const MAX_LEN: usize = 32 << 10;

    /// Joins the chunks of the message at the start of `input`. Empty chunks in
    /// front of it (NOOP, a keep-alive) are skipped.
    pub fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        let len = need!(framed_len(input));
        let mut body = Vec::with_capacity(len);
        let mut rest = &input[..len];
        while let Some(chunk) = chunk(&mut rest) {
            body.extend_from_slice(chunk);
        }
        Ok(Some((Self(body), len)))
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() + 4);
        for chunk in self.0.chunks(u16::MAX.into()) {
            out.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(&[0, 0]);
        out
    }

    pub fn is_success(&self) -> bool {
        self.0.get(1) == Some(&SUCCESS)
    }

    /// Checks for a HELLO whose login follows in LOGON.
    pub fn hello(self) -> Result<Self, Invalid> {
        self.only_map(HELLO, "first message must be HELLO")?;
        Ok(self)
    }

    /// The single map of a message with this tag; nothing may follow it.
    fn only_map(&self, tag: u8, otherwise: &'static str) -> Result<Option<Range<usize>>, Invalid> {
        let mut rest = self.0.strip_prefix(&[0xb1, tag]).ok_or(Invalid(otherwise))?;
        let principal = map_with_principal(&mut rest, self.0.len())?;
        if rest.is_empty() { Ok(principal) } else { Err(TRUNCATED) }
    }

    /// The answer to a HELLO that has to be given before the backend is known.
    pub fn hello_success() -> Self {
        let mut out = vec![0xb1, SUCCESS];
        put_map(&mut out, &[("server", "Neo4j/5.0.0"), ("connection_id", "xdatabase-proxy")]);
        Self(out)
    }

    pub fn failure(version: Version, code: &str, msg: &str) -> Self {
        let mut out = vec![0xb1, FAILURE];
        if version.has_gql_status() {
            let description = "error: connection exception";
            put_map(
                &mut out,
                &[("neo4j_code", code), ("message", msg), ("gql_status", "08000"), ("description", description)],
            );
        } else {
            put_map(&mut out, &[("code", code), ("message", msg)]);
        }
        Self(out)
    }
}

/// The message with the login: HELLO or LOGON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    message: Message,
    /// Where the value of `principal` stands in the message.
    principal: Range<usize>,
}

impl Login {
    pub fn new(message: Message, version: Version) -> Result<Self, Invalid> {
        let principal = if version.has_logon() {
            message.only_map(LOGON, "HELLO must be followed by LOGON")?
        } else {
            message.only_map(HELLO, "first message must be HELLO")?
        };
        let principal = principal.ok_or(Invalid("login without principal"))?;
        Ok(Self { message, principal })
    }

    pub fn user(&self) -> &[u8] {
        let mut value = &self.message.0[self.principal.clone()];
        // `principal` was read as a string before.
        string(&mut value).unwrap_or_default()
    }

    /// The message for the backend with `user` in place of the login; every other byte stays.
    pub fn with_user(&self, user: &[u8]) -> Message {
        let body = &self.message.0;
        let mut out = body[..self.principal.start].to_vec();
        put_string(&mut out, user);
        out.extend_from_slice(&body[self.principal.end..]);
        Message(out)
    }
}

/// Takes the next chunk, None if it is not complete.
fn chunk<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = input.split_first_chunk()?;
    let (chunk, rest) = rest.split_at_checked(u16::from_be_bytes(*len).into())?;
    *input = rest;
    Some(chunk)
}

/// Length of the first message with its framing, up to the empty chunk that ends it.
fn framed_len(input: &[u8]) -> Parsed<usize> {
    let mut rest = input;
    let mut started = false;
    while let Some(chunk) = chunk(&mut rest) {
        if chunk.is_empty() && started {
            return Ok(Some(input.len() - rest.len()));
        }
        started |= !chunk.is_empty();
    }
    Ok(None)
}

/// Reads a map to its end and returns where the value of `principal` stands,
/// given the length of the whole message. That value must be a string and must
/// not be repeated, so proxy and server cannot read different users.
fn map_with_principal(input: &mut &[u8], len: usize) -> Result<Option<Range<usize>>, Invalid> {
    let Item::Map(entries) = item(input)? else {
        return Err(TRUNCATED);
    };
    let mut principal = None;
    for _ in 0..entries {
        if string(input)? != b"principal" {
            skip(input, MAX_DEPTH)?;
            continue;
        }
        let start = len - input.len();
        string(input).map_err(|_| Invalid("principal is not a string"))?;
        if principal.replace(start..len - input.len()).is_some() {
            return Err(Invalid("repeated principal"));
        }
    }
    Ok(principal)
}

/// The start of a PackStream value.
#[derive(Debug, PartialEq, Eq)]
enum Item<'a> {
    String(&'a [u8]),
    List(usize),
    Map(usize),
    /// Null, boolean, number or bytes, read completely.
    Scalar,
}

fn item<'a>(input: &mut &'a [u8]) -> Result<Item<'a>, Invalid> {
    let marker = bytes(input, 1)?[0];
    let small = usize::from(marker & 0x0f);
    Ok(match marker {
        0x00..=0x7f | 0xf0..=0xff | 0xc0 | 0xc2 | 0xc3 => Item::Scalar,
        0x80..=0x8f => Item::String(bytes(input, small)?),
        0x90..=0x9f => Item::List(small),
        0xa0..=0xaf => Item::Map(small),
        0xc1 => scalar(input, 8)?,
        0xc8..=0xcb => scalar(input, 1 << (marker - 0xc8))?,
        0xcc..=0xce => {
            let len = size(input, marker - 0xcc)?;
            scalar(input, len)?
        }
        0xd0..=0xd2 => {
            let len = size(input, marker - 0xd0)?;
            Item::String(bytes(input, len)?)
        }
        0xd4..=0xd6 => Item::List(size(input, marker - 0xd4)?),
        0xd8..=0xda => Item::Map(size(input, marker - 0xd8)?),
        // Structures (dates, nodes) have no place in a login.
        _ => return Err(Invalid("unsupported value in login")),
    })
}

fn bytes<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], Invalid> {
    take(input, n)?.ok_or(TRUNCATED)
}

fn scalar<'a>(input: &mut &'a [u8], n: usize) -> Result<Item<'a>, Invalid> {
    bytes(input, n).map(|_| Item::Scalar)
}

/// A big-endian size of 1, 2 or 4 bytes.
fn size(input: &mut &[u8], log2: u8) -> Result<usize, Invalid> {
    Ok(bytes(input, 1 << log2)?.iter().fold(0, |n, b| n << 8 | usize::from(*b)))
}

fn string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Invalid> {
    match item(input)? {
        Item::String(s) => Ok(s),
        _ => Err(TRUNCATED),
    }
}

/// Skips one value. A forged number of entries ends at the end of the input,
/// because every entry takes at least one byte.
fn skip(input: &mut &[u8], depth: usize) -> Result<(), Invalid> {
    let (entries, is_map) = match item(input)? {
        Item::String(_) | Item::Scalar => return Ok(()),
        Item::List(n) => (n, false),
        Item::Map(n) => (n, true),
    };
    if depth == 0 {
        return Err(Invalid("login nested too deeply"));
    }
    for _ in 0..entries {
        if is_map {
            string(input)?;
        }
        skip(input, depth - 1)?;
    }
    Ok(())
}

/// Writes the shortest form, as drivers do.
fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    match s.len() {
        n @ ..0x10 => out.push(0x80 | n as u8),
        n @ ..0x100 => out.extend_from_slice(&[0xd0, n as u8]),
        n @ ..0x1_0000 => {
            out.push(0xd1);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0xd2);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(s);
}

/// A map of fewer than 16 strings.
fn put_map(out: &mut Vec<u8>, entries: &[(&str, &str)]) {
    out.push(0xa0 | entries.len() as u8);
    for s in entries.iter().flat_map(|(k, v)| [k, v]) {
        put_string(out, s.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use proptest_derive::Arbitrary;

    use super::*;

    const V44: Version = Version { major: 4, minor: 4 };
    const V58: Version = Version { major: 5, minor: 8 };

    /// What cypher-shell 5.26 sends: the manifest marker, 5.8 to 5.0, 4.4 to 4.2, 3.0.
    const DRIVER: &[u8] = b"\x60\x60\xb0\x17\0\0\x01\xff\0\x08\x08\x05\0\x02\x04\x04\0\0\0\x03";

    fn choose(proposals: [[u8; 4]; 4]) -> Option<Version> {
        Version::choose(&[&MAGIC[..], proposals.as_flattened()].concat()).unwrap().unwrap().0
    }

    fn logon(map: &[u8]) -> Message {
        Message([b"\xb1\x6a", map].concat())
    }

    fn user(map: &[u8]) -> Result<Vec<u8>, Invalid> {
        Login::new(logon(map), V58).map(|l| l.user().to_vec())
    }

    #[test]
    fn versions() {
        assert_eq!(Version::choose(DRIVER), Ok(Some((Some(V58), 20))));
        assert_eq!(Version::choose(&DRIVER[..19]), Ok(None));
        assert!(Version::choose(b"GET / HTTP/1.1\r\n").is_err());
        assert!(Version::choose(b"\x60\x60\xb1").is_err());

        let none = [0; 4];
        for (proposals, want) in [
            // The client's order counts, as on the server.
            ([[0, 2, 4, 4], [0, 8, 8, 5], none, none], Some((4, 4))),
            ([[0, 9, 9, 5], none, none, none], Some((5, 8))),
            ([[0, 0, 9, 5], [0, 0, 0, 6], [0, 0, 2, 4], none], Some((4, 2))),
            ([[0, 0, 5, 5], none, none, none], None),
            ([[0, 1, 5, 5], none, none, none], Some((5, 4))),
            ([[0, 255, 255, 5], none, none, none], Some((5, 8))),
            ([[0, 0, 0, 3], [0, 0, 1, 255], none, none], None),
            ([none; 4], None),
        ] {
            assert_eq!(choose(proposals).map(|v| (v.major, v.minor)), want, "{proposals:?}");
        }
        assert_eq!(V58.answer(), [0, 0, 8, 5]);
        assert_eq!(V44.handshake()[..], [&MAGIC[..], &[0, 0, 4, 4], &[0; 12]].concat());
        assert!(V58.has_logon() && !V44.has_logon() && !Version { major: 5, minor: 0 }.has_logon());
    }

    #[test]
    fn framing() {
        let message = Message(b"\xb1\x70\xa0".into());
        assert_eq!(message.encode(), b"\0\x03\xb1\x70\xa0\0\0");
        // NOOPs in front and split chunks, with something behind.
        let wire = b"\0\0\0\0\0\x01\xb1\0\x02\x70\xa0\0\0\0\x05";
        assert_eq!(Message::parse(wire), Ok(Some((message, 13))));
        for incomplete in [&b""[..], b"\0", b"\0\0", b"\0\0\0\0", b"\0\x01\xb1", b"\0\x01\xb1\0", b"\xff\xff\xb1"] {
            assert_eq!(Message::parse(incomplete), Ok(None), "{incomplete:?}");
        }
    }

    #[test]
    fn only_the_user_is_replaced() {
        let map = b"\xa3\x86scheme\x85basic\x89principal\x8ealice.db1.pool\x8bcredentials\x82pw";
        let login = Login::new(logon(map), V58).unwrap();
        assert_eq!(login.user(), b"alice.db1.pool");
        let want = b"\xa3\x86scheme\x85basic\x89principal\x85alice\x8bcredentials\x82pw";
        assert_eq!(login.with_user(b"alice"), logon(want));
    }

    #[test]
    fn every_size_of_a_string_is_understood() {
        for map in [
            &b"\xa1\x89principal\x81a"[..],
            b"\xd8\x01\xd0\x09principal\xd0\x01a",
            b"\xd9\0\x01\xd1\0\x09principal\xd1\0\x01a",
            b"\xda\0\0\0\x01\xd2\0\0\0\x09principal\xd2\0\0\0\x01a",
        ] {
            assert_eq!(user(map).unwrap(), b"a", "{map:?}");
        }
        for len in [0, 15, 16, 255, 256, 65535, 65536] {
            let mut out = Vec::new();
            put_string(&mut out, &vec![b'x'; len]);
            assert_eq!(string(&mut &out[..]).unwrap().len(), len);
        }
    }

    #[test]
    fn other_values_are_skipped() {
        let map = b"\xa8\x81a\xc0\x81b\xc3\x81c\xc9\x01\x02\x81d\xc1\0\0\0\0\0\0\0\0\x81e\xcc\x02xy\
            \x81f\x92\xa1\x81k\x90\xf0\x81g\xcb\0\0\0\0\0\0\0\0\x89principal\x81u";
        assert_eq!(user(map).unwrap(), b"u");
    }

    #[test]
    fn rejects_bad_logins() {
        let nested = |depth: usize| [&b"\xa2\x81x"[..], &vec![0x91; depth], b"\x90\x89principal\x81u"].concat();
        assert!(user(&nested(MAX_DEPTH - 1)).is_ok());
        for (name, map) in [
            ("no principal", &b"\xa1\x86scheme\x84none"[..]),
            ("repeated principal", b"\xa2\x89principal\x81a\x89principal\x81b"),
            ("repeated principal, other size", b"\xa2\x89principal\x81a\xd0\x09principal\x81b"),
            ("principal is null", b"\xa1\x89principal\xc0"),
            ("principal is a list", b"\xa1\x89principal\x91\x81a"),
            ("principal is bytes", b"\xa1\x89principal\xcc\x01a"),
            ("key is a number", b"\xa2\x01\x01\x89principal\x81a"),
            ("structure", b"\xa2\x81x\xb1\x01\x01\x89principal\x81a"),
            ("bytes behind the map", b"\xa1\x89principal\x81a\x01"),
            ("not a map", b"\x91\x81a"),
            ("too few entries", b"\xa2\x89principal\x81a"),
            ("forged list", b"\xa2\x89principal\x81a\x81x\xd6\xff\xff\xff\xff"),
            ("forged map", b"\xda\xff\xff\xff\xff\x89principal\x81a"),
            ("forged string", b"\xa1\x89principal\xd2\xff\xff\xff\xffa"),
            ("too deep", &nested(MAX_DEPTH)),
            ("far too deep", &nested(30_000)),
            ("undefined marker", b"\xa2\x81x\xc7\x89principal\x81a"),
            ("empty", b""),
        ] {
            assert!(user(map).is_err(), "{name}");
        }
    }

    #[test]
    fn the_login_message_depends_on_the_version() {
        let map = &b"\xa1\x89principal\x81a"[..];
        let hello = Message([b"\xb1\x01", map].concat());
        assert!(Login::new(hello.clone(), V44).is_ok() && Login::new(hello.clone(), V58).is_err());
        assert!(Login::new(logon(map), V58).is_ok() && Login::new(logon(map), V44).is_err());
        assert!(hello.hello().is_ok() && logon(map).hello().is_err());
        // Two fields, or RUN.
        assert!(Login::new(Message([b"\xb2\x01", map, map].concat()), V44).is_err());
        assert!(Message(b"\xb3\x10\x81x\xa0\xa0".into()).hello().is_err());
    }

    #[test]
    fn answers() {
        assert!(Message::hello_success().is_success());
        let old = Message::failure(V44, "C", "no");
        assert_eq!(old.0, b"\xb1\x7f\xa2\x84code\x81C\x87message\x82no");
        assert!(!old.is_success());
        assert!(Message::failure(V58, "C", "no").0.starts_with(b"\xb1\x7f\xa4\x8aneo4j_code\x81C\x87message\x82no"));
    }

    #[derive(Debug, Arbitrary)]
    struct Client {
        #[proptest(regex = ".{0,300}")]
        user: String,
        credentials: String,
        scheme: String,
        logon: bool,
        #[proptest(strategy = "1..70usize")]
        chunk: usize,
        #[proptest(strategy = "0..3usize")]
        noops: usize,
    }

    impl Client {
        fn message(&self) -> Message {
            let mut body = vec![0xb1, if self.logon { LOGON } else { HELLO }];
            let entries = [("scheme", &self.scheme), ("principal", &self.user), ("credentials", &self.credentials)];
            put_map(&mut body, &entries.map(|(k, v)| (k, v.as_str())));
            Message(body)
        }
    }

    proptest! {
        #[test]
        fn round_trips(c: Client, pipelined: Vec<u8>) {
            let message = c.message();
            let mut wire = vec![0; 2 * c.noops];
            for chunk in message.0.chunks(c.chunk) {
                wire.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
                wire.extend_from_slice(chunk);
            }
            wire.extend_from_slice(&[0, 0]);
            for cut in 0..wire.len() {
                prop_assert_eq!(Message::parse(&wire[..cut]), Ok(None));
            }
            let (got, len) = Message::parse(&[&wire[..], &pipelined].concat()).unwrap().unwrap();
            prop_assert_eq!((&got, len), (&message, wire.len()));
            prop_assert_eq!(Message::parse(&got.encode()), Ok(Some((got.clone(), got.encode().len()))));

            let login = Login::new(got, if c.logon { V58 } else { V44 }).unwrap();
            prop_assert_eq!(login.user(), c.user.as_bytes());
            let forwarded = login.with_user(b"plain");
            prop_assert_eq!(forwarded, Client { user: "plain".into(), ..c }.message());
        }

        #[test]
        fn never_panics(input: Vec<u8>) {
            let _ = Version::choose(&input);
            let _ = Version::choose(&[&MAGIC[..], &input].concat());
            if let Ok(Some((_, len))) = Message::parse(&input) {
                prop_assert!(len <= input.len());
            }
            for version in [V44, V58] {
                for message in [Message(input.clone()), logon(&input), Message([b"\xb1\x01\xa4", &input[..]].concat())] {
                    if let Ok(login) = Login::new(message.clone(), version) {
                        let again = Login::new(login.with_user(login.user()), version).unwrap();
                        prop_assert_eq!(again.user(), login.user());
                    }
                }
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever a client offers, only a known version that it offered is chosen.
    #[kani::proof]
    #[kani::unwind(258)]
    fn a_chosen_version_was_offered() {
        let proposal: [u8; 4] = kani::any();
        if let Some(v) = Version::highest(proposal) {
            let [_, range, minor, major] = proposal;
            assert!(v.known() && v.major == major && v.minor <= minor && minor - v.minor <= range);
        }
    }

    /// Framing stays inside the input for every sequence of chunk sizes.
    #[kani::proof]
    #[kani::unwind(6)]
    fn framing_is_bounded() {
        let buf: [u8; 9] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        if let Ok(Some(n)) = framed_len(&buf[..len]) {
            assert!(n >= 5 && n <= len && buf[n - 2] == 0 && buf[n - 1] == 0);
        }
    }

    /// Every marker with every size is read without a panic, and makes progress.
    #[kani::proof]
    #[kani::unwind(6)]
    fn item_is_total() {
        let buf: [u8; 10] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match item(&mut input) {
            Ok(Item::String(s)) => assert!(s.len() < len - input.len()),
            Ok(_) => assert!(input.len() < len),
            Err(_) => assert!(input.len() <= len),
        }
    }

    /// Lists and maps with forged sizes, nested as far as allowed, end at the end of the input.
    #[kani::proof]
    #[kani::unwind(7)]
    fn skip_ends() {
        let buf: [u8; 5] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        if skip(&mut input, 2).is_ok() {
            assert!(input.len() < len);
        }
    }
}

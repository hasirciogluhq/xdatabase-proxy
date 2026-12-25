//! SQL Server (TDS 7.2 to 7.4): packets, the PRELOGIN exchange, the LOGIN7
//! message that carries the user, and the server's answer to it.
//!
//! LOGIN7 is a table of offsets into its own tail. The proxy never patches it:
//! it copies the fields out and builds a new message, so the server cannot
//! read a crafted table differently than the proxy did.

use super::{Invalid, Parsed, need, take};

pub const HEADER_LEN: usize = 8;
pub const RESPONSE: u8 = 0x04;
pub const LOGIN7: u8 = 0x10;
pub const PRELOGIN: u8 = 0x12;
/// Packet size before the login negotiates another one, header included.
pub const PACKET_LEN: usize = 4096;
/// Longest messages accepted. Clients stay below a few KiB.
pub const MAX_PRELOGIN: usize = PACKET_LEN;
pub const MAX_LOGIN: usize = 32 << 10;

/// Answers a login that was refused before a server was asked.
pub const LOGIN_FAILED: i32 = 18456;
/// "Database is not currently available": drivers treat it as temporary.
pub const UNAVAILABLE: i32 = 40613;

const LAST_PACKET: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    /// Whether this packet ends its message.
    pub last: bool,
    /// Bytes that follow the header.
    pub len: usize,
}

impl Header {
    pub fn parse([kind, status, hi, lo, ..]: [u8; HEADER_LEN]) -> Result<Self, Invalid> {
        let last = match status {
            0 => false,
            LAST_PACKET => true,
            _ => return Err(Invalid("unexpected packet status")),
        };
        match usize::from(u16::from_be_bytes([hi, lo])).checked_sub(HEADER_LEN) {
            None | Some(0) => Err(Invalid("empty packet")),
            Some(len) => Ok(Self { kind, last, len }),
        }
    }
}

/// Encodes one message, split into packets.
pub fn packets(kind: u8, message: &[u8]) -> Vec<u8> {
    let chunks = message.chunks(PACKET_LEN - HEADER_LEN);
    let count = chunks.len();
    let mut out = Vec::with_capacity(message.len() + count * HEADER_LEN);
    for (i, chunk) in chunks.enumerate() {
        let len = ((chunk.len() + HEADER_LEN) as u16).to_be_bytes();
        let status = if i + 1 == count { LAST_PACKET } else { 0 };
        out.extend([kind, status, len[0], len[1], 0, 0, (i + 1) as u8, 0]);
        out.extend(chunk);
    }
    out
}

/// How a side wants to use TLS, from its PRELOGIN message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub enum Encryption {
    /// For the login packet only.
    Off,
    On,
    NotSupported,
    Required,
}

/// The PRELOGIN options that matter to the proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct Prelogin {
    pub encryption: Encryption,
    /// Multiple active result sets: the session is framed differently after the login.
    pub mars: bool,
}

impl Prelogin {
    const VERSION: u8 = 0;
    const ENCRYPTION: u8 = 1;
    const INSTANCE: u8 = 2;
    const MARS: u8 = 4;
    const END: u8 = 0xff;

    pub fn parse(message: &[u8]) -> Result<Self, Invalid> {
        let mut prelogin = Self { encryption: Encryption::NotSupported, mars: false };
        let mut options = message;
        while let Some((&token, rest)) = options.split_first() {
            if token == Self::END {
                return Ok(prelogin);
            }
            let Some((&[o0, o1, l0, l1], rest)) = rest.split_first_chunk() else {
                break;
            };
            options = rest;
            if token != Self::ENCRYPTION && token != Self::MARS {
                continue;
            }
            let (at, len) = (u16::from_be_bytes([o0, o1]), u16::from_be_bytes([l0, l1]));
            match (token, slice(message, at.into(), len.into())?) {
                (Self::MARS, [value]) => prelogin.mars = *value == 1,
                (_, [0]) => prelogin.encryption = Encryption::Off,
                (_, [1]) => prelogin.encryption = Encryption::On,
                (_, [2]) => prelogin.encryption = Encryption::NotSupported,
                (_, [3]) => prelogin.encryption = Encryption::Required,
                _ => return Err(Invalid("unsupported PRELOGIN option")),
            }
        }
        Err(Invalid("malformed PRELOGIN"))
    }

    /// The same for both directions. The thread id is left out: clients do not
    /// need it, and a server hangs up unless it is exactly 4 bytes long. The
    /// version (SQL Server 2022) is informative; the real one follows with the login.
    pub fn encode(self) -> Vec<u8> {
        let encryption = self.encryption as u8;
        let options: [(u8, &[u8]); 4] = [
            (Self::VERSION, &[16, 0, 0x10, 0, 0, 0]),
            (Self::ENCRYPTION, &[encryption]),
            (Self::INSTANCE, &[0]),
            (Self::MARS, &[self.mars.into()]),
        ];
        let (mut table, mut values) = (Vec::new(), Vec::<u8>::new());
        for (token, value) in options {
            let at = (options.len() * 5 + 1 + values.len()) as u16;
            table.push(token);
            table.extend(at.to_be_bytes());
            table.extend((value.len() as u16).to_be_bytes());
            values.extend(value);
        }
        table.push(Self::END);
        table.extend(values);
        table
    }
}

/// Fixed part of LOGIN7 (TDS 7.2 and later).
const FIXED: usize = 94;
/// Positions of the (offset, length in UTF-16 units) pairs: host name, user,
/// password, application, server, library, language, database, database file, new password.
const TEXTS: [usize; 10] = [36, 40, 44, 48, 52, 60, 64, 68, 82, 86];
/// Index of the user in `TEXTS`.
const USER: usize = 1;
const EXTENSION: usize = 56;
const SSPI: usize = 78;
const SSPI_LONG: usize = 90;

/// Option flags 2: integrated (Windows) login.
const INTEGRATED: u8 = 0x80;
/// Option flags 3: a feature list is present.
const EXTENDED: u8 = 0x10;
const FEATURE_FEDAUTH: u8 = 2;
const FEATURES_END: u8 = 0xff;

/// A login with user and password. It has no `Debug`: the password is only obfuscated.
pub struct Login<'a> {
    fixed: &'a [u8],
    texts: [&'a [u8]; TEXTS.len()],
    /// The feature list with its terminator, or empty.
    features: &'a [u8],
    pub user: String,
}

impl<'a> Login<'a> {
    pub fn parse(message: &'a [u8]) -> Result<Self, Invalid> {
        let Some(fixed) = message.get(..FIXED) else {
            return Err(Invalid("login too short"));
        };
        if message.len() > MAX_LOGIN {
            return Err(Invalid("login too long"));
        }
        if fixed[..4] != (message.len() as u32).to_le_bytes() {
            return Err(Invalid("wrong login length"));
        }
        if !(0x72..=0x74).contains(&fixed[7]) {
            return Err(Invalid("TDS version is not supported"));
        }
        if fixed[25] & INTEGRATED != 0 || fixed[SSPI + 2..SSPI + 4] != [0; 2] || fixed[SSPI_LONG..] != [0; 4] {
            return Err(Invalid("Windows (integrated) login is not supported, use a SQL Server login"));
        }
        let field = |at: usize, unit| {
            let (offset, len) = (u16_at(fixed, at), u16_at(fixed, at + 2) * unit);
            match len {
                0 => Ok(&[][..]), // some clients leave the offset of an absent field at 0
                _ if offset < FIXED => Err(Invalid("login field inside the fixed part")),
                _ => slice(message, offset, len),
            }
        };
        let mut texts = [&[][..]; TEXTS.len()];
        for (text, at) in texts.iter_mut().zip(TEXTS) {
            *text = field(at, 2)?;
        }
        let features = match (fixed[27] & EXTENDED != 0, field(EXTENSION, 1)?) {
            (true, &[a, b, c, d]) => {
                let list = message.get(u32::from_le_bytes([a, b, c, d]) as usize..);
                feature_list(list.unwrap_or_default())?
            }
            (true, _) => return Err(Invalid("malformed login extension")),
            (false, _) => &[],
        };
        // Overlapping fields would make the message for the server longer than this one.
        if texts.iter().map(|t| t.len()).sum::<usize>() + features.len() > message.len() - FIXED {
            return Err(Invalid("overlapping login fields"));
        }
        let units = texts[USER].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let user = char::decode_utf16(units).collect::<Result<_, _>>();
        Ok(Self { fixed, texts, features, user: user.map_err(|_| Invalid("user name is not valid UTF-16"))? })
    }

    /// The message for the server, with `user` in place of the login.
    pub fn encode_as(&self, user: &str) -> Vec<u8> {
        let user = utf16(user);
        let mut texts = self.texts;
        texts[USER] = &user;
        let mut out = self.fixed.to_vec();
        for (text, at) in texts.into_iter().zip(TEXTS) {
            put_field(&mut out, at, text.len() / 2);
            out.extend(text);
        }
        put_field(&mut out, SSPI, 0);
        put_field(&mut out, EXTENSION, 0);
        if !self.features.is_empty() {
            put_field(&mut out, EXTENSION, 4);
            let at = out.len() as u32 + 4;
            out.extend(at.to_le_bytes());
            out.extend(self.features);
        }
        let len = out.len() as u32;
        out[..4].copy_from_slice(&len.to_le_bytes());
        out
    }
}

/// The feature list at the start of `input`, terminator included.
fn feature_list(input: &[u8]) -> Result<&[u8], Invalid> {
    let mut rest = input;
    loop {
        match skip_feature(&mut rest)? {
            Some(FEATURES_END) => return Ok(&input[..input.len() - rest.len()]),
            Some(FEATURE_FEDAUTH) => {
                return Err(Invalid("Microsoft Entra login is not supported, use a SQL Server login"));
            }
            Some(_) => {}
            None => return Err(Invalid("malformed login features")),
        }
    }
}

/// Skips one entry of a feature list and returns its id.
fn skip_feature(input: &mut &[u8]) -> Parsed<u8> {
    let id = need!(take(input, 1))[0];
    if id != FEATURES_END {
        need!(skip_long(input));
    }
    Ok(Some(id))
}

/// Whether the server's answer to the login tells the client to go on at
/// another address. The client would follow it past the proxy.
pub fn redirects(answer: &[u8]) -> Result<bool, Invalid> {
    let mut rest = answer;
    while !rest.is_empty() {
        match skip_token(&mut rest)? {
            Some(true) => return Ok(true),
            Some(false) => {}
            None => return Err(Invalid("malformed login answer")),
        }
    }
    Ok(false)
}

/// Skips one token and says whether it is a redirect. Unknown tokens are an
/// error, because what follows them cannot be found.
fn skip_token(input: &mut &[u8]) -> Parsed<bool> {
    const ROUTING: u8 = 20;
    match need!(take(input, 1))[0] {
        // ENVCHANGE
        0xe3 => return Ok(Some(need!(skip_short(input)).first() == Some(&ROUTING))),
        // ERROR, INFO, LOGINACK
        0xaa | 0xab | 0xad => drop(need!(skip_short(input))),
        // FEATUREEXTACK
        0xae => while need!(skip_feature(input)) != FEATURES_END {},
        // SESSIONSTATE
        0xe4 => need!(skip_long(input)),
        // DONE
        0xfd => drop(need!(take(input, 12))),
        _ => return Err(Invalid("unknown token in the login answer")),
    }
    Ok(Some(false))
}

/// Takes a value with a 16 bit length in front.
fn skip_short<'a>(input: &mut &'a [u8]) -> Parsed<&'a [u8]> {
    let len = need!(take(input, 2));
    take(input, u16_at(len, 0))
}

/// Skips a value with a 32 bit length in front.
fn skip_long(input: &mut &[u8]) -> Parsed<()> {
    let len = need!(take(input, 4));
    let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]);
    Ok(take(input, len as usize)?.map(drop))
}

/// An error message (ERROR and DONE tokens), as a complete server response.
pub fn error_response(number: i32, msg: &str) -> Vec<u8> {
    let text = utf16(msg);
    let mut error = number.to_le_bytes().to_vec();
    error.extend([1, 14]); // state, severity
    error.extend(((text.len() / 2) as u16).to_le_bytes());
    error.extend(text);
    error.extend([0; 6]); // no server name, no procedure, line 0

    let mut out = vec![0xaa];
    out.extend((error.len() as u16).to_le_bytes());
    out.extend(error);
    out.push(0xfd);
    out.extend([2, 0]); // status: error, final
    out.extend([0; 10]);
    packets(RESPONSE, &out)
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn u16_at(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]).into()
}

fn slice(message: &[u8], at: usize, len: usize) -> Result<&[u8], Invalid> {
    at.checked_add(len).and_then(|end| message.get(at..end)).ok_or(Invalid("field outside the message"))
}

/// Points the field at `at` to the end of `out`.
fn put_field(out: &mut [u8], at: usize, len: usize) {
    let offset = (out.len() as u16).to_le_bytes();
    out[at..at + 2].copy_from_slice(&offset);
    out[at + 2..at + 4].copy_from_slice(&(len as u16).to_le_bytes());
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use proptest_derive::Arbitrary;

    use super::*;

    fn message(texts: [&str; 10], features: &[u8]) -> Vec<u8> {
        let mut fixed = [0; FIXED];
        fixed[4..8].copy_from_slice(&[4, 0, 0, 0x74]);
        fixed[8..12].copy_from_slice(&4096u32.to_le_bytes());
        fixed[72..78].copy_from_slice(b"\x01\x02\x03\x04\x05\x06");
        if !features.is_empty() {
            fixed[27] |= EXTENDED;
        }
        let texts = texts.map(utf16);
        let texts = texts.each_ref().map(|t| &t[..]);
        let user = String::from_utf16_lossy(
            &texts[USER].chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>(),
        );
        Login { fixed: &fixed, texts, features, user: user.clone() }.encode_as(&user)
    }

    fn login(user: &str) -> Vec<u8> {
        message(["host", user, "secret", "app", "server", "lib", "", "db", "", ""], &[4, 1, 0, 0, 0, 1, 0xff])
    }

    fn invalid(message: &[u8]) -> &'static str {
        Login::parse(message).err().expect("accepted").0
    }

    #[test]
    fn user_is_replaced_and_nothing_else() {
        let wire = login("alice.db1.pool");
        let parsed = Login::parse(&wire).unwrap();
        assert_eq!(parsed.user, "alice.db1.pool");
        assert!(parsed.encode_as("alice") == login("alice"));
    }

    #[test]
    fn unsupported_logins_say_why() {
        let set = |at: usize, value: u8| {
            let mut wire = login("a.b");
            wire[at] = value;
            wire
        };
        assert!(invalid(&set(25, INTEGRATED)).contains("Windows"));
        assert!(invalid(&set(SSPI + 2, 1)).contains("Windows"));
        assert!(invalid(&set(SSPI_LONG, 1)).contains("Windows"));
        assert!(invalid(&set(7, 0x71)).contains("version"));
        assert!(invalid(&set(7, 0x08)).contains("version"));
        assert!(invalid(&message([""; 10], &[2, 0, 0, 0, 0, 0xff])).contains("Entra"));
        assert!(invalid(&message([""; 10], &[4, 1, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0xff])).contains("Entra"));
    }

    #[test]
    fn crafted_offsets_are_refused() {
        for (what, at, value) in [
            ("outside", 40, [0xff, 0xff]),
            ("length", 42, [0xff, 0xff]),
            ("header", 40, [0, 0]),
            ("header, last byte", 40, [93, 0]),
            ("extension length", 58, [3, 0]),
            ("extension outside", 56, [0xff, 0xff]),
            ("total length", 0, [0, 0]),
        ] {
            let mut wire = login("alice.db1");
            wire[at..at + 2].copy_from_slice(&value);
            assert!(Login::parse(&wire).is_err(), "{what}");
        }
        // Every field points to the whole tail.
        let mut wire = login("alice.db1");
        let units = ((wire.len() - FIXED) / 2) as u16;
        for at in TEXTS {
            wire[at..at + 2].copy_from_slice(&94u16.to_le_bytes());
            wire[at + 2..at + 4].copy_from_slice(&units.to_le_bytes());
        }
        assert_eq!(invalid(&wire), "overlapping login fields");
        // The feature list has no end.
        let mut wire = login("alice.db1");
        *wire.last_mut().unwrap() = 1;
        assert_eq!(invalid(&wire), "malformed login features");
        assert_eq!(invalid(&[0; FIXED - 1]), "login too short");
    }

    #[test]
    fn user_must_be_valid_utf16() {
        let mut wire = login("\u{e000}.db1");
        let at = u16_at(&wire, 40);
        wire[at..at + 2].copy_from_slice(&0xd800u16.to_le_bytes());
        assert!(invalid(&wire).contains("UTF-16"));
    }

    /// The options of a real server, from a capture of SQL Server 2022.
    #[test]
    fn prelogin_of_a_real_server() {
        let captured = b"\0\0\x1a\0\x06\x01\0\x20\0\x01\x02\0\x21\0\x01\x03\0\x22\0\0\x04\0\x22\0\x01\xff\x10\0\x10\xef\0\0\x01\0\0";
        let prelogin = Prelogin { encryption: Encryption::On, mars: false };
        assert_eq!(Prelogin::parse(captured), Ok(prelogin));
        let ours = b"\0\0\x15\0\x06\x01\0\x1b\0\x01\x02\0\x1c\0\x01\x04\0\x1d\0\x01\xff\x10\0\x10\0\0\0\x01\0\0";
        assert_eq!(prelogin.encode(), ours);
    }

    #[test]
    fn malformed_prelogin() {
        for (what, input) in [
            ("empty", &b""[..]),
            ("no end", b"\x01\0\x05\0\x01"),
            ("cut", b"\x01\0\x05"),
            ("outside", b"\x01\xff\xff\0\x01\xff\0"),
            ("no value", b"\x01\0\x06\0\0\xff\0"),
            ("client certificate", b"\x01\0\x06\0\x01\xff\x81"),
        ] {
            assert!(Prelogin::parse(input).is_err(), "{what}");
        }
        assert_eq!(Prelogin::parse(b"\xff").unwrap().encryption, Encryption::NotSupported);
    }

    #[test]
    fn packet_headers() {
        let parse = |status, len: u16| {
            let [hi, lo] = len.to_be_bytes();
            Header::parse([LOGIN7, status, hi, lo, 0, 0, 1, 0])
        };
        assert_eq!(parse(1, 9), Ok(Header { kind: LOGIN7, last: true, len: 1 }));
        assert_eq!(parse(0, 0xffff), Ok(Header { kind: LOGIN7, last: false, len: 65527 }));
        for (status, len) in [(1, 0), (1, 7), (1, 8), (2, 9), (3, 9), (8, 9), (9, 9)] {
            assert!(parse(status, len).is_err(), "{status} {len}");
        }
    }

    /// The answer of SQL Server 2022 to a login, shortened, and the same with a redirect in it.
    #[test]
    fn redirect_is_found() {
        let info = b"\xab\x03\0abc\xe3\x02\0\x01\x04\xad\x01\0\x01";
        let features = b"\xae\x04\x01\0\0\0\x01\xff\xe4\x01\0\0\0\x09";
        let routing = b"\xe3\x03\0\x14\0\0";
        let done = b"\xfd\0\0\0\0\0\0\0\0\0\0\0\0";
        assert_eq!(redirects(&[&info[..], features, done].concat()), Ok(false));
        assert_eq!(redirects(&[&info[..], routing, features, done].concat()), Ok(true));
        assert!(redirects(&[&info[..], &[0x81]].concat()).is_err());
        assert!(redirects(&done[..5]).is_err());
        let error = error_response(LOGIN_FAILED, "no");
        assert_eq!(redirects(&error[HEADER_LEN..]), Ok(false));
    }

    #[derive(Debug, Arbitrary)]
    struct Fields {
        texts: [String; 10],
        #[proptest(strategy = "proptest::collection::vec((3u8..0xff, proptest::prelude::any::<Vec<u8>>()), 0..4)")]
        features: Vec<(u8, Vec<u8>)>,
    }

    proptest! {
        #[test]
        fn login_round_trips(f: Fields, user: String) {
            let mut features = Vec::new();
            for (id, data) in &f.features {
                features.push(*id);
                features.extend((data.len() as u32).to_le_bytes());
                features.extend(data);
            }
            features.push(FEATURES_END);
            let texts = f.texts.each_ref().map(|t| &t[..]);
            let wire = message(texts, &features);
            let parsed = Login::parse(&wire).unwrap();
            prop_assert_eq!(&parsed.user, &f.texts[USER]);
            let mut want = texts;
            want[USER] = &user;
            prop_assert!(parsed.encode_as(&user) == message(want, &features));
        }

        /// A damaged login is refused, or gives a message that is well formed and not longer.
        #[test]
        fn damaged_logins(at: proptest::sample::Index, bytes: [u8; 4]) {
            let mut wire = login("alice.db1");
            let at = at.index(wire.len() - 4);
            wire[at..at + 4].copy_from_slice(&bytes);
            if let Ok(parsed) = Login::parse(&wire) {
                let again = parsed.encode_as(&parsed.user);
                prop_assert!(again.len() <= wire.len());
                prop_assert_eq!(Login::parse(&again).unwrap().user, parsed.user);
            }
        }

        #[test]
        fn never_panics(input: Vec<u8>) {
            let _ = (Login::parse(&input), Prelogin::parse(&input), redirects(&input));
        }

        #[test]
        fn prelogin_round_trips(p: Prelogin) {
            prop_assert_eq!(Prelogin::parse(&p.encode()), Ok(p));
        }

        #[test]
        fn packets_round_trip(message in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..20_000)) {
            let wire = packets(LOGIN7, &message);
            let (mut rest, mut got) = (&wire[..], Vec::<u8>::new());
            loop {
                let header = Header::parse(*rest.first_chunk().unwrap()).unwrap();
                prop_assert!(header.len + HEADER_LEN <= PACKET_LEN);
                got.extend(&rest[HEADER_LEN..HEADER_LEN + header.len]);
                rest = &rest[HEADER_LEN + header.len..];
                prop_assert_eq!(header.last, rest.is_empty());
                if header.last {
                    break;
                }
            }
            prop_assert!(got == message);
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever the offset table says, a login is refused or its fields are
    /// real parts of the tail, and the message for the server is not longer.
    #[kani::proof]
    #[kani::unwind(12)]
    fn login_fields_stay_inside() {
        const LEN: usize = FIXED + 4;
        let mut message: [u8; LEN] = kani::any();
        message[27] &= !EXTENDED; // the feature list has its own proof
        message[42] = 0; // the user is decoded, which is std code
        message[43] = 0;
        if let Ok(login) = Login::parse(&message) {
            let tail = message[FIXED..].as_ptr_range();
            let mut total = 0;
            for text in login.texts {
                assert!(text.is_empty() || (tail.contains(&text.as_ptr()) && text.len() <= LEN - FIXED));
                total += text.len();
            }
            assert!(total <= LEN - FIXED);
        }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn feature_list_is_total() {
        let buf: [u8; 12] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        if let Ok(list) = feature_list(&buf[..len]) {
            assert!(!list.is_empty() && list.len() <= len && list[list.len() - 1] == FEATURES_END);
            assert!(list[0] != FEATURE_FEDAUTH);
        }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn prelogin_is_total() {
        let buf: [u8; 12] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let _ = Prelogin::parse(&buf[..len]);
    }

    /// Every token is skipped inside the input or refused, so a redirect cannot hide behind a wrong length.
    #[kani::proof]
    #[kani::unwind(16)]
    fn tokens_are_total() {
        let buf: [u8; 14] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        if let Ok(Some(redirect)) = skip_token(&mut input) {
            assert!(input.len() < len);
            assert!(!redirect || (buf[0] == 0xe3 && buf[3] == 20));
        }
    }

    #[kani::proof]
    fn header_is_total() {
        if let Ok(header) = Header::parse(kani::any()) {
            assert!(header.len >= 1 && header.len <= u16::MAX as usize - HEADER_LEN);
        }
    }
}

//! ClickHouse native protocol: the Hello packet carries the database, user and
//! password in the first client message.

use super::{Invalid, Login, Parsed, need, take};

const MAX_STRING: usize = 4096;
const MAX_VARINT: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct Hello {
    client_name: Vec<u8>,
    major: u64,
    minor: u64,
    revision: u64,
    database: Vec<u8>,
    user: Vec<u8>,
    password: Vec<u8>,
}

impl Login for Hello {
    const MAX_LEN: usize = 4 * (MAX_STRING + MAX_VARINT) + 4 * MAX_VARINT;

    fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        let mut rest = input;
        if need!(varint(&mut rest)) != 0 {
            return Err(Invalid("first packet must be a ClickHouse Hello"));
        }
        let hello = Self {
            client_name: need!(string(&mut rest)),
            major: need!(varint(&mut rest)),
            minor: need!(varint(&mut rest)),
            revision: need!(varint(&mut rest)),
            database: need!(string(&mut rest)),
            user: need!(string(&mut rest)),
            password: need!(string(&mut rest)),
        };
        Ok(Some((hello, input.len() - rest.len())))
    }

    fn user(&self) -> &[u8] {
        &self.user
    }

    fn encode_as(&self, user: &[u8]) -> Vec<u8> {
        let mut out = vec![0];
        put_string(&mut out, &self.client_name);
        for v in [self.major, self.minor, self.revision] {
            put_varint(&mut out, v);
        }
        for s in [&self.database, user, &self.password] {
            put_string(&mut out, s);
        }
        out
    }
}

fn string(input: &mut &[u8]) -> Parsed<Vec<u8>> {
    let len = need!(varint(input));
    if len > MAX_STRING as u64 {
        return Err(Invalid("string too long"));
    }
    Ok(Some(need!(take(input, len as usize)).to_vec()))
}

/// LEB128, as in the rest of the ClickHouse protocol.
fn varint(input: &mut &[u8]) -> Parsed<u64> {
    let mut value = 0;
    for i in 0..MAX_VARINT {
        let Some(&b) = input.get(i) else {
            return Ok(None);
        };
        if i == MAX_VARINT - 1 && b > 1 {
            break;
        }
        value |= u64::from(b & 0x7f) << (7 * i);
        if b < 0x80 {
            *input = &input[i + 1..];
            return Ok(Some(value));
        }
    }
    Err(Invalid("number too large"))
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s);
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};

    use super::*;

    fn hello(user: &str) -> Vec<u8> {
        let h = Hello {
            client_name: b"ClickHouse client".into(),
            major: 24,
            minor: 8,
            revision: 54471,
            database: b"default".into(),
            user: Vec::new(),
            password: b"pw".into(),
        };
        h.encode_as(user.as_bytes())
    }

    #[test]
    fn user_is_replaced() {
        let input = hello("alice.db1.pool");
        let (h, len) = Hello::parse(&input).unwrap().unwrap();
        assert_eq!((h.user(), len), (&b"alice.db1.pool"[..], input.len()));
        assert_eq!(h.encode_as(b"alice"), hello("alice"));
    }

    #[test]
    fn wire_format() {
        let want = b"\0\x11ClickHouse client\x18\x08\xc7\xa9\x03\x07default\x05alice\x02pw";
        assert_eq!(hello("alice"), want);
    }

    #[test]
    fn rejects_bad_input() {
        for (name, input) in [
            ("not hello", &[1, 0, 0][..]),
            ("too long", &[0, 0x80, 0x80, 0x40]),
            ("overflowing varint", &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]),
        ] {
            assert!(Hello::parse(input).is_err(), "{name}");
        }
    }

    proptest! {
        #[test]
        fn round_trips(h: Hello, pipelined: Vec<u8>) {
            let wire = h.encode_as(h.user());
            prop_assert!(wire.len() <= Hello::MAX_LEN);
            for cut in 0..wire.len() {
                prop_assert_eq!(Hello::parse(&wire[..cut]), Ok(None));
            }
            let parsed = Hello::parse(&[&wire[..], &pipelined].concat());
            prop_assert_eq!(parsed, Ok(Some((h, wire.len()))));
        }

        #[test]
        fn never_panics(input: Vec<u8>) {
            if let Ok(Some((_, len))) = Hello::parse(&input) {
                prop_assert!(len <= input.len());
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Every u64 survives encoding and decoding.
    #[kani::proof]
    #[kani::unwind(12)]
    fn varint_round_trips() {
        let v: u64 = kani::any();
        let mut out = Vec::with_capacity(MAX_VARINT);
        put_varint(&mut out, v);
        let mut input = &out[..];
        assert!(varint(&mut input) == Ok(Some(v)) && input.is_empty());
    }

    /// No byte sequence makes decoding panic or overflow; input is consumed only on success.
    #[kani::proof]
    #[kani::unwind(12)]
    fn varint_is_total() {
        let buf: [u8; 11] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match varint(&mut input) {
            Ok(Some(_)) => assert!(input.len() < len && len - input.len() <= MAX_VARINT),
            Ok(None) => assert!(input.len() == len && len < MAX_VARINT),
            Err(_) => assert!(input.len() == len),
        }
    }
}

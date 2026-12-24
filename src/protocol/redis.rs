//! Redis: the first command must carry credentials, `AUTH <user> <password>`
//! or `HELLO <version> AUTH <user> <password> [...]`. Clients that send
//! something else first (HELLO without AUTH, PING, or a password-only AUTH)
//! cannot be routed by username.

use super::{Invalid, Login, Parsed, need, take};

const MAX_ARGS: usize = 32;
const MAX_BYTES: usize = 4096;
/// A length line: type byte, digits, CRLF.
const MAX_LINE: usize = 16;

/// The first command of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Auth {
    args: Vec<Vec<u8>>,
    /// Index of the user in `args`.
    user: usize,
}

impl Login for Auth {
    const MAX_LEN: usize = MAX_BYTES + MAX_LINE + MAX_ARGS * (MAX_LINE + 2);

    fn parse(input: &[u8]) -> Parsed<(Self, usize)> {
        let mut rest = input;
        let args = need!(command(&mut rest));
        let Some(user) = user_index(&args) else {
            return Err(Invalid(
                "first command must be AUTH <user> <password> or HELLO <version> AUTH <user> <password>",
            ));
        };
        let args = args.into_iter().map(<[u8]>::to_vec).collect();
        Ok(Some((Self { args, user }, input.len() - rest.len())))
    }

    fn user(&self) -> &[u8] {
        &self.args[self.user]
    }

    fn encode_as(&self, user: &[u8]) -> Vec<u8> {
        let mut args: Vec<&[u8]> = self.args.iter().map(Vec::as_slice).collect();
        args[self.user] = user;
        encode(&args)
    }
}

fn user_index(args: &[&[u8]]) -> Option<usize> {
    let name = args.first()?;
    if name.eq_ignore_ascii_case(b"AUTH") {
        return (args.len() == 3).then_some(1);
    }
    if name.eq_ignore_ascii_case(b"HELLO") {
        let auth = (2..args.len().saturating_sub(2)).find(|&i| args[i].eq_ignore_ascii_case(b"AUTH"))?;
        return Some(auth + 1);
    }
    None
}

/// Reads one command encoded as an array of bulk strings.
fn command<'a>(input: &mut &'a [u8]) -> Parsed<Vec<&'a [u8]>> {
    match input.first() {
        None => return Ok(None),
        Some(b'*') => {}
        Some(_) => return Err(Invalid("inline commands are not supported")),
    }
    let n = need!(length(input, b'*', MAX_ARGS, "invalid RESP array length"));
    if n == 0 {
        return Err(Invalid("invalid RESP array length"));
    }
    let mut args = Vec::with_capacity(n);
    let mut total = 0;
    for _ in 0..n {
        let len = need!(length(input, b'$', MAX_BYTES, "invalid RESP bulk length"));
        total += len;
        if total > MAX_BYTES {
            return Err(Invalid("command too large"));
        }
        let arg = need!(take(input, len));
        if need!(take(input, 2)) != b"\r\n" {
            return Err(Invalid("malformed RESP bulk string"));
        }
        args.push(arg);
    }
    Ok(Some(args))
}

/// Reads a length line such as `$14\r\n` with a value of at most `max`.
fn length(input: &mut &[u8], kind: u8, max: usize, err: &'static str) -> Parsed<usize> {
    match input.first() {
        None => return Ok(None),
        Some(b) if *b == kind => {}
        Some(_) => return Err(Invalid("expected RESP bulk string")),
    }
    let window = &input[..input.len().min(MAX_LINE)];
    let Some(end) = window.iter().position(|&b| b == b'\n') else {
        return if window.len() == MAX_LINE { Err(Invalid(err)) } else { Ok(None) };
    };
    let Some(digits) = window[1..end].strip_suffix(b"\r") else {
        return Err(Invalid("malformed RESP line"));
    };
    if digits.is_empty() {
        return Err(Invalid(err));
    }
    let mut value = 0;
    for d in digits {
        if !d.is_ascii_digit() {
            return Err(Invalid(err));
        }
        value = value * 10 + usize::from(d - b'0');
        if value > max {
            return Err(Invalid(err));
        }
    }
    *input = &input[end + 1..];
    Ok(Some(value))
}

fn encode(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A RESP error reply.
pub fn error_reply(msg: &str) -> Vec<u8> {
    format!("-ERR {}\r\n", msg.replace(['\r', '\n'], " ")).into_bytes()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use proptest_derive::Arbitrary;

    use super::*;

    fn resp(args: &[&str]) -> Vec<u8> {
        encode(&args.iter().map(|a| a.as_bytes()).collect::<Vec<_>>())
    }

    fn parse(input: &[u8]) -> (Auth, usize) {
        Auth::parse(input).unwrap().unwrap()
    }

    #[test]
    fn auth() {
        let input = b"*3\r\n$4\r\nAUTH\r\n$14\r\nalice.db1.pool\r\n$6\r\nsecret\r\n";
        let (auth, len) = parse(input);
        assert_eq!((auth.user(), len), (&b"alice.db1.pool"[..], input.len()));
        assert_eq!(auth.encode_as(b"alice"), b"*3\r\n$4\r\nAUTH\r\n$5\r\nalice\r\n$6\r\nsecret\r\n");
    }

    #[test]
    fn hello_auth_keeps_the_other_arguments() {
        let (auth, _) = parse(&resp(&["hello", "3", "auth", "bob.d1", "pw", "SETNAME", "app"]));
        assert_eq!(auth.user(), b"bob.d1");
        assert_eq!(auth.encode_as(b"bob"), resp(&["hello", "3", "auth", "bob", "pw", "SETNAME", "app"]));
        let (auth, _) = parse(&resp(&["HELLO", "3", "SETNAME", "app", "AUTH", "bob.d1", "pw"]));
        assert_eq!(auth.user(), b"bob.d1");
    }

    #[test]
    fn rejects_unroutable_first_commands() {
        for (name, input) in [
            ("ping", resp(&["PING"])),
            ("hello no auth", resp(&["HELLO", "3"])),
            ("hello auth without password", resp(&["HELLO", "3", "AUTH", "u"])),
            ("password only", resp(&["AUTH", "secret"])),
            ("inline", b"PING\r\n".to_vec()),
            ("zero args", b"*0\r\n".to_vec()),
            ("negative", b"*-1\r\n".to_vec()),
            ("too many args", b"*33\r\n".to_vec()),
            ("huge bulk", b"*1\r\n$99999\r\n".to_vec()),
            ("bad bulk", b"*1\r\n$4\r\nPINGXX".to_vec()),
            ("bare newline", b"*1\n".to_vec()),
            ("endless length", b"*00000000000000000000".to_vec()),
        ] {
            assert!(Auth::parse(&input).is_err(), "{name}");
        }
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        assert_eq!(Auth::parse(&resp(&["AUTH", &big, &big])), Err(Invalid("command too large")));
    }

    #[test]
    fn largest_command_fits_max_len() {
        let big = "x".repeat(MAX_BYTES - 4 - 1);
        let input = resp(&["AUTH", &big, "p"]);
        assert!(input.len() <= Auth::MAX_LEN);
        assert_eq!(parse(&input).1, input.len());
    }

    #[test]
    fn error_reply_is_one_line() {
        assert_eq!(error_reply("a\r\nb"), b"-ERR a  b\r\n");
    }

    #[derive(Debug, Arbitrary)]
    struct Credentials {
        #[proptest(regex = "[^\r\n]{0,40}")]
        user: String,
        password: Vec<u8>,
        hello: bool,
        pipelined: Vec<u8>,
    }

    proptest! {
        /// Whatever the credentials: the command round-trips, every shorter
        /// prefix is incomplete, and pipelined bytes are not consumed.
        #[test]
        fn round_trips(c: Credentials) {
            let mut args: Vec<&[u8]> = if c.hello { vec![b"HELLO", b"3", b"AUTH"] } else { vec![b"AUTH"] };
            args.extend([c.user.as_bytes(), &c.password]);
            let wire = encode(&args);
            for cut in 0..wire.len() {
                prop_assert_eq!(Auth::parse(&wire[..cut]), Ok(None));
            }
            let (auth, len) = parse(&[&wire[..], &c.pipelined].concat());
            prop_assert_eq!(len, wire.len());
            prop_assert_eq!(auth.user(), c.user.as_bytes());
            prop_assert_eq!(auth.encode_as(auth.user()), wire);
        }

        #[test]
        fn never_panics(input: Vec<u8>, tail: Vec<u8>) {
            for prefix in [&b""[..], b"*3\r\n$4\r\nAUTH\r\n$", b"*2\r\n"] {
                if let Ok(Some((_, len))) = Auth::parse(&[prefix, &input, &tail].concat()) {
                    prop_assert!(len <= prefix.len() + input.len() + tail.len());
                }
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Length lines never panic or overflow, respect the limit and only
    /// consume bytes on success.
    #[kani::proof]
    #[kani::unwind(18)]
    fn length_is_bounded() {
        let buf: [u8; 17] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let mut input = &buf[..len];
        match length(&mut input, b'$', MAX_BYTES, "") {
            Ok(Some(n)) => assert!(n <= MAX_BYTES && input.len() + 4 <= len),
            Ok(None) => assert!(input.len() == len && len < MAX_LINE),
            Err(_) => assert!(input.len() == len),
        }
    }
}

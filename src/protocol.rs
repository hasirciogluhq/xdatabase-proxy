//! Reads the first client message of each protocol, so the proxy can route by
//! the login it carries.
//!
//! Every reader is a pure function over the bytes received so far. It returns
//! `Ok(None)` when the message is still incomplete, and an error as soon as
//! the input can no longer become valid. Input is hostile: every size is bounded.

pub mod bolt;
pub mod clickhouse;
pub mod mysql;
pub mod postgres;
pub mod redis;
pub mod tds;
pub mod tls;

use std::fmt;

/// Why a first message was refused. Never contains client data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Invalid {}

/// `Ok(None)` means more bytes are needed.
pub type Parsed<T> = Result<Option<T>, Invalid>;

/// Unwraps a [`Parsed`] value or returns early.
macro_rules! need {
    ($parsed:expr) => {
        match $parsed? {
            Some(value) => value,
            None => return Ok(None),
        }
    };
}
pub(crate) use need;

/// Takes the next `n` bytes.
fn take<'a>(input: &mut &'a [u8], n: usize) -> Parsed<&'a [u8]> {
    let Some((head, rest)) = input.split_at_checked(n) else {
        return Ok(None);
    };
    *input = rest;
    Ok(Some(head))
}

/// A complete first message carrying a login.
pub trait Login: Sized {
    /// Upper bound for the encoded message; longer input is refused.
    const MAX_LEN: usize;

    /// Parses the message at the start of `input` and returns its length.
    fn parse(input: &[u8]) -> Parsed<(Self, usize)>;
    fn user(&self) -> &[u8];
    /// Encodes the message for the backend with `user` in place of the login.
    fn encode_as(&self, user: &[u8]) -> Vec<u8>;
}

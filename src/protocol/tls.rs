//! TLS: recognises a handshake record and reads the server name from it.

use rustls::server::Acceptor;

use super::{Invalid, Parsed};

pub const HEADER_LEN: usize = 5;
/// Largest record accepted: 16 KiB plus the expansion TLS allows.
const MAX_RECORD: usize = (16 << 10) + 256;
pub const MAX_LEN: usize = HEADER_LEN + MAX_RECORD;

/// Whether the bytes start with a TLS handshake record header.
pub fn is_handshake(input: &[u8]) -> bool {
    matches!(input, [0x16, 3, 0..=4, ..])
}

/// The first record of `input`, header included.
pub fn record(input: &[u8]) -> Parsed<&[u8]> {
    let Some(&[_, _, _, hi, lo]) = input.first_chunk::<HEADER_LEN>() else {
        return Ok(None);
    };
    let len = usize::from(u16::from_be_bytes([hi, lo]));
    if len > MAX_RECORD {
        return Err(Invalid("TLS record too large"));
    }
    Ok(input.get(..HEADER_LEN + len))
}

/// Extracts the SNI from a record holding a ClientHello. rustls parses it; the
/// handshake goes no further and nothing is sent.
pub fn server_name(mut record: &[u8]) -> Option<String> {
    let mut acceptor = Acceptor::default();
    while !record.is_empty() {
        acceptor.read_tls(&mut record).ok()?;
    }
    let accepted = acceptor.accept().ok()??;
    accepted.client_hello().server_name().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};

    use super::*;

    fn client_hello(name: &str) -> Vec<u8> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let name = ServerName::try_from(name.to_owned()).unwrap();
        let mut wire = Vec::new();
        ClientConnection::new(Arc::new(config), name).unwrap().write_tls(&mut wire).unwrap();
        wire
    }

    #[test]
    fn reads_the_server_name() {
        let hello = client_hello("db1.pool.example.com");
        assert!(is_handshake(&hello));
        assert_eq!(record(&hello), Ok(Some(&hello[..])));
        assert_eq!(server_name(&hello).as_deref(), Some("db1.pool.example.com"));
    }

    #[test]
    fn no_name_without_sni() {
        assert_eq!(server_name(&client_hello("127.0.0.1")), None);
        assert_eq!(server_name(b""), None);
    }

    #[test]
    fn record_limits() {
        assert_eq!(record(&[0x16, 3, 1, 0]), Ok(None));
        assert_eq!(record(&[0x16, 3, 1, 0, 2, 9]), Ok(None));
        assert_eq!(record(&[0x16, 3, 1, 0, 1, 9, 9]), Ok(Some(&[0x16, 3, 1, 0, 1, 9][..])));
        assert!(record(&[0x16, 3, 1, 0xff, 0xff]).is_err());
        assert!(!is_handshake(b"*3\r\n$4"));
    }

    proptest! {
        #[test]
        fn any_host_name_is_found(name in "[a-z0-9][a-z0-9-]{0,20}[a-z0-9](\\.pool)?\\.[a-z]{2,10}\\.[a-z]{2,4}") {
            prop_assert_eq!(server_name(&client_hello(&name)), Some(name));
        }

        /// A ClientHello with one corrupted byte, or plain garbage, must not panic.
        #[test]
        fn never_panics(at: proptest::sample::Index, byte: u8, garbage: Vec<u8>) {
            let mut hello = client_hello("db1.example.com");
            let i = at.index(hello.len());
            hello[i] = byte;
            server_name(&hello);
            server_name(&garbage);
            if let Ok(Some(r)) = record(&garbage) {
                prop_assert!(r.len() <= garbage.len());
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn record_is_bounded() {
        let buf: [u8; 32] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        match record(&buf[..len]) {
            Ok(Some(r)) => assert!(r.len() >= HEADER_LEN && r.len() <= len),
            Ok(None) => assert!(len < MAX_LEN),
            Err(_) => assert!(len >= HEADER_LEN),
        }
    }
}

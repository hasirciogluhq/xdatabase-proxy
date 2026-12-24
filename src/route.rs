//! How a client connection is mapped to a backend: the routing key, the
//! strategies that can produce it and the resolver contract.

use std::fmt;

/// Says where the routing key came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub enum Strategy {
    /// The login carries the deployment, `user.deployment[.pool]`.
    Username,
    /// The TLS server name carries it, `deployment[.pool].example.com`.
    Sni,
}

impl Strategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Strategy::Username => "username",
            Strategy::Sni => "sni",
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Identifies a backend: a deployment and whether the pooled endpoint is wanted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct Key {
    pub deployment: String,
    pub pooled: bool,
}

/// Finds the backend address (`host:port`) for a key. `via` is the strategy
/// that produced the key, so a resolver can refuse strategies the operator did
/// not enable. Lookups are local, hence not async.
pub trait Resolver: Send + Sync {
    fn resolve(&self, key: &Key, via: Strategy) -> anyhow::Result<String>;
}

impl<R: Resolver + ?Sized> Resolver for std::sync::Arc<R> {
    fn resolve(&self, key: &Key, via: Strategy) -> anyhow::Result<String> {
        (**self).resolve(key, via)
    }
}

/// Splits `name.deployment[.pool]`. Without a deployment part it returns the
/// whole login as name and an empty key. Logins are bytes: protocols do not
/// promise UTF-8, and the name must reach the backend unchanged.
pub fn parse_login(user: &[u8]) -> (&[u8], Key) {
    let (name, deployment, pooled) = split_login(user);
    let deployment = String::from_utf8_lossy(deployment).into_owned();
    (name, Key { deployment, pooled })
}

fn split_login(user: &[u8]) -> (&[u8], &[u8], bool) {
    let none = (user, &user[..0], false);
    let Some((rest, last)) = rsplit_dot(user) else {
        return none;
    };
    if last != b"pool" {
        return (rest, last, false);
    }
    match rsplit_dot(rest) {
        Some((name, deployment)) => (name, deployment, true),
        None => none,
    }
}

fn rsplit_dot(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let dot = s.iter().rposition(|&b| b == b'.')?;
    Some((&s[..dot], &s[dot + 1..]))
}

/// Maps `db1.example.com` to db1 and `db1.pool.example.com` to db1 pooled.
pub fn parse_host(host: &str) -> Key {
    let host = host.strip_suffix('.').unwrap_or(host).to_lowercase();
    let mut labels = host.split('.');
    let deployment = labels.next().unwrap_or_default().to_owned();
    let pooled = labels.next() == Some("pool") && labels.next().is_some();
    Key { deployment, pooled }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert_eq, prop_assume, proptest};

    use super::{Key, parse_host, parse_login};

    #[test]
    fn login() {
        for (input, name, deployment, pooled) in [
            ("alice.db1", "alice", "db1", false),
            ("alice.db1.pool", "alice", "db1", true),
            ("a.b.db1.pool", "a.b", "db1", true),
            ("a.b.db1", "a.b", "db1", false),
            ("alice", "alice", "", false),
            ("alice.pool", "alice.pool", "", false),
            ("", "", "", false),
            (".", "", "", false),
            ("alice.", "alice", "", false),
            ("alice..pool", "alice", "", true),
        ] {
            let (n, k) = parse_login(input.as_bytes());
            assert_eq!((n, k.deployment.as_str(), k.pooled), (name.as_bytes(), deployment, pooled), "{input:?}");
        }
    }

    #[test]
    fn host() {
        for (input, deployment, pooled) in [
            ("db1.example.com", "db1", false),
            ("db1.pool.example.com", "db1", true),
            ("DB1.Pool.Example.com.", "db1", true),
            ("db1", "db1", false),
            ("db1.pool", "db1", false),
            ("", "", false),
        ] {
            let k = parse_host(input);
            assert_eq!((k.deployment.as_str(), k.pooled), (deployment, pooled), "{input:?}");
        }
    }

    proptest! {
        /// Any user name, dots included, survives the suffix being added and removed.
        #[test]
        fn login_round_trips(name in ".*", deployment in "[a-z0-9-]{1,20}", pooled: bool) {
            prop_assume!(deployment != "pool");
            let login = format!("{name}.{deployment}{}", if pooled { ".pool" } else { "" });
            let (n, k) = parse_login(login.as_bytes());
            prop_assert_eq!(n, name.as_bytes());
            prop_assert_eq!(k, Key { deployment, pooled });
        }

        #[test]
        fn host_round_trips(deployment in "[a-z0-9-]{1,20}", pooled: bool, domain in "[a-z]{1,8}\\.[a-z]{2,3}") {
            prop_assume!(!domain.starts_with("pool."));
            let host = format!("{deployment}{}.{domain}", if pooled { ".pool" } else { "" });
            prop_assert_eq!(parse_host(&host.to_uppercase()), Key { deployment, pooled });
        }

        #[test]
        fn never_panics(login: Vec<u8>, host: String) {
            parse_login(&login);
            parse_host(&host);
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// For every login up to 8 bytes: no panic, the name is a prefix of the
    /// login, and an unroutable login is returned untouched.
    #[kani::proof]
    #[kani::unwind(10)]
    fn split_login_is_total() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any_where(|n| *n <= buf.len());
        let login = &buf[..len];
        let (name, deployment, pooled) = split_login(login);

        assert!(login.starts_with(name));
        let suffix = if pooled { ".pool".len() } else { 0 };
        if name.len() == login.len() {
            assert!(deployment.is_empty() && !pooled);
        } else {
            assert!(name.len() + 1 + deployment.len() + suffix == login.len());
            assert!(!deployment.contains(&b'.'));
        }
    }
}

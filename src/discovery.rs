//! Maps a routing key to a backend address.

pub mod kubernetes;

use std::collections::HashMap;

use anyhow::{Context, Result};

use crate::route::{Key, Resolver, Strategy};

/// Resolves routes from a fixed table. It allows every strategy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Static(HashMap<String, String>);

impl Static {
    /// Parses `deployment[.pool]=host:port,...`.
    pub fn parse(spec: &str) -> Result<Self> {
        let entry = |pair: &str| {
            let (name, addr) = pair.split_once('=')?;
            let (name, addr) = (name.trim(), addr.trim());
            (!name.is_empty() && !addr.is_empty()).then(|| (name.to_owned(), addr.to_owned()))
        };
        spec.split(',')
            .filter(|pair| !pair.trim().is_empty())
            .map(|pair| {
                entry(pair).with_context(|| {
                    format!("invalid STATIC_BACKENDS entry {pair:?} (want deployment[.pool]=host:port)")
                })
            })
            .collect::<Result<_>>()
            .map(Self)
    }
}

impl Resolver for Static {
    fn resolve(&self, key: &Key, _: Strategy) -> Result<String> {
        let name = format!("{}{}", key.deployment, if key.pooled { ".pool" } else { "" });
        self.0.get(&name).cloned().with_context(|| format!("no backend for {name:?}"))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{any, prop_assert_eq, proptest};

    use super::*;

    #[test]
    fn table() {
        let table = Static::parse("db1=h1:5432, db1.pool = h1:6432,,").unwrap();
        let resolve = |deployment: &str, pooled| {
            table.resolve(&Key { deployment: deployment.into(), pooled }, Strategy::Sni).ok()
        };
        assert_eq!(resolve("db1", false).as_deref(), Some("h1:5432"));
        assert_eq!(resolve("db1", true).as_deref(), Some("h1:6432"));
        assert_eq!(resolve("x", false), None);
        for broken in ["broken", "=h:1", "db1=", "ok=h:1,broken"] {
            assert!(Static::parse(broken).is_err(), "{broken:?}");
        }
    }

    proptest! {
        #[test]
        fn every_entry_is_found(
            entries in proptest::collection::hash_map(("[a-z0-9-]{1,12}", any::<bool>()), "[a-z0-9.]{1,20}:[1-9][0-9]{0,3}", 0..10),
        ) {
            let spec: Vec<_> = entries
                .iter()
                .map(|((d, pooled), addr)| format!(" {d}{}={addr} ", if *pooled { ".pool" } else { "" }))
                .collect();
            let table = Static::parse(&spec.join(",")).unwrap();
            for ((deployment, pooled), addr) in entries {
                let key = Key { deployment, pooled };
                prop_assert_eq!(table.resolve(&key, Strategy::Username).unwrap(), addr);
            }
        }
    }
}

//! Loads the proxy configuration from environment variables.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::route::Strategy;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseType {
    /// Login based; also used by the compatible products.
    Postgresql,
    /// Username routing (the proxy terminates TLS if the client uses it) and SNI.
    Redis,
    Clickhouse,
    /// Login based. The three differ in how the proxy introduces itself.
    Mysql,
    Mariadb,
    Tidb,
    Neo4j,
    /// Username routing with TLS on both sides; SNI for strict connections or logins without a deployment.
    Sqlserver,
    /// No username is available before authentication, so only SNI routes these.
    Mongodb,
    Tls,
}

impl DatabaseType {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "postgresql" => Self::Postgresql,
            // Same wire protocol; Services keep the label xdatabase-proxy-database-type: postgresql.
            "cockroachdb" | "yugabytedb" | "timescaledb" | "citus" | "greenplum" | "questdb" | "cratedb" => {
                Self::Postgresql
            }
            // Same here, with the label redis.
            "redis" | "valkey" | "keydb" | "dragonfly" => Self::Redis,
            "clickhouse" => Self::Clickhouse,
            "mysql" => Self::Mysql,
            "mariadb" => Self::Mariadb,
            "tidb" => Self::Tidb,
            "neo4j" => Self::Neo4j,
            "sqlserver" | "mssql" => Self::Sqlserver,
            "mongodb" => Self::Mongodb,
            "tls" => Self::Tls,
            _ => bail!(
                "unsupported DATABASE_TYPE {s:?} \
                 (postgresql, mysql, mariadb, tidb, mongodb, redis, clickhouse, neo4j, sqlserver, tls)"
            ),
        })
    }

    /// Value of the Service label `xdatabase-proxy-database-type`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgresql => "postgresql",
            Self::Redis => "redis",
            Self::Clickhouse => "clickhouse",
            Self::Mysql | Self::Mariadb | Self::Tidb => "mysql",
            Self::Neo4j => "neo4j",
            Self::Sqlserver => "sqlserver",
            Self::Mongodb => "mongodb",
            Self::Tls => "tls",
        }
    }

    /// Strategies allowed for Services without the `xdatabase-proxy-routing`
    /// label. MongoDB sends its username only after the connection is
    /// established, so it is routed by SNI.
    pub const fn default_routing(self) -> &'static [Strategy] {
        match self {
            Self::Postgresql | Self::Mysql | Self::Mariadb | Self::Tidb => &[Strategy::Username],
            Self::Redis | Self::Clickhouse | Self::Neo4j | Self::Sqlserver => &[Strategy::Username, Strategy::Sni],
            Self::Mongodb | Self::Tls => &[Strategy::Sni],
        }
    }

    const fn sni_only(self) -> bool {
        matches!(self, Self::Mongodb | Self::Tls)
    }

    const fn is_mysql(self) -> bool {
        matches!(self, Self::Mysql | Self::Mariadb | Self::Tidb)
    }

    /// TLS starts inside the protocol, so it cannot be passed through.
    const fn always_terminates(self) -> bool {
        matches!(self, Self::Postgresql) || self.is_mysql()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discovery {
    Static,
    Kubernetes,
}

impl Discovery {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Kubernetes => "kubernetes",
        }
    }
}

/// Where the server certificate lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsSource {
    File { cert: String, key: String },
    Kubernetes { secret: String },
    Memory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    pub source: TlsSource,
    pub auto_generate: bool,
    pub renewal_window: Duration,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub debug: bool,
    pub database_type: DatabaseType,
    /// For SNI routes the proxy terminates client TLS itself and talks plain
    /// TCP to the backend. Default is passthrough (the backend terminates).
    pub sni_terminate: bool,
    pub proxy_port: u16,
    /// Serves /health and /ready.
    pub health_port: u16,
    /// 0 means unlimited.
    pub max_connections: usize,
    pub dial_timeout: Duration,
    /// How long new clients are still accepted after SIGTERM.
    pub shutdown_delay: Duration,
    pub discovery: Discovery,
    /// `deployment[.pool]=host:port,...`
    pub static_backends: String,
    /// Where the proxy runs (TLS secret).
    pub namespace: String,
    /// Limits service discovery; None means all namespaces (needs a ClusterRole).
    pub watch_namespace: Option<String>,
    pub cluster_domain: String,
    /// Refuse a route that several Services claim instead of using the first one.
    pub reject_duplicates: bool,
    /// Out-of-cluster access to the Kubernetes API (None = in-cluster).
    pub kubeconfig: Option<String>,
    pub kube_context: Option<String>,
    /// None when TLS is disabled.
    pub tls: Option<Tls>,
    /// Certificate authorities (PEM file) for TLS to backends. None accepts any certificate.
    pub backend_tls_ca: Option<String>,
}

/// Kubernetes sends clients to a pod for a moment after it told the pod to stop.
const POD_SHUTDOWN_DELAY: u32 = 5;
/// The delay is part of the time that running sessions get, so it must stay below that.
const MAX_SHUTDOWN_DELAY: u32 = 20;

/// Reads one variable; empty counts as unset.
struct Env<F>(F);

impl<F: Fn(&str) -> Option<String>> Env<F> {
    fn get(&self, key: &str) -> Option<String> {
        (self.0)(key).filter(|v| !v.is_empty())
    }

    fn lower(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| v.to_lowercase())
    }

    fn bool(&self, key: &str, default: bool) -> bool {
        match self.get(key).as_deref() {
            Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
            Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
            _ => default,
        }
    }

    /// Negative values count as 0.
    fn uint(&self, key: &str, default: u32) -> u32 {
        match self.get(key).and_then(|v| v.parse::<i64>().ok()) {
            Some(n) => n.clamp(0, u32::MAX.into()) as u32,
            None => default,
        }
    }

    fn port(&self, key: &str, default: u16) -> Result<u16> {
        match self.get(key) {
            Some(v) => v.parse().with_context(|| format!("{key} {v:?} is not a port number")),
            None => Ok(default),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Builds the configuration from any variable source, so tests need not
    /// touch the process environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let env = Env(lookup);

        let database_type = DatabaseType::parse(&env.lower("DATABASE_TYPE").unwrap_or("postgresql".into()))?;

        let mut tls_enabled = env.bool("TLS_ENABLED", true);
        if database_type == DatabaseType::Sqlserver && !tls_enabled {
            bail!("DATABASE_TYPE=sqlserver needs TLS_ENABLED=true, its logins are readable without encryption");
        }
        let sni_terminate = match env.lower("SNI_TLS_MODE").as_deref() {
            None | Some("passthrough") => {
                // The backend terminates TLS, so the proxy needs no certificate.
                tls_enabled &= !database_type.sni_only();
                false
            }
            Some("terminate") if !tls_enabled => bail!("SNI_TLS_MODE=terminate needs TLS_ENABLED=true"),
            Some("terminate") if database_type.always_terminates() => {
                bail!("SNI_TLS_MODE does not apply to {}, which always terminates TLS", database_type.as_str())
            }
            Some("terminate") if database_type == DatabaseType::Sqlserver => {
                bail!("SNI_TLS_MODE=terminate does not apply to sqlserver, whose backends need TLS")
            }
            Some("terminate") => true,
            Some(mode) => bail!("unknown SNI_TLS_MODE {mode:?} (passthrough, terminate)"),
        };

        let static_backends = env.get("STATIC_BACKENDS").unwrap_or_default();
        let discovery = match env.lower("DISCOVERY_MODE").as_deref() {
            None if static_backends.is_empty() => Discovery::Kubernetes,
            None | Some("static") => Discovery::Static,
            Some("kubernetes") => Discovery::Kubernetes,
            Some(mode) => bail!("unknown DISCOVERY_MODE {mode:?} (static, kubernetes)"),
        };

        let reject_duplicates = match env.lower("DUPLICATE_ROUTES").as_deref() {
            None | Some("first") => false,
            Some("reject") if discovery == Discovery::Static => {
                bail!("DUPLICATE_ROUTES=reject applies to Kubernetes discovery only")
            }
            Some("reject") => true,
            Some(mode) => bail!("unknown DUPLICATE_ROUTES {mode:?} (first, reject)"),
        };

        // Kubernetes sets this variable in every container.
        let in_pod = env.get("KUBERNETES_SERVICE_HOST").is_some();
        let shutdown_delay = env.uint("SHUTDOWN_DELAY_SECONDS", if in_pod { POD_SHUTDOWN_DELAY } else { 0 });
        if shutdown_delay > MAX_SHUTDOWN_DELAY {
            bail!("SHUTDOWN_DELAY_SECONDS must be at most {MAX_SHUTDOWN_DELAY}");
        }

        let backend_tls_ca = env.get("BACKEND_TLS_CA_FILE");
        if backend_tls_ca.is_some() && !database_type.is_mysql() && database_type != DatabaseType::Sqlserver {
            bail!("BACKEND_TLS_CA_FILE does not apply to {}", database_type.as_str());
        }

        let tls = if tls_enabled { Some(load_tls(&env)?) } else { None };

        Ok(Self {
            debug: env.bool("DEBUG", false),
            database_type,
            sni_terminate,
            proxy_port: match env.get("PROXY_START_PORT") {
                Some(_) => env.port("PROXY_START_PORT", 5432)?,
                None => env.port("POSTGRESQL_PROXY_START_PORT", 5432)?,
            },
            health_port: env.port("HEALTH_SERVER_PORT", 8080)?,
            max_connections: env.uint("MAX_CONNECTIONS", 10_000) as usize,
            dial_timeout: Duration::from_secs(env.uint("DIAL_TIMEOUT_SECONDS", 5).into()),
            shutdown_delay: Duration::from_secs(shutdown_delay.into()),
            discovery,
            static_backends,
            namespace: env
                .get("NAMESPACE")
                .or_else(|| env.get("POD_NAMESPACE"))
                .unwrap_or_else(namespace_from_service_account),
            watch_namespace: env.get("WATCH_NAMESPACE"),
            cluster_domain: env.get("CLUSTER_DOMAIN").unwrap_or("cluster.local".into()),
            reject_duplicates,
            kubeconfig: env.get("KUBECONFIG"),
            kube_context: env.get("KUBE_CONTEXT"),
            tls,
            backend_tls_ca,
        })
    }

    /// Whether a Kubernetes API client is required.
    pub fn needs_kube(&self) -> bool {
        self.discovery == Discovery::Kubernetes
            || matches!(&self.tls, Some(t) if matches!(t.source, TlsSource::Kubernetes { .. }))
    }
}

fn load_tls(env: &Env<impl Fn(&str) -> Option<String>>) -> Result<Tls> {
    let (cert, key, secret) = (env.get("TLS_CERT_FILE"), env.get("TLS_KEY_FILE"), env.get("TLS_SECRET_NAME"));
    let mode = env.lower("TLS_MODE").unwrap_or_else(|| {
        match (&cert, &secret) {
            (Some(_), _) => "file",
            (None, Some(_)) => "kubernetes",
            _ => "memory",
        }
        .into()
    });
    let source = match mode.as_str() {
        "file" => match (cert, key) {
            (Some(cert), Some(key)) => TlsSource::File { cert, key },
            _ => bail!("TLS_CERT_FILE and TLS_KEY_FILE are required when TLS_MODE=file"),
        },
        "kubernetes" => {
            TlsSource::Kubernetes { secret: secret.context("TLS_SECRET_NAME is required when TLS_MODE=kubernetes")? }
        }
        "memory" => TlsSource::Memory,
        _ => bail!("unknown TLS_MODE {mode:?} (file, kubernetes, memory)"),
    };
    Ok(Tls {
        source,
        auto_generate: env.bool("TLS_AUTO_GENERATE", true),
        renewal_window: Duration::from_secs(u64::from(env.uint("TLS_RENEWAL_THRESHOLD_DAYS", 30)) * 24 * 60 * 60),
    })
}

fn namespace_from_service_account() -> String {
    match std::fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/namespace") {
        Ok(ns) => ns.trim().to_owned(),
        Err(_) => "default".into(),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{Just, Strategy, any, prop_assert, prop_oneof, proptest};

    use super::{Config, DatabaseType, Discovery, Duration, Result, TlsSource};

    fn load(vars: &[(&str, &str)]) -> Result<Config> {
        Config::from_lookup(|key| vars.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn database_types() {
        use DatabaseType::*;
        for (name, want, tls) in [
            ("", Postgresql, true),
            ("postgresql", Postgresql, true),
            ("CockroachDB", Postgresql, true),
            ("yugabytedb", Postgresql, true),
            ("timescaledb", Postgresql, true),
            ("citus", Postgresql, true),
            ("greenplum", Postgresql, true),
            ("questdb", Postgresql, true),
            ("cratedb", Postgresql, true),
            ("mongodb", Mongodb, false),
            ("redis", Redis, true),
            ("Valkey", Redis, true),
            ("KeyDB", Redis, true),
            ("Dragonfly", Redis, true),
            ("clickhouse", Clickhouse, true),
            ("mysql", Mysql, true),
            ("MariaDB", Mariadb, true),
            ("tidb", Tidb, true),
            ("Neo4j", Neo4j, true),
            ("sqlserver", Sqlserver, true),
            ("MSSQL", Sqlserver, true),
            ("tls", Tls, false),
        ] {
            let c = load(&[("DATABASE_TYPE", name), ("STATIC_BACKENDS", "a=b:1")]).unwrap();
            assert_eq!((c.database_type, c.tls.is_some()), (want, tls), "{name:?}");
        }
        assert!(load(&[("DATABASE_TYPE", "oracle")]).is_err());
        for t in [Mysql, Mariadb, Tidb] {
            assert_eq!((t.as_str(), t.default_routing()), ("mysql", &[crate::route::Strategy::Username][..]));
        }
    }

    #[test]
    fn backend_tls_ca() {
        let ca = |db| load(&[("DATABASE_TYPE", db), ("BACKEND_TLS_CA_FILE", "ca.pem")]);
        for db in ["mysql", "mariadb", "tidb", "sqlserver"] {
            assert_eq!(ca(db).unwrap().backend_tls_ca.as_deref(), Some("ca.pem"));
            assert_eq!(load(&[("DATABASE_TYPE", db)]).unwrap().backend_tls_ca, None);
        }
        // Elsewhere it would promise a check that nobody makes.
        assert!(ca("postgresql").is_err() && ca("redis").is_err());
    }

    #[test]
    fn defaults() {
        let c = load(&[]).unwrap();
        assert_eq!((c.proxy_port, c.health_port, c.max_connections), (5432, 8080, 10_000));
        assert_eq!((c.dial_timeout, c.discovery), (Duration::from_secs(5), Discovery::Kubernetes));
        assert_eq!((c.cluster_domain.as_str(), c.watch_namespace.as_ref()), ("cluster.local", None));
        let tls = c.tls.as_ref().unwrap();
        assert_eq!((&tls.source, tls.auto_generate), (&TlsSource::Memory, true));
        assert_eq!(tls.renewal_window, Duration::from_secs(30 * 86400));
        assert!(!c.debug && c.needs_kube());
    }

    #[test]
    fn shutdown_delay() {
        let delay = |vars: &[(&str, &str)]| load(vars).map(|c| c.shutdown_delay.as_secs());
        let pod = ("KUBERNETES_SERVICE_HOST", "10.0.0.1");
        assert_eq!(delay(&[]).unwrap(), 0);
        assert_eq!(delay(&[pod]).unwrap(), 5);
        assert_eq!(delay(&[pod, ("SHUTDOWN_DELAY_SECONDS", "0")]).unwrap(), 0);
        assert_eq!(delay(&[("SHUTDOWN_DELAY_SECONDS", "20")]).unwrap(), 20);
        assert!(delay(&[("SHUTDOWN_DELAY_SECONDS", "21")]).is_err());
    }

    #[test]
    fn duplicate_routes() {
        let reject = |mode| load(&[("DUPLICATE_ROUTES", mode)]).map(|c| c.reject_duplicates);
        assert!(!reject("").unwrap() && !reject("first").unwrap() && reject("Reject").unwrap());
        // A typo must not leave the protection off.
        assert!(reject("true").is_err());
        // The static table would promise a check that nobody makes.
        assert!(load(&[("DUPLICATE_ROUTES", "reject"), ("STATIC_BACKENDS", "a=b:1")]).is_err());
    }

    #[test]
    fn tls_mode_is_inferred_and_validated() {
        let source = |vars: &[(&str, &str)]| load(vars).map(|c| c.tls.unwrap().source);
        let file = TlsSource::File { cert: "c".into(), key: "k".into() };
        assert_eq!(source(&[("TLS_CERT_FILE", "c"), ("TLS_KEY_FILE", "k"), ("TLS_SECRET_NAME", "s")]).unwrap(), file);
        let secret = TlsSource::Kubernetes { secret: "s".into() };
        assert_eq!(source(&[("TLS_SECRET_NAME", "s")]).unwrap(), secret);
        assert_eq!(source(&[("TLS_MODE", "Memory"), ("TLS_SECRET_NAME", "s")]).unwrap(), TlsSource::Memory);
        for bad in [
            &[("TLS_MODE", "file")][..],
            &[("TLS_CERT_FILE", "c")],
            &[("TLS_MODE", "kubernetes")],
            &[("TLS_MODE", "bogus")],
        ] {
            assert!(source(bad).is_err(), "{bad:?}");
        }
        // Not validated when TLS is off.
        assert!(load(&[("TLS_MODE", "bogus"), ("TLS_ENABLED", "false")]).unwrap().tls.is_none());
    }

    #[test]
    fn sni_tls_mode() {
        for (db, mode, tls, want) in [
            ("mongodb", "", "", Some((false, false))),
            ("mongodb", "terminate", "", Some((true, true))),
            ("mongodb", "terminate", "false", None), // terminate needs TLS
            ("redis", "terminate", "", Some((true, true))),
            ("redis", "", "", Some((true, false))),
            ("postgresql", "terminate", "", None), // always terminates, setting does not apply
            ("mariadb", "terminate", "", None),
            ("sqlserver", "", "", Some((true, false))),
            ("sqlserver", "terminate", "", None), // its backends need TLS
            ("sqlserver", "", "false", None),     // the password would be readable
            ("mongodb", "bogus", "", None),
        ] {
            let got = load(&[("DATABASE_TYPE", db), ("SNI_TLS_MODE", mode), ("TLS_ENABLED", tls)]);
            assert_eq!(got.ok().map(|c| (c.tls.is_some(), c.sni_terminate)), want, "{db} {mode} {tls}");
        }
    }

    #[test]
    fn discovery_and_kube_client() {
        let c = load(&[("STATIC_BACKENDS", "a=b:1")]).unwrap();
        assert_eq!((c.discovery, c.needs_kube()), (Discovery::Static, false));
        assert!(load(&[("STATIC_BACKENDS", "a=b:1"), ("TLS_SECRET_NAME", "s")]).unwrap().needs_kube());
        let c = load(&[("STATIC_BACKENDS", "a=b:1"), ("DISCOVERY_MODE", "Kubernetes")]).unwrap();
        assert_eq!(c.discovery, Discovery::Kubernetes);
        assert!(load(&[("DISCOVERY_MODE", "dns")]).is_err());
    }

    #[test]
    fn legacy_names() {
        assert_eq!(load(&[("POSTGRESQL_PROXY_START_PORT", "7000")]).unwrap().proxy_port, 7000);
        let c = load(&[("POSTGRESQL_PROXY_START_PORT", "7000"), ("PROXY_START_PORT", "7001")]).unwrap();
        assert_eq!(c.proxy_port, 7001);
        assert_eq!(load(&[("POD_NAMESPACE", "p")]).unwrap().namespace, "p");
        assert_eq!(load(&[("POD_NAMESPACE", "p"), ("NAMESPACE", "n")]).unwrap().namespace, "n");
    }

    #[test]
    fn unparsable_values() {
        let c = load(&[("MAX_CONNECTIONS", "many"), ("DEBUG", "yes"), ("TLS_ENABLED", "no")]).unwrap();
        assert_eq!((c.max_connections, c.debug, c.tls.is_some()), (10_000, false, true));
        assert_eq!(load(&[("MAX_CONNECTIONS", "-1")]).unwrap().max_connections, 0);
        assert!(load(&[("PROXY_START_PORT", "70000")]).is_err());
    }

    proptest! {
        /// Hostile values never panic, and what loads is consistent.
        #[test]
        fn arbitrary_environment(
            values in proptest::collection::hash_map(
                proptest::sample::select(vec![
                    "DATABASE_TYPE", "SNI_TLS_MODE", "DISCOVERY_MODE", "TLS_MODE", "TLS_ENABLED", "TLS_CERT_FILE",
                    "TLS_KEY_FILE", "TLS_SECRET_NAME", "TLS_RENEWAL_THRESHOLD_DAYS", "MAX_CONNECTIONS",
                    "DIAL_TIMEOUT_SECONDS", "PROXY_START_PORT", "STATIC_BACKENDS",
                ]),
                prop_oneof![
                    Just("terminate".to_owned()), Just("mongodb".to_owned()), Just("redis".to_owned()),
                    Just("file".to_owned()), Just("kubernetes".to_owned()), Just("false".to_owned()),
                    any::<i64>().prop_map(|n| n.to_string()), any::<String>(),
                ],
                0..8,
            )
        ) {
            if let Ok(c) = Config::from_lookup(|k| values.get(k).cloned()) {
                prop_assert!(!c.sni_terminate || c.tls.is_some());
                prop_assert!(!c.sni_terminate || !c.database_type.always_terminates());
            }
        }
    }
}

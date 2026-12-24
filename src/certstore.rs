//! Loads and persists the proxy's server certificate.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::Api;
use kube::api::PostParams;
use tracing::{info, warn};

use crate::tls::{Certificate, Pem, self_signed};

const SECRET_CERT: &str = "tls.crt";
const SECRET_KEY: &str = "tls.key";

/// Where the certificate is kept.
#[allow(clippy::large_enum_variant)] // there is one per process
pub enum Store {
    /// PEM files.
    File { cert: String, key: String },
    /// A `kubernetes.io/tls` Secret.
    Secret { api: Api<Secret>, name: String },
    /// Only for the life of the process.
    Memory(Mutex<Option<Pem>>),
}

impl Store {
    pub fn memory() -> Self {
        Self::Memory(Mutex::new(None))
    }

    async fn load(&self) -> Result<Certificate> {
        let pem = match self {
            Self::File { cert, key } => {
                let read = async |path| tokio::fs::read(path).await.with_context(|| format!("read {path}"));
                Pem { cert: read(cert).await?, key: read(key).await? }
            }
            Self::Secret { api, name } => {
                let mut data = api.get(name).await?.data.unwrap_or_default();
                let mut part = |key| data.remove(key).unwrap_or_default().0;
                Pem { cert: part(SECRET_CERT), key: part(SECRET_KEY) }
            }
            Self::Memory(pem) => pem.lock().unwrap().clone().context("no certificate yet")?,
        };
        Certificate::from_pem(&pem)
    }

    /// Persists a certificate. With `replace` false an existing Secret is not
    /// overwritten, so concurrent replicas converge on the first writer.
    async fn save(&self, pem: Pem, replace: bool) -> Result<()> {
        match self {
            Self::File { cert, key } => {
                write_file(cert, &pem.cert, 0o644).with_context(|| format!("write {cert}"))?;
                write_file(key, &pem.key, 0o600).with_context(|| format!("write {key}"))?;
            }
            Self::Secret { api, name } => {
                let mut secret = Secret { type_: Some("kubernetes.io/tls".into()), ..Default::default() };
                secret.metadata.name = Some(name.clone());
                secret.data = Some([(SECRET_CERT, pem.cert), (SECRET_KEY, pem.key)].map(own).into());
                if replace {
                    api.replace(name, &PostParams::default(), &secret).await?;
                } else {
                    api.create(&PostParams::default(), &secret).await?;
                }
            }
            Self::Memory(current) => *current.lock().unwrap() = Some(pem),
        }
        Ok(())
    }
}

fn own((key, value): (&str, Vec<u8>)) -> (String, ByteString) {
    (key.to_owned(), ByteString(value))
}

fn write_file(path: &str, data: &[u8], mode: u32) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(path)?.write_all(data)
}

/// Returns a usable certificate, generating (and storing) a self-signed one
/// when none exists, or when our own self-signed certificate is about to expire.
pub async fn ensure(store: &Store, auto_generate: bool, renewal_window: Duration) -> Result<Certificate> {
    let renewal = match store.load().await {
        Ok(cert) if auto_generate && cert.is_own_self_signed() && cert.expires_within(renewal_window) => true,
        Ok(cert) => return Ok(cert),
        Err(err) if !auto_generate => return Err(err.context("load certificate (TLS_AUTO_GENERATE=false)")),
        Err(_) => false,
    };
    info!(renewal, "generating self-signed certificate");
    if let Err(err) = store.save(self_signed()?, renewal).await {
        warn!(error = format!("{err:#}"), "storing certificate failed, reloading");
    }
    store.load().await
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const LONGER_THAN_VALIDITY: Duration = Duration::from_secs(400 * 86400);

    #[tokio::test]
    async fn generates_once_and_reuses() {
        let store = Store::memory();
        let first = ensure(&store, true, HOUR).await.unwrap();
        assert!(first.same_as(&ensure(&store, true, HOUR).await.unwrap()));
    }

    #[tokio::test]
    async fn renews_own_expiring_certificate() {
        let store = Store::memory();
        let first = ensure(&store, true, HOUR).await.unwrap();
        assert!(!first.same_as(&ensure(&store, true, LONGER_THAN_VALIDITY).await.unwrap()));
        // Not without permission to generate.
        let second = ensure(&store, true, HOUR).await.unwrap();
        assert!(second.same_as(&ensure(&store, false, LONGER_THAN_VALIDITY).await.unwrap()));
    }

    #[tokio::test]
    async fn foreign_certificate_is_never_replaced() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["db.example.com".to_owned()]).unwrap().self_signed(&key).unwrap();
        let pem = Pem { cert: cert.pem().into(), key: key.serialize_pem().into() };
        let store = Store::Memory(Mutex::new(Some(pem.clone())));
        // rcgen's default validity ends in 4096, so ask for a window beyond it.
        let window = Duration::from_secs(3000 * 366 * 86400);
        let got = ensure(&store, true, window).await.unwrap();
        assert!(got.expires_within(window) && got.same_as(&Certificate::from_pem(&pem).unwrap()));
    }

    #[tokio::test]
    async fn fails_without_auto_generate() {
        let err = ensure(&Store::memory(), false, HOUR).await.unwrap_err();
        assert!(err.to_string().contains("TLS_AUTO_GENERATE=false"));
    }

    #[tokio::test]
    async fn file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let store = Store::File { cert: path("tls.crt"), key: path("tls.key") };
        let created = ensure(&store, true, HOUR).await.unwrap();
        assert!(created.same_as(&store.load().await.unwrap()));
        let mode = std::fs::metadata(path("tls.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn unwritable_file_is_an_error() {
        let store = Store::File { cert: "/nonexistent/tls.crt".into(), key: "/nonexistent/tls.key".into() };
        assert!(ensure(&store, true, HOUR).await.is_err());
    }
}

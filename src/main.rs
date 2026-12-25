use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::Secret;
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::{Api, Client};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};

use xdatabase_proxy::certstore::{self, Store};
use xdatabase_proxy::config::{Config, DatabaseType, Discovery, Tls, TlsSource};
use xdatabase_proxy::discovery::Static;
use xdatabase_proxy::discovery::kubernetes::Kubernetes;
use xdatabase_proxy::gateway::{self, Login};
use xdatabase_proxy::health::{self, Ready};
use xdatabase_proxy::protocol::mysql::{MARIADB, MYSQL, TIDB};
use xdatabase_proxy::route::Resolver;
use xdatabase_proxy::server::{Handler, Server, listen};
use xdatabase_proxy::tls::{Connector, Terminator};
use xdatabase_proxy::{logging, mysql, postgres, sqlserver};

const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// From the signal to stop until the last session is cut.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(25);
const CERTIFICATE_REFRESH: Duration = Duration::from_secs(6 * 60 * 60);

fn main() -> ExitCode {
    let healthcheck = match std::env::args().nth(1).as_deref() {
        None => false,
        // Probes the local /health endpoint and exits (for container HEALTHCHECK).
        Some("-healthcheck" | "--healthcheck") => true,
        Some(arg) => {
            eprintln!("unknown argument {arg:?} (the only option is -healthcheck)");
            return ExitCode::from(2);
        }
    };
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("configuration error: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    if healthcheck {
        return if health::probe(config.health_port) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }

    tracing::subscriber::set_global_default(logging::subscriber(config.debug, std::io::stdout))
        .expect("the subscriber is set once");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let result = runtime.block_on(run(config));
    // Do not wait for blocking DNS lookups that are still running.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = format!("{err:#}"), "fatal");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> Result<()> {
    let (mut sigterm, mut sigint) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let shutdown = async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    };
    tokio::pin!(shutdown);
    info!(
        version = VERSION,
        discovery = config.discovery.as_str(),
        tls = config.tls.is_some(),
        "starting xdatabase-proxy"
    );

    let ready = Ready::default();
    match listen(config.health_port) {
        Ok(listener) => drop(tokio::spawn(health::serve(listener, ready.clone()))),
        Err(err) => error!(error = %err, "health server"),
    }

    let (resolver, tls) = tokio::select! {
        () = &mut shutdown => {
            info!("stopped");
            return Ok(());
        }
        prepared = prepare(&config) => prepared?,
    };

    let dial_timeout = config.dial_timeout;
    let login = match config.database_type {
        DatabaseType::Postgresql => {
            let handler = postgres::Handler { tls, resolver, dial_timeout };
            return serve(&config, handler, ready, shutdown).await;
        }
        DatabaseType::Mysql | DatabaseType::Mariadb | DatabaseType::Tidb => {
            let flavor = match config.database_type {
                DatabaseType::Mariadb => MARIADB,
                DatabaseType::Tidb => TIDB,
                _ => MYSQL,
            };
            let backend_tls = connector(&config, Connector::new)?;
            let handler = mysql::Handler { tls, backend_tls, resolver, dial_timeout, flavor };
            return serve(&config, handler, ready, shutdown).await;
        }
        DatabaseType::Sqlserver => {
            let tls = tls.context("sqlserver needs a certificate")?;
            let backend_tls = connector(&config, Connector::tds)?;
            let handler = sqlserver::Handler::new(tls, backend_tls, resolver, dial_timeout);
            return serve(&config, handler, ready, shutdown).await;
        }
        DatabaseType::Redis => Some(Login::Redis),
        DatabaseType::Clickhouse => Some(Login::Clickhouse),
        DatabaseType::Neo4j => Some(Login::Neo4j),
        DatabaseType::Mongodb | DatabaseType::Tls => None,
    };
    let handler = gateway::Handler { resolver, login, tls, terminate_sni: config.sni_terminate, dial_timeout };
    serve(&config, handler, ready, shutdown).await
}

/// Service discovery and the certificate: everything needed before clients may connect.
async fn prepare(config: &Config) -> Result<(Arc<dyn Resolver>, Option<Terminator>)> {
    let client = if config.needs_kube() {
        Some(kube_client(config).await.context("kubernetes client (outside a pod set KUBECONFIG)")?)
    } else {
        None
    };
    let resolver: Arc<dyn Resolver> = match (config.discovery, &client) {
        (Discovery::Kubernetes, Some(client)) => {
            Kubernetes::watch(
                client.clone(),
                config.watch_namespace.as_deref(),
                config.database_type.as_str(),
                config.cluster_domain.clone(),
                config.database_type.default_routing(),
                config.reject_duplicates,
            )
            .await?
        }
        _ => Arc::new(Static::parse(&config.static_backends)?),
    };
    let tls = match &config.tls {
        Some(tls) => Some(terminator(tls, client, &config.namespace).await?),
        None => {
            // SNI passthrough needs no certificate, so nothing is missing for mongodb and tls.
            if !matches!(config.database_type, DatabaseType::Mongodb | DatabaseType::Tls) {
                warn!("TLS is disabled, client connections will not be encrypted");
            }
            None
        }
    };
    Ok((resolver, tls))
}

async fn serve(config: &Config, handler: impl Handler, ready: Ready, shutdown: impl Future<Output = ()>) -> Result<()> {
    let listener = listen(config.proxy_port).with_context(|| format!("listen on port {}", config.proxy_port))?;
    ready.set(true);
    info!(port = %config.proxy_port, "listening");
    let delay = config.shutdown_delay;
    // Load balancers learn late that this instance stops, so clients keep coming for a moment.
    let shutdown = async {
        shutdown.await;
        if !delay.is_zero() {
            info!(seconds = delay.as_secs(), "stopping, still accepting connections");
            tokio::time::sleep(delay).await;
        }
    };
    let drain_timeout = DRAIN_TIMEOUT.saturating_sub(delay);
    let server = Server { handler, max_connections: config.max_connections, drain_timeout };
    server.serve(listener, shutdown).await;
    ready.set(false);
    info!("stopped");
    Ok(())
}

/// TLS to backends, with the certificate check of BACKEND_TLS_CA_FILE.
fn connector(config: &Config, new: fn(Option<&[u8]>) -> Result<Connector>) -> Result<Connector> {
    let pem = config.backend_tls_ca.as_ref().map(std::fs::read).transpose().context("BACKEND_TLS_CA_FILE")?;
    new(pem.as_deref()).context("BACKEND_TLS_CA_FILE")
}

/// Loads the certificate and refreshes it in the background, so renewed or
/// rotated certificates are picked up without a restart.
async fn terminator(tls: &Tls, client: Option<Client>, namespace: &str) -> Result<Terminator> {
    let store = match (&tls.source, client) {
        (TlsSource::File { cert, key }, _) => Store::File { cert: cert.clone(), key: key.clone() },
        (TlsSource::Kubernetes { secret }, Some(client)) => {
            Store::Secret { api: Api::<Secret>::namespaced(client, namespace), name: secret.clone() }
        }
        _ => Store::memory(),
    };
    let (auto_generate, window) = (tls.auto_generate, tls.renewal_window);
    let terminator = Terminator::new(certstore::ensure(&store, auto_generate, window).await?)?;
    let current = terminator.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CERTIFICATE_REFRESH).await;
            match certstore::ensure(&store, auto_generate, window).await {
                Ok(cert) => current.replace(cert),
                Err(err) => warn!(error = format!("{err:#}"), "certificate refresh failed"),
            }
        }
    });
    Ok(terminator)
}

/// Uses the pod's service account, or KUBECONFIG when set (VM/container runtimes).
async fn kube_client(config: &Config) -> Result<Client> {
    let kube_config = match &config.kubeconfig {
        None => kube::Config::incluster_env()?,
        Some(path) => {
            let options = KubeConfigOptions { context: config.kube_context.clone(), ..Default::default() };
            kube::Config::from_custom_kubeconfig(Kubeconfig::read_from(path)?, &options).await?
        }
    };
    Ok(Client::try_from(kube_config)?)
}

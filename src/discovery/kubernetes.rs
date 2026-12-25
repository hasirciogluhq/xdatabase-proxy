//! Resolves routes from labelled Services. A watch keeps an index by route in
//! memory, so a lookup never waits for the API server.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::Service;
use kube::runtime::{WatchStreamExt, watcher};
use kube::{Api, Client};
use tokio::sync::oneshot;
use tracing::{error, warn};

use crate::route::{Key, Resolver, Strategy};

const ENABLED: &str = "xdatabase-proxy-enabled";
const DATABASE_TYPE: &str = "xdatabase-proxy-database-type";
const DEPLOYMENT: &str = "xdatabase-proxy-deployment-id";
const POOLED: &str = "xdatabase-proxy-pooled";
const DESTINATION_PORT: &str = "xdatabase-proxy-destination-port";
const ROUTING: &str = "xdatabase-proxy-routing";

/// What the resolver needs to know about one Service.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    key: Key,
    name: String,
    namespace: String,
    /// The port, or the label value that matches none.
    port: Result<i32, String>,
    username: bool,
    sni: bool,
}

impl Endpoint {
    /// None for a Service that cannot be routed to: no deployment label or no port.
    fn new(service: &Service, defaults: &[Strategy]) -> Option<Self> {
        let label = |name| service.metadata.labels.as_ref()?.get(name).map(String::as_str).filter(|v| !v.is_empty());
        let ports = service.spec.as_ref()?.ports.as_deref()?;
        let first = ports.first()?;
        // A label that matches no port is an error, not a silent fallback to the first port.
        let port = match label(DESTINATION_PORT) {
            None => Ok(first.port),
            Some(want) => ports
                .iter()
                .find(|p| p.port.to_string() == want || p.name.as_deref() == Some(want))
                .map(|p| p.port)
                .ok_or_else(|| want.to_owned()),
        };
        // Without a (known) label the database type's defaults apply.
        let (username, sni) = match label(ROUTING) {
            Some("all") => (true, true),
            Some("username") => (true, false),
            Some("sni") => (false, true),
            _ => (defaults.contains(&Strategy::Username), defaults.contains(&Strategy::Sni)),
        };
        Some(Self {
            key: Key { deployment: label(DEPLOYMENT)?.to_owned(), pooled: label(POOLED) == Some("true") },
            name: service.metadata.name.clone()?,
            namespace: service.metadata.namespace.clone().unwrap_or_default(),
            port,
            username,
            sni,
        })
    }

    fn allows(&self, via: Strategy) -> bool {
        match via {
            Strategy::Username => self.username,
            Strategy::Sni => self.sni,
        }
    }
}

/// Services by route. Candidates are ordered by `namespace/name`.
#[derive(Default)]
struct Index {
    routes: HashMap<Key, BTreeMap<String, Endpoint>>,
    /// Route of every known Service, to find its old entry when labels change.
    services: HashMap<String, Key>,
}

impl Index {
    fn apply(&mut self, service: &Service, defaults: &[Strategy]) {
        self.delete(service);
        if let Some(endpoint) = Endpoint::new(service, defaults) {
            let id = id(service);
            self.services.insert(id.clone(), endpoint.key.clone());
            self.routes.entry(endpoint.key.clone()).or_default().insert(id, endpoint);
        }
    }

    fn delete(&mut self, service: &Service) {
        let id = id(service);
        if let Some(key) = self.services.remove(&id)
            && let Some(candidates) = self.routes.get_mut(&key)
        {
            candidates.remove(&id);
            if candidates.is_empty() {
                self.routes.remove(&key);
            }
        }
    }
}

fn id(service: &Service) -> String {
    let meta = &service.metadata;
    format!("{}/{}", meta.namespace.as_deref().unwrap_or_default(), meta.name.as_deref().unwrap_or_default())
}

pub struct Kubernetes {
    index: RwLock<Index>,
    cluster_domain: String,
    /// Strategies allowed for Services without the routing label.
    defaults: &'static [Strategy],
    /// Refuse a route that several Services claim, so that nobody can take over
    /// the clients of another Service by using its deployment id.
    reject_duplicates: bool,
    /// Ambiguous routes already reported, so the warning is logged once per
    /// distinct set of candidates instead of once per connection.
    warned: Mutex<HashSet<String>>,
}

impl Kubernetes {
    fn new(cluster_domain: String, defaults: &'static [Strategy], reject_duplicates: bool) -> Self {
        Self { index: RwLock::default(), cluster_domain, defaults, reject_duplicates, warned: Mutex::default() }
    }

    /// Starts watching and waits for the first complete list, so the proxy is
    /// never ready with an empty table. Without a namespace it watches all.
    pub async fn watch(
        client: Client,
        namespace: Option<&str>,
        database_type: &str,
        cluster_domain: String,
        defaults: &'static [Strategy],
        reject_duplicates: bool,
    ) -> Result<Arc<Self>> {
        let api: Api<Service> = match namespace {
            Some(ns) => Api::namespaced(client, ns),
            None => Api::all(client),
        };
        let selector = format!("{ENABLED}=true,{DATABASE_TYPE}={database_type}");
        let resolver = Arc::new(Self::new(cluster_domain, defaults, reject_duplicates));
        let (synced, first_sync) = oneshot::channel();
        tokio::spawn(resolver.clone().follow(api, selector, synced));
        first_sync.await.context("service watch failed to sync")?;
        Ok(resolver)
    }

    async fn follow(self: Arc<Self>, api: Api<Service>, selector: String, synced: oneshot::Sender<()>) {
        let mut synced = Some(synced);
        let mut events = watcher(api, watcher::Config::default().labels(&selector)).default_backoff().boxed();
        // A (re)list is collected aside; lookups use the old index until it is complete.
        let mut listing = Index::default();
        while let Some(event) = events.next().await {
            match event {
                Ok(watcher::Event::Init) => listing = Index::default(),
                Ok(watcher::Event::InitApply(service)) => listing.apply(&service, self.defaults),
                Ok(watcher::Event::InitDone) => {
                    *self.index.write().unwrap() = std::mem::take(&mut listing);
                    if let Some(synced) = synced.take() {
                        let _ = synced.send(());
                    }
                }
                Ok(watcher::Event::Apply(service)) => self.index.write().unwrap().apply(&service, self.defaults),
                Ok(watcher::Event::Delete(service)) => self.index.write().unwrap().delete(&service),
                Err(err) => warn!(error = format!("{:#}", anyhow::Error::from(err)), "service watch failed, retrying"),
            }
        }
        error!("service watch ended");
    }

    /// Reports a route that matches more than one Service. A missing
    /// xdatabase-proxy-pooled label counts as false, so a pooler Service
    /// without it shares the direct route and may win the name sort.
    fn warn_ambiguous(&self, key: &Key, via: Strategy, chosen: &str, candidates: String) {
        let id = format!("{}|{}|{via}|{candidates}", key.deployment, key.pooled);
        if self.warned.lock().unwrap().insert(id) {
            warn!(
                deployment = key.deployment,
                pooled = key.pooled,
                via = via.as_str(),
                chosen,
                candidates,
                "several services match one route, using the first by namespace/name; \
                 set {POOLED} or {ROUTING} to disambiguate",
            );
        }
    }
}

impl Resolver for Kubernetes {
    fn resolve(&self, key: &Key, via: Strategy) -> Result<String> {
        let index = self.index.read().unwrap();
        let Some(candidates) = index.routes.get(key) else {
            bail!("no service for deployment {:?} (pooled={})", key.deployment, key.pooled);
        };
        let allowed: Vec<_> = candidates.iter().filter(|(_, e)| e.allows(via)).collect();
        // Several services on one route: pick deterministically, but say so.
        let Some((chosen, endpoint)) = allowed.first() else {
            bail!("deployment {:?} is not routable via {via} (label {ROUTING})", key.deployment);
        };
        if allowed.len() > 1 {
            let ids = allowed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(",");
            if self.reject_duplicates {
                bail!("several services match deployment {:?} (pooled={}): {ids}", key.deployment, key.pooled);
            }
            self.warn_ambiguous(key, via, chosen, ids);
        }
        match &endpoint.port {
            Ok(port) => Ok(format!("{}.{}.svc.{}:{port}", endpoint.name, endpoint.namespace, self.cluster_domain)),
            Err(want) => bail!("service {chosen}: {DESTINATION_PORT} {want:?} matches no port"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
    use hyper::body::{Bytes, Frame};
    use hyper::{Request, Response};
    use k8s_openapi::api::core::v1::{ServicePort, ServiceSpec};
    use kube::client::Body;
    use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
    use proptest_derive::Arbitrary;
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::logging::capture::logs;

    fn service(name: &str, deployment: &str, extra: &[(&str, &str)]) -> Service {
        let port = |name: &str, port| ServicePort { name: Some(name.into()), port, ..Default::default() };
        let mut service = Service::default();
        service.metadata.name = Some(name.into());
        service.metadata.namespace = Some("ns".into());
        let labels = [(ENABLED, "true"), (DATABASE_TYPE, "postgresql"), (DEPLOYMENT, deployment)];
        let labels = labels.iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string()));
        service.metadata.labels = Some(labels.collect());
        service.spec =
            Some(ServiceSpec { ports: Some(vec![port("metrics", 9187), port("pg", 5432)]), ..Default::default() });
        service
    }

    fn resolver(services: &[Service]) -> Kubernetes {
        let k = Kubernetes::new("cluster.local".into(), &[Strategy::Username], false);
        for s in services {
            k.index.write().unwrap().apply(s, k.defaults);
        }
        k
    }

    fn direct(deployment: &str) -> Key {
        Key { deployment: deployment.into(), pooled: false }
    }

    fn pooled(deployment: &str) -> Key {
        Key { deployment: deployment.into(), pooled: true }
    }

    #[test]
    fn destination_port() {
        for (label, want) in [
            (None, Some(9187)),
            (Some(""), Some(9187)),
            (Some("pg"), Some(5432)),
            (Some("5432"), Some(5432)),
            (Some("pgg"), None), // must not fall back to the first (metrics) port
        ] {
            let extra: Vec<_> = label.map(|v| (DESTINATION_PORT, v)).into_iter().collect();
            let got = resolver(&[service("a", "db1", &extra)]).resolve(&direct("db1"), Strategy::Username);
            assert_eq!(got.ok(), want.map(|p| format!("a.ns.svc.cluster.local:{p}")), "{label:?}");
        }
    }

    /// The routing label (or the type's defaults) decides which strategies may reach a Service.
    #[test]
    fn routing_label() {
        for (label, username, sni) in [
            (None, true, false), // default for this type: username only
            (Some("bogus"), true, false),
            (Some("sni"), false, true),
            (Some("username"), true, false),
            (Some("all"), true, true),
        ] {
            let extra: Vec<_> = label.map(|v| (ROUTING, v)).into_iter().collect();
            let k = resolver(&[service("a", "d", &extra)]);
            let ok = |via| k.resolve(&direct("d"), via).is_ok();
            assert_eq!((ok(Strategy::Username), ok(Strategy::Sni)), (username, sni), "{label:?}");
        }
    }

    /// A Service without the pooled label is a direct endpoint, and a .pool
    /// login must fail loudly instead of falling through to it.
    #[test]
    fn missing_pooled_label_is_direct() {
        let k = resolver(&[service("orders-db", "orders", &[])]);
        assert!(k.resolve(&direct("orders"), Strategy::Username).is_ok());
        assert!(k.resolve(&pooled("orders"), Strategy::Username).is_err());
    }

    #[test]
    fn unroutable_services_are_ignored() {
        let mut no_ports = service("a", "db1", &[]);
        no_ports.spec = Some(ServiceSpec::default());
        let k = resolver(&[no_ports, service("b", "", &[])]);
        assert!(k.resolve(&direct("db1"), Strategy::Username).is_err());
        assert!(k.resolve(&direct(""), Strategy::Username).is_err());
    }

    /// A pooler whose pooled label was forgotten shares the direct route. The
    /// pick stays deterministic, and the ambiguity is reported once.
    #[test]
    fn ambiguous_route_is_reported_once() {
        let k = resolver(&[
            service("db-prod-postgres", "db-prod", &[(POOLED, "false")]),
            service("db-prod-pgbouncer", "db-prod", &[]),
        ]);
        let lines = logs(false, || {
            for _ in 0..3 {
                let addr = k.resolve(&direct("db-prod"), Strategy::Username).unwrap();
                assert!(addr.starts_with("db-prod-pgbouncer.ns."), "{addr}");
            }
        });
        assert_eq!(lines.len(), 1);
        assert!(lines[0]["msg"].as_str().unwrap().starts_with("several services match one route"));
        assert_eq!(lines[0]["chosen"], "ns/db-prod-pgbouncer");
        assert_eq!(lines[0]["candidates"], "ns/db-prod-pgbouncer,ns/db-prod-postgres");
    }

    #[test]
    fn duplicates_can_be_rejected() {
        let mut thief = service("a", "orders", &[]);
        thief.metadata.namespace = Some("aaa".into());
        let mut k = resolver(&[
            service("orders", "orders", &[]),
            service("pooler", "orders", &[(POOLED, "true")]),
            service("by-name", "orders", &[(ROUTING, "sni")]),
        ]);
        k.reject_duplicates = true;
        let owner = "orders.ns.svc.cluster.local:9187";
        // Another pooled flag or strategy is another route.
        assert_eq!(k.resolve(&direct("orders"), Strategy::Username).unwrap(), owner);

        k.index.write().unwrap().apply(&thief, k.defaults);
        let err = k.resolve(&direct("orders"), Strategy::Username).unwrap_err().to_string();
        assert!(err.contains("aaa/a,ns/orders"), "{err}");
        assert!(k.resolve(&pooled("orders"), Strategy::Username).is_ok());
        assert!(k.resolve(&direct("orders"), Strategy::Sni).is_ok());

        k.index.write().unwrap().delete(&thief);
        assert_eq!(k.resolve(&direct("orders"), Strategy::Username).unwrap(), owner);
    }

    #[derive(Clone, Debug, Arbitrary)]
    struct Change {
        #[proptest(regex = "[ab]")]
        name: String,
        #[proptest(regex = "[xy]?")]
        deployment: String,
        pooled: bool,
        delete: bool,
    }

    proptest! {
        /// After any sequence of changes the index equals one built from scratch.
        #[test]
        fn index_follows_changes(changes: Vec<Change>) {
            let mut index = Index::default();
            let mut model = BTreeMap::new();
            for c in changes {
                let s = service(&c.name, &c.deployment, &[(POOLED, if c.pooled { "true" } else { "false" })]);
                if c.delete {
                    index.delete(&s);
                    model.remove(&c.name);
                } else {
                    index.apply(&s, &[]);
                    model.insert(c.name, s);
                }
            }
            let mut fresh = Index::default();
            model.values().for_each(|s| fresh.apply(s, &[]));
            prop_assert_eq!(&index.routes, &fresh.routes);
            prop_assert_eq!(&index.services, &fresh.services);
            prop_assert!(index.routes.values().all(|c| !c.is_empty()));
        }
    }

    /// The real watcher against a fake API server: list, then add and delete events.
    #[tokio::test]
    async fn follows_the_api_server() {
        let (events, watch) = mpsc::unbounded_channel::<serde_json::Value>();
        let watch = Arc::new(Mutex::new(Some(watch)));
        let api_server =
            tower::service_fn(move |req: Request<Body>| {
                let query = req.uri().query().unwrap_or_default().to_owned();
                assert_eq!(req.uri().path(), "/api/v1/services");
                assert!(query.contains(
                    "labelSelector=xdatabase-proxy-enabled%3Dtrue%2Cxdatabase-proxy-database-type%3Dpostgresql"
                ));
                let body: BoxBody<Bytes, Infallible> = if query.contains("watch=true") {
                    match watch.lock().unwrap().take() {
                        Some(watch) => {
                            BodyExt::boxed(StreamBody::new(futures_util::stream::unfold(watch, async |mut w| {
                                let line = format!("{}\n", w.recv().await?);
                                Some((Ok(Frame::data(Bytes::from(line))), w))
                            })))
                        }
                        None => BodyExt::boxed(StreamBody::new(futures_util::stream::pending())),
                    }
                } else {
                    let list = json!({
                        "apiVersion": "v1", "kind": "ServiceList", "metadata": {"resourceVersion": "1"},
                        "items": [service("a", "db1", &[])],
                    });
                    BodyExt::boxed(Full::from(list.to_string()))
                };
                async move { Ok::<_, Infallible>(Response::new(body)) }
            });
        let client = Client::new(api_server, "default");
        let k = Kubernetes::watch(client, None, "postgresql", "cluster.local".into(), &[Strategy::Username], false);
        let k = tokio::time::timeout(Duration::from_secs(5), k).await.unwrap().unwrap();
        assert_eq!(k.resolve(&direct("db1"), Strategy::Username).unwrap(), "a.ns.svc.cluster.local:9187");

        let event = |kind: &str, s: Service, version: &str| {
            let mut object = serde_json::to_value(s).unwrap();
            object["metadata"]["resourceVersion"] = version.into();
            json!({"type": kind, "object": object})
        };
        events.send(event("ADDED", service("b", "db2", &[(POOLED, "true"), (DESTINATION_PORT, "pg")]), "2")).unwrap();
        events.send(event("DELETED", service("a", "db1", &[]), "3")).unwrap();
        for _ in 0..200 {
            if k.resolve(&direct("db1"), Strategy::Username).is_err() {
                assert_eq!(k.resolve(&pooled("db2"), Strategy::Username).unwrap(), "b.ns.svc.cluster.local:5432");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("events were not applied");
    }
}

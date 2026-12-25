# XDatabase Proxy

![xdatabase-proxy banner](static/images/banner-en.jpeg)

A small database connection router written in Rust, for PostgreSQL (and compatibles), MySQL, MariaDB, Redis, Valkey, KeyDB, Dragonfly, ClickHouse, Neo4j, SQL Server, MongoDB and any TLS-first protocol. Clients connect to one endpoint and the proxy picks the backend from the **username** in the login or from the **TLS server name (SNI)**. It runs in Kubernetes, containers, VMs and bare metal.

```
postgresql://user.<deployment>[.pool]@proxy:5432/db
```

- `user.db-prod` → service of deployment `db-prod` (direct)
- `user.db-prod.pool` → the pooled service (pgbouncer, odyssey, …) of the same deployment
- Plain `user` with TLS host `db-prod.pool.example.com` → the same pooled service, chosen by SNI when the Service allows it (`xdatabase-proxy-routing: sni` or `all`; also works with PostgreSQL 17 `sslnegotiation=direct`)

The proxy strips the routing suffix before forwarding, so the backend sees plain `user`. If `database` is empty or equals the full login (psql's default), it becomes `postgres`.

Full documentation: https://hasirciogluhq.github.io/xdatabase-proxy/ (sources in [docs/](docs)): [getting started](docs/getting-started.md), per-database guides for [PostgreSQL](docs/databases/postgresql.md), [MySQL and MariaDB](docs/databases/mysql.md), [Redis](docs/databases/redis.md), [ClickHouse](docs/databases/clickhouse.md), [Neo4j](docs/databases/neo4j.md), [SQL Server](docs/databases/sqlserver.md) and [MongoDB/TLS](docs/databases/mongodb.md), [configuration](docs/configuration.md), [upgrading](docs/upgrading.md).

## Supported databases

| Database | `DATABASE_TYPE` | Routing | Status |
| --- | --- | --- | --- |
| PostgreSQL | `postgresql` | Login `user.deployment[.pool]`, TLS terminated by the proxy | ✅ Supported |
| PostgreSQL-compatible: CockroachDB, YugabyteDB, TimescaleDB, Citus, Greenplum, QuestDB, CrateDB (Aurora/AlloyDB PostgreSQL need nothing special) | `postgresql` or the product name (`cockroachdb`, `yugabytedb`, `timescaledb`, `citus`, `greenplum`, `questdb`, `cratedb`) | Same as PostgreSQL | ✅ Same code path. Wire handling is covered by tests; not yet run against the real products |
| MySQL, MariaDB, TiDB | `mysql`, `mariadb`, `tidb` | Login `user.deployment[.pool]`, TLS terminated by the proxy. Services use the label `mysql` | ✅ Supported, e2e-tested with real MySQL 8.4, MariaDB 11.4 and TiDB 8.5 |
| Redis | `redis` | Login `user.deployment[.pool]` in `AUTH`/`HELLO … AUTH`, and/or TLS SNI passthrough | ✅ Supported, e2e-tested with real Redis |
| Valkey | `valkey` or `redis` | Same as Redis, Services keep the label `redis` | ✅ Supported, e2e-tested with real Valkey 8 |
| KeyDB | `keydb` or `redis` | Same as Redis, Services keep the label `redis` | ✅ Supported, e2e-tested with real KeyDB 6.3 |
| Dragonfly | `dragonfly` or `redis` | Same as Redis, Services keep the label `redis` | ✅ Supported, e2e-tested with real Dragonfly 2.2 |
| ClickHouse (native protocol) | `clickhouse` | Login in the Hello packet, and/or TLS SNI passthrough | ✅ Supported, e2e-tested with real ClickHouse |
| Neo4j (Bolt) | `neo4j` | Login `user.deployment[.pool]`, and/or TLS SNI passthrough | ✅ Supported, e2e-tested with real Neo4j 5 Community. Username routing needs a server that knows the client's Bolt version ([details](docs/databases/neo4j.md#bolt-versions)) |
| SQL Server | `sqlserver` or `mssql` | Login `user.deployment[.pool]`, TLS on both sides of the proxy; "strict" connections by TLS SNI passthrough | ✅ Supported for SQL Server logins, e2e-tested with real SQL Server 2022 |
| MongoDB, any TLS-first protocol | `mongodb`, `tls` | TLS SNI `deployment[.pool].your-domain`, passed through to the backend | ✅ Supported, e2e-tested with real MongoDB 8 (passthrough and terminate) |

One proxy instance serves one `DATABASE_TYPE`. Which routing strategy (username or SNI) may reach a route is chosen by the cluster administrator with the Service label `xdatabase-proxy-routing: username | sni | all`; without it each type has a default. Details: [Routing strategies](docs/routing-strategies.md).

**TLS handling:** PostgreSQL, MySQL and MariaDB, and username routing for Redis, ClickHouse and Neo4j, terminate TLS at the proxy. SNI routes default to passthrough (the backend terminates TLS and the client sees the backend's certificate) and can terminate at the proxy with `SNI_TLS_MODE=terminate` (the backend may then be plain TCP).

**MongoDB limits:** routing needs the client to use TLS and send the server name (SNI); plaintext connections or clients without SNI are closed. Routing by username is not possible, because MongoDB sends the user only after the server answered `hello`. With passthrough the client must trust the backend's certificate (or use options like `tlsAllowInvalidCertificates` for a self-signed one); with `SNI_TLS_MODE=terminate` it sees the proxy's certificate.

## Roadmap & a promise

As promised, XDatabase Proxy is no longer just a PostgreSQL router: MySQL, MariaDB, Redis, ClickHouse, Neo4j, SQL Server, MongoDB and any TLS-first protocol are now in, along with SNI routing and TLS termination or passthrough.

And here is a new promise: if I make it, this will grow into a truly universal database proxy. Every top-tier database will get first-class support, and the goal is for it to become an indispensable tool for platforms.

Next up: wider real-world testing of the PostgreSQL-compatible and ClickHouse paths. Ideas, bug reports and contributions are very welcome, see [CONTRIBUTING.md](CONTRIBUTING.md).

## How it is built

| Concern | Implementation |
| --- | --- |
| PostgreSQL wire protocol | Small bounded reader for the startup phase only; everything after it is copied untouched |
| MySQL / MariaDB login | The proxy greets the client, then lets it prove its password to the real server; it never decides about a password |
| Redis / ClickHouse login | Small bounded readers for the first `AUTH`/`HELLO` command and the native Hello packet |
| Neo4j login | Bolt version agreed with both sides, small bounded reader for the `HELLO`/`LOGON` messages |
| SQL Server login | Small bounded reader for PRELOGIN and LOGIN7, with TLS inside TDS packets |
| SNI | ClientHello peeked with [`rustls`](https://github.com/rustls/rustls), then passed through or terminated |
| Kubernetes | [`kube`](https://github.com/kube-rs/kube) watcher with a route index (no polling, O(1) lookup) |
| Logging | `tracing` (JSON) |
| TLS | `rustls` with `aws-lc-rs`, self-signed ECDSA P-256 generated on demand, TLS ≥ 1.2 |

Written in Rust. `src/` holds one module per concern (`server`, `stream`, `postgres`, `mysql`, `sqlserver`, `gateway`, `bolt`, `protocol`, `route`, `discovery`, `tls`, `certstore`, `config`, `health`, `logging`), `tests/` the integration tests.

## Deployment

All manifests are Kustomize bases under [`kubernetes/`](kubernetes):

| Path | What it deploys |
| --- | --- |
| `kubernetes/base` | Namespace, ServiceAccount, least-privilege RBAC (`list/watch services`, own TLS secret only) |
| `kubernetes/production/nodeport` | 3-replica Deployment, `NodePort` Service (30432, `externalTrafficPolicy: Local`), PDB |
| `kubernetes/production/daemonset-hostport` | DaemonSet, one proxy per node on `hostPort 5432`, no Service hop |
| `kubernetes/development` | 1 replica, debug logs, in-memory TLS, `-development` image |
| `kubernetes/test` | Throw-away PostgreSQL with the discovery labels |

```bash
kubectl apply -k kubernetes/production/nodeport          # or .../daemonset-hostport
kubectl apply -k kubernetes/development && kubectl apply -n xdatabase-proxy -f kubernetes/test/postgresql.yaml
```

Pin the image to a version tag (`X.Y.Z` or `X.Y`; image tags have no `v`) or digest in production. Images are multi-arch, distroless, non-root, and published with SBOM and provenance attestations.

**Container / VM** (static routing, no Kubernetes needed):

<!-- x-release-please-start-version -->
```bash
docker run -p 5432:5432 -e STATIC_BACKENDS="db1=db.internal:5432,db1.pool=db.internal:6432" \
  ghcr.io/hasirciogluhq/xdatabase-proxy:2.6.0
```
<!-- x-release-please-end -->

For Kubernetes discovery outside a cluster set `KUBECONFIG` (and optionally `KUBE_CONTEXT`).

## Service discovery (Kubernetes)

Label a Service and it becomes routable:

| Label | Meaning |
| --- | --- |
| `xdatabase-proxy-enabled: "true"` | opt in |
| `xdatabase-proxy-database-type: postgresql` | protocol, must equal the proxy's `DATABASE_TYPE` (`postgresql`, `mysql`, `redis`, `clickhouse`, `neo4j`, `sqlserver`, `mongodb`, `tls`) |
| `xdatabase-proxy-deployment-id: <id>` | routing key |
| `xdatabase-proxy-pooled: "true"` | pooled endpoint (default `false`) |
| `xdatabase-proxy-destination-port: <port or name>` | optional, defaults to the first port; a value matching no port is an error |
| `xdatabase-proxy-routing: username \| sni \| all` | optional, which strategies may reach the Service; default depends on the database type |

If several Services share a route, the one with the lowest `namespace/name` wins and the proxy logs one warning naming every candidate. With `DUPLICATE_ROUTES=reject` such a route is refused instead, so nobody can take over the clients of another Service. Recommended for shared clusters.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `DATABASE_TYPE` | `postgresql` | `postgresql` (or a compatible product name), `mysql`, `mariadb`, `tidb`, `redis` (or `valkey`, `keydb`, `dragonfly`), `clickhouse`, `neo4j`, `sqlserver`, `mongodb`, `tls` |
| `SNI_TLS_MODE` | `passthrough` | `passthrough` or `terminate` for SNI routes (not for `postgresql`, `mysql` and `sqlserver`); `terminate` needs `TLS_ENABLED=true` |
| `PROXY_START_PORT` | `5432` | Listener port |
| `HEALTH_SERVER_PORT` | `8080` | `/health` (liveness), `/ready` (readiness) |
| `DEBUG` | `false` | Debug logging |
| `MAX_CONNECTIONS` | `10000` | Concurrent client limit (`0` = unlimited) |
| `DIAL_TIMEOUT_SECONDS` | `5` | Backend resolve + dial timeout |
| `SHUTDOWN_DELAY_SECONDS` | `5` in a pod, else `0` | Still accept clients this long after SIGTERM (at most 20) |
| `DISCOVERY_MODE` | auto | `static` if `STATIC_BACKENDS` is set, else `kubernetes` |
| `STATIC_BACKENDS` | – | `deployment[.pool]=host:port,…` |
| `WATCH_NAMESPACE` | all | Restrict discovery to one namespace (then a Role is enough) |
| `CLUSTER_DOMAIN` | `cluster.local` | Used to build service DNS names |
| `DUPLICATE_ROUTES` | `first` | Several Services on one route: `first` uses the first by `namespace/name`, `reject` refuses the connection |
| `KUBECONFIG`, `KUBE_CONTEXT` | – | Kubernetes access outside a pod |
| `NAMESPACE` | pod namespace | Namespace of the TLS secret |
| `TLS_ENABLED` | `true` | Offer TLS to clients; forced off for `mongodb`/`tls` in passthrough mode |
| `TLS_MODE` | auto | `file` (if `TLS_CERT_FILE`), `kubernetes` (if `TLS_SECRET_NAME`), else `memory` |
| `TLS_CERT_FILE`, `TLS_KEY_FILE` | – | Certificate files |
| `TLS_SECRET_NAME` | – | `kubernetes.io/tls` Secret (created if missing) |
| `BACKEND_TLS_CA_FILE` | – | Certificate authorities (PEM file) to check the backends of `mysql`, `mariadb`, `tidb` and `sqlserver` with; empty accepts any certificate |
| `TLS_AUTO_GENERATE` | `true` | Generate a self-signed cert when none exists |
| `TLS_RENEWAL_THRESHOLD_DAYS` | `30` | Re-issue **our own** self-signed cert this long before expiry; certificates you provide are never replaced |

Certificates are re-checked every 6 hours and hot-swapped, so cert-manager rotations need no restart.

## Hardening

- Startup packets are size-limited (10 kB), startup has a 10 s deadline, negotiation attempts are capped (no recursion).
- MySQL/Redis/ClickHouse/Neo4j/SQL Server logins and TLS ClientHellos are read with fixed size limits and a 10 s deadline.
- Connection cap, graceful shutdown: after SIGTERM a pod still accepts clients for 5 s, so rolling updates lose no connection, and sessions get 25 s to finish.
- Startup parameters and passwords are never logged.
- Memory-safe Rust, `unsafe` is forbidden in this crate. The parsers of untrusted bytes are property tested with proptest and model checked with [Kani](https://github.com/model-checking/kani).
- `cargo audit` and Trivy in CI, Dependabot for crates, actions and base image.
- Pods run non-root with a read-only filesystem and all capabilities dropped.
- `CancelRequest` is not routable (it carries no user); clients simply fall back to their own timeout.

## Development

rustup installs the Rust version in `rust-toolchain.toml` by itself.

```bash
cargo test                  # unit, property and integration tests
cargo clippy --all-targets -- -D warnings
cargo kani                  # proofs for the parsers
scripts/dev-run.sh          # proxy on :6432 → postgres on localhost:5432
scripts/e2e.sh              # real databases in Docker
scripts/local-deploy.sh     # build, load and deploy to a local cluster
```

CI (`.github/workflows/ci.yaml`): format, Clippy, tests, Kani proofs, `cargo audit`, manifest rendering, image build + scan, and `scripts/e2e.sh` as a matrix job against real PostgreSQL, MySQL, MariaDB, TiDB, Redis, Valkey, KeyDB, Dragonfly, ClickHouse, SQL Server, MongoDB and Neo4j.

## Releases

`main` is the only long-lived branch, and [release-please](https://github.com/googleapis/release-please) manages every release from it:

1. Pull requests with [Conventional Commit](https://www.conventionalcommits.org) messages (`fix:`, `feat:`, `feat!:`) are merged into `main`.
2. release-please keeps a release pull request open with the next version and `CHANGELOG.md`.
3. Merging it tags the version, runs the full CI, publishes the multi-arch image (SBOM + provenance) and then the GitHub release.

Details: [docs/development.md](docs/development.md).

## License

Licensed under the [Apache License 2.0](LICENSE), free for any use including commercial; no fees or revenue limits. Contributing: [CONTRIBUTING.md](CONTRIBUTING.md). Conduct: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Security: [SECURITY.md](SECURITY.md). Help: [SUPPORT.md](SUPPORT.md). Issues: https://github.com/hasirciogluhq/xdatabase-proxy/issues

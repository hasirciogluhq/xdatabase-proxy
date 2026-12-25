AGENTS.md

Guide for AI coding agents working on this repository. Read this first. It is short on purpose. Details live in the docs folder.

PROJECT

XDatabase Proxy is a database connection router written in Rust. A client logs in as user.deployment or user.deployment.pool, or connects to the host deployment[.pool].domain with TLS. The proxy reads that name, finds the backend address, terminates TLS or passes it through, rewrites the login to the plain user name and then copies bytes both ways. It does not parse SQL and does not authenticate users. Login based routing supports PostgreSQL, MySQL (and MariaDB, TiDB), Redis (also Valkey, KeyDB and Dragonfly), ClickHouse, Neo4j and SQL Server. MongoDB and other TLS-first protocols use SNI routing only. PostgreSQL-compatible products use the PostgreSQL handler.

One crate, xdatabase-proxy: a library with a thin binary. The Rust version is the one in rust-toolchain.toml.

LAYOUT

src/main.rs wires everything, handles signals, builds the Kubernetes client.
src/config.rs reads environment variables and validates them. It also holds the default routing strategies per database type.
src/server.rs is a generic TCP server with a connection limit, accept back-off and graceful shutdown.
src/stream.rs has the peekable stream, dialling and the bidirectional pipe.
src/postgres.rs is the PostgreSQL handler: startup negotiation, user parsing, dial, pipe.
src/mysql.rs is the MySQL and MariaDB handler: own greeting, TLS on both sides, login repeated at the backend, authentication messages carried until the server decides.
src/sqlserver.rs is the SQL Server handler: PRELOGIN, TLS inside TDS packets on both sides, LOGIN7. It hands strict (TDS 8) connections to the gateway.
src/gateway.rs routes Redis, ClickHouse, Neo4j, MongoDB and generic TLS connections: SNI passthrough or username routing.
src/bolt.rs is the login phase of Neo4j, called by the gateway: version agreement with both sides, HELLO and LOGON.
src/protocol.rs and src/protocol hold the parsers of the first client message: postgres, mysql (the whole login), redis, clickhouse, bolt (Neo4j), tds (SQL Server) and tls (ClientHello).
src/route.rs holds the routing key, strategies (username, sni) and the resolver contract.
src/discovery.rs has the static table, src/discovery/kubernetes.rs the Service watcher and its route index.
src/tls.rs creates and inspects self-signed certificates and builds the TLS acceptors. It also opens TLS to backends (Connector).
src/certstore.rs stores certificates in a file, a Kubernetes Secret or memory.
src/health.rs serves health and ready. src/logging.rs writes the JSON logs.
tests holds integration tests: handlers over real sockets (postgres.rs, mysql.rs, sqlserver.rs, gateway.rs, bolt.rs) and the real binary (binary.rs).
kubernetes holds Kustomize bases: base, production/nodeport, production/daemonset-hostport, development, test.
scripts holds dev-run.sh, local-deploy.sh, e2e-kind.sh (the manifests in a kind cluster) and e2e.sh (real databases in Docker, queried with their own CLIs). e2e.sh runs e2e_redis_security.py, e2e_mysql_security.py, e2e_neo4j_security.py and e2e_sqlserver_security.py, which attack Redis-compatible servers, MySQL and MariaDB, Neo4j and SQL Server through the proxy (Python standard library only).
docs is the documentation site, built with Jekyll and just-the-docs.
static/images holds banners and a screenshot.
.github/workflows holds ci.yaml, release-please.yaml, publish.yaml and pages.yaml.

Rule: parsers in src/protocol are pure functions from bytes to a result. They do no I/O.

WHERE TO READ MORE

Overview: docs/index.md
Core model (route key, strategies, resolvers, TLS ownership): docs/concepts.md
Per-database behaviour and limits: docs/databases/ (postgresql, mysql, redis, clickhouse, neo4j, sqlserver, mongodb)
Version changes and upgrade checks: docs/upgrading.md
Labels and log messages: docs/reference/labels.md, docs/reference/log-messages.md
Common questions: docs/faq.md
Routing strategies per database and the Service label: docs/routing-strategies.md
How a connection flows: docs/architecture.md
Login format and errors: docs/connection-routing.md
Every environment variable: docs/configuration.md
Labels and discovery rules: docs/service-discovery.md
Certificates: docs/tls.md
Deploy targets: docs/deployment/index.md, docs/deployment/kubernetes.md, docs/deployment/container-and-vm.md
Typical setups: docs/use-cases.md
Threat model and hardening: docs/security.md
Health, logs, troubleshooting: docs/operations.md
Tests, CI, release, doc rules: docs/development.md
History of changes: CHANGELOG.md
Contribution process: CONTRIBUTING.md. Conduct: CODE_OF_CONDUCT.md. Vulnerability reporting: SECURITY.md. Help: SUPPORT.md. License: Apache-2.0 (LICENSE, NOTICE). It is free for commercial use; do not add paid or revenue-based terms.

COMMANDS

Run all tests: cargo test
Format check: cargo fmt --check
Static checks: cargo clippy --all-targets -- -D warnings
Model checking of the parsers: cargo kani (install: cargo install --locked kani-verifier, then cargo kani setup)
Run locally: scripts/dev-run.sh
End-to-end tests with real databases in Docker: scripts/e2e.sh (E2E_ONLY selects postgres, mysql, mariadb, tidb, redis, valkey, keydb, dragonfly, clickhouse, mongodb, neo4j and the opt-in set sqlserver, which accepts Microsoft's licence for the Developer edition; see docs/development.md for image variables)
End-to-end test in a kind cluster: E2E_BINARY=path/to/static/binary scripts/e2e-kind.sh
Render a manifest variant: kubectl kustomize kubernetes/production/nodeport
Vulnerability scan: cargo audit

CODING RULES

Write the simplest code that works. Prefer the standard library. Use maintained crates for TLS (rustls), HTTP (hyper) and Kubernetes (kube watcher) instead of writing them again. Only the first message of each database protocol is parsed by hand. Such a parser must have a size limit, unit tests, a proptest and a Kani proof.
unsafe code is forbidden.
Add a dependency only when it removes real code and has a good maintenance record. Keep Cargo.toml small, disable default features that are not needed, and commit Cargo.lock.
No factory or strategy layers without a second implementation that needs them. Traits exist only for that.
Log with tracing. Never log startup parameters, passwords or backend addresses to clients.
Treat everything a client sends before login as hostile: bound sizes, set deadlines, cap loops.
Match the style of the surrounding code and keep comments short and useful.

BEHAVIOUR TO PRESERVE

Routing strategies: username and sni. The Service label xdatabase-proxy-routing (username, sni or all) decides which may reach a Service; without it the defaults in src/config.rs apply (postgresql and mysql username, redis, clickhouse, neo4j and sqlserver both, mongodb and tls sni). PostgreSQL always reads the username; the TLS server name is used only if the login has no deployment and the label enables sni. Gateway order for TLS: enabled SNI route first (passthrough), else terminate TLS and route by username. Redis needs AUTH or HELLO AUTH as first command. Neo4j: the proxy picks the Bolt version before it knows the backend and refuses a backend that does not agree on the same one; it never continues on another. SQL Server reads the username first and falls back to the TLS server name like PostgreSQL; it needs TLS_ENABLED=true, demands full encryption from clients and backends, and never sends a login without it. BACKEND_TLS_CA_FILE turns on the check of the backend certificates of SQL Server and MySQL. SNI_TLS_MODE passthrough (default) or terminate decides who ends TLS for SNI routes; username routing always terminates at the proxy. Direct TLS (first byte 0x16, ALPN postgresql) is supported. DATABASE_TYPE names of PostgreSQL-compatible products map to postgresql, valkey, keydb and dragonfly map to redis, mariadb and tidb use the label mysql. The Service label is the mapped name.

MySQL: the server speaks first, so the proxy greets with its own random nonce, drops the client's first proof and lets the backend ask for a new one. The backend connection uses TLS exactly when the client does and the backend can. A full password may pass only if both sides use TLS. Bytes sent before the TLS handshake are never read as a login. The greeting offers only flags that all supported servers share; do not add one that changes the wire format. A login that the client gives up ends with a wrong password at the backend, not with a disconnect. The server name routes only a login without a deployment.

Last dot separated part of the user is the deployment, unless it is the word pool, then the part before it is. The proxy sends the plain user to the backend.
PostgreSQL: if database is empty or equals the full login, the backend gets postgres.
Kubernetes Services are routable only with labels xdatabase-proxy-enabled true, xdatabase-proxy-database-type equal to DATABASE_TYPE and xdatabase-proxy-deployment-id. Label xdatabase-proxy-pooled defaults to false. Several Services on one route: lowest namespace/name wins and one warning is logged; with DUPLICATE_ROUTES=reject the route is refused. A destination-port label matching no port is an error.
The proxy never overwrites a certificate it did not create.
Sessions get 25 seconds after SIGTERM. In a pod new clients are accepted for the first 5 of them (SHUTDOWN_DELAY_SECONDS), because Kubernetes moves the traffic late. Pod grace period must stay longer than 25 seconds.
Configuration is environment variables only. Removed variables are listed in docs/configuration.md.

TESTING

Every behaviour change needs a test. Handler tests use real local sockets and a fake backend. Property tests use proptest, with derive(Arbitrary) for structured input. Kani proofs live in the module they prove, behind cfg(kani). Discovery tests use a fake API server in process. Do not add tests that need external services to cargo test. Real database tests live in scripts/e2e.sh and run in the e2e matrix job of ci.yaml. Add a check there when routing behaviour changes, and in scripts/e2e-kind.sh when Kubernetes behaviour changes. Use the latest major versions of GitHub Actions.

WORKFLOW RULES FOR EVERY CHANGE

1. Update the matching page in docs.
2. Use Conventional Commit messages (feat, fix, deps, docs, ci, test, refactor, chore; ! or a BREAKING CHANGE footer for breaking changes). release-please derives the version and CHANGELOG.md from them, so do not edit CHANGELOG.md or versions by hand.
3. Update this file when layout, commands, variables or rules change.
4. Run cargo fmt, clippy and the tests before finishing, and cargo kani when a parser changed.
5. Do not commit or push unless the user asks.

Branches: main is the only long-lived branch. Changes reach it through pull requests from short-lived branches. release-please keeps a release pull request open on main; merging it creates the v tag, the image and the GitHub release. Version numbers in README and docs that it must update stand between x-release-please markers.
Image names in static/images are banner-en.jpeg, banner-tr.jpeg, banner-default.jpeg and psql-tls-connection.png. Use descriptive lowercase names with hyphens for new files.

PUBLISHING

docs are deployed to GitHub Pages by pages.yaml on pushes to main. The repository setting Pages source must be GitHub Actions. This is a one-time manual step.

KNOWN LIMITS

CancelRequest is not routed. The proxy to backend hop is plain TCP unless SNI passthrough or SQL Server is used, or a MySQL client uses TLS; the backend certificate is verified only with BACKEND_TLS_CA_FILE. MySQL: no compression, change user only with the plain name, Ctrl+C does nothing, the server sees the proxy's address. SQL Server: no Windows or Entra login, and redirects to another server are refused. Self-signed certificates do not pass verify-full.

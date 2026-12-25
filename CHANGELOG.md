# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [2.6.0](https://github.com/hasirciogluhq/xdatabase-proxy/compare/v2.5.0...v2.6.0) (2026-12-25)


### Features

* DUPLICATE_ROUTES=reject refuses a deployment id that several Services claim ([8d4808e](https://github.com/hasirciogluhq/xdatabase-proxy/commit/8d4808ea6615843815f827a4b985b7bc9e627530))
* lossless rolling updates and protection against duplicate deployment ids ([046a2f9](https://github.com/hasirciogluhq/xdatabase-proxy/commit/046a2f9a94b032dd7cc869a535c28339f1a7c0dd))


### Bug Fixes

* keep accepting connections for 5 seconds after SIGTERM in Kubernetes ([8c3ce7d](https://github.com/hasirciogluhq/xdatabase-proxy/commit/8c3ce7d664e4db9f368a3bb09d0d8936db30b612))

## [2.5.0](https://github.com/hasirciogluhq/xdatabase-proxy/compare/v2.4.0...v2.5.0) (2026-12-25)


### Features

* support MySQL and MariaDB ([6b914f6](https://github.com/hasirciogluhq/xdatabase-proxy/commit/6b914f631f3f2ae634524b70f8062638febd0bdb))
* support Neo4j ([720fcb6](https://github.com/hasirciogluhq/xdatabase-proxy/commit/720fcb667e96879a6b922752ddebeb0758357843))
* support SQL Server ([d93390a](https://github.com/hasirciogluhq/xdatabase-proxy/commit/d93390aee25aa9587c7da3fb85088eec8ca4f1b3))

## [2.4.0](https://github.com/hasirciogluhq/xdatabase-proxy/compare/v2.3.0...v2.4.0) (2026-12-25)


### Features

* accept DATABASE_TYPE=dragonfly ([42c65da](https://github.com/hasirciogluhq/xdatabase-proxy/commit/42c65dacc94a51b1fd2d515a3e405687e171317f))
* accept DATABASE_TYPE=keydb ([b1f5775](https://github.com/hasirciogluhq/xdatabase-proxy/commit/b1f5775559b4d175df521c5217549490677a761b))
* accept DATABASE_TYPE=valkey ([ef608fa](https://github.com/hasirciogluhq/xdatabase-proxy/commit/ef608faedf976e3fd81017cd8cc6ce0be3c288e1))
* support Dragonfly ([cca2628](https://github.com/hasirciogluhq/xdatabase-proxy/commit/cca2628f1a0fdc74685f004a862a28a4d3df224b))
* support KeyDB ([de68a08](https://github.com/hasirciogluhq/xdatabase-proxy/commit/de68a086237db219d894705d1002750aa237d113))
* support Valkey ([8e2a8df](https://github.com/hasirciogluhq/xdatabase-proxy/commit/8e2a8dfe8d8991d9a39483eec66af243e0706dfe))

## [2.3.0](https://github.com/hasirciogluhq/xdatabase-proxy/compare/v2.2.0...v2.3.0) (2026-12-24)


### Features

* add service discovery, health endpoints and JSON logging ([f3b8c69](https://github.com/hasirciogluhq/xdatabase-proxy/commit/f3b8c6958f27b7c5d3e945d71f1fc6f424cfbcb3))
* add TCP server, stream plumbing and certificate handling ([972c7d7](https://github.com/hasirciogluhq/xdatabase-proxy/commit/972c7d796bffb50e4c8125fd18f935c416565ebf))
* parse PostgreSQL, Redis, ClickHouse and TLS first messages ([c3ffcbe](https://github.com/hasirciogluhq/xdatabase-proxy/commit/c3ffcbe376883b2c6ec9e0f054ab9d18b7c0aa43))
* replace the Go implementation with Rust ([1d30d4f](https://github.com/hasirciogluhq/xdatabase-proxy/commit/1d30d4f54e070adc1c67b73beb3e50d5a94a14c8))
* rewrite the proxy in Rust ([7a3be60](https://github.com/hasirciogluhq/xdatabase-proxy/commit/7a3be60bc099c4f233e99e162e3a30e3877ad069))
* route PostgreSQL, Redis, ClickHouse and SNI connections ([f2e9fce](https://github.com/hasirciogluhq/xdatabase-proxy/commit/f2e9fce338de094b453c8fdec893378e88a6fdea))
* start the Rust crate with routing keys and configuration ([b4b3901](https://github.com/hasirciogluhq/xdatabase-proxy/commit/b4b39018b88883e9dfcd8eb55a41434586c7ab9e))
* wire the binary with signals, probes and certificate refresh ([eae9bb2](https://github.com/hasirciogluhq/xdatabase-proxy/commit/eae9bb26a4a67c7d907cbea50564088cb28a07a0))

## [2.2.0] - 2026-11-18

### Added
- README roadmap section: MySQL / MariaDB support is next

### Changed
- Kubernetes discovery logs one warning per ambiguous route (several Services on the same deployment/pooled key), naming the chosen Service and every candidate
- **Breaking:** an `xdatabase-proxy-destination-port` label that matches no port of the Service is now an error instead of a silent fallback to the first port
- Go 1.27.4, `golang.org/x/net` v0.62.0
- Documentation rewritten for 2.1: new pages for concepts, each database (PostgreSQL, Redis, ClickHouse, MongoDB/TLS), upgrading, FAQ, Service labels and log messages; every existing page updated to match the code (routing label for SNI, `SNI_TLS_MODE` rules, image tags without `v`, shutdown behaviour, current tests and CI)

## [2.1.2] - 2026-10-24

### Changed
- `LICENSE` appendix and `NOTICE` now carry the copyright year (2025-2026) and owner (XDatabase Proxy Contributors) instead of the empty Apache template placeholders

## [2.1.1] - 2026-10-24

### Changed
- License is now the plain Apache License 2.0. The previous dual license with a paid commercial tier for organizations above USD 100,000 revenue is gone: the software is free for all uses, including commercial. Versions up to 2.1.0 were published under the old text
- README, docs, CONTRIBUTING and AGENTS.md state the new license; added a `NOTICE` file

## [2.1.0] - 2026-10-24

### Added
- `SNI_TLS_MODE=passthrough|terminate`: SNI routes can terminate TLS at the proxy (backend may be plain TCP) instead of passing it through; documented per database with MongoDB limits (TLS and SNI required, no username routing)
- `scripts/e2e.sh`: end-to-end tests against real PostgreSQL, Redis, ClickHouse and MongoDB in Docker, using their own CLIs in client containers; CI runs it as a matrix job per database
- Routing strategies: every route can be reached by username and/or TLS SNI; the Service label `xdatabase-proxy-routing: username|sni|all` decides, defaults depend on the database type (see `docs/routing-strategies.md`)
- Username routing for Redis (`AUTH` / `HELLO … AUTH`) and ClickHouse (native Hello packet), with the routing suffix removed before forwarding
- Gateway handler: SNI passthrough first, otherwise TLS termination and username routing
- PostgreSQL: routing by TLS server name when the login has no deployment, and PostgreSQL 17 direct TLS (`sslnegotiation=direct`)
- `DATABASE_TYPE` accepts `cockroachdb`, `yugabytedb`, `timescaledb`, `citus`, `greenplum`, `questdb`, `cratedb` (PostgreSQL handler); tests cover forwarding of extra startup parameters
- `DATABASE_TYPE=mongodb|redis|clickhouse|tls` with SNI passthrough for MongoDB and any TLS-first protocol
- Documentation site in `docs/` (configuration, routing, discovery, TLS, deployment targets, use cases, security, operations, development), published with GitHub Pages by `pages.yaml`
- `AGENTS.md` project guide for AI coding agents
- README lists supported databases and a roadmap (PostgreSQL-compatible, TLS SNI routing, MySQL)
- Community files: `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, `SUPPORT.md`, `.editorconfig`
- `pkg/` (reusable `proxy` server, `tlsutil`) and `cmd/proxy/internal/` (project code) layout
- Kubernetes manifests split by purpose: `base`, `production/nodeport`, `production/daemonset-hostport`, `development`, `test`
- Informer with a route index for service discovery; `WATCH_NAMESPACE`, `CLUSTER_DOMAIN`, `MAX_CONNECTIONS`, `DIAL_TIMEOUT_SECONDS`
- Graceful shutdown, GSSENC negotiation, `-healthcheck` flag, hot certificate reload
- CI: race tests, govulncheck, manifest rendering, image scan, end-to-end psql test; Dependabot
- Release pipeline: tag runs the full CI first, then multi-arch image with SBOM and provenance, then the GitHub release
- GitHub Actions moved to the latest major versions
- Trivy runs as a container instead of a third-party action, with a cached database
- CI is faster: jobs run in parallel (test, vulncheck, manifests, image, e2e), govulncheck is installed instead of rebuilt, images are packaged from binaries built on the runner (`--build-arg SRC=prebuilt`), QEMU and Docker layer cache uploads are gone, Dockerfile uses BuildKit cache mounts
- Publish calls the full CI only for tags, so branch pushes no longer run CI twice

### Changed
- Static images renamed: `banner-en.jpeg`, `banner-tr.jpeg`, `banner-default.jpeg`, `psql-tls-connection.png`
- PostgreSQL wire handling now uses `pgx/pgproto3`; logging is JSON `slog`
- Self-signed certificates are ECDSA P-256 with random serials; TLS minimum is 1.2
- Image is distroless, non-root; Go 1.27
- Factory/strategy layers, unused interfaces and the MySQL/MongoDB stubs were removed
- `xdatabase-proxy-pooled` defaults to `false` when absent; `xdatabase-proxy-destination-port` is honoured
- Release notes are extracted with `awk` instead of an npm tool

### Fixed
- Unbounded allocation from the client-supplied startup length (DoS)
- No startup deadline (slowloris) and unbounded SSLRequest recursion
- Connections no longer hang when only one side closes
- `TLS_AUTO_RENEW` was a no-op; our own certificates are now actually renewed

### Removed
- Env vars: `RUNTIME`, `TLS_MODE` aliases, `TLS_AUTO_RENEW`, `TLS_ENABLE_SELF_SIGNED`, `POSTGRESQL_PROXY_ENABLED`
- Over-broad RBAC (`secrets` delete, `nodes`, `deployments`, …) in the example manifests
- `linux/386` image; stale test scripts and `Dockerfile.test`

### Security
- Least-privilege RBAC, hardened pod security context, startup parameters no longer logged
- Backend addresses are no longer leaked in client error messages

## [2.0.0] - 2026-01-12

### Added
- **Runtime Environment Detection**: Auto-detect execution environment (Kubernetes/Container/VM)
- **Flexible Discovery Modes**: 
  - Kubernetes discovery from any runtime (in-cluster or remote with kubeconfig)
  - Static backend configuration for non-Kubernetes deployments
- **Enterprise TLS Management**:
  - `TLS_AUTO_GENERATE`: Automatic self-signed certificate generation
  - `TLS_AUTO_RENEW`: Automatic certificate renewal for expired/invalid certs
  - `TLS_RENEWAL_THRESHOLD_DAYS`: Configurable renewal threshold
  - Certificate expiration validation
  - **Optional TLS**: `TLS_ENABLED` flag to make TLS completely optional
- **Professional Configuration System**:
  - Runtime-aware configuration (kubernetes/container/vm)
  - Type-safe configuration with validation
  - Smart auto-detection for all modes (runtime, discovery, TLS)
- **Enhanced Environment Variables**:
  - `DATABASE_TYPE`: Database type (postgresql)
  - `RUNTIME`: Explicit runtime environment setting
  - `DISCOVERY_MODE`: Explicit discovery mode
  - `TLS_MODE`: Explicit TLS provider mode
  - `TLS_ENABLED`: Enable/disable TLS
  - `NAMESPACE`: Professional naming (replaces POD_NAMESPACE)
- **Multi-Runtime Kubernetes Access**:
  - Access Kubernetes from VM/Container using KUBECONFIG
  - Support for multiple Kubernetes contexts
  - Remote cluster discovery from non-Kubernetes environments
- **Configuration Validation**: Comprehensive validation with helpful error messages
- **Backward Compatibility**: Full support for legacy environment variables
- New proxy manager component for advanced proxy infrastructure management
- Comprehensive structured logger with improved console output formatting
- Self-signed certificate generation capability for TLS
- Database type support in resolver configurations (Kubernetes and Memory resolvers)
- Test client script (`scripts/test-client.sh`) for connection testing
- Certificate utility functions for certificate management (`cmd/proxy/internal/utils/cert.go`)
- Memory-based TLS provider implementation
- API server component for proxy management
- Core server architecture with improved request handling
- Protocol handler for PostgreSQL connections
- Filesystem-based TLS storage provider

### Changed
- **Removed `PROXY_ENABLED`**: Proxy always runs when started (fail-fast on misconfiguration)
- **Professional Configuration Architecture**:
  - Type-safe enums for modes (RuntimeEnvironment, DiscoveryMode, TLSMode)
  - Validation-first approach with clear error messages
  - Smart defaults for all settings
- **Improved Factory Pattern**:
  - Runtime-aware resolver factory
  - TLS factory with certificate lifecycle management
  - Better error handling and logging
- **Enhanced README**:
  - Complete rewrite with enterprise focus
  - Clear runtime scenarios and examples
  - Professional documentation structure
  - Architecture diagram
- **Better Logging**:
  - Runtime information in startup logs
  - TLS mode and certificate status
  - Discovery mode details
- Merged main branch into development branch for latest stable features
- Updated Docker CMD path to reflect new folder structure (`cmd/proxy`)
- Refactored connection handler to improve error handling and lifecycle management for production environments
- Moved PostgreSQL handler from protocol package to proxy package
- Reorganized project structure: moved from `apps/proxy` to `cmd/proxy` and `pkg/*` to `cmd/proxy/internal/*`
- Updated TLS provider implementation with enhanced self-signed certificate support
- Improved discovery system for both Kubernetes and memory-based resolvers
- Enhanced PostgreSQL protocol parser implementation
- Restructured folder hierarchy for better organization
- Updated GitHub usernames and repository references across all configuration files
- Modified platform support in deployment workflow (amd64, arm64, 386)
- **TLS Now Optional**: Proxy can run without TLS if `TLS_ENABLED=false`
- Updated all Kubernetes deployment YAMLs to use new environment variable scheme
- Updated test and development scripts to use new configuration format

### Fixed
- **PostgreSQL Database Parameter Handling**: Complete fix for database defaulting logic
  - Defaults to "postgres" when client omits database name
  - Detects when client auto-fills database with username (common psql behavior)
  - Prevents "database does not exist" errors when username contains deployment_id suffix
  - Example: `database=postgres.team-1992252154561` now correctly becomes `database=postgres`
- **PostgreSQL Resolver**: Uses correct database type (postgresql) instead of mysql for routing
- **StartupMessage Rebuild**: Simplified logic - now rebuilds on every handshake for consistency
  - Every TCP connection gets a fresh StartupMessage
  - Eliminates unnecessary optimization that caused edge cases
  - Ensures username parsing and database defaulting always work correctly
- **Enhanced Logging**: Added comprehensive logging for connection parameters and username parsing
- Multi-instance TLS certificate creation race conditions
- Kubernetes discovery from non-Kubernetes runtimes
- Certificate lifecycle management issues
- Configuration validation edge cases
- Connection lifecycle issues in production environments
- Error response handling in connection handler
- Binary file cleanup (removed `proxy` binary from tracking)
- Certificate file management in repository

### Removed
- `PROXY_ENABLED` environment variable (proxy always runs)
- `POD_NAMESPACE` in favor of generic `NAMESPACE`
- `POSTGRESQL_PROXY_ENABLED` in favor of `DATABASE_TYPE`
- `TLS_ENABLE_SELF_SIGNED` in favor of `TLS_AUTO_GENERATE`
- Unnecessary configuration complexity
- Deleted old HTTP health check implementation (`cmd/proxy/internal/http/health.go`)
- Removed legacy Kubernetes client implementation
- Cleaned up old proxy server implementations and tests
- Removed temporary binary and certificate files from repository root

### Security
- Enhanced certificate validation
- Automatic certificate renewal prevents expired certs
- Multi-instance safe certificate generation
- Better TLS configuration validation
- Enhanced TLS configuration with improved certificate management
- Added self-signed certificate generation for development environments
- Improved certificate storage security with filesystem provider

### Architecture
- **Configuration-Driven Design**: All behavior controlled by environment variables
- **Runtime Awareness**: Detects and adapts to execution environment
- **Fail-Fast Philosophy**: Clear errors on misconfiguration
- **Production-Grade**: Enterprise-ready with proper validation and error handling
- **Optional TLS**: Full support for non-TLS deployments

## [1.0.8] - 2025-07-07

### Fixed

- Fixed the buildx error

## [1.0.7] - 2025-07-07

### Added

- Added GitHub Actions workflow to build and push Docker images for multiple platforms (amd64, arm64, 386)

## [1.0.6] - 2025-07-01

### Added

- Added KUBE_CONTEXT environment variable to support multiple Kubernetes contexts (only used in development/test mode, ignored in prod) (dummy variable update for testing)

### Changed

- Updated README.md with new details

## [1.0.5] - 2025-06-30

### Added

### Changed

- Improved TLS handshake timeout handling
- Enhanced TLS configuration with stronger security settings
- Added session ticket support for improved session resumption
- Updated TLS version support to include TLS 1.2 and 1.3
- Improved error handling for TLS handshake failures
- Added more detailed logging for TLS handshake process

### Removed

### Fixed

### Security

## [1.0.4] - 2024-03-26

### Added

### Changed

- Updated logging logic to remove unused parts
- Improved PostgreSQL proxy configuration with auto TLS
- Updated scripts and project settings to enforce SSL mode
- Applied patches for replicas configuration
- Adjusted deployment strategy to use DaemonSet instead of Deployment

### Deprecated

### Removed

- Removed unused logging logic
- Removed unnecessary entries from gitignore
- Deleted 001-rbac.yaml, daemonset.yaml, service.yaml, kustomization.yaml from base and overlays
- Removed postgresql.yaml and postgresql-service.yaml from postgresql directory
- Eliminated database-patch.yaml and its kustomization from test overlay

### Fixed

### Security

## [1.0.3] - 2025-04-24

### Added

- Enhanced tool-agnostic proxy behavior (supports any connection pooler, not just pgbouncer)
- Updated README with comprehensive documentation about label-based routing
- Dynamic namespace support through environment variables
- Port-forwarding integrated in test scripts for easier local testing
- Automatic service discovery for labeled Kubernetes services

### Changed

- Improved TLS/SSL certificate management: certificates now only stored in Kubernetes, not in local filesystem
- Directly loading certificates from memory instead of temporary files, improving security and performance
- Updated Go version to 1.23.4 in Dockerfile
- Enhanced Kubernetes integration with automatic secret management
- Optimized health check endpoints with atomic state management
- Improved resource utilization in proxy connections

### Security

- Eliminated local file system access for SSL certificates
- Certificates are now stored and retrieved exclusively from Kubernetes secrets
- Memory-only certificate handling reduces security exposure
- Improved TLS handshake error handling with better error messages
- Environment-based configuration to prevent hardcoded secrets

### Fixed

- Resolved potential memory leaks in connection handling
- Fixed certificate renewal logic when certificates expire
- Improved connection cleanup on proxy shutdown
- Better error handling for malformed PostgreSQL protocol messages

## [1.0.2] - 2025-03-16

### Added

- Postgresql deployment yaml
- Postgresql service yaml
- Psql Script

### Changed

- Deployment -> DaemonSet
- Minikube scripts
- Kubernetes Yamls
- Kubernetes Kustomize yamls

## [1.0.1] - 2025-03-16

### Added

- Kubernetes RBAC configuration
- Health check endpoints
- Startup probe
- Liveness probe
- Readiness probe

### Changed

- Minikube test environment setup
- Health check endpoints (!!!CURRENTLY NOT USED!!!)
- Minikube RBAC configuration

## [1.0.0] - 2025-03-15

### Added

- First stable release
- Kubernetes deployment support
- Automated deployments with GitHub Actions
- Separate configurations for test and production environments
- Container registry integration with GHCR

### Changed

- Optimized deployment strategy
- Fine-tuned resource limits and requests
- Enhanced build pipeline performance

### Security

- Added container security configurations
- Implemented secure registry authentication
- Added RBAC configurations

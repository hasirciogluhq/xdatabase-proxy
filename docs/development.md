---
title: Development
nav_order: 18
---

# Development

## Layout

```
src/main.rs                  wiring, signals, Kubernetes client, certificate refresh
src/                         config, server, stream, postgres, mysql, sqlserver, gateway, bolt, protocol, route, discovery, tls, certstore, health, logging
tests/                       integration tests: handlers over real sockets, the real binary
kubernetes/                  base, production/nodeport, production/daemonset-hostport, development, test
scripts/                     dev-run.sh, local-deploy.sh, e2e.sh
docs/                        this site (Jekyll, just-the-docs)
static/images/               banners and screenshots, copied into the site at build time
.github/workflows/           ci.yaml, release-please.yaml, publish.yaml, pages.yaml
```

## Commands

```bash
cargo test                                      # unit, property and integration tests
cargo fmt --check && cargo clippy --all-targets -- -D warnings
cargo kani                                      # proofs for the parsers
cargo audit                                     # known vulnerabilities
scripts/dev-run.sh                              # proxy on :6432 against PostgreSQL on localhost:5432
scripts/e2e.sh                                  # real databases in Docker
scripts/local-deploy.sh                         # build and deploy to a local cluster
kubectl kustomize kubernetes/production/nodeport
```

The Rust version is set in `rust-toolchain.toml`; rustup installs it on first use, CI too. The Dockerfile names the matching `rust` image.

## Tests

`cargo test` runs three kinds. None needs an external service.

| Kind | Where | Covers |
| --- | --- | --- |
| Unit | `mod tests` in each module | Configuration rules, login and host parsing, protocol parsing, certificate generation and renewal, connection limit, drain and accept errors, Service index, routing labels, ambiguity warning, the watcher against a fake API server, log format, probes |
| Property ([proptest](https://github.com/proptest-rs/proptest)) | next to the unit tests | Parsers never panic and survive a round trip, fragmentation of the input does not matter, reads are bounded, the Service index equals one built from scratch after any changes. Structured input uses `#[derive(Arbitrary)]` |
| Integration | `tests/` | All handlers over real sockets with fake backends: every routing path, TLS negotiation, error replies, large transfers. The binary: configuration errors, health check, SIGTERM delay and drain |

[Kani](https://github.com/model-checking/kani) proves for all inputs up to a bounded length that the parsers do not panic, overflow or read out of bounds. Proofs are the `#[kani::proof]` functions next to the parsers:

```bash
cargo install --locked kani-verifier && cargo kani setup    # once
cargo kani
```

## End-to-end tests with real databases

`scripts/e2e.sh` needs Docker, openssl, Python 3 (for the security tests), Rust and [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) with zig (`pip install ziglang`). It builds a static binary for the Docker host (or takes the one in `E2E_BINARY`), creates a throw-away network and, per database, starts the server, the proxy (the binary mounted into a `busybox` container) and runs the database's own CLI in a client container.

| Set | Image (default) | Checks |
| --- | --- | --- |
| postgres | postgres:17-alpine | login routing and user rewrite over TLS and plaintext, pooled route, database default, TLS really negotiated, direct TLS, unknown and missing deployment errors, large result |
| mysql | mysql:8.4 | the official `mysql` and `mariadb` clients, each with and without TLS, for mysql_native_password, caching_sha2_password (password cached or not) and sha256_password; TLS to the backend, verified and refused certificates, `REQUIRE SSL`, users without a password, pooled route, LOCAL INFILE, large result, errors, [security tests](#security-tests) |
| mariadb | mariadb:11.4 | the same with native and ed25519 users |
| tidb | pingcap/tidb:v8.5.0 | both clients, with and without TLS, on a server with and one without TLS; the full password is not sent to a server without TLS |
| redis | redis:7-alpine | AUTH routing and rewrite, SET/GET, pooled route, TLS terminated by the proxy, HELLO 3 AUTH, unknown deployment error, pipelined commands, [security tests](#security-tests) |
| valkey | valkey/valkey:8-alpine | the same as redis, with `DATABASE_TYPE=valkey` and `valkey-cli` |
| keydb | eqalpha/keydb:alpine | the same as redis, with `DATABASE_TYPE=keydb` and `keydb-cli`. The security tests run with 4 server threads and also cover the commands that only KeyDB has |
| dragonfly | docker.dragonflydb.io/dragonflydb/dragonfly:v2.2.1 | the same as redis, with `DATABASE_TYPE=dragonfly` and the `redis-cli` of the redis image |
| clickhouse | clickhouse/clickhouse-server:latest-alpine | Hello routing and rewrite, query, pooled route, large result, unknown deployment |
| sqlserver (opt-in) | mcr.microsoft.com/mssql/server:2022-latest | login routing and rewrite, encryption on both sides, pooled route, host name route, MARS, large result, server errors, `BACKEND_TLS_CA_FILE`, strict passthrough, [security tests](#security-tests) |
| mongodb | mongo:8 | SNI passthrough, pooled host, insert and read, unknown host refused, SNI terminate with a plain mongod |
| neo4j | neo4j:5-community | login routing with cypher-shell over TLS and plaintext, pooled route on a second server, SNI passthrough, `neo4j://`, unknown deployment, large result, [security tests](#security-tests) |

```bash
scripts/e2e.sh                                  # all sets except the opt-in ones
E2E_ONLY=sqlserver scripts/e2e.sh               # see the licence note below
E2E_ONLY="postgres redis" scripts/e2e.sh        # a subset
E2E_PG_IMAGE=postgres:18 E2E_REDIS_IMAGE=redis:latest E2E_PROXY_IMAGE=ubuntu:22.04 scripts/e2e.sh
```

Image variables: `E2E_PROXY_IMAGE`, `E2E_PG_IMAGE` (17 or newer for direct TLS), `E2E_MYSQL_IMAGE`, `E2E_MARIADB_IMAGE`, `E2E_TIDB_IMAGE`, `E2E_REDIS_IMAGE`, `E2E_VALKEY_IMAGE`, `E2E_KEYDB_IMAGE`, `E2E_DRAGONFLY_IMAGE`, `E2E_CH_IMAGE`, `E2E_MONGO_IMAGE`, `E2E_NEO4J_IMAGE`, `E2E_MSSQL_IMAGE`. Everything is removed at the end, also on failure. CI runs each set as its own matrix job.

**SQL Server licence.** The sqlserver set starts Microsoft's image with `ACCEPT_EULA=Y` and `MSSQL_PID=Developer`. By running it you accept [Microsoft's licence](https://go.microsoft.com/fwlink/?LinkId=746388) for the free Developer edition, which is for development and tests, not for production. That is why it runs only when you name it in `E2E_ONLY`. The image exists for amd64 only, and the two servers need about 4 GB of memory.

### Security tests

The redis, valkey, keydb and dragonfly sets also run `scripts/e2e_redis_security.py`, the mysql and mariadb sets `scripts/e2e_mysql_security.py`. Each uses two real servers with different passwords and data, and attacks them through the proxy over raw sockets. They need only the Python standard library. The rule: the proxy never allows what the server itself would refuse, and never connects a client to a server other than the one named in the login.

| Group | Checks |
| --- | --- |
| A | No access without a valid login: wrong, empty or other server's passwords, commands before the login or behind a failed one, HTTP and memcached requests |
| B | No extra rights: every forbidden command gets the same answer as on a direct connection, a second login cannot switch the server, parallel sessions stay apart |
| K | KeyDB only: its own commands (`KEYDB.CRON`, `EXPIREMEMBER`, …) are refused as on a direct connection, no job behind a failed login, many pipelining sessions on several server threads stay apart |
| C | No wrong route: `.pool`, malformed and unknown deployments, server names, no backend name in the error |
| D | Malformed, random, slow and too many connections, a server that dies, no password in the debug log |

The neo4j set does the same with `scripts/e2e_neo4j_security.py`. It also tries every authentication scheme in several Bolt versions, a second login inside a session (LOGOFF and LOGON) as a user of the other server, repeated and forged user names, deeply nested logins and the ROUTE message. Checks that cannot run print SKIP with the reason.

The sqlserver set runs `scripts/e2e_sqlserver_security.py`, which has the same groups.

When you add a check, make sure that it can fail: break the proxy on purpose in a scratch copy and run the set with `E2E_BINARY`.

## End-to-end test in Kubernetes

`scripts/e2e-kind.sh` creates a [kind](https://kind.sigs.k8s.io) cluster with three nodes, deploys both production variants with your binary and checks them with real PostgreSQL servers: routing through the NodePort and the host port, Services that are added, renamed and deleted, the permissions of the service account, a stolen deployment id with both values of `DUPLICATE_ROUTES`, two rolling updates under load without a lost connection, and an outage of the API server. It needs Linux, Docker, kind, kubectl and Python 3, and deletes the cluster at the end.

```bash
cargo zigbuild --release --target x86_64-unknown-linux-musl
E2E_BINARY=target/x86_64-unknown-linux-musl/release/xdatabase-proxy scripts/e2e-kind.sh
```

`KEEP_CLUSTER=1` keeps the cluster `xdatabase-proxy-e2e` for the next run, `E2E_KIND_IMAGE` selects the Kubernetes version.

## CI

`ci.yaml` runs on pushes to main and on pull requests to main, and is called by `publish.yaml` for releases. Jobs run in parallel:

| Job | Does |
| --- | --- |
| test | rustfmt, Clippy, `cargo test` |
| kani | Proofs for the parsers |
| audit | `cargo audit` |
| manifests | Kustomize rendering of the production variants |
| kubernetes | `scripts/e2e-kind.sh` |
| binaries | Static linux/amd64 and linux/arm64 binaries, used by the next two jobs and by `publish.yaml` |
| image | Binary packaged with `--build-arg SRC=prebuilt`, Trivy scan |
| e2e | `scripts/e2e.sh`, one job per database |

`docker build .` without arguments compiles inside Docker and is what users run locally; CI does not exercise that path.

## Release

[release-please](https://github.com/googleapis/release-please) does the bookkeeping. Commits follow [Conventional Commits](https://www.conventionalcommits.org): `fix:` and `deps:` lead to a patch version, `feat:` to a minor and `!` or `BREAKING CHANGE:` to a major one.

1. Merge a pull request into `main`. With a squash merge its title becomes the commit message, so it must be a Conventional Commit. `release-please.yaml` opens or updates a release pull request with the next version in `Cargo.toml`, `Cargo.lock` and the docs, and the new `CHANGELOG.md` section.
2. Merge that pull request. It creates the tag and a draft GitHub release, then calls `publish.yaml`.
3. `publish.yaml` runs the whole CI. Only if it passes does it push `ghcr.io/hasirciogluhq/xdatabase-proxy` with the tags `X.Y.Z`, `X.Y` and `latest`, with SBOM and provenance, and make the release public.

If publishing fails nothing is public. Re-run the failed jobs, or start `publish.yaml` by hand with the tag selected as the ref. To choose a version yourself, add the footer `Release-As: X.Y.Z` to a commit.

One-time setting: the tag ruleset of this repository lets only administrators and maintainers create tags, so release-please needs a token of one. Create a fine-grained personal access token for this repository with read and write access to Contents, Issues and Pull requests, and save it as the Actions secret `RELEASE_PLEASE_TOKEN`. CI then also runs on the release pull request. Without the secret the workflow falls back to `GITHUB_TOKEN`, which works only if tag creation is not restricted and Settings → Actions → General → "Allow GitHub Actions to create and approve pull requests" is on.

Version numbers in the docs stand between `x-release-please-start-version` and `x-release-please-end` comments. Only the first `X.Y.Z` on each line inside is replaced, so keep IP addresses out of these blocks.

## Branches

`main` is the only long-lived branch. Work happens on short-lived branches that are merged into it by pull request.

## Documentation

This site builds from `docs/` with GitHub Pages. `pages.yaml` deploys it on every push to main that touches `docs/`, `static/images/` or the workflow. Pages source must be GitHub Actions (one-time setting).

Rules for every change:

1. Update the page in `docs/` that describes the behaviour.
2. Use Conventional Commit messages; `CHANGELOG.md` is generated from them.
3. Update `AGENTS.md` if layout, commands, variables or rules changed.
4. Add or update tests, and an e2e check when routing behaviour changes.

Preview locally:

```bash
cd docs && cp -r ../static/images assets/images
docker run --rm -p 4000:4000 -v "$PWD:/srv/jekyll" jekyll/jekyll:4 jekyll serve --host 0.0.0.0
```

## Adding a database protocol

If the login arrives in the first client message, add a parser in `src/protocol/` that implements the `Login` trait:

```rust
const MAX_LEN: usize;                                    // longest message to buffer
fn parse(input: &[u8]) -> Parsed<(Self, usize)>;         // Ok(None): more bytes needed
fn user(&self) -> &[u8];
fn encode_as(&self, user: &[u8]) -> Vec<u8>;             // the message for the backend
```

Give it unit tests, a proptest and a Kani proof, then add it to `gateway::Login`. If the protocol needs its own negotiation, write a handler that implements `server::Handler` next to `postgres`, or a login phase like `bolt` that the gateway calls. In both cases use `route::Resolver`, accept the new `DATABASE_TYPE` and its default strategies in `config`, add an integration test and an `e2e.sh` set, and document it under Databases and Configuration.

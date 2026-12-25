---
title: Security
nav_order: 12
---

# Security

## Threat model

The proxy sits on a network edge and talks to unauthenticated clients before any login. Everything a client sends before the backend is chosen is treated as hostile. The proxy does not authenticate users; it forwards the authentication exchange to the backend. It sees passwords only where the protocol sends them in the first message (Redis AUTH, ClickHouse Hello, Neo4j LOGON, SQL Server LOGIN7) and where a MySQL client sends its full password inside TLS, and forwards them without logging. With SNI passthrough it never sees decrypted data at all.

## Built-in protections

| Area | Protection |
| --- | --- |
| PostgreSQL startup | Packets over 10000 bytes rejected before allocation; at most four negotiation packets, no recursion |
| MySQL login | Packets over 16 KiB rejected before allocation; a new random number for every greeting; passwords never cross an unencrypted link in clear, neither from the client nor to the backend |
| Redis first command | At most 32 arguments and 4096 bytes in total; inline commands refused |
| ClickHouse Hello | Strings at most 4096 bytes |
| Neo4j HELLO and LOGON | At most 32 KiB each with framing, eight levels of nesting; a repeated user name (`principal`) is refused, so proxy and server cannot read different ones |
| SQL Server login | PRELOGIN at most 4096 bytes and LOGIN7 at most 32 KiB, in at most 128 packets; the login is rebuilt, never patched. Plain text is not read after PRELOGIN, and a login only leaves over TLS |
| TLS ClientHello | Peeked at most one TLS record (16 KiB plus header) |
| Time | Startup, login or ClientHello must arrive within 10 seconds (MySQL: the whole login); backend resolve and dial bounded by `DIAL_TIMEOUT_SECONDS` |
| Load | `MAX_CONNECTIONS` caps concurrent sessions; extra connections are closed at once. Accept errors (such as running out of file descriptors) back off instead of crashing |
| Sessions | When one side closes, the other is closed too, so no half-open sessions pile up |
| Errors | Client messages never contain backend addresses or internal errors |
| Logs | Startup parameters, passwords and first messages are never logged |
| TLS | Minimum TLS 1.2, AEAD ciphers with forward secrecy only; private keys of generated certificates written with mode 0600 |

The crate forbids `unsafe` code. The parsers of the first message (PostgreSQL, MySQL, Redis, ClickHouse, Neo4j, SQL Server, TLS record, login and host names) are model checked with Kani for bounded inputs and property tested with proptest: no input makes them panic, read out of bounds or accept more than the limits above.

The end-to-end tests also attack real MySQL, MariaDB, Redis, Valkey, KeyDB and Dragonfly servers through the proxy: wrong and missing logins, users who try to get more rights, routes that do not exist, malformed, slow and too many connections, and a search for passwords in the debug log. See [Development](development.md#security-tests).

## Kubernetes permissions

The base RBAC grants:

- `list` and `watch` on Services, cluster wide (ClusterRole);
- `get` and `update` on the Secret `xdatabase-proxy-tls` and `create` on Secrets, in the proxy namespace only (Role).

Nothing else. Reduce it further:

- Use a namespaced Role instead of the ClusterRole when you set `WATCH_NAMESPACE`.
- Drop `create` and `update` when cert-manager manages the certificate, or remove the Role entirely with file or memory TLS.

## Who can route traffic

A label routes traffic. Anyone who can create or label a Service with `xdatabase-proxy-enabled: "true"` and a deployment id can attract connections for that deployment, including credentials sent in the first message. By default a Service in a namespace that sorts first even takes over the deployment id of an existing one. In shared clusters:

- set `DUPLICATE_ROUTES=reject`: a route that several Services claim is refused, so a second Service gets no connection,
- restrict `services` create and patch rights,
- use `WATCH_NAMESPACE` so only one trusted namespace is watched,
- or enforce label ownership with an admission policy (Kyverno, Gatekeeper, ValidatingAdmissionPolicy),
- and watch for the `several services match one route` warning, (with `reject`: `resolve failed` with `several services match deployment`), which also reveals a conflicting Service.

`DUPLICATE_ROUTES=reject` has two limits. A second Service stops new connections to that deployment until it is removed, so it can still cause an outage. And it only protects an id while its Service exists: an id that nobody uses, or whose Service was deleted, goes to whoever claims it. Only restricted rights or an admission policy prevent both.

## Pod hardening

The manifests run as non-root with a read-only root filesystem, no privilege escalation, all capabilities dropped and the RuntimeDefault seccomp profile. The image is distroless static, with no shell or package manager.

## Supply chain

- Dependencies are pinned with checksums in `Cargo.lock`; every build uses `--locked`. The main ones are tokio, rustls with aws-lc-rs, kube and hyper.
- `cargo audit` and a Trivy image scan run in CI. Dependabot proposes updates for crates, GitHub Actions and the base image.
- Release images are multi-architecture and carry an SBOM and build provenance attestation; verify with `gh attestation verify`.
- Pin the image by version or digest in production.

## Things you must handle

- When the proxy terminates TLS (PostgreSQL, username routing, `SNI_TLS_MODE=terminate`), the proxy to backend hop is plain TCP, except for SQL Server and MySQL. For MySQL and MariaDB it uses TLS if the client does and the backend offers it. Keep it on a trusted network or use a mesh. Only SNI passthrough keeps TLS end to end.
- The proxy encrypts connections to SQL Server and MySQL but accepts any certificate unless `BACKEND_TLS_CA_FILE` is set. Without it, somebody who can take the place of the server gets the passwords of SQL Server users, and of MySQL users if their client sends the full password inside TLS.
- Authentication is the backend's job. Use strong passwords, SCRAM, ACL users or certificates there.
- The default self-signed certificate protects against passive sniffing, not against an active attacker. Use a certificate clients verify.
- NetworkPolicies: allow clients to the proxy, the proxy to the databases, and deny clients direct access to the databases.

## MySQL accounts bound to a host

MySQL and MariaDB choose the account by user name **and client address**, for example `'root'@'10.0.0.%'`. Behind the proxy every client has the proxy's address. This can **widen access**:

- An account for the proxy's address or network, such as `'app'@'10.%'` when the proxy runs in `10.0.0.0/8`, is open to everybody who reaches the proxy. The password is still needed. An account without a password is then open to everybody.
- Accounts for `localhost` stay closed, unless the proxy runs on the same host (or in the same pod) as the server.
- Two accounts with one name but different hosts, such as `'app'@'10.%'` and `'app'@'%'`, can have different rights. Through the proxy everybody gets the one that matches the proxy.

Do not use the host part as a protection for servers behind the proxy. Give every account a password, remove accounts without one, and restrict who can reach the proxy with a firewall or NetworkPolicy. Audit logs of the server show the proxy's address; the proxy's debug log has the client's address.

Two more facts about MySQL and MariaDB:

- The proxy connects to the backend before the password is checked, because only the server can check it. An unknown client can therefore cause connections to a deployment whose name it knows. `MAX_CONNECTIONS` limits them.
- MariaDB blocks an address after `max_connect_errors` broken logins (100 by default), and here this address is the proxy's. The proxy ends broken logins with a wrong password, which the server does not count, so a client cannot block the others. Something else that breaks logins from the proxy can, for example a backend certificate that `BACKEND_TLS_CA_FILE` does not accept. `FLUSH HOSTS` on the server clears it.

## Reporting a vulnerability

Open a private security advisory on the GitHub repository. See `SECURITY.md`.

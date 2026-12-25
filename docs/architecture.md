---
title: Architecture
nav_order: 17
---

# Architecture

## Components

| Module | Role |
| --- | --- |
| src/main.rs | Wires everything: configuration, health server, Kubernetes client, resolver, certificate refresh, handler choice, signals |
| config | Reads environment variables, applies defaults and validates combinations; default strategies per database type |
| server | Protocol-agnostic TCP server: connection limit, accept back-off, graceful drain |
| stream | `Peek` (a stream whose first bytes can be parsed before they are consumed), `dial`, bidirectional `pipe` |
| route | Route key (deployment, pooled), strategies (username, sni), `parse_login`, `parse_host`, the `Resolver` trait |
| postgres | PostgreSQL handler: direct TLS, SSLRequest and GSSENCRequest negotiation, StartupMessage rewrite, error responses |
| gateway | Handler for Redis, ClickHouse, Neo4j, MongoDB and tls: ClientHello peek, SNI passthrough or termination, otherwise TLS termination and username routing |
| bolt | Login phase of Neo4j: version agreed with the client and then with the backend, HELLO and LOGON |
| mysql | MySQL and MariaDB handler: greets the client, TLS on both sides, repeats the login at the backend and carries the authentication messages |
| sqlserver | Handler for SQL Server: PRELOGIN and TLS with the client, LOGIN7, the same with the backend; strict connections go to the gateway |
| protocol | Parsers and encoders of the first message: PostgreSQL startup, MySQL (greeting, login, authentication messages), Redis (AUTH, HELLO AUTH, `-ERR` replies), ClickHouse (native Hello), Bolt (handshake, HELLO, LOGON, FAILURE), SQL Server (PRELOGIN, LOGIN7), TLS record and server name |
| discovery | Static table and Kubernetes watcher with route index, routing label filter and ambiguity warning |
| tls | Self-signed certificate generation and inspection, TLS acceptors with a replaceable certificate, TLS to backends |
| certstore | Certificate stores (file, Kubernetes Secret, memory) and `ensure`: load, generate or renew |
| health, logging | `/health` and `/ready`; JSON log lines |

Parsers are pure functions from bytes to "complete", "incomplete" or "invalid" and do no I/O, which is what makes them easy to property test and to verify with Kani.

External crates: tokio for I/O, rustls with aws-lc-rs for TLS, kube for Kubernetes, hyper for the probes, tracing for logs.

```
                    ┌────────────── main.rs ──────────────┐
 client ─TCP─▶ server::Server ─▶ Handler (one per DATABASE_TYPE)
                                    ├─ postgres::Handler
                                    ├─ mysql::Handler
                                    ├─ sqlserver::Handler
                                    └─ gateway::Handler ─ Login: Redis | ClickHouse | Neo4j | none
                                          │
                                   route::Resolver
                                    ├─ discovery::Static
                                    └─ discovery::Kubernetes (watcher + index)
                                          │
                                   backend host:port ─TCP─▶ database
```

## Handler choice

| DATABASE_TYPE | Handler | Login parser | Default strategies |
| --- | --- | --- | --- |
| postgresql | postgres::Handler | (StartupMessage) | username |
| mysql, mariadb, tidb | mysql::Handler | protocol::mysql | username |
| redis | gateway::Handler | protocol::redis | username, sni |
| clickhouse | gateway::Handler | protocol::clickhouse | username, sni |
| neo4j | gateway::Handler, bolt | protocol::bolt | username, sni |
| sqlserver | sqlserver::Handler | protocol::tds | username, sni |
| mongodb, tls | gateway::Handler | none | sni |

## Life of a PostgreSQL connection

1. `server` accepts the connection. At `MAX_CONNECTIONS` it closes it at once.
2. The handler sets a 10 second deadline. If the first byte is `0x16`, it performs a direct TLS handshake with ALPN `postgresql`.
3. It reads startup packets. SSLRequest gets `S` and a TLS handshake when TLS is enabled and the connection is not yet encrypted, otherwise `N`. GSSENCRequest gets `N`. After four packets, or on CancelRequest, the connection is closed.
4. `route::parse_login` splits the user. Without a deployment and with a TLS server name, `route::parse_host` provides the key and the strategy becomes sni.
5. The resolver returns `host:port` if a route exists and allows the strategy.
6. The proxy dials within `DIAL_TIMEOUT_SECONDS` and sends a re-encoded StartupMessage with the plain user (and `postgres` as database when it was empty or equal to the login).
7. The deadline is cleared and `pipe` copies bytes both ways until either side closes.

Errors before step 7 reach the client as an ErrorResponse with severity FATAL and SQLSTATE 08001 where possible.

## Life of a MySQL connection

1. The handler sends a greeting with 20 fresh random bytes and the flags that every supported server has. One 10 second deadline covers the whole login.
2. SSLRequest starts TLS with the proxy certificate. Bytes that came with the request become part of the handshake, so nothing sent in clear is read as if it came through TLS.
3. The login message gives the user; its proof is dropped. `route::parse_login`, or `route::parse_host` for a login without a deployment, gives the key. Resolve and dial.
4. The handler reads the greeting of the backend and starts TLS there if the client uses it. It sends the login with the plain user, an empty proof and a plugin name that no server knows. The server then always asks for another plugin (AuthSwitchRequest) with its own random bytes. A client accepts this request only once, which is why the proxy lets the server send it.
5. `authenticate` carries packets between both sides, each with its own sequence number. `protocol::mysql` decides which may pass: a request for a full password only if both sides use TLS, answers only with the right size.
6. OK starts `pipe`; an error goes to the client and ends the connection. If the client gives up earlier, the handler answers the server with a wrong password, because MariaDB counts plain disconnects against the proxy's address.

## Life of a gateway connection

1. The handler sets a 10 second deadline and peeks at five bytes without consuming them.
2. **TLS record** (`0x16 0x03`): it peeks the whole first record (at most 16 KiB plus header) and extracts the server name by feeding it to the rustls `Acceptor`, which stops right after reading the ClientHello.
   - Route exists and allows sni: with passthrough, dial the backend, replay the buffered bytes, pipe. With terminate, finish the handshake with the proxy certificate, dial, pipe plaintext.
   - Otherwise, if there is a login parser and a certificate: terminate TLS and continue on the decrypted stream.
   - Otherwise close.
3. **Plaintext**: continue if there is a login parser, else close.
4. The login parser parses the first message into a value that knows its user and can be encoded again with another one.
5. `route::parse_login`, resolve with strategy username, dial, send the re-encoded first message. Bytes the client already sent after it (pipelined commands) are still in the buffer and follow.
6. `pipe` until either side closes. Routing errors become `-ERR` replies for Redis; other protocols are closed.

## Service discovery

`discovery::Kubernetes` runs one watcher for Services, filtered server side by the label selector `xdatabase-proxy-enabled=true,xdatabase-proxy-database-type=<type>` and optionally by namespace. An index keyed by deployment and pooled flag gives constant time lookup. A lookup filters candidates by the routing label, already sorted by `namespace/name`, warns once per distinct candidate set when more than one remains (or fails with `DUPLICATE_ROUTES=reject`), and picks the destination port. Watch, relist and reconnect come from kube; during a relist the old index stays in use. `Kubernetes::watch` waits for the first complete list, so the proxy is never ready with an empty table.

## Certificates

`certstore::ensure` loads the certificate from the store. If loading fails and auto generation is on, or the certificate is the proxy's own self-signed one and expires within the renewal window, it generates a new one and saves it (Kubernetes: create if missing, update if renewing; concurrent replicas converge on the first writer), then loads again. `main.rs` repeats `ensure` every 6 hours and swaps the certificate that new handshakes use.

## Shutdown

On SIGTERM or SIGINT the proxy still accepts clients for `SHUTDOWN_DELAY_SECONDS` (5 in a pod, else 0), then the listener closes. Sessions have until 25 seconds after the signal, the remainder are closed, readiness turns off and the process exits. Keep `terminationGracePeriodSeconds` above 25 (the manifests use 40).

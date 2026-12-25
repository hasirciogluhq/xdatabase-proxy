---
title: Log messages
parent: Reference
nav_order: 2
---

# Log messages

Value of the `msg` field, grouped by area. DEBUG messages appear only with `DEBUG=true`.

## Lifecycle

| Level | msg | Meaning |
| --- | --- | --- |
| INFO | starting xdatabase-proxy | Fields `version`, `discovery`, `tls` |
| INFO | listening | Listener open, `/ready` is 200. Field `port` |
| INFO | stopped | Shutdown finished |
| WARN | TLS is disabled, client connections will not be encrypted | `TLS_ENABLED=false` for a type that routes by username |
| ERROR | health server | The health port could not be served (for example already in use) |
| ERROR | fatal | Startup failed; the process exits 1. Field `error` |

Configuration errors are printed as `configuration error: …` on standard error before logging starts.

## Connections

| Level | msg | Meaning |
| --- | --- | --- |
| DEBUG | session started | Backend dialled, bytes flowing. Fields `via`, `deployment`, `pooled`, `backend` |
| DEBUG | session started (tls terminated) | Same, for an SNI route with `SNI_TLS_MODE=terminate` |
| WARN | resolve failed | No route, route not allowed, or bad destination port. Field `error` |
| ERROR | dial failed | Backend unreachable within `DIAL_TIMEOUT_SECONDS`. Fields `backend`, `error` |
| DEBUG | login accepted / login denied by the server | MySQL or MariaDB finished the login. Fields `backend`, `tls` (is the backend connection encrypted) for accepted ones |
| DEBUG | login refused | The proxy ended a MySQL or MariaDB login. Field `reason` is the message the client got |
| DEBUG | startup failed | PostgreSQL startup malformed, too slow, CancelRequest, direct TLS without TLS, too many negotiation packets |
| DEBUG | login read failed | Redis, ClickHouse or Neo4j login not routable |
| DEBUG | bolt negotiation failed | Not a Bolt client (HTTP, WebSocket), or no Bolt version the proxy knows |
| ERROR | forward login failed | The backend closed during the login, or does not support the Bolt version of the client. Fields `backend` (Neo4j), `error` |
| DEBUG | login failed | SQL Server client went away, was too slow, or sent something else than PRELOGIN, TLS and LOGIN7 |
| DEBUG | unsupported login | SQL Server login of a kind that is not supported. Field `error` |
| ERROR | backend login failed | SQL Server or MySQL was reached, but had a refused certificate, did not answer, or answered with something unexpected. SQL Server also: it did not encrypt or redirects clients. Fields `backend`, `error`. A wrong password is not logged |
| DEBUG | tls handshake failed | Client TLS handshake with the proxy failed (often an untrusted certificate) |
| DEBUG | sni route unavailable | Server name has no usable route; field `host`. The proxy then tries username routing or closes |
| DEBUG | plaintext connection but protocol is routed by SNI only | Plaintext client on mongodb or tls |
| ERROR | forward startup failed / forward login failed / forward client hello failed | Backend closed while the first message was being sent |

## Server

| Level | msg | Meaning |
| --- | --- | --- |
| WARN | connection limit reached, rejecting | `MAX_CONNECTIONS` reached. Field `remote` |
| WARN | accept failed, retrying | Temporary accept error, for example out of file descriptors. Field `delay` |
| INFO | stopping, still accepting connections | SIGTERM received, the listener closes after the delay. Field `seconds`. Since 2.6.0 |
| WARN | shutdown timeout, closing remaining connections | Sessions still open 25 s after the signal to stop |
| ERROR | session failed | A session ended with an internal error; others are not affected. Please report it. Since 2.3.0 |
| WARN | health accept failed, retrying | Temporary accept error on the health port. Since 2.3.0 |

## Discovery and TLS

| Level | msg | Meaning |
| --- | --- | --- |
| WARN | several services match one route, using the first by namespace/name; … | Ambiguous route; fields `chosen`, `candidates`. Logged once per candidate set. With `DUPLICATE_ROUTES=reject` the connection fails with `resolve failed` instead. Since 2.2.0 |
| WARN | service watch failed, retrying | The API server is unreachable or refused the watch. Known routes keep working. Since 2.3.0 |
| INFO | generating self-signed certificate | Field `renewal` is true when an expiring own certificate is replaced |
| WARN | storing certificate failed, reloading | Another replica won the race, or the file or Secret is not writable |
| WARN | certificate refresh failed | The 6 hourly reload failed; the current certificate stays in use |

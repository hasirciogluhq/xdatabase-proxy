---
title: Neo4j
parent: Databases
nav_order: 5
---

# Neo4j

`DATABASE_TYPE=neo4j`. Usually with `PROXY_START_PORT=7687`.

Only the **Bolt protocol** over TCP is supported. Bolt over WebSocket (Neo4j Browser) and the HTTP API are not: such connections are closed. Default routing: username and sni.

## Connecting by username

Put the deployment in the user name:

```bash
cypher-shell -a bolt://proxy.example.com:7687 -u neo4j.graph1 -p secret
cypher-shell -a bolt+ssc://proxy.example.com:7687 -u neo4j.graph1.pool -p secret     # TLS, self-signed certificate
```

```python
GraphDatabase.driver("bolt+s://proxy.example.com:7687", auth=("neo4j.graph1", "secret"))
```

The proxy replaces `neo4j.graph1` with `neo4j` and sends everything else of the login unchanged. Every authentication scheme with a user name (`principal`) can be routed; the server decides whether it accepts it. Logins without one (`none`, `bearer`) need SNI routing.

With TLS (`bolt+s`, `bolt+ssc`) the proxy ends TLS with its own certificate and talks plain TCP to the server.

### Bolt versions

Client and server normally agree on a Bolt version before the login. Here the proxy has to answer before it knows the server. It takes the version the client prefers, of 4.0 to 4.4 and 5.0 to 5.8, and then asks the server for exactly the same one.

**If the server does not support that version, the login fails** with `backend does not support the Bolt version agreed with the client`. Current drivers prefer 5.8, so username routing with them needs Neo4j 5.26 or newer. Clients of an older server must use SNI routing, where client and server agree directly, or a driver from the time of the server.

Versions newer than 5.8 are not used. Current drivers then fall back to 5.8.

## Connecting by server name

```bash
cypher-shell -a bolt+s://graph1.neo4j.example.com:7687 -u neo4j -p secret
```

With TLS and a host name that has a route, the connection is routed by SNI. The login is not read, so any Bolt version, user name and authentication scheme works. `SNI_TLS_MODE=passthrough` (default) needs TLS on the server (`server.bolt.tls_level`), `terminate` does not. If the host name has no route, the proxy ends TLS itself and routes by the user name.

## `bolt://` or `neo4j://`

Use `bolt://`, `bolt+s://` or `bolt+ssc://`.

With `neo4j://` the driver asks the server for a list of addresses and connects to those. A single server (tested with Neo4j 5.26 Community) answers with the address the client used, so the driver stays on the proxy. A cluster answers with the addresses of its members, and the driver then goes around the proxy or cannot connect. This is not supported.

## Errors

| Situation | Client sees |
| --- | --- |
| No deployment in the user, unknown deployment, route not allowed | `Neo.ClientError.Security.Unauthorized`: `no backend for this user; expected user.deployment[.pool]` |
| Login that cannot be read or has no user name | `Neo.ClientError.Request.Invalid`: `unsupported login: …` |
| Server does not support the Bolt version | `Neo.ClientError.Request.Invalid`: `backend does not support the Bolt version …` |
| Backend unreachable | `Neo.TransientError.General.DatabaseUnavailable`: `backend unavailable`; drivers may retry |
| No common Bolt version, WebSocket, HTTP | connection closed |

## Limits

- A session keeps its server. Logging in again inside it (LOGOFF and LOGON) is sent unchanged, so it needs the plain user name. Drivers use this for `auth` on a session and for rotating credentials. Create one driver per user instead, or use SNI routing.
- A client that waits for the answer to HELLO before it sends LOGON gets that answer from the proxy, with the server name `Neo4j/5.0.0` instead of the real version. cypher-shell and the Python driver do not wait.
- From Bolt 5.8 on the server tells clients its `advertised_address` after a successful login. The proxy does not change it.
- Tested with cypher-shell and the Python driver against Neo4j Community. Clusters and roles need the Enterprise edition and are not tested.

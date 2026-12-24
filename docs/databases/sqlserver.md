---
title: SQL Server
parent: Databases
nav_order: 4
---

# SQL Server

`DATABASE_TYPE=sqlserver` (or `mssql`). Usually with `PROXY_START_PORT=1433`. Services keep the label `xdatabase-proxy-database-type: sqlserver`.

SQL Server logins (user and password) over TDS 7.2 to 7.4 are supported. That is what drivers use unless you ask for "strict" encryption.

## Connecting by username

```bash
sqlcmd -S proxy.example.com,1433 -U sa.orders -P secret -C
sqlcmd -S proxy.example.com,1433 -U sa.orders.pool -P secret -C
```

```
Server=proxy.example.com,1433;User Id=app.orders;Password=secret;Encrypt=True;TrustServerCertificate=True
```

The proxy sends `sa` to the server. Everything else in the login stays the same: password, database, application name, packet size, MARS, a new password. Always give the port; the SQL Server Browser service and `host\instance` names do not go through the proxy.

`-C` and `TrustServerCertificate=True` accept the proxy's self-signed certificate. Give the proxy a [certificate](../tls.md) that clients can verify and leave them out.

## Connecting by server name

If the login has no deployment, the TLS server name is used: `sqlcmd -S orders.sql.example.com -U sa` goes to `orders`. A deployment in the login always wins. Because a dot in the user name starts the deployment, users such as `john.doe` must add it: `john.doe.orders`.

## Encryption

The proxy always encrypts the whole connection, on both sides, with TLS 1.2 (TDS 7 does not use TLS 1.3).

| Client setting | Result |
| --- | --- |
| Encrypt mandatory (`-Nm`, `Encrypt=True`) | works |
| Encrypt optional (`-No`, `Encrypt=False`) | works, and is encrypted anyway |
| Client without TLS support | refused, as by a server with "Force Encryption" |
| Encrypt strict (`-Ns`, TDS 8.0) | passed through by server name, see below |

`TLS_ENABLED=false` is refused, because the password in a SQL Server login can be read by anyone who sees it.

The proxy also encrypts the connection to the server, and never sends a login to a server that does not offer it. By default it accepts any certificate of the server, because SQL Server makes up a new one at each start if none is configured. This protects against listening, but not against somebody who takes the place of the server. To check the certificate, set `BACKEND_TLS_CA_FILE` to a PEM file with the authorities you trust. The certificate of each server then needs its host name (the one in `STATIC_BACKENDS`, or `service.namespace.svc.cluster.local`) as a subject alternative name. A certificate with only a common name, or one that is itself a certificate authority, as `openssl req -x509` makes by default, is refused.

### Strict encryption (TDS 8.0)

A strict connection starts with TLS, so it is routed by host name only and passed through: `orders.sql.example.com` goes to `orders`, the user has no suffix and the client sees the certificate of the server. If the host name has no route, the connection is closed. `SNI_TLS_MODE=terminate` is not available.

SQL Server 2022 on Linux refused strict connections in our tests, also with a configured certificate (error 17821). The tests therefore only show that such a connection reaches the right server.

## Errors

The proxy answers with a normal SQL Server error, which clients show:

| Number | Message | Meaning |
| --- | --- | --- |
| 18456 | `no backend for this user; expected user.deployment[.pool]` | No deployment, or an unknown one |
| 18456 | `Windows (integrated) login is not supported, …`, `Microsoft Entra login is not supported, …` | See Limits |
| 40613 | `backend unavailable` | Server not reachable, without encryption, with a refused certificate, or redirecting |

Errors of the server itself, such as `Login failed for user 'sa'`, arrive unchanged.

## Limits

- Windows (NTLM, Kerberos) and Microsoft Entra logins are refused. The client binds them to the server or its TLS connection.
- TDS 7.1 and older (SQL Server 2000 clients) is refused.
- A server may tell the client to continue at another address: read-only routing of an availability group, or the redirect of Azure SQL. The client would then leave the proxy, so the proxy refuses the connection and logs `backend login failed`. Point a deployment at the replica itself. This is tested with a fake server only.
- If `Failover Partner` is in the connection string, the client connects to the partner by itself.
- The server sees the address of the proxy as client address, for example in its error log.
- Tested with SQL Server 2022 on Linux, sqlcmd 18 (ODBC), and by hand with pymssql (FreeTDS) and python-tds.

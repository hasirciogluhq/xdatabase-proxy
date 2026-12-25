---
title: MySQL and MariaDB
parent: Databases
nav_order: 6
---

# MySQL and MariaDB

`DATABASE_TYPE=mysql`, `mariadb` or `tidb`. Usually with `PROXY_START_PORT=3306`.

Tested end to end with MySQL 8.4, MariaDB 11.4 and TiDB 8.5, each with the official `mysql` and `mariadb` clients, with and without TLS. Default routing: username.

The three names route in the same way, and Services always keep the label `xdatabase-proxy-database-type: mysql`. The name only decides which server version the proxy shows to clients before it knows the backend, because some clients choose their SQL by it:

| DATABASE_TYPE | Version shown |
| --- | --- |
| mysql | `8.4.0-xdatabase-proxy` |
| mariadb | `10.6.0-MariaDB-xdatabase-proxy` |
| tidb | `8.0.11-TiDB-xdatabase-proxy` |

`SELECT VERSION()` returns the version of the real server.

## Connecting

```bash
mysql -h proxy.example.com -u alice.orders -p appdb          # direct endpoint of deployment "orders"
mysql -h proxy.example.com -u alice.orders.pool -p appdb     # pooled endpoint
mariadb -h proxy.example.com -u alice.orders -p --ssl-ca=ca.pem appdb
```

```
mysql://alice.orders:secret@proxy.example.com:3306/appdb
```

PyMySQL and MySQL Connector/Python were tried by hand and work. Other drivers should work if they support protocol 4.1 and authentication plugins (MySQL 5.5 or newer).

The `mariadb` client 11.4 verifies the server certificate by default and refuses the proxy's self-signed one. Use your own certificate with `--ssl-ca`, or `--skip-ssl-verify-server-cert` for tests.

## What the proxy does

In this protocol the server speaks first, and the password proof depends on a random number from the server. So the proxy logs in the client in two steps:

1. It greets the client itself, with a new random number for every connection.
2. If the client asks for TLS, it ends TLS here. Then it reads the login and throws away the password proof in it, which is useless for any server.
3. It splits the user: `alice.orders.pool` → user `alice`, deployment `orders`, pooled. Then it dials the backend.
4. It starts a login at the backend as `alice`, without a proof. The backend answers with its own random number and the authentication plugin of that user.
5. It passes this request to the client, which proves its password again, now to the real server. The proxy carries these messages until the server accepts or refuses.
6. It copies bytes both ways.

All of this must finish within 10 seconds. The proxy never decides about a password. A refusal such as `Access denied for user 'alice'@'10.0.0.7'` comes from the server, and the address in it is the proxy's.

## Authentication plugins

| Plugin | Client without TLS | Client with TLS, backend with TLS | Client with TLS, backend without TLS |
| --- | --- | --- | --- |
| mysql_native_password | yes | yes | yes |
| caching_sha2_password | yes | yes | only while the password is in the server's cache |
| sha256_password | yes | yes | refused |
| client_ed25519 (MariaDB) | yes | yes | yes |
| parsec (MariaDB 11.6 and newer) | passed on, not tested | passed on, not tested | passed on, not tested |
| mysql_clear_password and all others (PAM, LDAP, Kerberos, …) | refused | passed on, not tested | refused |

With mysql_native_password and client_ed25519 the proxy never sees the password. With caching_sha2_password and sha256_password a client inside TLS may send the full password. The proxy then sees it, as every TLS end point does, and passes it on only inside TLS. It does not log it. A client without TLS encrypts the password with the server's RSA key, and the proxy cannot read it.

## TLS

The connection to the backend follows the client:

| Client | Backend offers TLS | Proxy to backend |
| --- | --- | --- |
| with TLS | yes | TLS |
| with TLS | no | plain TCP |
| without TLS | any | plain TCP |

So `REQUIRE SSL` and `require_secure_transport` have the same effect as on a direct connection.

**The certificate of the backend is not verified by default**, because MySQL and MariaDB make their own self-signed one. This protects against listeners between proxy and backend, not against somebody who can redirect that traffic. To verify it, set `BACKEND_TLS_CA_FILE` to a PEM file with the certificate authority. The certificate must then name the host the proxy dials (in Kubernetes `<service>.<namespace>.svc.<CLUSTER_DOMAIN>`), and clients with TLS are refused if the backend has no TLS or another certificate. Clients without TLS are not affected: their connections stay plain on both sides.

`SNI_TLS_MODE=terminate` is a configuration error, because the proxy always terminates TLS here. With `TLS_ENABLED=false` the proxy does not offer TLS.

## Routing by server name

A client starts TLS only after the greeting, so TLS cannot be passed through. But if the login has no deployment, the proxy uses the TLS server name, as for PostgreSQL:

```bash
mysql -h orders.pool.mysql.example.com -u alice -p --ssl-mode=REQUIRED --tls-sni-servername=orders.pool.mysql.example.com
```

The Service must allow it with `xdatabase-proxy-routing: sni` or `all`. A deployment in the login always wins.

## Errors

| Situation | Client sees |
| --- | --- |
| No deployment (and no usable server name), unknown deployment, or route does not allow the strategy | `ERROR 1043 (08S01): no backend for this user; expected user.deployment[.pool]` |
| Backend unreachable, or its certificate is not accepted | `ERROR 1043 (08S01): backend unavailable` |
| Plugin that needs TLS | `ERROR 1043 (08S01): this user's authentication plugin needs TLS` or `… needs a server with TLS` |
| caching_sha2_password not in the cache, client with TLS, backend without | `ERROR 1043 (08S01): the server needs the full password but has no TLS` |
| Malformed or slow login, client older than protocol 4.1 | `ERROR 1043 (08S01): …` with the reason |
| Wrong password, no rights, too many connections | the server's own error |
| Connection limit of the proxy reached | connection closed |

## Limits

- **Change user** (`COM_CHANGE_USER`, `mysql_change_user()`, some connection pools) goes to the server as it is. With MySQL and MariaDB it works with the plain user name and fails with `alice.orders`. With TiDB it always fails, because TiDB expects a proof for its own greeting, which the client never saw. It cannot move a session to another deployment. Resetting a session (`COM_RESET_CONNECTION`) works.
- **Ctrl+C** in the clients does not stop a query. They send `KILL QUERY` with the connection id of the greeting. The proxy does not know the id at that time and shows 0, so that nobody stops the query of someone else. Use `SELECT CONNECTION_ID()` and `KILL QUERY` in another session.
- **Not offered to clients**, because the proxy must promise it before it knows the backend: compression, session state tracking, query attributes, multi-factor authentication and the MariaDB protocol extensions. Clients work without them. A client that insists on compression fails: `mysql --compression-algorithms=zlib` needs `,uncompressed`.
- **Client certificates** are not requested, so accounts with `REQUIRE X509`, `SUBJECT` or `ISSUER` cannot log in.
- **The server sees the address of the proxy.** This matters for accounts such as `'alice'@'10.%'`: see [Security](../security.md#mysql-accounts-bound-to-a-host).
- A login message may have at most 16 KiB.

---
title: Databases
nav_order: 6
has_children: true
---

# Databases

One page per protocol: how clients connect, what the proxy reads and rewrites, which TLS modes apply, and the known limits.

| Database | DATABASE_TYPE | Username routing | SNI routing | Default routing label | Test coverage |
| --- | --- | --- | --- | --- | --- |
| [PostgreSQL](postgresql.md) | postgresql | yes, StartupMessage | yes, if the label allows it | username | unit tests and e2e with real PostgreSQL 17/18 |
| [PostgreSQL-compatible](postgresql.md#postgresql-compatible-databases) | cockroachdb, yugabytedb, timescaledb, citus, greenplum, questdb, cratedb | yes | yes, if allowed | username | same code path, not run against the real products |
| [MySQL, MariaDB, TiDB](mysql.md) | mysql, mariadb, tidb | yes, login message | yes, if the label allows it | username | unit tests and e2e with real MySQL 8.4, MariaDB 11.4 and TiDB 8.5 |
| [Redis](redis.md) | redis | yes, AUTH or HELLO … AUTH | yes | username and sni | unit tests and e2e with real Redis |
| [Valkey](redis.md) | valkey or redis | yes, same as Redis | yes | username and sni | same code path as Redis, e2e with real Valkey 8 |
| [KeyDB](redis.md) | keydb or redis | yes, same as Redis | yes | username and sni | same code path as Redis, e2e with real KeyDB 6.3 |
| [Dragonfly](redis.md#dragonfly) | dragonfly or redis | yes, same as Redis | yes | username and sni | same code path as Redis, e2e with real Dragonfly 2.2 |
| [ClickHouse](clickhouse.md) | clickhouse | yes, native Hello packet | yes | username and sni | unit tests and e2e with real ClickHouse |
| [Neo4j](neo4j.md) | neo4j | yes, Bolt HELLO or LOGON | yes | username and sni | unit tests and e2e with real Neo4j 5 Community |
| [SQL Server](sqlserver.md) | sqlserver, mssql | yes, LOGIN7 message | yes, for strict connections and logins without a deployment | username and sni | unit tests and e2e with real SQL Server 2022 |
| [MongoDB](mongodb.md) | mongodb | no | yes, required | sni | e2e with real MongoDB 8 (passthrough and terminate) |
| [Generic TLS](mongodb.md#generic-tls-protocols) | tls | no | yes, required | sni | unit tests with a TLS backend |

Default ports in the examples: PostgreSQL 5432, MySQL and MariaDB 3306, Redis 6379, ClickHouse 9000, Neo4j 7687, SQL Server 1433, MongoDB 27017. The proxy listens on `PROXY_START_PORT` (default 5432) whatever the type, so set it to the port your clients expect.

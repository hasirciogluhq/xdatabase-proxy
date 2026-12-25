#!/usr/bin/env bash
# End-to-end tests against real databases, all inside Docker.
#
# A throw-away Docker network holds: the database, the proxy (the freshly built
# linux binary mounted into a tiny container) and a client container that runs the
# database's own CLI. The host needs Docker, Python 3, openssl, Rust and cargo-zigbuild
# (with zig), which links a static linux binary from any system.
#
#   scripts/e2e.sh                        # postgres, mysql, mariadb, tidb, redis, valkey, keydb, dragonfly, clickhouse, mongodb, neo4j
#   E2E_ONLY="postgres redis" scripts/e2e.sh
#   E2E_ONLY=sqlserver scripts/e2e.sh     # opt-in: starts the Developer edition of SQL Server, which
#                                         # accepts Microsoft's licence for it (see docs/development.md)
#
# E2E_BINARY=path uses an existing static linux binary instead of building one.
#
# Image overrides (useful offline or on a slow connection):
#   E2E_PROXY_IMAGE  any image with a shell-less static exec capability (default busybox:1.37)
#   E2E_PG_IMAGE     PostgreSQL server and psql, version 17 or newer for direct TLS (default postgres:17-alpine)
#   E2E_MYSQL_IMAGE  MySQL server and mysql (default mysql:8.4)
#   E2E_MARIADB_IMAGE MariaDB server and mariadb (default mariadb:11.4)
#   E2E_TIDB_IMAGE   TiDB server (default pingcap/tidb:v8.5.0)
#   E2E_REDIS_IMAGE  Redis server and redis-cli (default redis:7-alpine)
#   E2E_VALKEY_IMAGE Valkey server and valkey-cli (default valkey/valkey:8-alpine)
#   E2E_KEYDB_IMAGE  KeyDB server and keydb-cli (default eqalpha/keydb:alpine)
#   E2E_DRAGONFLY_IMAGE  Dragonfly server (default docker.dragonflydb.io/dragonflydb/dragonfly:v2.2.1); the CLI is redis-cli from E2E_REDIS_IMAGE
#   E2E_CH_IMAGE     ClickHouse server and clickhouse-client (default clickhouse/clickhouse-server:latest-alpine)
#   E2E_MONGO_IMAGE  MongoDB server and mongosh (default mongo:8)
#   E2E_NEO4J_IMAGE  Neo4j Community server and cypher-shell (default neo4j:5-community)
#   E2E_MSSQL_IMAGE  SQL Server and sqlcmd, linux/amd64 only (default mcr.microsoft.com/mssql/server:2022-latest)
set -uo pipefail
cd "$(dirname "$0")/.."

PROXY_IMAGE=${E2E_PROXY_IMAGE:-busybox:1.37}
PG_IMAGE=${E2E_PG_IMAGE:-postgres:17-alpine}
MYSQL_IMAGE=${E2E_MYSQL_IMAGE:-mysql:8.4}
MARIADB_IMAGE=${E2E_MARIADB_IMAGE:-mariadb:11.4}
TIDB_IMAGE=${E2E_TIDB_IMAGE:-pingcap/tidb:v8.5.0}
REDIS_IMAGE=${E2E_REDIS_IMAGE:-redis:7-alpine}
VALKEY_IMAGE=${E2E_VALKEY_IMAGE:-valkey/valkey:8-alpine}
KEYDB_IMAGE=${E2E_KEYDB_IMAGE:-eqalpha/keydb:alpine}
DRAGONFLY_IMAGE=${E2E_DRAGONFLY_IMAGE:-docker.dragonflydb.io/dragonflydb/dragonfly:v2.2.1}
CH_IMAGE=${E2E_CH_IMAGE:-clickhouse/clickhouse-server:latest-alpine}
MONGO_IMAGE=${E2E_MONGO_IMAGE:-mongo:8}
NEO4J_IMAGE=${E2E_NEO4J_IMAGE:-neo4j:5-community}
MSSQL_IMAGE=${E2E_MSSQL_IMAGE:-mcr.microsoft.com/mssql/server:2022-latest}
ONLY=${E2E_ONLY:-"postgres mysql mariadb tidb redis valkey keydb dragonfly clickhouse mongodb neo4j"}
ALIASES=() # extra "docker run" args for the next proxy (network aliases used as SNI host names, published ports, files)

NET="xdp-e2e-$$"
WORK=$(mktemp -d)
FAILED=0

cleanup() {
  docker ps -aq --filter "label=xdp-e2e=$$" | xargs -r docker rm -fv >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT

if [ -n "${E2E_BINARY:-}" ]; then
  cp "$E2E_BINARY" "$WORK/xdatabase-proxy" || exit 1
else
  case $(docker version --format '{{.Server.Arch}}') in
    arm64) target=aarch64-unknown-linux-musl ;;
    *) target=x86_64-unknown-linux-musl ;;
  esac
  echo "building $target proxy binary"
  rustup target add "$target" >/dev/null 2>&1
  cargo zigbuild --release --locked --target "$target" || exit 1
  cp "target/$target/release/xdatabase-proxy" "$WORK/xdatabase-proxy" || exit 1
fi
docker network create "$NET" >/dev/null || exit 1

# run_bg NAME IMAGE [docker run args...] -- [command...]
run_bg() {
  local name=$1 image=$2; shift 2
  docker run -d --name "$name" --network "$NET" --label "xdp-e2e=$$" "$@" >/dev/null || return 1
}

# start_proxy NAME ENV... : proxy container running the freshly built binary
start_proxy() {
  local name=$1; shift
  local envs=()
  for e in "$@"; do envs+=(-e "$e"); done
  docker run -d --name "$name" --network "$NET" --label "xdp-e2e=$$" -v "$WORK/xdatabase-proxy:/xdp:ro" \
    "${ALIASES[@]}" "${envs[@]}" "$PROXY_IMAGE" /xdp >/dev/null || return 1
  for _ in $(seq 50); do
    docker logs "$name" 2>&1 | grep -q '"msg":"listening"' && return 0
    sleep 0.2
  done
  echo "proxy $name did not start:"; docker logs "$name" 2>&1 | tail -5
  return 1
}

# wait_for DESCRIPTION [CONTAINER] CMD... : retry a command for up to 60 s.
# With a CONTAINER name (when the second argument names a running container) its log is printed on timeout.
wait_for() {
  local what=$1 ctr=""; shift
  if docker inspect "$1" >/dev/null 2>&1; then ctr=$1; shift; fi
  for _ in $(seq 120); do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done
  echo "timeout waiting for $what"
  if [ -n "$ctr" ]; then
    echo "--- last command output:"; "$@" 2>&1 | tail -5
    echo "--- container state: $(docker inspect -f '{{.State.Status}} exit={{.State.ExitCode}}' "$ctr")"
    echo "--- container log:"; docker logs "$ctr" 2>&1 | tail -15
  fi
  return 1
}

# client IMAGE ARGS... : run a CLI in a container on the test network
client() { local image=$1; shift; docker run --rm --network "$NET" "$image" "$@"; }

# check NAME EXPECTED CMD... : the command output must contain EXPECTED
check() {
  local name=$1 want=$2; shift 2
  local out
  if out=$("$@" 2>&1) && grep -qF -- "$want" <<<"$out"; then
    echo "  PASS  $name"
  else
    echo "  FAIL  $name (wanted: $want)"; sed 's/^/        /' <<<"$out" | head -8
    FAILED=1
  fi
}

# check_fails NAME EXPECTED CMD... : the command must fail and print EXPECTED
check_fails() {
  local name=$1 want=$2; shift 2
  local out
  if out=$("$@" 2>&1); then
    echo "  FAIL  $name (command succeeded)"; FAILED=1
  elif grep -qF -- "$want" <<<"$out"; then
    echo "  PASS  $name"
  else
    echo "  FAIL  $name (wanted: $want)"; sed 's/^/        /' <<<"$out" | head -8; FAILED=1
  fi
}

test_postgres() {
  echo "== postgresql ($PG_IMAGE)"
  run_bg pg "$PG_IMAGE" -e POSTGRES_PASSWORD=secret "$PG_IMAGE" || return 1
  wait_for "postgres" docker exec pg pg_isready -U postgres || return 1
  start_proxy proxy-pg DATABASE_TYPE=postgresql STATIC_BACKENDS=e2e=pg:5432,e2e.pool=pg:5432 || return 1
  local psql=(client "$PG_IMAGE" psql -tA -c)
  local base="host=proxy-pg user=postgres.e2e dbname=postgres"
  # PGPASSWORD must reach the client container
  psql() { docker run --rm --network "$NET" -e PGPASSWORD=secret "$PG_IMAGE" psql -tA "$@"; }
  check "login routes and user suffix is stripped (TLS)" "postgres" psql "$base sslmode=require" -c "select current_user"
  check "plaintext connection" "postgres" psql "$base sslmode=disable" -c "select current_user"
  check "pooled route (.pool)" "postgres" psql "host=proxy-pg user=postgres.e2e.pool dbname=postgres sslmode=require" -c "select current_user"
  check "database defaults to postgres when equal to login" "postgres" psql "host=proxy-pg user=postgres.e2e sslmode=disable" -c "select current_database()"
  # \conninfo: psql 17 prints "SSL connection (protocol: ...)", psql 18 prints a table row "SSL Connection|true"
  tls_in_use() { psql "$base sslmode=require" -c '\conninfo' | grep -iE 'ssl connection( \(|\|true)'; }
  check "TLS is really negotiated with the client" "onnection" tls_in_use
  check "direct TLS (sslnegotiation=direct)" "postgres" psql "$base sslmode=require sslnegotiation=direct" -c "select current_user"
  check_fails "unknown deployment is rejected" "no backend for this user" psql "host=proxy-pg user=postgres.nope dbname=postgres sslmode=disable" -c "select 1"
  check_fails "login without deployment is rejected" "no backend for this user" psql "host=proxy-pg user=postgres dbname=postgres sslmode=disable" -c "select 1"
  check "large result passes through" "100000" psql "$base sslmode=require" -c "select count(*) from generate_series(1,100000)"
}

# The two official clients, kept running because starting a container per query takes long.
start_mysql_clients() {
  docker inspect cli-mysql >/dev/null 2>&1 && return 0
  run_bg cli-mysql "$MYSQL_IMAGE" --entrypoint sleep "$MYSQL_IMAGE" infinity &&
    run_bg cli-mariadb "$MARIADB_IMAGE" --entrypoint sleep "$MARIADB_IMAGE" infinity
}

# sql CLIENT TRANSPORT PASSWORD ARGS... : runs a query with the mysql or the mariadb client
sql() {
  local client=$1 transport=$2 password=$3 args=(-BN); shift 3
  case $client-$transport in
    mysql-tls) args+=(--ssl-mode=REQUIRED) ;;
    mysql-plain) args+=(--ssl-mode=DISABLED --get-server-public-key) ;;
    mariadb-tls) args+=(--ssl --skip-ssl-verify-server-cert) ;; # throw-away certificate
    mariadb-plain) args+=(--skip-ssl) ;;
  esac
  docker exec -e MYSQL_PWD="$password" "cli-$client" "$client" "${args[@]}" "$@"
}

# whoami CLIENT TRANSPORT PASSWORD ARGS... : prints "user@host TLSv1.3" or "user@host plain", as the server sees it
whoami() {
  local out
  out=$(sql "$@" -e "select current_user(); show status like 'Ssl_version'" 2>&1) || { echo "$out"; return 1; }
  tr '\n\t' '  ' <<<"$out" | sed -E 's/Ssl_version +$/plain/; s/Ssl_version //'
}

# mysql_like NAME IMAGE SQL LOGINS SERVER_OPTIONS... : logins with both official clients, then attacks
# from scripts/e2e_mysql_security.py. Two servers with different passwords, so that a wrong route
# cannot go unnoticed. SQL creates the users on server a, LOGINS are "user:password" to try.
mysql_like() {
  local name=$1 image=$2 sql=$3 logins=$4; shift 4
  local a=sec-$name-a b=sec-$name-b proxy=proxy-$name small=proxy-$name-small
  local pw_a=admin-pw-a-5f1c pw_b=admin-pw-b-93de
  echo "== $name ($image)"
  # Server b has a certificate that BACKEND_TLS_CA_FILE can verify, server a makes its own.
  make_certificate "$b" || { echo "openssl failed"; return 1; }
  # Five broken logins are enough to block an address: the proxy must not cause any.
  local options=(--max-connect-errors=5 --skip-name-resolve=OFF --host-cache-size=128 "$@")
  run_bg "$a" "$image" -p 127.0.0.1::3306 -e MYSQL_ROOT_PASSWORD=$pw_a "$image" "${options[@]}" || return 1
  run_bg "$b" "$image" -p 127.0.0.1::3306 -e MYSQL_ROOT_PASSWORD=$pw_b -v "$WORK/tls-$b:/tls:ro" "$image" "${options[@]}" \
    --ssl-ca=/tls/ca.crt --ssl-cert=/tls/server.crt --ssl-key=/tls/server.key || return 1
  start_mysql_clients || return 1
  wait_for "$a" "$a" sql mysql tls $pw_a -h "$a" -u root -e "select 1" || return 1
  wait_for "$b" "$b" sql mysql tls $pw_b -h "$b" -u root -e "select 1" || return 1

  local env=(DATABASE_TYPE="$name" STATIC_BACKENDS="a=$a:3306,a.pool=$b:3306,b=$b:3306" PROXY_START_PORT=3306 DEBUG=true)
  ALIASES=(-p 127.0.0.1::3306 -v "$WORK/tls-$b/ca.crt:/ca.crt:ro")
  start_proxy "$proxy" "${env[@]}" && start_proxy "$small" "${env[@]}" MAX_CONNECTIONS=3 BACKEND_TLS_CA_FILE=/ca.crt
  local started=$?
  ALIASES=()
  [ "$started" -eq 0 ] || return 1

  root() { sql mysql tls $pw_a -h "$a" -u root -e "$1"; }
  root "create database app; create table app.t (n int); create table app.big (s text);
    insert into app.big values (repeat('x', 60000)); create user nopw; create user tlsonly identified by 'tls-pw' require ssl;
    create user nat; grant all on app.* to nat; $sql" || return 1
  local login user password client transport tls
  for login in $logins; do
    user=${login%%:*} password=${login#*:}
    for client in mysql mariadb; do
      [ "$client-$user" = mysql-ed ] && continue # the mysql client has no ed25519 plugin
      for transport in tls plain; do
        [ $transport = tls ] && tls=TLSv1.3 || tls=plain
        root "flush privileges" # empties the cache of caching_sha2_password
        check "$client client, user $user, $transport" "$user@% $tls" whoami $client $transport "$password" -h "$proxy" -u "$user.a"
        [ "$user" = sha ] || continue
        check "$client client, user $user, $transport, password cached" "$user@% $tls" whoami $client $transport "$password" -h "$proxy" -u "$user.a"
      done
    done
  done
  check_fails "wrong password" "Access denied for user 'nat'" sql mysql tls nope -h "$proxy" -u nat.a -e "select 1"
  check "user without a password" "nopw@%" whoami mysql tls "" -h "$proxy" -u nopw.a
  check_fails "and with one" "Access denied" whoami mysql tls nope -h "$proxy" -u nopw.a
  check "REQUIRE SSL, client with TLS" "tlsonly@%" whoami mysql tls tls-pw -h "$proxy" -u tlsonly.a
  check_fails "REQUIRE SSL, client without TLS" "Access denied" whoami mysql plain tls-pw -h "$proxy" -u tlsonly.a
  check "pooled route (.pool)" "$b" sql mysql tls $pw_b -h "$proxy" -u root.a.pool -e "select if(@@ssl_cert = '/tls/server.crt', '$b', 'wrong server')"
  check "database in the login" "app" sql mariadb tls nat-pw -h "$proxy" -u nat.a app -e "select database()"
  check "queries, prepared statement, LOCAL INFILE" "2" docker exec -e MYSQL_PWD=nat-pw cli-mysql sh -c \
    "printf '1\n2\n' > /tmp/n; mysql -h $proxy -u nat.a --local-infile=1 app -BNe \"load data local infile '/tmp/n' into table t; prepare s from 'select count(*) from t'; execute s\""
  check "large result passes through" "24000000" docker exec -e MYSQL_PWD=nat-pw cli-mariadb sh -c \
    "mariadb -h $proxy -u nat.a --skip-ssl-verify-server-cert app -BNe 'with recursive n as (select 1 i union all select i + 1 from n where i < 400) select s from big, n' | tr -d '\n' | wc -c"
  check_fails "unknown deployment is rejected" "no backend for this user" sql mysql tls x -h "$proxy" -u nat.nope -e "select 1"
  check_fails "login without deployment is rejected" "no backend for this user" sql mariadb plain x -h "$proxy" -u nat -e "select 1"
  check "verified certificate of the backend" "root@% TLSv1.3" whoami mysql tls $pw_b -h "$small" -u root.b
  check_fails "backend with a foreign certificate is refused" "backend unavailable" whoami mysql tls nat-pw -h "$small" -u nat.a

  echo "== $name security ($image)"
  port() { docker port "$1" 3306/tcp | head -1 | sed 's/.*://'; }
  python3 scripts/e2e_mysql_security.py --product "$name" --proxy "$(port "$proxy")" --small "$(port "$small")" --small-limit 3 \
    --a "$(port "$a")" --b "$(port "$b")" --proxy-container "$proxy" --small-container "$small" --b-container "$b"
}

# make_certificate HOST : an authority and a server certificate in $WORK/tls-HOST
make_certificate() {
  local dir=$WORK/tls-$1
  mkdir "$dir" && {
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=e2e-ca -keyout "$dir/ca.key" -out "$dir/ca.crt" &&
      openssl req -newkey rsa:2048 -nodes -subj "/CN=$1" -keyout "$dir/server.key" -out "$dir/server.csr" &&
      openssl x509 -req -in "$dir/server.csr" -CA "$dir/ca.crt" -CAkey "$dir/ca.key" -CAcreateserial -days 1 \
        -extfile <(echo "subjectAltName=DNS:$1") -out "$dir/server.crt" && chmod 755 "$dir" && chmod 644 "$dir"/*
  } >/dev/null 2>&1
}

test_mysql() {
  mysql_like mysql "$MYSQL_IMAGE" "alter user nat identified with mysql_native_password by 'nat-pw';
    create user sha identified with caching_sha2_password by 'sha-pw';
    create user sha256 identified with sha256_password by 'sha256-pw'" \
    "nat:nat-pw sha:sha-pw sha256:sha256-pw" --mysql-native-password=ON --local-infile=1
}

test_mariadb() {
  mysql_like mariadb "$MARIADB_IMAGE" "alter user nat identified by 'nat-pw';
    create user ed identified via ed25519 using password('ed-pw')" \
    "nat:nat-pw ed:ed-pw" --plugin-load-add=auth_ed25519
}

test_tidb() {
  echo "== tidb ($TIDB_IMAGE)"
  # The defaults of TiDB have no TLS; the second server makes a certificate.
  printf '[security]\nauto-tls = true\n' > "$WORK/tidb.toml"
  run_bg tidb "$TIDB_IMAGE" "$TIDB_IMAGE" || return 1
  run_bg tidb-tls "$TIDB_IMAGE" -v "$WORK/tidb.toml:/tidb.toml:ro" "$TIDB_IMAGE" -config /tidb.toml || return 1
  start_mysql_clients || return 1
  local server client transport tls
  for server in tidb tidb-tls; do
    wait_for "$server" "$server" sql mysql "" "" -h $server -P 4000 -u root -e "create user if not exists nat identified by 'nat-pw';
      create user if not exists sha identified with caching_sha2_password by 'sha-pw'" || return 1
  done
  start_proxy proxy-tidb DATABASE_TYPE=tidb STATIC_BACKENDS=t=tidb:4000,t.pool=tidb-tls:4000 PROXY_START_PORT=3306 || return 1
  for client in mysql mariadb; do
    for transport in tls plain; do
      [ $transport = tls ] && tls=TLSv1.3 || tls=plain
      check "$client client, $transport, server without TLS" "nat@% plain" whoami $client $transport nat-pw -h proxy-tidb -u nat.t
      check "$client client, $transport, server with TLS" "nat@% $tls" whoami $client $transport nat-pw -h proxy-tidb -u nat.t.pool
    done
    check "$client client, caching_sha2_password" "sha@% TLSv1.3" whoami $client tls sha-pw -h proxy-tidb -u sha.t.pool
    check_fails "$client client, the password is not sent on in clear" "the server needs the full password but has no TLS" \
      whoami $client tls sha-pw -h proxy-tidb -u sha.t
  done
  check_fails "wrong password" "Access denied for user 'nat'" whoami mysql tls nope -h proxy-tidb -u nat.t
  check_fails "unknown deployment is rejected" "no backend for this user" whoami mysql tls nat-pw -h proxy-tidb -u nat.nope
}

# redis_like PREFIX IMAGE DATABASE_TYPE [CLI_IMAGE CLI SERVER...] : login routing with a real CLI.
# Without the optional arguments the image has PREFIX-cli and PREFIX-server.
redis_like() {
  local name=$1 image=$2 type=$3 client=${4:-$2} cli=${5:-$1-cli} server=("${@:6}")
  [ "${#server[@]}" -gt 0 ] || server=("$name-server")
  local proxy=proxy-$name
  echo "== $name ($image)"
  run_bg "$name" "$image" "$image" "${server[@]}" --requirepass secret || return 1
  wait_for "$name" "$name" client "$client" "$cli" -h "$name" -a secret --no-auth-warning ping || return 1
  start_proxy "$proxy" DATABASE_TYPE="$type" STATIC_BACKENDS="cache1=$name:6379,cache1.pool=$name:6379" PROXY_START_PORT=6379 || return 1
  local cmd=(client "$client" "$cli" -h "$proxy" --no-auth-warning --pass secret)
  local rc=("${cmd[@]}" --user default.cache1)
  check "AUTH user.deployment is routed and rewritten" "default" "${rc[@]}" acl whoami
  check "SET through proxy" "OK" "${rc[@]}" set e2e-key e2e-value
  check "GET through proxy" "e2e-value" "${rc[@]}" get e2e-key
  check "pooled route" "default" "${cmd[@]}" --user default.cache1.pool acl whoami
  check "TLS to the proxy (proxy terminates)" "default" "${rc[@]}" --tls --insecure acl whoami
  check "HELLO 3 AUTH (RESP3 clients)" "default" "${rc[@]}" -3 acl whoami
  check_fails "unknown deployment is rejected" "no backend for this user" "${cmd[@]}" --user default.nope ping
  check "pipelined commands after AUTH" "2" client "$client" sh -c "printf 'incr e2e-n\nincr e2e-n\n' | $cli -h $proxy --no-auth-warning --user default.cache1 --pass secret | tail -1"
}

# redis_security PREFIX IMAGE DATABASE_TYPE [CLI_IMAGE CLI SERVER...] : attacks from scripts/e2e_redis_security.py.
# Two servers with different passwords, so that a wrong route cannot go unnoticed.
redis_security() {
  local name=$1 image=$2 type=$3 client=${4:-$2} cli=${5:-$1-cli} server=("${@:6}")
  [ "${#server[@]}" -gt 0 ] || server=("$name-server")
  local a=sec-$1-a b=sec-$1-b proxy=sec-$1-proxy small=sec-$1-small
  echo "== $name security ($image)"
  run_bg "$a" "$image" -p 127.0.0.1::6379 "$image" "${server[@]}" --requirepass admin-pw-a-5f1c || return 1
  run_bg "$b" "$image" -p 127.0.0.1::6379 "$image" "${server[@]}" --requirepass admin-pw-b-93de || return 1
  wait_for "$a" "$a" client "$client" "$cli" -h "$a" -a admin-pw-a-5f1c --no-auth-warning ping || return 1
  wait_for "$b" "$b" client "$client" "$cli" -h "$b" -a admin-pw-b-93de --no-auth-warning ping || return 1
  local env=(DATABASE_TYPE="$type" STATIC_BACKENDS="a=$a:6379,a.pool=$b:6379,b=$b:6379" PROXY_START_PORT=6379 SNI_TLS_MODE=terminate DEBUG=true)
  ALIASES=(-p 127.0.0.1::6379)
  start_proxy "$proxy" "${env[@]}" && start_proxy "$small" "${env[@]}" MAX_CONNECTIONS=3
  local started=$?
  ALIASES=()
  [ "$started" -eq 0 ] || return 1
  port() { docker port "$1" 6379/tcp | head -1 | sed 's/.*://'; }
  python3 scripts/e2e_redis_security.py --server "$name" --proxy "$(port "$proxy")" --small "$(port "$small")" --small-limit 3 \
    --a "$(port "$a")" --b "$(port "$b")" --proxy-container "$proxy" --small-container "$small" --b-container "$b"
}

test_redis() {
  redis_like redis "$REDIS_IMAGE" redis && redis_security redis "$REDIS_IMAGE" redis
}

test_valkey() {
  redis_like valkey "$VALKEY_IMAGE" valkey && redis_security valkey "$VALKEY_IMAGE" valkey
}

test_keydb() {
  # several server threads: KeyDB runs commands of different connections in parallel
  redis_like keydb "$KEYDB_IMAGE" keydb && redis_security keydb "$KEYDB_IMAGE" keydb "$KEYDB_IMAGE" keydb-cli keydb-server --server-threads 4
}

test_dragonfly() {
  # two threads and a memory limit, because by default it takes every core and most of the memory
  local args=(dragonfly "$DRAGONFLY_IMAGE" dragonfly "$REDIS_IMAGE" redis-cli
    dragonfly --logtostderr --proactor_threads=2 --maxmemory=512mb --version_check=false)
  redis_like "${args[@]}" && redis_security "${args[@]}"
}

test_mongodb() {
  echo "== mongodb ($MONGO_IMAGE)"
  # mongod with a throw-away certificate made on the host (the image may not ship openssl);
  # the proxy only passes TLS through, routed by host name (SNI)
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=mongo \
    -keyout "$WORK/mongo.key" -out "$WORK/mongo.crt" >/dev/null 2>&1 || { echo "openssl failed"; return 1; }
  cat "$WORK/mongo.key" "$WORK/mongo.crt" > "$WORK/mongo.pem" && chmod 644 "$WORK/mongo.pem" "$WORK/mongo.crt"
  # mongod 8 refuses TLS without a chain of trust: the self-signed certificate is its own CA,
  # and clients do not have to present a certificate.
  run_bg mongo "$MONGO_IMAGE" -v "$WORK/mongo.pem:/tls/mongo.pem:ro" -v "$WORK/mongo.crt:/tls/ca.pem:ro" "$MONGO_IMAGE" \
    mongod --tlsMode requireTLS --tlsCertificateKeyFile /tls/mongo.pem --tlsCAFile /tls/ca.pem \
    --tlsAllowConnectionsWithoutCertificates --bind_ip_all || return 1
  wait_for "mongod" mongo docker exec mongo mongosh --quiet --tls --tlsAllowInvalidCertificates --tlsAllowInvalidHostnames \
    --eval "db.runCommand({ping:1}).ok" || return 1
  ALIASES=(--network-alias m1.mongo.example.com --network-alias m1.pool.mongo.example.com --network-alias nope.mongo.example.com)
  start_proxy proxy-mongo DATABASE_TYPE=mongodb STATIC_BACKENDS=m1=mongo:27017,m1.pool=mongo:27017 PROXY_START_PORT=27017 || return 1
  ALIASES=()
  local ms=(client "$MONGO_IMAGE" mongosh --quiet --tls --tlsAllowInvalidCertificates --tlsAllowInvalidHostnames --eval)
  check "ping through SNI route" "1" "${ms[@]}" "db.runCommand({ping:1}).ok" --host m1.mongo.example.com
  check "pooled route (.pool host)" "1" "${ms[@]}" "db.runCommand({ping:1}).ok" --host m1.pool.mongo.example.com
  check "insert and read back" "e2e" "${ms[@]}" "db.t.insertOne({v:'e2e'}); db.t.findOne().v" --host m1.mongo.example.com
  check_fails "unknown deployment is refused" "Mongo" "${ms[@]}" "db.runCommand({ping:1}).ok" --host nope.mongo.example.com --serverSelectionTimeoutMS 2000

  # SNI_TLS_MODE=terminate: the proxy presents its own certificate and talks plain TCP to a mongod without TLS
  run_bg mongo-plain "$MONGO_IMAGE" "$MONGO_IMAGE" mongod --bind_ip_all || return 1
  wait_for "plain mongod" mongo-plain docker exec mongo-plain mongosh --quiet --eval "db.runCommand({ping:1}).ok" || return 1
  ALIASES=(--network-alias m2.mongo.example.com)
  start_proxy proxy-mongo-term DATABASE_TYPE=mongodb SNI_TLS_MODE=terminate STATIC_BACKENDS=m2=mongo-plain:27017 PROXY_START_PORT=27017 || return 1
  ALIASES=()
  check "TLS terminated at the proxy, plain backend" "e2e-term" "${ms[@]}" "db.t.insertOne({v:'e2e-term'}); db.t.findOne().v" --host m2.mongo.example.com
}

test_clickhouse() {
  echo "== clickhouse ($CH_IMAGE)"
  run_bg ch "$CH_IMAGE" -e CLICKHOUSE_PASSWORD=secret --ulimit nofile=262144:262144 "$CH_IMAGE" || return 1
  wait_for "clickhouse" docker exec ch clickhouse-client --password secret -q "select 1" || return 1
  start_proxy proxy-ch DATABASE_TYPE=clickhouse STATIC_BACKENDS=ch1=ch:9000,ch1.pool=ch:9000 PROXY_START_PORT=9000 || return 1
  local ch=(client "$CH_IMAGE" clickhouse-client --host proxy-ch --password secret)
  check "Hello user.deployment is routed and rewritten" "default" "${ch[@]}" --user default.ch1 -q "select currentUser()"
  check "query result" "42" "${ch[@]}" --user default.ch1 -q "select 6*7"
  check "pooled route" "default" "${ch[@]}" --user default.ch1.pool -q "select currentUser()"
  check "large result passes through" "1000000" "${ch[@]}" --user default.ch1 -q "select count() from numbers(1000000)"
  check_fails "unknown deployment is rejected" "Connection reset" "${ch[@]}" --user default.nope -q "select 1"
}

test_neo4j() {
  echo "== neo4j ($NEO4J_IMAGE)"
  # Two servers with different passwords and data, so that a wrong route cannot go unnoticed.
  # Server b also accepts TLS. The lock after three wrong passwords would hide what the attacks do.
  mkdir "$WORK/neo4j-ssl" && openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=neo4j-srv-b \
    -keyout "$WORK/neo4j-ssl/private.key" -out "$WORK/neo4j-ssl/public.crt" >/dev/null 2>&1 || { echo "openssl failed"; return 1; }
  chmod 755 "$WORK/neo4j-ssl" && chmod 644 "$WORK"/neo4j-ssl/*
  local env=(-p 127.0.0.1::7687 -e NEO4J_server_memory_heap_max__size=512m -e NEO4J_server_memory_pagecache_size=64m
    -e NEO4J_dbms_security_auth__max__failed__attempts=0)
  run_bg neo4j-srv-a "$NEO4J_IMAGE" "${env[@]}" -e NEO4J_AUTH=neo4j/admin-pw-a-5f1c "$NEO4J_IMAGE" || return 1
  run_bg neo4j-srv-b "$NEO4J_IMAGE" "${env[@]}" -e NEO4J_AUTH=neo4j/admin-pw-b-93de -v "$WORK/neo4j-ssl:/ssl:ro" \
    -e NEO4J_server_bolt_tls__level=OPTIONAL -e NEO4J_dbms_ssl_policy_bolt_enabled=true \
    -e NEO4J_dbms_ssl_policy_bolt_base__directory=/ssl -e NEO4J_dbms_ssl_policy_bolt_private__key=private.key \
    -e NEO4J_dbms_ssl_policy_bolt_public__certificate=public.crt "$NEO4J_IMAGE" || return 1
  wait_for "neo4j a" neo4j-srv-a docker exec neo4j-srv-a cypher-shell -u neo4j -p admin-pw-a-5f1c "CREATE (:Marker {name: 'server-a'})" || return 1
  wait_for "neo4j b" neo4j-srv-b docker exec neo4j-srv-b cypher-shell -u neo4j -p admin-pw-b-93de "CREATE (:Marker {name: 'server-b'})" || return 1

  local env=(DATABASE_TYPE=neo4j STATIC_BACKENDS=a=neo4j-srv-a:7687,a.pool=neo4j-srv-b:7687,b=neo4j-srv-b:7687 PROXY_START_PORT=7687)
  ALIASES=(--network-alias b.neo4j.example.com --network-alias nope.neo4j.example.com)
  start_proxy neo4j-proxy "${env[@]}" || return 1
  # cypher URL USER PASSWORD QUERY
  cypher() { client "$NEO4J_IMAGE" cypher-shell --format plain -a "$1" -u "$2" -p "$3" "$4"; }
  local a=(cypher bolt://neo4j-proxy neo4j.a admin-pw-a-5f1c) marker="MATCH (m:Marker) RETURN m.name"
  check "login is routed and the user suffix is stripped" '"neo4j"' "${a[@]}" "SHOW CURRENT USER YIELD user"
  check "write and read through the proxy" '"e2e-value"' "${a[@]}" "CREATE (t:Test {v: 'e2e-value'}) WITH t DETACH DELETE t RETURN 'e2e-value'"
  check "the login chooses server a" '"server-a"' "${a[@]}" "$marker"
  check "the pooled route is the other server" '"server-b"' cypher bolt://neo4j-proxy neo4j.a.pool admin-pw-b-93de "$marker"
  check "TLS to the proxy (proxy terminates)" '"server-a"' cypher bolt+ssc://neo4j-proxy neo4j.a admin-pw-a-5f1c "$marker"
  check "SNI passthrough: plain user, TLS ends at the server" '"server-b"' cypher bolt+ssc://b.neo4j.example.com neo4j admin-pw-b-93de "$marker"
  check "unknown host name falls back to the login" '"server-a"' cypher bolt+ssc://nope.neo4j.example.com neo4j.a admin-pw-a-5f1c "$marker"
  check "neo4j:// to a single server stays on the proxy" '"server-a"' cypher neo4j://neo4j-proxy neo4j.a admin-pw-a-5f1c "$marker"
  check "large result passes through" "100000" "${a[@]}" "UNWIND range(1,100000) AS x RETURN x"
  check_fails "wrong password is refused by the server" "unauthorized due to authentication failure" cypher bolt://neo4j-proxy neo4j.a wrong "RETURN 1"
  check_fails "unknown deployment is rejected" "no backend for this user" cypher bolt://neo4j-proxy neo4j.nope admin-pw-a-5f1c "RETURN 1"
  check_fails "login without deployment is rejected" "no backend for this user" cypher bolt://neo4j-proxy neo4j admin-pw-a-5f1c "RETURN 1"

  echo "== neo4j security"
  ALIASES=(-p 127.0.0.1::7687)
  env+=(SNI_TLS_MODE=terminate DEBUG=true)
  start_proxy neo4j-sec-proxy "${env[@]}" && start_proxy neo4j-sec-small "${env[@]}" MAX_CONNECTIONS=3
  local started=$?
  ALIASES=()
  [ "$started" -eq 0 ] || return 1
  port() { docker port "$1" 7687/tcp | head -1 | sed 's/.*://'; }
  python3 scripts/e2e_neo4j_security.py --proxy "$(port neo4j-sec-proxy)" --small "$(port neo4j-sec-small)" --small-limit 3 \
    --a "$(port neo4j-srv-a)" --b "$(port neo4j-srv-b)" --proxy-container neo4j-sec-proxy --small-container neo4j-sec-small \
    --b-container neo4j-srv-b
}

test_sqlserver() {
  echo "== sqlserver ($MSSQL_IMAGE)"
  # Two servers with different passwords, so that a wrong route cannot go unnoticed. b has a configured
  # certificate, a makes one up. ACCEPT_EULA accepts
  # the licence of the free Developer edition (MSSQL_PID).
  local a=sec-sqlserver-a b=sec-sqlserver-b proxy=sec-sqlserver-proxy small=sec-sqlserver-small ca=sec-sqlserver-ca
  local sqlcmd=/opt/mssql-tools18/bin/sqlcmd name
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=$b" -addext "subjectAltName=DNS:$b" -addext basicConstraints=critical,CA:FALSE \
    -keyout "$WORK/mssql.key" -out "$WORK/mssql.crt" >/dev/null 2>&1 || { echo "openssl failed"; return 1; }
  printf '[network]\ntlscert = /tls/mssql.crt\ntlskey = /tls/mssql.key\n' > "$WORK/mssql.conf"
  chmod 644 "$WORK/mssql.key" "$WORK/mssql.crt" "$WORK/mssql.conf"
  local env=(-e ACCEPT_EULA=Y -e MSSQL_PID=Developer -e MSSQL_MEMORY_LIMIT_MB=2000 --memory 2500m -p 127.0.0.1::1433
    --restart on-failure:3) # the server sometimes dies while it starts for the first time
  run_bg "$a" "$MSSQL_IMAGE" "${env[@]}" -e MSSQL_SA_PASSWORD=Admin-pw-a-5f1c "$MSSQL_IMAGE" || return 1
  run_bg "$b" "$MSSQL_IMAGE" "${env[@]}" -e MSSQL_SA_PASSWORD=Admin-pw-b-93de -v "$WORK/mssql.conf:/var/opt/mssql/mssql.conf:ro" \
    -v "$WORK/mssql.key:/tls/mssql.key:ro" -v "$WORK/mssql.crt:/tls/mssql.crt:ro" "$MSSQL_IMAGE" || return 1
  for name in a b; do
    local password=Admin-pw-a-5f1c; [ "$name" = a ] || password=Admin-pw-b-93de
    wait_for "sec-sqlserver-$name" "sec-sqlserver-$name" \
      docker exec "sec-sqlserver-$name" "$sqlcmd" -C -S localhost -U sa -P "$password" -b -Q "select 1" || return 1
  done

  local routes="a=$a:1433,a.pool=$b:1433,b=$b:1433"
  local penv=(DATABASE_TYPE=sqlserver STATIC_BACKENDS="$routes" PROXY_START_PORT=1433 DEBUG=true)
  ALIASES=(-p 127.0.0.1::1433 --network-alias b.sql.example.com)
  start_proxy "$proxy" "${penv[@]}" && start_proxy "$small" "${penv[@]}" MAX_CONNECTIONS=3
  local started=$?
  ALIASES=(-v "$WORK/mssql.crt:/ca.pem:ro")
  [ "$started" -eq 0 ] && start_proxy "$ca" "${penv[@]}" BACKEND_TLS_CA_FILE=/ca.pem
  started=$?
  ALIASES=()
  [ "$started" -eq 0 ] || return 1

  # sql HOST USER PASSWORD QUERY [sqlcmd args...] : the sqlcmd in a, which trusts any certificate (-C)
  sql() { docker exec "$a" "$sqlcmd" -S "$1" -U "$2" -P "$3" -Q "set nocount on; $4" -C -b -y0 "${@:5}"; }
  local who="select suser_sname() + '@' + cast(serverproperty('MachineName') as varchar) + ' encrypted=' + encrypt_option from sys.dm_exec_connections where session_id = @@spid"
  local id_a id_b
  id_a=$(docker exec "$a" hostname) id_b=$(docker exec "$b" hostname)
  check "login routes and user suffix is stripped" "sa@$id_a encrypted=TRUE" sql "$proxy" sa.a Admin-pw-a-5f1c "$who"
  check "client without mandatory encryption gets it anyway" "sa@$id_a encrypted=TRUE" sql "$proxy" sa.a Admin-pw-a-5f1c "$who" -No
  check "pooled route (.pool)" "sa@$id_b" sql "$proxy" sa.a.pool Admin-pw-b-93de "$who"
  check "host name routes a login without deployment" "sa@$id_b" sql b.sql.example.com sa Admin-pw-b-93de "$who"
  check "MARS" "sa@$id_a" sql "$proxy" sa.a Admin-pw-a-5f1c "$who" -M
  check "large packets and a large result" "4000000" sql "$proxy" sa.a Admin-pw-a-5f1c \
    "declare @t nvarchar(max) = replicate(cast('x' as nvarchar(max)), 4000000); select len(@t); select @t" -a 32767
  check_fails "the server's own login error arrives" "Login failed for user 'sa'." sql "$proxy" sa.a wrong "select 1"
  check_fails "unknown deployment is rejected" "no backend for this user" sql "$proxy" sa.nope Admin-pw-a-5f1c "select 1"
  check_fails "login without deployment is rejected" "no backend for this user" sql "$proxy" sa Admin-pw-a-5f1c "select 1"
  check "BACKEND_TLS_CA_FILE accepts the certificate it covers" "sa@$id_b" sql "$ca" sa.b Admin-pw-b-93de "$who"
  check_fails "BACKEND_TLS_CA_FILE refuses any other" "backend unavailable" sql "$ca" sa.a Admin-pw-a-5f1c "$who"
  # SQL Server on Linux refuses strict connections (error 17821), so its log is the only proof that they arrive.
  strict() { sql b.sql.example.com sa Admin-pw-b-93de "select 1" -Ns >/dev/null 2>&1; docker logs "$b" 2>&1; }
  check "strict encryption is passed through by host name" "Error: 17821" strict

  port() { docker port "$1" 1433/tcp | head -1 | sed 's/.*://'; }
  echo "== sqlserver security"
  python3 scripts/e2e_sqlserver_security.py --proxy "$(port "$proxy")" --small "$(port "$small")" --small-limit 3 \
    --a "$(port "$a")" --b "$(port "$b")" --proxy-container "$proxy" --small-container "$small" --b-container "$b"
}

for t in $ONLY; do
  case $t in
    postgres|postgresql) test_postgres || FAILED=1 ;;
    mysql) test_mysql || FAILED=1 ;;
    mariadb) test_mariadb || FAILED=1 ;;
    tidb) test_tidb || FAILED=1 ;;
    redis) test_redis || FAILED=1 ;;
    valkey) test_valkey || FAILED=1 ;;
    keydb) test_keydb || FAILED=1 ;;
    dragonfly) test_dragonfly || FAILED=1 ;;
    clickhouse) test_clickhouse || FAILED=1 ;;
    mongodb|mongo) test_mongodb || FAILED=1 ;;
    neo4j) test_neo4j || FAILED=1 ;;
    sqlserver|mssql) test_sqlserver || FAILED=1 ;;
    *) echo "unknown test set: $t"; FAILED=1 ;;
  esac
done

if [ "$FAILED" -eq 0 ]; then echo "all e2e checks passed"; else echo "e2e FAILED"; fi
exit "$FAILED"

#!/usr/bin/env bash
# End-to-end test of the Kubernetes manifests in a throw-away kind cluster: discovery,
# RBAC, duplicate routes, updates under load and an API server outage.
# Needs Linux, docker, kind, kubectl and python3.
#
#   E2E_BINARY=path/to/static/linux/binary scripts/e2e-kind.sh
#
#   E2E_KIND_IMAGE  Node image (default: the one of the installed kind)
#   E2E_PG_IMAGE    PostgreSQL server and psql (default postgres:17-alpine)
#   KEEP_CLUSTER=1  Keep the cluster at the end. An existing cluster of that name is reused.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${E2E_BINARY:?path to a static Linux binary of the proxy}"
PG_IMAGE=${E2E_PG_IMAGE:-postgres:17-alpine}
CLUSTER=xdatabase-proxy-e2e
IMAGE=ghcr.io/hasirciogluhq/xdatabase-proxy:e2e
NS=xdatabase-proxy
WORK=$(mktemp -d)
export KUBECONFIG=$WORK/kubeconfig
FAILED=0

cleanup() {
  [ "$FAILED" = 0 ] || kubectl -n $NS logs -l app=xdatabase-proxy --tail=20 --prefix 2>/dev/null || true
  [ -n "${KEEP_CLUSTER:-}" ] || kind delete cluster --name $CLUSTER >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

pass() { echo "  PASS  $1"; }
fail() { echo "  FAIL  $1: ${2:-}"; FAILED=1; }

# check NAME EXPECTED CMD... : the output must contain EXPECTED, within a few seconds
check() {
  local name=$1 want=$2 out; shift 2
  for _ in $(seq "${TRIES:-5}"); do
    out=$("$@" 2>&1) || true
    if grep -qF -- "$want" <<<"$out"; then pass "$name"; return; fi
    sleep 1
  done
  fail "$name" "wanted $want, got $out"
}

# sql NODE_IP PORT USER PASSWORD [QUERY] : prints the name of the server that answers
sql() {
  docker run --rm --network kind -e PGPASSWORD="$4" -e PGCONNECT_TIMEOUT=8 "$PG_IMAGE" \
    psql "host=$1 port=$2 user=$3 dbname=postgres sslmode=require" -Atc "${5:-show cluster_name}"
}

# database NAMESPACE NAME : a PostgreSQL that knows its name; the password is pw-NAME
database() {
  kubectl create namespace "$1" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n "$1" apply -f - >/dev/null <<Y
apiVersion: apps/v1
kind: Deployment
metadata: {name: $2}
spec:
  selector: {matchLabels: {app: $2}}
  template:
    metadata: {labels: {app: $2}}
    spec:
      containers:
        - name: postgres
          image: $PG_IMAGE
          args: [-c, cluster_name=$2]
          env: [{name: POSTGRES_PASSWORD, value: pw-$2}]
          readinessProbe: {exec: {command: [pg_isready, -h, 127.0.0.1]}, periodSeconds: 1}
Y
}

# route NAMESPACE NAME APP LABEL... : a Service that the proxy finds
route() {
  local ns=$1 name=$2 app=$3; shift 3
  kubectl -n "$ns" create service clusterip "$name" --tcp=9187:9187 --tcp=5432:5432 >/dev/null
  kubectl -n "$ns" set selector "svc/$name" "app=$app" >/dev/null
  kubectl -n "$ns" label svc "$name" xdatabase-proxy-enabled=true xdatabase-proxy-database-type=postgresql \
    xdatabase-proxy-destination-port=5432 "$@" >/dev/null
}

deploy() {
  mkdir -p "$WORK/$1"
  cp -r kubernetes "$WORK/"
  cat > "$WORK/$1/kustomization.yaml" <<Y
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources: [../kubernetes/production/$1]
images: [{name: ghcr.io/hasirciogluhq/xdatabase-proxy, newTag: e2e}]
Y
  kubectl apply -k "$WORK/$1" >/dev/null
}

rollout() { kubectl -n $NS rollout status "$1" --timeout=90s >/dev/null || fail "rollout of $1"; }

echo "== cluster"
if ! kind get clusters 2>/dev/null | grep -qx $CLUSTER; then
  printf 'kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nnodes: [{role: control-plane}, {role: worker}, {role: worker}]\n' > "$WORK/kind.yaml"
  kind create cluster --name $CLUSTER --config "$WORK/kind.yaml" --wait 120s ${E2E_KIND_IMAGE:+--image "$E2E_KIND_IMAGE"} -q
fi
kind export kubeconfig --name $CLUSTER -q
kubectl delete namespace $NS data aaa --ignore-not-found >/dev/null
mkdir -p "$WORK/image/bin/linux-amd64" "$WORK/image/bin/linux-arm64"
cp Dockerfile "$WORK/image/"
for arch in amd64 arm64; do install -m 755 "$E2E_BINARY" "$WORK/image/bin/linux-$arch/xdatabase-proxy"; done
docker build -q --build-arg SRC=prebuilt -t $IMAGE "$WORK/image" >/dev/null
docker image inspect "$PG_IMAGE" >/dev/null 2>&1 || docker pull -q "$PG_IMAGE" >/dev/null
for node in $(kind get nodes --name $CLUSTER); do
  docker save $IMAGE "$PG_IMAGE" | docker exec -i "$node" ctr -n k8s.io images import - >/dev/null &
done
wait
node_ip() { kubectl get node "$CLUSTER-$1" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}'; }
N0=$(node_ip control-plane) N1=$(node_ip worker) N2=$(node_ip worker2)

echo "== nodeport variant"
deploy nodeport
database data orders; database data pooler; database aaa thief
route data orders orders xdatabase-proxy-deployment-id=orders
route data orders-pooler pooler xdatabase-proxy-deployment-id=orders xdatabase-proxy-pooled=true
kubectl -n data rollout status deploy/orders --timeout=90s >/dev/null
kubectl -n data rollout status deploy/pooler --timeout=90s >/dev/null
kubectl -n aaa rollout status deploy/thief --timeout=90s >/dev/null
rollout deploy/xdatabase-proxy
# Any node must answer below, wherever the scheduler puts the pods during an update.
kubectl -n $NS patch svc xdatabase-proxy -p '{"spec":{"externalTrafficPolicy":"Cluster"}}' >/dev/null
P=30432
check "direct route" orders sql "$N1" $P postgres.orders pw-orders
check "pooled route reaches the other server" pooler sql "$N2" $P postgres.orders.pool pw-pooler
check "wrong password" "password authentication failed" sql "$N1" $P postgres.orders nope
check "unknown deployment" "FATAL" sql "$N1" $P postgres.nope pw-orders

echo "== changes without a restart"
route data live pooler xdatabase-proxy-deployment-id=live
check "new Service" pooler sql "$N1" $P postgres.live pw-pooler
kubectl -n data label svc live --overwrite xdatabase-proxy-deployment-id=renamed >/dev/null
check "renamed" pooler sql "$N1" $P postgres.renamed pw-pooler
check "old name is gone" FATAL sql "$N1" $P postgres.live pw-pooler
kubectl -n data delete svc live >/dev/null
check "deleted Service is gone" FATAL sql "$N1" $P postgres.renamed pw-pooler

echo "== permissions of the proxy"
# can yes|no VERB RESOURCE NAMESPACE
can() {
  local got; got=$(kubectl auth can-i "$2" "$3" -n "$4" --as=system:serviceaccount:$NS:xdatabase-proxy 2>/dev/null) || true
  if [ "$got" = "$1" ]; then pass "$2 $3 in $4: $1"; else fail "$2 $3 in $4" "wanted $1, got $got"; fi
}
can yes list services data
can yes get secret/xdatabase-proxy-tls $NS
can no get secrets data
can no list secrets $NS
can no get secret/other $NS
can no patch services data
can no create pods $NS
can no create pods/exec data
can no create clusterrolebindings default

echo "== duplicate deployment id"
route aaa thief thief xdatabase-proxy-deployment-id=orders
check "default: the first namespace/name wins" thief sql "$N1" $P postgres.orders pw-thief
kubectl -n $NS set env deploy/xdatabase-proxy DUPLICATE_ROUTES=reject >/dev/null
rollout deploy/xdatabase-proxy
check "reject: the thief gets nobody" "no backend for this user" sql "$N1" $P postgres.orders pw-thief
check "reject: other routes work" pooler sql "$N1" $P postgres.orders.pool pw-pooler
kubectl -n aaa delete svc thief >/dev/null
check "reject: the owner is back" orders sql "$N1" $P postgres.orders pw-orders

echo "== update under load"
cat > "$WORK/load.py" <<'Y'
# Opens connections with a PostgreSQL SSLRequest all the time and counts the failures.
import collections, socket, sys, threading, time

end, results = time.time() + float(sys.argv[1]), collections.Counter()

def run(host, port):
    while time.time() < end:
        try:
            with socket.create_connection((host, int(port)), timeout=5) as s:
                s.sendall(b"\0\0\0\x08\x04\xd2\x16\x2f")
                results["ok" if s.recv(1) == b"S" else "closed"] += 1
        except OSError as err:
            results[type(err).__name__] += 1
        time.sleep(0.1)

threads = [threading.Thread(target=run, args=t.split(":")) for t in sys.argv[2:] for _ in range(8)]
[t.start() for t in threads]
[t.join() for t in threads]
print(dict(results))
sys.exit(set(results) != {"ok"})
Y
sql "$N1" $P postgres.orders pw-orders "select pg_sleep(15), 'survived'" > "$WORK/long" 2>&1 &
LONG=$!
python3 "$WORK/load.py" 30 "$N1:$P" "$N2:$P" > "$WORK/load" 2>&1 &
LOAD=$!
sleep 2
for _ in 1 2; do
  kubectl -n $NS rollout restart deploy/xdatabase-proxy >/dev/null
  rollout deploy/xdatabase-proxy
  sleep 1
done
if wait $LOAD; then pass "no connection lost in two updates: $(cat "$WORK/load")"; else fail "connections lost" "$(cat "$WORK/load")"; fi
wait $LONG || true
check "a running query survives" survived cat "$WORK/long"

echo "== API server outage"
MANIFEST=/etc/kubernetes/manifests/kube-apiserver.yaml
docker exec $CLUSTER-control-plane mv $MANIFEST /root/
for _ in $(seq 60); do kubectl get --raw /livez --request-timeout=1s >/dev/null 2>&1 || break; sleep 1; done
if kubectl get --raw /livez --request-timeout=1s >/dev/null 2>&1; then fail "the API server did not stop"; fi
check "known routes still work" orders sql "$N1" $P postgres.orders pw-orders
docker exec $CLUSTER-control-plane mv /root/kube-apiserver.yaml $MANIFEST
for _ in $(seq 120); do kubectl get --raw /readyz --request-timeout=2s >/dev/null 2>&1 && break; sleep 1; done
route data after pooler xdatabase-proxy-deployment-id=after
TRIES=60 check "a Service created after the outage is found" pooler sql "$N1" $P postgres.after pw-pooler
kubectl -n $NS logs -l app=xdatabase-proxy --tail=-1 > "$WORK/log"
if grep -qE 'pw-(orders|pooler|thief)|panicked' "$WORK/log"; then fail "password or panic in the log"; else pass "no password in the log"; fi

echo "== daemonset-hostport variant"
kubectl -n $NS delete deploy/xdatabase-proxy svc/xdatabase-proxy pdb/xdatabase-proxy >/dev/null
deploy daemonset-hostport
rollout ds/xdatabase-proxy
for ip in "$N0" "$N1" "$N2"; do check "port 5432 of node $ip" orders sql "$ip" 5432 postgres.orders pw-orders; done

if [ "$FAILED" = 0 ]; then echo "all Kubernetes checks passed"; else echo "FAILED"; fi
exit $FAILED

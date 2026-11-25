#!/usr/bin/env bash
# End-to-end check of a running kind stack (`just kind-up`): the route, the API backed by
# PostgreSQL, the console's security headers, readiness, the engine and the partitions it
# keeps, the secrets key, the agent listener, the fake origin, the NetworkPolicies, and the
# browser flow with the real API and the real web server.
# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT pick another cluster, as for up.sh.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
CONTEXT="kind-${CLUSTER}"
BASE="http://localhost:${STONEFLY_KIND_HOST_PORT:-8088}"
failures=0

pass() { printf '  ok    %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*" >&2; failures=$((failures + 1)); }

# Pods matching a label selector that are not on their way out. Right after an upgrade the
# previous pods terminate for up to their grace period, and their logs and readiness describe
# the release being replaced.
current_pods() {
  kubectl --context "$CONTEXT" -n stonefly get pods -l "$1" --field-selector=status.phase=Running \
    -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.metadata.deletionTimestamp}{"\n"}{end}' \
    | awk 'NF == 1 { print $1 }'
}

forward=""
cleanup() {
  if [ -n "$forward" ]; then kill "$forward" 2>/dev/null || true; fi
  kubectl --context "$CONTEXT" delete -f deploy/kind/smoke-clients.yaml \
    --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "Smoke test against ${BASE} (cluster ${CLUSTER})"

# Client pods for the in-cluster checks further down; created first so their image pull
# overlaps the checks before them.
kubectl --context "$CONTEXT" apply -f deploy/kind/smoke-clients.yaml >/dev/null

# Retry briefly: right after install the Gateway may still be programming its routes.
for _ in $(seq 1 30); do
  if curl -fsS -o /dev/null "${BASE}/api/v1/me"; then break; fi
  sleep 2
done

me="$(curl -fsS "${BASE}/api/v1/me" || true)"
if printf '%s' "$me" | grep -q '"email":"dev@stonefly.local"'; then
  pass "GET /api/v1/me returns the dev user from PostgreSQL"
else
  fail "GET /api/v1/me: ${me:-no response}"
fi

headers="$(curl -fsS -D - -o /dev/null "${BASE}/" || true)"
if printf '%s' "$headers" | grep -qi '^content-security-policy: .*script-src .self.'; then
  pass "the console is served with a Content Security Policy"
else
  fail "no Content Security Policy on /"
fi

status="$(curl -s -o /dev/null -w '%{http_code}' "${BASE}/streams/some/deep/link")"
if [ "$status" = "200" ]; then
  pass "client-side routes fall back to the app shell"
else
  fail "deep link returned ${status}"
fi

status="$(curl -s -o /dev/null -w '%{http_code}' "${BASE}/api/v1/nothing")"
if [ "$status" = "404" ]; then
  pass "an unknown API path is a 404 from the API, not the app shell"
else
  fail "unknown API path returned ${status}"
fi

# Readiness is on the operations port, which the Gateway never exposes.
kubectl --context "$CONTEXT" -n stonefly port-forward svc/stonefly-server-ops 19090:9090 >/dev/null 2>&1 &
forward=$!
sleep 2
ready="$(curl -fsS http://127.0.0.1:19090/readyz || true)"
if printf '%s' "$ready" | grep -q '"postgres":"ok"'; then
  pass "/readyz reports PostgreSQL ok"
else
  fail "/readyz: ${ready:-no response}"
fi

schema="$(kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
  psql -U stonefly -d stonefly -Atc 'select max(version) from _sqlx_migrations where success')"
if [ -n "$schema" ]; then
  pass "the migration job applied schema version ${schema}"
else
  fail "no applied migrations found"
fi

# The engine: every replica ready, and today's partitions of the raw observations, with the
# days ahead, created by its partition loop. Nothing else creates them (the migrations make
# the partitioned tables only), and the loop runs as the engine starts, so they appear within
# seconds of a fresh install; without them ingestion could store nothing. Days are UTC on the
# database's clock, as the engine names them.
engine_wanted="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-engine \
  -o jsonpath='{.spec.replicas}' 2>/dev/null || true)"
engine_ready="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-engine \
  -o jsonpath='{.status.readyReplicas}' 2>/dev/null || true)"
if [ -n "$engine_wanted" ] && [ "$engine_wanted" -ge 1 ] && [ "${engine_ready:-0}" = "$engine_wanted" ]; then
  pass "the engine runs ${engine_ready} ready replicas"
else
  fail "the engine is not ready (${engine_ready:-0} of ${engine_wanted:-no} replicas)"
fi
partitions_sql="select count(*) from pg_inherits i
  join pg_class c on c.oid = i.inhrelid join pg_class p on p.oid = i.inhparent
  where p.relname = 'probe_polls' and c.relname in (
    select 'probe_polls_p' || to_char((now() at time zone 'utc')::date + d, 'YYYYMMDD')
    from generate_series(0, 3) d)"
partitions=""
for _ in $(seq 1 30); do
  partitions="$(kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    psql -U stonefly -d stonefly -Atc "$partitions_sql" 2>/dev/null || true)"
  [ "$partitions" = 4 ] && break
  sleep 2
done
if [ "$partitions" = 4 ]; then
  pass "the engine created today's partition of probe_polls and the three days after it"
else
  fail "probe_polls has ${partitions:-no} of today's and the next three days' partitions, not 4"
fi

# The agent listener has a Service of its own on 8081, which no HTTPRoute names: assignments
# carry opened credentials. Who may reach it is checked from the client pods further down.
agent_ports="$(kubectl --context "$CONTEXT" -n stonefly get service/stonefly-server-agent \
  -o jsonpath='{.spec.ports[*].port}' 2>/dev/null || true)"
if [ "$agent_ports" = 8081 ]; then
  pass "the agent listener has its own Service on 8081"
else
  fail "no agent Service on 8081 (ports: ${agent_ports:-none})"
fi
backends="$(kubectl --context "$CONTEXT" -n stonefly get httproutes \
  -o jsonpath='{range .items[*].spec.rules[*].backendRefs[*]}{.name}:{.port}{"\n"}{end}')"
if [ -z "$backends" ]; then
  fail "no HTTPRoute backends to check"
elif printf '%s\n' "$backends" | grep -Eq '^stonefly-server-agent:|:8081$'; then
  fail "an HTTPRoute sends traffic to the agent listener: ${backends}"
else
  pass "no HTTPRoute reaches the agent listener"
fi

# The server runs in the environment its Deployment sets, with the secrets key the chart mounts
# from the Secret up.sh created (ADR 0014). Each server pod's start log says both, and sealing
# a credential proves the key works: without one, creating an auth profile answers 503.
environment="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-server \
  -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="STONEFLY_ENVIRONMENT")].value}')"
server_pods="$(current_pods app.kubernetes.io/component=server)"
for pod in $server_pods; do
  # The start lines come first; a long-lived pod's request log does not matter here.
  start_log="$(kubectl --context "$CONTEXT" -n stonefly logs "$pod" -c server 2>/dev/null \
    | head -n 50 || true)"
  if [ -n "$environment" ] && printf '%s\n' "$start_log" | grep '"message":"serving"' \
    | grep -qi "\"environment\":\"${environment}\""; then
    pass "${pod} runs in its configured environment (${environment})"
  else
    fail "${pod}: the start log does not show environment '${environment:-unset}'"
  fi
  key_line="$(printf '%s\n' "$start_log" | grep '"message":"secrets key loaded"' | tail -n1 || true)"
  if [ -z "$key_line" ] || printf '%s\n' "$start_log" | grep -q 'no secrets key'; then
    fail "${pod} did not load a secrets key"
    continue
  fi
  key_id="$(printf '%s' "$key_line" | sed -nE 's/.*"key_id":"([^"]+)".*/\1/p')"
  pass "${pod} loaded the mounted secrets key (key id ${key_id:-unknown})"
  # The chart asks for mode 0400 and Kubernetes adds group read for the pod's fsGroup (the
  # server's own group), so the file arrives as 0440. The server accepts that and warns only
  # when others have access or the group may write the file, which must never happen here.
  key_warning="$(printf '%s\n' "$start_log" | grep 'secrets key file is open to others' \
    | tail -n1 || true)"
  if [ -z "$key_warning" ]; then
    pass "${pod}: the server found the secrets key file closed to others"
  else
    key_mode="$(printf '%s' "$key_warning" | sed -nE 's/.*"mode":"([0-7]+)".*/\1/p')"
    fail "${pod}: the secrets key file is open to others or writable by its group (mode ${key_mode:-unknown})"
  fi
done
[ -n "$server_pods" ] || fail "no running server pod"
profile_name="kind-smoke-$(date +%s)-$$"
created="$(curl -sS -w '\n%{http_code}' -H 'content-type: application/json' \
  -d "{\"name\":\"${profile_name}\",\"allowed_hosts\":[\"cdn.example.com\"],\"credential\":{\"kind\":\"static\",\"headers\":{\"X-Smoke\":\"smoke-value\"}}}" \
  "${BASE}/api/v1/auth-profiles" || true)"
status="$(printf '%s\n' "$created" | tail -n1)"
profile_id="$(printf '%s\n' "$created" | sed -nE 's/.*"id":"([0-9a-f-]{36})".*/\1/p' | head -n1)"
if [ "$status" = "201" ] && [ -n "$profile_id" ]; then
  pass "an auth profile's credential is sealed with the key (201)"
  deleted="$(curl -s -o /dev/null -w '%{http_code}' -X DELETE \
    "${BASE}/api/v1/auth-profiles/${profile_id}?version=1")"
  [ "$deleted" = "204" ] || fail "deleting the smoke auth profile returned ${deleted}"
else
  fail "creating an auth profile returned ${status:-no response}"
fi

nonroot="$(kubectl --context "$CONTEXT" -n stonefly get pods \
  -o jsonpath='{range .items[*]}{.metadata.name}={.spec.securityContext.runAsNonRoot}{"\n"}{end}')"
if printf '%s\n' "$nonroot" | grep -v '=true$' | grep -q .; then
  fail "pods not running as non-root: ${nonroot}"
else
  pass "every pod runs as non-root under the restricted Pod Security level"
fi

# NetworkPolicy: the kind values admit only the Gateway's namespace to the API port. A pod in
# another namespace (the PostgreSQL pod, which has busybox wget) must be refused there, yet
# still reach the operations port, so a refusal cannot be a broken client.
probe_from_other_namespace() {
  kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    wget -q -T 3 -O /dev/null "$1" >/dev/null 2>&1
}
if probe_from_other_namespace http://stonefly-server.stonefly.svc.cluster.local:8080/api/v1/me; then
  fail "a pod outside the Gateway namespace reached the API port directly"
else
  pass "a pod outside the Gateway namespace is refused on the API port"
fi
if probe_from_other_namespace http://stonefly-server-ops.stonefly.svc.cluster.local:9090/livez; then
  pass "cluster pods still reach the operations port"
else
  fail "cluster pods cannot reach the operations port"
fi

# The fake origin and the agent port, from inside the cluster. The client pods sit in the
# stonefly namespace and differ only in the labels the NetworkPolicies admit: test-runner to
# the origin's control port, agent to the server's agent port.
if kubectl --context "$CONTEXT" -n stonefly wait --for=condition=Ready \
  pod/kind-smoke-runner pod/kind-smoke-stranger pod/kind-smoke-agent --timeout 120s >/dev/null; then
  in_pod() {
    local pod="$1" url="$2"
    kubectl --context "$CONTEXT" -n stonefly exec "$pod" -- wget -q -T 3 -O - "$url" 2>/dev/null
  }
  media=http://stonefly-testorigin.stonefly.svc.cluster.local:8080
  control=http://stonefly-testorigin-control.stonefly.svc.cluster.local:8081
  playlist="${media}/live/demo/720p/index.m3u8"
  sequence() { printf '%s\n' "$1" | sed -nE 's/^#EXT-X-MEDIA-SEQUENCE:([0-9]+).*/\1/p'; }
  first="$(in_pod kind-smoke-stranger "$playlist" || true)"
  # One segment lasts 4 s, so a live playlist has moved on 6 s later.
  sleep 6
  second="$(in_pod kind-smoke-stranger "$playlist" || true)"
  before="$(sequence "$first")"
  after="$(sequence "$second")"
  if [ -n "$before" ] && [ -n "$after" ] && [ "$after" -gt "$before" ] \
    && ! printf '%s\n' "$second" | grep -q '^#EXT-X-ENDLIST'; then
    pass "the fake origin serves a live playlist in the cluster (media sequence ${before} then ${after})"
  else
    fail "no live playlist from the fake origin (media sequence '${before}' then '${after}')"
  fi
  if in_pod kind-smoke-runner "${control}/control/streams" | grep -q '"demo"'; then
    pass "a test-runner pod reaches the fake origin's control API"
  else
    fail "a test-runner pod cannot reach the fake origin's control API"
  fi
  # The refusal only means something if the same pod reaches the media port, which it just
  # did for the playlist.
  if [ -z "$before" ]; then
    fail "cannot judge the control port: the unlabelled pod could not read the media port either"
  elif in_pod kind-smoke-stranger "${control}/control/streams" >/dev/null; then
    fail "a pod without the test-runner label reached the fake origin's control API"
  else
    pass "a pod without the test-runner label is refused on the control port, yet reads the media port"
  fi

  # Any HTTP answer means the policy let the pod in: without a token the agent listener
  # answers 401. A refused pod's connection is dropped and times out without one.
  http_status() {
    local pod="$1" url="$2" out
    out="$(kubectl --context "$CONTEXT" -n stonefly exec "$pod" -- \
      wget -S -T 3 -O /dev/null "$url" 2>&1 || true)"
    printf '%s\n' "$out" | sed -nE 's/^ *HTTP\/1\.1 ([0-9]{3}).*/\1/p' | head -n1
  }
  agent_url=http://stonefly-server-agent.stonefly.svc.cluster.local:8081/agent/v1/assignments
  ops_url=http://stonefly-server-ops.stonefly.svc.cluster.local:9090/livez
  agent_status="$(http_status kind-smoke-agent "$agent_url")"
  if [ -n "$agent_status" ]; then
    pass "a pod labelled agent reaches the agent listener (HTTP ${agent_status} without a token)"
  else
    fail "a pod labelled agent cannot reach the agent listener"
  fi
  # The refusal only means something if the same pod reaches the server at all: the
  # operations port admits every pod of the cluster on kind.
  if [ -z "$(http_status kind-smoke-stranger "$ops_url")" ]; then
    fail "cannot judge the agent port: the unlabelled pod could not reach the server's operations port either"
  elif [ -n "$(http_status kind-smoke-stranger "$agent_url")" ]; then
    fail "a pod without the agent label reached the agent listener"
  else
    pass "a pod without the agent label is refused on the agent port, yet reaches the operations port"
  fi
else
  fail "the smoke client pods did not start"
fi

# Kubelet probes come from the node, which the policies do not list. Ready pods with no
# restarts mean the CNI lets them through.
# Pods still terminating after an upgrade are not ready by design, so they are left out.
unready="$(kubectl --context "$CONTEXT" -n stonefly get pods -l app.kubernetes.io/part-of=stonefly \
  --field-selector=status.phase=Running \
  -o jsonpath='{range .items[*]}{.metadata.name} ready={.status.containerStatuses[0].ready} restarts={.status.containerStatuses[0].restartCount} {.metadata.deletionTimestamp}{"\n"}{end}' \
  | awk 'NF == 3')"
if printf '%s\n' "$unready" | grep -q 'ready=true restarts=0' \
  && ! printf '%s\n' "$unready" | grep -qv 'ready=true restarts=0'; then
  pass "kubelet probes pass under the NetworkPolicies"
else
  fail "probe trouble under the NetworkPolicies: ${unready}"
fi

echo "Browser flow (Playwright, real API)"
if (cd web && STONEFLY_E2E_BASE_URL="$BASE" pnpm exec playwright test); then
  pass "the console shows the signed-in user"
else
  fail "Playwright against the kind stack"
fi

if [ "$failures" -ne 0 ]; then
  echo "${failures} check(s) failed" >&2
  exit 1
fi
echo "All smoke checks passed."

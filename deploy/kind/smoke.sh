#!/usr/bin/env bash
# End-to-end check of a running kind stack (`just kind-up`): the route, the API backed by
# PostgreSQL, the console's security headers, readiness, the engine and the partitions it
# keeps, the secrets key, the agent listener, the fake origin, the NetworkPolicies, the probe
# agents and what they may reach, the exit checks E1 to E4 of the Phase 1 plan with their
# budgets, live events through the Gateway past Envoy's default timeout, and the browser flow
# with the real API and the real web server.
# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT pick another cluster, as for up.sh; the
# smoke stops before changing anything unless the API on that port is that cluster's own, and
# its port-forwards take local ports the system picks, so two runs on two clusters never mix.
# Needs bash 5 (macOS's /bin/bash is 3.2: brew install bash), curl, jq, kubectl and pnpm (for
# Playwright).
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
CONTEXT="kind-${CLUSTER}"
BASE="http://localhost:${STONEFLY_KIND_HOST_PORT:-8088}"
# shellcheck source=deploy/kind/lib.sh
. deploy/kind/lib.sh
require_bash5
failures=0
started_at="$EPOCHREALTIME"
# Names this run's channel and in-cluster helpers, so runs never mix.
run="$(date +%s)-$$"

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

sse_reader=""
channel_id=""
agents_scaled_from=""
killer=""
killed_pod=""
# The port-forward to the fake origin's control API and the demo stream's faults URL through
# it, and whether the stream may be stalled by this run: from just before E2's stall until its
# clear succeeds. Faults live in the origin's memory until cleared or the pod restarts, so a
# stall left in force would meet the next run.
control_forward=""
control=""
stall_pending=""

# Opens the port-forward to the fake origin's control API unless one runs, sets control to the
# demo stream's faults URL through it, and waits until it answers. Returns 1 when it does not.
open_control_forward() {
  forward_alive "$control_forward" && return 0
  port_forward stonefly svc/stonefly-testorigin-control 8081 || return 1
  control_forward="$PF_PID"
  control="http://127.0.0.1:${PF_PORT}/control/streams/demo/faults"
  for _ in $(seq 1 20); do
    forward_alive "$control_forward" || return 1
    curl -fsS --max-time 5 -o /dev/null "$control" 2>/dev/null && return 0
    sleep 0.5
  done
  return 1
}

# Clears every fault of the fake origin's demo stream. DELETE is idempotent, so this is safe
# whether a fault is in force or not. It goes through the control forward, and through a new one
# when that fails: a Ctrl-C reaches the forward's kubectl too, which can still be running, on
# its way out, when the cleanup asks. As a last resort it restarts the fake origin, whose faults
# live only in its memory, and waits for it. Returns 1 when none of that worked.
clear_origin_faults() {
  local attempt
  for attempt in 1 2; do
    if open_control_forward \
      && curl -fsS --max-time 5 -o /dev/null -X DELETE "$control" 2>/dev/null; then
      return 0
    fi
    if [ -n "$control_forward" ]; then kill "$control_forward" 2>/dev/null || true; fi
    control_forward=""
  done
  echo "the fake origin's control API did not take the clear: restarting deployment/stonefly-testorigin" >&2
  kubectl --context "$CONTEXT" -n stonefly rollout restart deployment/stonefly-testorigin >/dev/null \
    && kubectl --context "$CONTEXT" -n stonefly rollout status deployment/stonefly-testorigin \
      --timeout 90s >/dev/null
}

cleanup() {
  # Before stop_port_forwards, which ends the forward the clear goes through.
  if [ -n "$stall_pending" ]; then
    echo "Cleanup: clearing the stall E2 put on the fake origin's demo stream" >&2
    clear_origin_faults \
      || echo "Cleanup: could not clear the fake origin's faults; the next smoke run clears them before E1" >&2
  fi
  stop_port_forwards
  if [ -n "$sse_reader" ]; then kill "$sse_reader" 2>/dev/null || true; fi
  if [ -n "${sse_log:-}" ]; then rm -f "$sse_log"; fi
  # E3 scales the agents to zero; a run cut short there must not leave the cluster without them.
  if [ -n "$agents_scaled_from" ]; then
    kubectl --context "$CONTEXT" -n stonefly scale deployment/stonefly-agent \
      --replicas="$agents_scaled_from" >/dev/null 2>&1 || true
  fi
  # E4's helper pod may have frozen an agent and not killed it yet. Deleting the pod stops its
  # shell, whose trap resumes the agent (SIGCONT) before it exits; waiting for the deletion
  # gives it that time. Then the agent's pod is replaced, as the end of E4 replaces it, so a run
  # cut short leaves no agent stopped and the next run finds fresh agents, not a restarted one.
  if [ -n "$killer" ]; then
    echo "Cleanup: deleting helper pod ${killer}, which resumes the agent it froze" >&2
    kubectl --context "$CONTEXT" -n default delete pod "$killer" --ignore-not-found \
      --wait=true --timeout=30s >/dev/null 2>&1 || true
  fi
  if [ -n "$killed_pod" ]; then
    echo "Cleanup: replacing agent pod ${killed_pod}, which E4 stopped" >&2
    kubectl --context "$CONTEXT" -n stonefly delete pod "$killed_pod" --ignore-not-found \
      --wait=false >/dev/null 2>&1 || true
  fi
  if [ -n "$channel_id" ]; then delete_smoke_channel >/dev/null 2>&1 || true; fi
  kubectl --context "$CONTEXT" delete -f deploy/kind/smoke-clients.yaml \
    --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT
# Ctrl-C or a TERM ends the run through the EXIT trap above, which puts the cluster back.
trap 'exit 130' INT TERM

echo "Smoke test against ${BASE} (cluster ${CLUSTER})"

# Client pods for the in-cluster checks further down; created first so their image pull
# overlaps the checks before them.
kubectl --context "$CONTEXT" apply -f deploy/kind/smoke-clients.yaml >/dev/null

# Retry briefly: right after install the Gateway may still be programming its routes.
for _ in $(seq 1 30); do
  if curl -fsS -o /dev/null "${BASE}/api/v1/me"; then break; fi
  sleep 2
done
# Every check below acts through both BASE and kubectl, so they must reach the same cluster.
if check_base_cluster; then
  pass "the API at ${BASE} is ${CONTEXT}'s own (the user it signs in is in that cluster's database)"
else
  fail "the API at ${BASE} is not ${CONTEXT}'s; nothing was changed"
  exit 1
fi

# Live events (GET /api/v1/events) through the Gateway, opened now and judged before E1, while
# nothing changes status: the stream must outlive Envoy's default route timeout of 15 s (and
# the server's 30 s request timeout) and carry the heartbeat sent after 15 quiet seconds. Each
# line is stamped as it arrives; curl leaves at 35 s (exit 28) unless the stream was cut first.
sse_log="$(mktemp)"
sse_opened="$EPOCHREALTIME"
{
  # set -e holds in this group too: keep curl's exit code instead of ending on it.
  code=0
  curl -sS -N --max-time 35 -H 'accept: text/event-stream' "${BASE}/api/v1/events" 2>/dev/null \
    || code=$?
  echo "curl-exit ${code}"
} | while IFS= read -r line; do printf '%s %s\n' "$EPOCHREALTIME" "$line"; done >"$sse_log" &
sse_reader=$!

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
ready=""
if port_forward stonefly svc/stonefly-server-ops 9090; then
  forward="$PF_PID"
  ready_url="http://127.0.0.1:${PF_PORT}/readyz"
  for _ in $(seq 1 10); do
    forward_alive "$forward" || break
    ready="$(curl -fsS --max-time 5 "$ready_url" 2>/dev/null || true)"
    [ -n "$ready" ] && break
    sleep 0.5
  done
  forward_alive "$forward" || fail "the port-forward to the server's operations port ended"
fi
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
  control_service=http://stonefly-testorigin-control.stonefly.svc.cluster.local:8081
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
  if in_pod kind-smoke-runner "${control_service}/control/streams" | grep -q '"demo"'; then
    pass "a test-runner pod reaches the fake origin's control API"
  else
    fail "a test-runner pod cannot reach the fake origin's control API"
  fi
  # The refusal only means something if the same pod reaches the media port, which it just
  # did for the playlist.
  if [ -z "$before" ]; then
    fail "cannot judge the control port: the unlabelled pod could not read the media port either"
  elif in_pod kind-smoke-stranger "${control_service}/control/streams" >/dev/null; then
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

# ---------------------------------------------------------------------------------------------
# The probe agents, what they may reach, and the exit checks E1 to E4 of the Phase 1 plan
# (section 1) with their budgets. Every stream is the fake origin's: no real stream URL ever
# enters this script. Measured times are printed beside their budgets and again at the end.

timings=()
record() { timings+=("$*"); }
# Seconds since `$1` (an $EPOCHREALTIME), to a tenth.
since() { awk -v start="$1" -v end="$EPOCHREALTIME" 'BEGIN { printf "%.1f", end - start }'; }
# Whether `$1` seconds is within a budget of `$2`.
within() { awk -v took="$1" -v budget="$2" 'BEGIN { exit !(took <= budget) }'; }
api() { curl -fsS --max-time 10 "${BASE}$1"; }
sql() {
  kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    psql -U stonefly -d stonefly -Atc "$1"
}
# The database's clock now, as seconds since the epoch: windows over status_changes are cut on
# the clock that stamps them.
db_now() { sql "select extract(epoch from clock_timestamp())"; }
# The busybox image the smoke client pods pin, for the helpers below.
BUSYBOX="$(awk '$1 == "image:" { print $2; exit }' deploy/kind/smoke-clients.yaml)"
ORIGIN="http://stonefly-testorigin.stonefly.svc.cluster.local:8080"
STREAM_URL="${ORIGIN}/live/demo/master.m3u8"
# The fake origin's demo stream has 4 s segments: E2's recovery budget is 2 target durations.
TARGET_DURATION=4
# The worst case the probe's rules allow for each timed check, printed beside its measured
# time and budget, from the plan's numbers for 4 s segments (TD) and the agent's 2 s upload
# flush (flush_after). Measured times add the smoke's own polling (every 0.5 s) and request
# times, so one can sit a fraction of a second over its worst case without a fault.
# - E2 down, 1 + 4 + 0.5 TD + 2 s: the newest segment before the stall may be first listed up
#   to 1 TD after it appeared; the stall turns red 4 TD after that first listing; it is judged
#   at a read of the frozen playlist, which is read again every 0.5 TD while it does not
#   change; the report then waits up to 2 s for the upload.
# - E2 up, 0.5 TD + 2 s: cleared, the playlists return to the live window at once; each is read
#   again within 0.5 TD, and the report waits up to 2 s.
# - E3 unknown, 15 + 2 s after the agents stop: no agent reports, and the staleness pass (every
#   2 s) turns an endpoint unknown once it has not been heard for max(3 TD, 15 s); the agents
#   send what they hold as they stop.
# - E4 hard failure, 15 + 2 s after the freeze: the frozen agent's last request arrived before
#   it; the rebalance pass (every 2 s) declares it dead once not heard for the liveness timeout
#   (server.agents.livenessTimeout, 15 s) and moves its endpoints in the same pass. The smoke's
#   clock starts before the helper pod that freezes it starts, so that start adds to the time.
# - E4 graceful delete, 10 + 2 s: the agent deregisters as it stops, within its shutdown grace
#   (agent.shutdownGraceSeconds, 10 s), and the next rebalance pass moves its endpoints.
# E1 has none: its first status waits on a new session's first reads, which the plan does not
# time.
E2_DOWN_WORST="$(awk -v td="$TARGET_DURATION" 'BEGIN { print (1 + 4 + 0.5) * td + 2 }')"
E2_UP_WORST="$(awk -v td="$TARGET_DURATION" 'BEGIN { print 0.5 * td + 2 }')"
E3_UNKNOWN_WORST=17
E4_HARD_WORST=17
E4_GRACEFUL_WORST=12

agent_pods() { current_pods app.kubernetes.io/name=stonefly,app.kubernetes.io/component=agent; }

# Runs a probe test (the console's Test button) of `$1` and prints the finished test as JSON,
# or nothing if it did not finish within 30 s.
probe_test() {
  local created id test status
  created="$(curl -sS --max-time 10 -w '\n%{http_code}' -H 'content-type: application/json' \
    -d "{\"source\":{\"kind\":\"static\",\"url\":\"$1\"}}" "${BASE}/api/v1/probe-tests" || true)"
  [ "$(printf '%s\n' "$created" | tail -n1)" = 202 ] || return 0
  id="$(printf '%s\n' "$created" | sed '$d' | jq -r '.id')"
  for _ in $(seq 1 60); do
    test="$(api "/api/v1/probe-tests/${id}" || true)"
    status="$(printf '%s' "$test" | jq -r '.status' 2>/dev/null || true)"
    case "$status" in
      completed | expired) printf '%s' "$test"; return 0 ;;
    esac
    sleep 0.5
  done
}

# This run's endpoints as "name<TAB>status<TAB>reason" lines, from the status overview.
endpoint_states() {
  api "/api/v1/status?labels=kind-smoke-run=${run}&limit=200" \
    | jq -r '.items[].endpoints[] | "\(.name)\t\(.status)\t\(.reason)"'
}

# Waits up to `$2` seconds, from `$3` (an $EPOCHREALTIME), until every endpoint of this run has
# status `$1` with a reason matching the extended regular expression `$4` (any when empty).
# Prints the seconds it took; fails when the time is up.
wait_all() {
  local status="$1" limit="$2" start="$3" reason="${4:-}" states matching
  while :; do
    states="$(endpoint_states 2>/dev/null || true)"
    matching="$(printf '%s\n' "$states" | awk -F '\t' -v s="$status" -v r="$reason" \
      '$2 == s && (r == "" || $3 ~ r)' | grep -c . || true)"
    if [ "$matching" = "$endpoint_count" ]; then since "$start"; return 0; fi
    within "$(since "$start")" "$limit" || return 1
    sleep 0.5
  done
}

# The agent holding each of this run's endpoints, one id per line ("none" when unassigned).
owners() {
  local id
  for id in $endpoint_ids; do
    api "/api/v1/endpoints/${id}/status" | jq -r '.assignment.agent_id // "none"'
  done
}

# The ids of the live agents, one per line.
live_agents() { api '/api/v1/agents?live=true&limit=200' | jq -r '.items[].id'; }

# Waits up to `$2` seconds, from `$3`, until no endpoint of this run is held by agent `$1` and
# every one is held by a live agent. Prints the seconds it took; fails when the time is up.
wait_moved_off() {
  local gone="$1" limit="$2" start="$3" held live
  while :; do
    held="$(owners 2>/dev/null || true)"
    live="$(live_agents 2>/dev/null || true)"
    if [ -n "$held" ] && ! printf '%s\n' "$held" | grep -qx -- "$gone" \
      && ! printf '%s\n' "$held" | grep -qxv -F -f <(printf '%s\n' "$live"); then
      since "$start"
      return 0
    fi
    within "$(since "$start")" "$limit" || return 1
    sleep 0.5
  done
}

# Changes of this run's endpoints to status `$1` recorded from `$2` to `$3` (db_now marks).
changes_between() {
  sql "select count(*) from status_changes where endpoint_id in (${endpoint_list})
         and to_status = '$1' and recorded_at >= to_timestamp($2) and recorded_at <= to_timestamp($3)"
}
# A window on the database's clock, from `$1` to `$2` (db_now marks), as
# "HH:MM:SS.mmm to HH:MM:SS.mmm UTC (N s)".
window_text() {
  sql "select to_char(to_timestamp($1) at time zone 'utc', 'HH24:MI:SS.MS') || ' to '
         || to_char(to_timestamp($2) at time zone 'utc', 'HH24:MI:SS.MS') || ' UTC ('
         || round(($2 - $1)::numeric, 1) || ' s)'"
}

# The agent (its id) holding most of this run's endpoints, and its pod.
busiest_agent() { owners | grep -vx none | sort | uniq -c | sort -rn | awk 'NR == 1 { print $2 }'; }
pod_of_agent() { api '/api/v1/agents?limit=200' | jq -r --arg id "$1" '.items[] | select(.id == $id) | .name'; }

# Picks the agent E4 freezes and everything its helper pod needs: the agent's id (victim), its
# pod (victim_pod), the pod's node and uid (node, pod_uid), and the uid the agent runs as
# (agent_uid). The helper finds the agent's process by the pod uid in the process's cgroup, so
# an empty uid would match every agent process on the node and freeze an arbitrary one. Fails,
# with victim_problem saying what is missing, before any helper pod exists.
single_out_victim() {
  local pod_user container_user
  victim_problem=""
  victim="$(busiest_agent || true)"
  victim_pod=""
  node=""
  pod_uid=""
  agent_uid=""
  if [ -z "$victim" ]; then
    victim_problem="no agent holds any of this run's endpoints"
    return 1
  fi
  victim_pod="$(pod_of_agent "$victim" || true)"
  if [ -z "$victim_pod" ]; then
    victim_problem="no pod found for agent ${victim}"
    return 1
  fi
  node="$(kubectl --context "$CONTEXT" -n stonefly get pod "$victim_pod" -o jsonpath='{.spec.nodeName}' || true)"
  pod_uid="$(kubectl --context "$CONTEXT" -n stonefly get pod "$victim_pod" -o jsonpath='{.metadata.uid}' || true)"
  # The uid the agent's process runs as: the container's own setting wins over the pod's. The
  # helper runs as the same uid, which is what lets it signal the agent without any capability.
  pod_user="$(kubectl --context "$CONTEXT" -n stonefly get pod "$victim_pod" \
    -o jsonpath='{.spec.securityContext.runAsUser}' || true)"
  container_user="$(kubectl --context "$CONTEXT" -n stonefly get pod "$victim_pod" \
    -o jsonpath='{.spec.containers[?(@.name=="agent")].securityContext.runAsUser}' || true)"
  agent_uid="${container_user:-$pod_user}"
  if [ -z "$node" ]; then
    victim_problem="agent pod ${victim_pod} has no node"
  elif ! [[ "$pod_uid" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]]; then
    victim_problem="agent pod ${victim_pod} has no usable uid ('${pod_uid}')"
  elif ! [[ "$agent_uid" =~ ^[1-9][0-9]*$ ]]; then
    victim_problem="agent pod ${victim_pod} names no non-root uid its agent runs as ('${agent_uid}')"
  fi
  [ -z "$victim_problem" ]
}

# Waits until both agents are live and every endpoint of this run is up, before a check that
# needs them.
settle() {
  local start="$EPOCHREALTIME"
  while :; do
    if [ "$(live_agents 2>/dev/null | grep -c . || true)" = 2 ] \
      && [ "$(endpoint_states 2>/dev/null | awk -F '\t' '$2 == "up"' | grep -c . || true)" = "$endpoint_count" ]; then
      return 0
    fi
    within "$(since "$start")" 90 || return 1
    sleep 1
  done
}

# A window over status changes closes this long after the last endpoint changed agent: the
# staleness window (max(3 target durations, 15 s) = 15 s here) plus 2 s. An endpoint that has
# just moved, or resumed on a new agent, has that long to show a wrong down (4 target
# durations without a new segment: 16 s) or a wrong unknown before the window is counted.
QUIET=17
# Waits until two agents are live, every endpoint of this run is up and held by a live agent,
# and no endpoint has changed agent for QUIET seconds; fails after 120 s.
settle_moves() {
  local start="$EPOCHREALTIME" moved_at="$EPOCHREALTIME" last="" held live up
  while :; do
    held="$(owners 2>/dev/null | paste -sd ' ' - || true)"
    if [ "$held" != "$last" ]; then
      last="$held"
      moved_at="$EPOCHREALTIME"
    fi
    live="$(live_agents 2>/dev/null || true)"
    up="$(endpoint_states 2>/dev/null | awk -F '\t' '$2 == "up"' | grep -c . || true)"
    if [ "$(printf '%s\n' "$live" | grep -c . || true)" = 2 ] && [ "$up" = "$endpoint_count" ] \
      && [ -n "$held" ] && ! printf '%s\n' $held | grep -qxv -F -f <(printf '%s\n' "$live") \
      && ! within "$(since "$moved_at")" "$QUIET"; then
      return 0
    fi
    within "$(since "$start")" 120 || return 1
    sleep 1
  done
}

# Waits up to 90 s until the agent pods not on their way out are as many as wanted, every one
# ready and never restarted.
wait_agents_fresh() {
  local start="$EPOCHREALTIME" pods
  while :; do
    pods="$(kubectl --context "$CONTEXT" -n stonefly get pods \
      -l app.kubernetes.io/name=stonefly,app.kubernetes.io/component=agent \
      -o jsonpath='{range .items[*]}{.metadata.name} {.status.containerStatuses[0].ready}/{.status.containerStatuses[0].restartCount} {.metadata.deletionTimestamp}{"\n"}{end}' \
      | awk 'NF == 2' || true)"
    if [ "$(printf '%s\n' "$pods" | awk '$2 == "true/0"' | grep -c . || true)" = "$agents_wanted" ] \
      && [ "$(printf '%s\n' "$pods" | grep -c . || true)" = "$agents_wanted" ]; then
      return 0
    fi
    within "$(since "$start")" 90 || return 1
    sleep 1
  done
}

delete_smoke_channel() {
  local id version
  for id in $endpoint_ids; do
    version="$(api "/api/v1/endpoints/${id}" | jq -r '.version')"
    curl -fsS -o /dev/null -X DELETE "${BASE}/api/v1/endpoints/${id}?version=${version}"
  done
  version="$(api "/api/v1/channels/${channel_id}" | jq -r '.version')"
  curl -fsS -o /dev/null -X DELETE "${BASE}/api/v1/channels/${channel_id}?version=${version}"
}

echo "Probe agents"
agents_wanted="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-agent \
  -o jsonpath='{.spec.replicas}' 2>/dev/null || true)"
agents_ready="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-agent \
  -o jsonpath='{.status.readyReplicas}' 2>/dev/null || true)"
agents_ok=no
if [ "${agents_wanted:-0}" -ge 2 ] && [ "${agents_ready:-0}" = "$agents_wanted" ]; then
  pass "the agents run ${agents_ready} ready replicas (registered and polling)"
  agents_ok=yes
else
  fail "the agents are not ready (${agents_ready:-0} of ${agents_wanted:-no} replicas; E4 needs 2)"
fi
regions="$(api '/api/v1/agents?live=true&limit=200' | jq -r '[.items[].region] | unique | join(",")' || true)"
live_count="$(live_agents 2>/dev/null | grep -c . || true)"
if [ "$agents_ok" = yes ] && [ "$live_count" = "$agents_ready" ] && [ "$regions" = home ]; then
  pass "${live_count} agents are live in region home, their token's"
else
  fail "live agents: ${live_count:-none}, regions '${regions}' (want ${agents_ready:-2} in home)"
fi
# The fetch policy admits exactly the fake origin's Service address, as a /32, and refuses the
# deny list the chart renders (agent.fetch: NAT64's prefix while the NetworkPolicy refuses it,
# and the cluster's own ranges an IPv6 cluster lists); each agent logs both lists at start
# (ADR 0016).
origin_ip="$(kubectl --context "$CONTEXT" -n stonefly get service stonefly-testorigin \
  -o jsonpath='{.spec.clusterIP}' 2>/dev/null || true)"
deny_env="$(kubectl --context "$CONTEXT" -n stonefly get deployment/stonefly-agent \
  -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="STONEFLY_AGENT_FETCH_DENY_CIDR")].value}' \
  2>/dev/null || true)"
# The agent logs a list as Rust's Debug writes it: [a, b].
deny_want="[${deny_env//,/, }]"
[ -n "$(agent_pods)" ] || fail "no running agent pod to read the fetch allowance of"
for pod in $(agent_pods); do
  policy_line="$(kubectl --context "$CONTEXT" -n stonefly logs "$pod" -c agent 2>/dev/null \
    | grep '"message":"outbound fetch policy"' | tail -n1 || true)"
  allowed="$(printf '%s' "$policy_line" | jq -r '.allowed // .fields.allowed // empty' 2>/dev/null || true)"
  if [ -n "$origin_ip" ] && [ "$allowed" = "[${origin_ip}/32]" ]; then
    pass "${pod} admits only the fake origin's address (${allowed})"
  else
    fail "${pod}: fetch allowance '${allowed:-not logged}', want [${origin_ip:-?}/32]"
  fi
  denied="$(printf '%s' "$policy_line" | jq -r '.denied // .fields.denied // empty' 2>/dev/null || true)"
  if [ -n "$deny_env" ] && [ "$denied" = "$deny_want" ]; then
    pass "${pod} refuses the chart's deny list, as its NetworkPolicy does (${denied})"
  else
    fail "${pod}: fetch deny list '${denied:-not logged}', want ${deny_want} (the chart's STONEFLY_AGENT_FETCH_DENY_CIDR '${deny_env:-unset}')"
  fi
done

# What an agent pod may reach, from its own network: an ephemeral container in one agent pod,
# under the agent's NetworkPolicy (it shares the pod's network). The agent's own image has no
# shell, hence busybox.
agent_pod="$(agent_pods | head -n1)"
if [ -z "$agent_pod" ]; then
  fail "no running agent pod to check its network from"
else
  net_container="smoke-net-${run}"
  # A public address, as a literal so DNS plays no part: Cloudflare's anycast resolver, which
  # answers TCP 443 from anywhere with internet.
  public_address=1.1.1.1
  net_script='reach() { if nc -z -w 3 "$2" "$3" 2>/dev/null; then echo "$1 open"; else echo "$1 closed"; fi; }
reach agent-port stonefly-server-agent.stonefly.svc.cluster.local 8081
reach origin-media stonefly-testorigin.stonefly.svc.cluster.local 8080
reach postgres postgres.stonefly-deps.svc.cluster.local 5432
reach server-ops stonefly-server-ops.stonefly.svc.cluster.local 9090
reach kubernetes-api kubernetes.default.svc.cluster.local 443
reach internet '"${public_address}"' 443'
  kubectl --context "$CONTEXT" -n stonefly debug "pod/${agent_pod}" --image="$BUSYBOX" \
    --profile=restricted --container="$net_container" --quiet -- sh -c "$net_script" >/dev/null \
    || fail "could not add a network check container to ${agent_pod}"
  for _ in $(seq 1 60); do
    exited="$(kubectl --context "$CONTEXT" -n stonefly get pod "$agent_pod" -o jsonpath="{.status.ephemeralContainerStatuses[?(@.name==\"${net_container}\")].state.terminated.exitCode}" || true)"
    [ -n "$exited" ] && break
    sleep 1
  done
  reached="$(kubectl --context "$CONTEXT" -n stonefly logs "pod/${agent_pod}" -c "$net_container" 2>/dev/null || true)"
  verdict() { printf '%s\n' "$reached" | awk -v what="$1" '$1 == what { print $2 }'; }
  # From the stranger pod, which no egress policy limits: what the agent is refused must exist.
  stranger_reaches() {
    kubectl --context "$CONTEXT" -n stonefly exec kind-smoke-stranger -- nc -z -w 3 "$1" "$2" >/dev/null 2>&1
  }
  if [ "$(verdict agent-port)" = open ] && [ "$(verdict origin-media)" = open ]; then
    pass "an agent pod reaches the server's agent port and the fake origin's media port"
  else
    fail "an agent pod cannot reach what it needs: ${reached:-no output}"
  fi
  if ! stranger_reaches postgres.stonefly-deps.svc.cluster.local 5432; then
    fail "cannot judge PostgreSQL: the unrestricted stranger pod cannot reach it either"
  elif [ "$(verdict postgres)" = closed ]; then
    pass "an agent pod cannot reach PostgreSQL, which a pod without egress rules can"
  else
    fail "an agent pod reached PostgreSQL: ${reached:-no output}"
  fi
  for target in "server-ops stonefly-server-ops.stonefly.svc.cluster.local 9090" \
    "kubernetes-api kubernetes.default.svc.cluster.local 443"; do
    set -- $target
    if ! stranger_reaches "$2" "$3"; then
      fail "cannot judge $1: the unrestricted stranger pod cannot reach it either"
    elif [ "$(verdict "$1")" = closed ]; then
      pass "an agent pod cannot reach $1 ($2:$3), a private address outside its allowance"
    else
      fail "an agent pod reached $1 ($2:$3): ${reached:-no output}"
    fi
  done
  # The agents must still reach the internet. Every refusal above also passes when the internet
  # rule drops all public egress (an except entry, its ports, a CNI reading the ipBlock its own
  # way), and E1 to E4 never leave the cluster, so only this check sees it. On a real cluster
  # every stream's fetch would fail as a network error, which reads down: a page for every
  # stream at once. Judged only when the stranger pod reaches the same address: a cluster with
  # no internet (an offline laptop) skips it with a line saying so, and fails nothing.
  if ! stranger_reaches "$public_address" 443; then
    printf '  skip  %s\n' "an agent pod reaches the internet: not judged, the unrestricted stranger pod cannot reach ${public_address}:443 either (no internet from this cluster)"
  elif [ "$(verdict internet)" = open ]; then
    pass "an agent pod reaches a public address (${public_address}:443), as a pod without egress rules does"
  else
    fail "an agent pod cannot reach a public address (${public_address}:443), which a pod without egress rules can: the agents' internet rule lets nothing out: ${reached:-no output}"
  fi
fi

# The same from inside the agent: its fetch policy refuses a private address outside the
# allowance before connecting (a probe test fails as blocked).
blocked="$(probe_test "http://stonefly-server-ops.stonefly.svc.cluster.local:9090/livez")"
blocked_kind="$(printf '%s' "$blocked" | jq -r '.result.failure.kind // empty' 2>/dev/null || true)"
if [ "$blocked_kind" = blocked ]; then
  pass "the agents' fetch policy refuses a private address outside the allowance (blocked)"
else
  fail "a probe test of a private address outside the allowance: ${blocked:-no result}"
fi

# The live events stream opened at the start, through the Gateway. It is read before E1, whose
# status changes would reset the heartbeat's 15 quiet seconds.
wait "$sse_reader" 2>/dev/null || true
sse_reader=""
sse_heartbeat="$(awk -v open="$sse_opened" '$2 == "event:" && $3 == "heartbeat" { printf "%.1f\n", $1 - open }' "$sse_log" \
  | awk '$1 >= 15 { print; exit }')"
sse_end="$(awk -v open="$sse_opened" '$2 == "curl-exit" { printf "%s %.1f", $3, $1 - open }' "$sse_log")"
if grep -q ' event: ready$' "$sse_log" && [ -n "$sse_heartbeat" ] && [ "${sse_end%% *}" = 28 ]; then
  pass "live events through the Gateway: a heartbeat ${sse_heartbeat} s in, still open when the client left at ${sse_end#* } s"
  record "SSE through the Gateway: heartbeat at ${sse_heartbeat} s, open until the client left at ${sse_end#* } s (must outlive 15 s)"
else
  fail "live events through the Gateway: heartbeat after 15 s '${sse_heartbeat:-none}', stream ended '${sse_end:-?}' (curl exit, seconds): Envoy's 15 s route timeout?"
  record "SSE through the Gateway: FAIL (heartbeat '${sse_heartbeat:-none}', ended '${sse_end:-?}')"
fi
rm -f "$sse_log"

echo "Exit checks E1 to E4, against the fake origin"
endpoint_count=4
endpoint_ids=""
endpoint_list=""

# E2 stalls the fake origin's demo stream through its control API. A fault an earlier run left
# in force (it was killed before its cleanup, or its clear failed) is cleared first: E1 would
# read a stalled stream, or E2 would time a stall this run never applied.
open_control_forward || true
left="$(curl -fsS --max-time 5 "$control" 2>/dev/null | jq -r '[.faults[].kind] | join(", ")' 2>/dev/null || true)"
if ! clear_origin_faults; then
  fail "could not clear the fake origin's faults before E1, so E1 and E2 would judge an unknown stream"
elif [ -n "$left" ]; then
  pass "cleared the fault(s) an earlier run left on the fake origin's demo stream (${left}) before E1"
else
  pass "the fake origin's demo stream has no fault in force before E1"
fi

# E1: test the stream with a probe test, save it, and see its first status within 10 s of
# saving, timed from before the request that saves it (the stricter reading). Four endpoints
# on the fake origin's stream, so both agents hold some for E4.
tested_at="$EPOCHREALTIME"
tested="$(probe_test "$STREAM_URL")"
test_took="$(since "$tested_at")"
findings="$(printf '%s' "$tested" | jq -c '.result.findings // empty' 2>/dev/null || true)"
if [ "$(printf '%s' "$tested" | jq -r '.status' 2>/dev/null)" = completed ] \
  && [ "$(printf '%s' "$findings" | jq -r '"\(.manifest) \(.live) \(.renditions | length)"')" = "ladder true 3" ]; then
  pass "E1: a probe test of the fake origin's stream finds a live ladder of 3 renditions (${test_took} s)"
else
  fail "E1: the probe test did not describe the fake origin's stream: ${tested:-no result}"
fi
endpoints_json="$(jq -nc --arg url "$STREAM_URL" \
  '[range(1; 5) | {name: "e\(.)", source: {kind: "static", url: $url}}]')"
saved_at="$EPOCHREALTIME"
created="$(curl -sS --max-time 10 -w '\n%{http_code}' -H 'content-type: application/json' \
  -d "{\"name\":\"kind-smoke-${run}\",\"labels\":{\"kind-smoke-run\":\"${run}\"},\"endpoints\":${endpoints_json}}" \
  "${BASE}/api/v1/channels" || true)"
if [ "$(printf '%s\n' "$created" | tail -n1)" = 201 ]; then
  channel_id="$(printf '%s\n' "$created" | sed '$d' | jq -r '.id')"
  endpoint_ids="$(api "/api/v1/endpoints?channel_id=${channel_id}&limit=200" | jq -r '.items[].id' || true)"
  endpoint_list="$(printf "'%s'," $endpoint_ids | sed 's/,$//')"
fi
e1_ok=no
if [ -z "$channel_id" ] || [ "$(printf '%s\n' "$endpoint_ids" | grep -c . || true)" != "$endpoint_count" ]; then
  fail "E1: saving the stream returned $(printf '%s\n' "$created" | tail -n1)"
elif took="$(wait_all up 30 "$saved_at")" && within "$took" 10; then
  pass "E1: every endpoint's first status (up) came ${took} s after the save was sent (budget 10 s)"
  record "E1 first status after the save was sent: ${took} s (budget 10 s; no worst case derived)"
  e1_ok=yes
else
  fail "E1: first status ${took:-not} within 10 s of the save being sent: $(endpoint_states | tr '\t\n' ' ;')"
  record "E1 first status after the save was sent: ${took:-over 30} s (budget 10 s) FAIL"
fi

# E2: stall the stream at the fake origin (its control API, through a port-forward from here):
# down within 25 s with the stall as its reason; clear it: up within 2 target durations.
if [ "$e1_ok" = yes ]; then
  settle || true
  stalled=no
  stall_problem=""
  # From here until the clear succeeds, the stream may be stalled by this run (a POST cut short
  # may still have landed): the cleanup clears it if the run ends first.
  stall_pending=yes
  # Only through a forward that answers: once one ends, its port is anyone's to take.
  if ! open_control_forward; then
    stall_problem="the port-forward to the fake origin's control API is not running"
  elif curl -fsS -o /dev/null -H 'content-type: application/json' -d '{"kind":"stall"}' "$control"; then
    stalled=yes
  else
    stall_problem="the fake origin's control API did not take the stall"
  fi
  stalled_at="$EPOCHREALTIME"
  if [ "$stalled" = no ]; then
    fail "E2: ${stall_problem}"
  elif took="$(wait_all down 40 "$stalled_at" 'playlist_stalled|not advancing')" && within "$took" 25; then
    pass "E2: every endpoint went down ${took} s after the stall, for the stall (budget 25 s, worst case ${E2_DOWN_WORST} s)"
    record "E2 down after the stall: ${took} s (budget 25 s; worst case ${E2_DOWN_WORST} s)"
  else
    fail "E2: not down for the stall within 25 s (${took:-over 40} s): $(endpoint_states | tr '\t\n' ' ;')"
    record "E2 down after the stall: ${took:-over 40} s (budget 25 s; worst case ${E2_DOWN_WORST} s) FAIL"
  fi
  if ! forward_alive "$control_forward"; then
    fail "E2: the port-forward to the fake origin's control API ended before the stall was cleared"
  elif ! curl -fsS -o /dev/null -X DELETE "$control"; then
    fail "E2: the fake origin's control API did not clear the stall"
  else
    stall_pending=""
  fi
  # The stall is still in force: clear it another way, or E3 and E4 would judge a stalled stream.
  if [ -n "$stall_pending" ]; then
    if clear_origin_faults; then
      stall_pending=""
    else
      fail "E2: the stall could not be cleared another way either"
    fi
  fi
  cleared_at="$EPOCHREALTIME"
  budget=$((2 * TARGET_DURATION))
  if took="$(wait_all up 30 "$cleared_at")" && within "$took" "$budget"; then
    pass "E2: every endpoint was up ${took} s after the stall cleared (budget ${budget} s, 2 target durations; worst case ${E2_UP_WORST} s)"
    record "E2 up after clearing: ${took} s (budget ${budget} s; worst case ${E2_UP_WORST} s)"
  else
    fail "E2: not up within ${budget} s of clearing (${took:-over 30} s): $(endpoint_states | tr '\t\n' ' ;')"
    record "E2 up after clearing: ${took:-over 30} s (budget ${budget} s; worst case ${E2_UP_WORST} s) FAIL"
  fi
  if [ -n "$control_forward" ]; then kill "$control_forward" 2>/dev/null || true; fi
  control_forward=""
fi

# E3: scale the agents to zero: every endpoint unknown within 30 s and none down; scale back
# and they recover. The count of changes to down covers the whole of it, from before the scale
# to zero until every endpoint is up again on the agents that came back and has stayed on its
# agent for QUIET seconds: resuming on a new agent is where a wrongly judged state would show.
if [ "$e1_ok" = yes ] && [ "$agents_ok" = yes ]; then
  settle || true
  e3_from="$(db_now)"
  agents_scaled_from="$agents_wanted"
  kubectl --context "$CONTEXT" -n stonefly scale deployment/stonefly-agent --replicas=0 >/dev/null \
    || fail "E3: could not scale the agents to zero"
  scaled_at="$EPOCHREALTIME"
  if took="$(wait_all unknown 45 "$scaled_at")" && within "$took" 30; then
    pass "E3: with no agent, every endpoint was unknown ${took} s after scaling to zero (budget 30 s, worst case ${E3_UNKNOWN_WORST} s after the agents stop)"
    record "E3 unknown after scaling to zero: ${took} s (budget 30 s; worst case ${E3_UNKNOWN_WORST} s after the agents stop)"
  else
    fail "E3: not all unknown within 30 s (${took:-over 45} s): $(endpoint_states | tr '\t\n' ' ;')"
    record "E3 unknown after scaling to zero: ${took:-over 45} s (budget 30 s; worst case ${E3_UNKNOWN_WORST} s) FAIL"
  fi
  kubectl --context "$CONTEXT" -n stonefly scale deployment/stonefly-agent \
    --replicas="$agents_scaled_from" >/dev/null || fail "E3: could not scale the agents back"
  agents_scaled_from=""
  back_at="$EPOCHREALTIME"
  if took="$(wait_all up 90 "$back_at")"; then
    pass "E3: scaled back, every endpoint was up again ${took} s later"
    record "E3 up again after scaling back: ${took} s (no budget; pods start, register and report)"
  else
    fail "E3: not up again within 90 s of scaling back: $(endpoint_states | tr '\t\n' ' ;')"
    record "E3 up again after scaling back: over 90 s FAIL"
  fi
  # The agents start at their own moments: endpoints placed on the first to register move when
  # the second does. The window stays open until that has settled.
  settle_moves || fail "E3: the endpoints did not settle on two live agents within 120 s of being up again"
  e3_to="$(db_now)"
  downs="$(changes_between down "$e3_from" "$e3_to")"
  window="$(window_text "$e3_from" "$e3_to")"
  if [ "$downs" = 0 ]; then
    pass "E3: no endpoint went down from before the scale to zero until it was up again and settled (${window})"
  else
    fail "E3: ${downs} change(s) to down between the scale to zero and the settled recovery (${window})"
  fi
  record "E3 changes to down: ${downs} (budget 0) over ${window}, from before the scale to zero to ${QUIET} s after the last move once every endpoint was up again"
fi

# E4: with two agents, one fails hard: its endpoints move to the other within 20 s, none goes
# down. Then a graceful delete: they move at once. Each count of changes covers its part until
# the agents are back and the endpoints have stayed put for QUIET seconds, moves back included,
# and the two windows meet, so no change falls between them.
if [ "$e1_ok" = yes ] && [ "$agents_ok" = yes ]; then
  if ! settle; then
    fail "E4: two live agents with every endpoint up did not come back within 90 s"
  elif ! single_out_victim; then
    fail "E4: cannot single out the agent to stop: ${victim_problem}; no helper pod was created"
  else
    held="$(owners | grep -cx -- "$victim" || true)"
    hard_from="$(db_now)"
    # Timed from before the helper pod starts, so its start counts against the budget.
    killed_at="$EPOCHREALTIME"
    # A pod in the node's process namespace finds the agent process of that pod by the pod's
    # uid in its cgroup, freezes it (SIGSTOP) and kills it (SIGKILL) 25 s later. Frozen, the
    # agent sends nothing, deregisters nothing and is not restarted, as an agent on a node that
    # died; a SIGKILL alone would have the kubelet restart it in place within seconds, and the
    # new agent would take endpoints by rendezvous before the liveness timeout is ever tested.
    # Deleting the pod would not do either: the agent deregisters on SIGTERM in milliseconds.
    # hostPID is what lets the pod see the agent's process at all. It is safe here because the
    # pod runs on kind only, for at most activeDeadlineSeconds, as the agent's own non-root uid
    # with every capability dropped, no privilege escalation and a read-only root: it can read
    # what any process on the node may read of /proc and signal only processes of that uid.
    # Signalling needs no capability when the sender's uid is the target's, so it runs as the
    # uid the agent runs as (single_out_victim reads it from the pod: 65532 in this chart).
    # It finds exactly one agent process or does nothing, and if it is stopped while the agent
    # is frozen (deleted by the cleanup, or past its deadline) its trap resumes the agent
    # before it exits. The default namespace allows a host process namespace; the stonefly
    # namespace's restricted Pod Security level would not.
    killer="kind-smoke-killer-${run}"
    killed_pod="$victim_pod"
    kubectl --context "$CONTEXT" -n default create -f - >/dev/null <<EOF || true
apiVersion: v1
kind: Pod
metadata:
  name: ${killer}
  labels:
    app.kubernetes.io/name: kind-smoke
spec:
  nodeName: ${node}
  hostPID: true
  restartPolicy: Never
  automountServiceAccountToken: false
  enableServiceLinks: false
  # Time for the trap below to resume a frozen agent once the pod is told to stop.
  terminationGracePeriodSeconds: 5
  # The kubelet stops the pod this long after it starts, whatever became of the smoke, and the
  # trap then resumes the agent. Its work takes about 25 s.
  activeDeadlineSeconds: 120
  securityContext:
    runAsNonRoot: true
    runAsUser: ${agent_uid}
    runAsGroup: ${agent_uid}
    seccompProfile:
      type: RuntimeDefault
  containers:
    - name: killer
      image: ${BUSYBOX}
      env:
        - name: POD_UID
          value: "${pod_uid}"
      resources:
        requests:
          cpu: 10m
          memory: 8Mi
        limits:
          memory: 32Mi
      securityContext:
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities:
          drop: ["ALL"]
      command:
        - sh
        - -c
        - |
          case "\$POD_UID" in
            ????????-????-????-????-????????????) ;;
            *) echo "refusing pod uid '\$POD_UID'"; exit 1 ;;
          esac
          alt="\$(echo "\$POD_UID" | tr - _)"
          pids=""
          for proc in /proc/[0-9]*; do
            [ "\$(cat "\$proc/comm" 2>/dev/null)" = stonefly-agent ] || continue
            grep -qE "pod(\$POD_UID|\$alt)" "\$proc/cgroup" 2>/dev/null || continue
            pids="\$pids \${proc#/proc/}"
          done
          set -- \$pids
          [ "\$#" = 1 ] || { echo "want one agent process in pod \$POD_UID, found \$#:\$pids"; exit 1; }
          pid="\$1"
          frozen=""
          trap '[ -z "\$frozen" ] || { kill -CONT "\$pid" && echo "resumed \$pid"; }; exit 143' TERM INT
          frozen=yes
          kill -STOP "\$pid" || { echo "could not stop \$pid"; exit 1; }
          echo "stopped \$pid"
          # Short sleeps, so the trap runs within half a second of a stop request.
          i=0
          while [ "\$i" -lt 50 ]; do sleep 0.5; i=\$((i + 1)); done
          kill -KILL "\$pid" && echo "killed \$pid"
          frozen=""
EOF
    stopped=no
    for _ in $(seq 1 60); do
      if kubectl --context "$CONTEXT" -n default logs "$killer" 2>/dev/null | grep -q '^stopped '; then
        stopped=yes
        break
      fi
      sleep 0.5
    done
    if [ "$stopped" = no ]; then
      fail "E4: could not stop the agent in ${victim_pod}: $(kubectl --context "$CONTEXT" -n default logs "$killer" 2>&1 | tail -n1)"
    elif took="$(wait_moved_off "$victim" 40 "$killed_at")" && within "$took" 20; then
      pass "E4: ${held} endpoint(s) of the failed agent moved to the other ${took} s after it stopped dead (budget 20 s, worst case ${E4_HARD_WORST} s after the freeze)"
      record "E4 moved after a hard failure: ${took} s (budget 20 s; worst case ${E4_HARD_WORST} s after the freeze, plus the helper pod's start; ${held} endpoint(s))"
    else
      fail "E4: the failed agent's endpoints did not move within 20 s (${took:-over 40} s)"
      record "E4 moved after a hard failure: ${took:-over 40} s (budget 20 s; worst case ${E4_HARD_WORST} s) FAIL"
    fi
    for _ in $(seq 1 80); do
      phase="$(kubectl --context "$CONTEXT" -n default get pod "$killer" -o jsonpath='{.status.phase}' || true)"
      case "$phase" in Succeeded | Failed) break ;; esac
      sleep 0.5
    done
    if ! kubectl --context "$CONTEXT" -n default logs "$killer" 2>/dev/null | grep -q '^killed '; then
      fail "E4: the frozen agent in ${victim_pod} was not killed"
    fi
    kubectl --context "$CONTEXT" -n default delete pod "$killer" --wait=false >/dev/null || true
    killer=""
    # After the SIGKILL the kubelet restarts the agent in its pod: it registers with a new id,
    # and rendezvous moves some endpoints back to it. The hard failure's window stays open
    # until that has settled.
    settle_moves || fail "E4: after the hard failure the endpoints did not settle on two live agents within 120 s"
    hard_to="$(db_now)"
    downs="$(changes_between down "$hard_from" "$hard_to")"
    window="$(window_text "$hard_from" "$hard_to")"
    if [ "$downs" = 0 ]; then
      pass "E4: no endpoint went down from before the hard failure until its agent was back and the endpoints had settled (${window})"
    else
      fail "E4: ${downs} change(s) to down between the hard failure and the settled return (${window})"
    fi
    record "E4 changes to down after the hard failure: ${downs} (budget 0) over ${window}, from before the freeze to ${QUIET} s after the last move once the restarted agent took its share"

    # A graceful delete: SIGTERM, the agent sends what it holds and deregisters, and its
    # endpoints move at the engine's next pass, never turning unknown. Its window opens where
    # the hard failure's closed and stays open until the replacement has taken endpoints back
    # and the hard-failed pod, whose container restarted, is replaced as well (gracefully too),
    # so the stack is left as a fresh install leaves it: the probe check above counts restarts.
    graceful_from="$hard_to"
    victim="$(busiest_agent || true)"
    victim_pod="$(pod_of_agent "$victim" || true)"
    held="$(owners | grep -cx -- "$victim" || true)"
    deleted_at="$EPOCHREALTIME"
    if ! kubectl --context "$CONTEXT" -n stonefly delete pod "$victim_pod" --wait=false >/dev/null; then
      fail "E4: could not delete the agent pod '${victim_pod}'"
    elif took="$(wait_moved_off "$victim" 40 "$deleted_at")" && within "$took" 20; then
      pass "E4: ${held} endpoint(s) of the deleted agent moved ${took} s after a graceful delete (budget 20 s, worst case ${E4_GRACEFUL_WORST} s)"
      record "E4 moved after a graceful delete: ${took} s (budget 20 s; worst case ${E4_GRACEFUL_WORST} s; ${held} endpoint(s))"
    else
      fail "E4: the deleted agent's endpoints did not move within 20 s (${took:-over 40} s)"
      record "E4 moved after a graceful delete: ${took:-over 40} s (budget 20 s; worst case ${E4_GRACEFUL_WORST} s) FAIL"
    fi
    # The replacement must be live before the other agent goes, or no agent would hold them.
    settle || fail "E4: two live agents with every endpoint up did not come back after the graceful delete"
  fi
  if [ -n "$killed_pod" ]; then
    kubectl --context "$CONTEXT" -n stonefly delete pod "$killed_pod" --ignore-not-found \
      --wait=false >/dev/null || true
    killed_pod=""
    if ! wait_agents_fresh; then
      fail "E4: the agents did not come back as ${agents_wanted} fresh ready pods"
    fi
  fi
  if [ -n "${graceful_from:-}" ]; then
    settle_moves || fail "E4: after the graceful deletes the endpoints did not settle on two live agents within 120 s"
    graceful_to="$(db_now)"
    downs="$(changes_between down "$graceful_from" "$graceful_to")"
    unknowns="$(changes_between unknown "$graceful_from" "$graceful_to")"
    window="$(window_text "$graceful_from" "$graceful_to")"
    if [ "$downs" = 0 ] && [ "$unknowns" = 0 ]; then
      pass "E4: through the graceful deletes no endpoint went down or unknown (${window})"
    else
      fail "E4: through the graceful deletes, ${downs} change(s) to down and ${unknowns} to unknown (${window})"
    fi
    record "E4 changes through the graceful deletes: ${downs} to down, ${unknowns} to unknown (budget 0) over ${window}, from the hard failure's end to ${QUIET} s after the last move once both pods were replaced"
  fi
fi

if [ -n "$channel_id" ]; then
  if delete_smoke_channel; then channel_id=""; else fail "could not delete the smoke channel ${channel_id}"; fi
fi

echo "Browser flow (Playwright, real API)"
if (cd web && STONEFLY_E2E_BASE_URL="$BASE" pnpm exec playwright test); then
  pass "the console shows the signed-in user"
else
  fail "Playwright against the kind stack"
fi

echo "Measured (phase plan section 1 budgets; worst cases by the probe's rules, derived beside TARGET_DURATION)"
for timing in "${timings[@]+"${timings[@]}"}"; do printf '  %s\n' "$timing"; done
echo "Smoke test wall time: $(since "$started_at") s"

if [ "$failures" -ne 0 ]; then
  echo "${failures} check(s) failed" >&2
  exit 1
fi
echo "All smoke checks passed."

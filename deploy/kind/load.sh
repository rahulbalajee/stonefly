#!/usr/bin/env bash
# E5 of the Phase 1 plan (section 1), a measurement run once and reported, not a check of CI:
# one probe agent probes 300 of the fake origin's streams at the standard probe profile for
# 15 minutes, and this prints what that cost in a summary: the agent's CPU and memory, the
# server's ingestion latency (p99), observations dropped or refused and observation batches
# refused or failed (each must be 0, or the run fails), observations ingested a second, the
# database's growth, and the CPU and memory of the server, the engines, the fake origin and
# PostgreSQL beside the agent's. The streams are judged too: the run fails unless every one is
# up at the window's end, none turned down or unknown in the window, and the agent read late or
# skipped samples on at most 1 in 100 (the bound is derived where it is checked, at the end).
#
# It runs against a kind stack from up.sh, with STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT
# as there, and stops before changing anything unless the API on that port is that cluster's
# own. For the run it upgrades the release with --reuse-values: the fake origin serves the
# streams (testorigin.config) and the agents scale to one, which then holds every stream. It
# saves one channel per stream, each with one endpoint on it, labelled kind-load-run=<run>. On
# exit, however the run ends, it deletes those channels and rolls the release back to the
# revision it found. Their observations stay in the database, as any deleted channel's history
# does, until the engine drops their partitions.
#
# Where each number comes from:
# - CPU and memory: the kubelet's Summary API (stats/summary, through the API server), which
#   reads every container's cgroup through cAdvisor. CPU time is cumulative: the mean is its
#   growth over the window, the peak its fastest growth between two consecutive readings
#   (cAdvisor refreshes them every 10 to 15 s). Working set and RSS: the largest reading. The
#   agent's and the servers' peak resident set is also read from the kernel's own high-water
#   mark (VmHWM in /proc/<pid>/status) by a pod in the node's process namespace, which finds
#   each process by its pod's uid as kind-smoke's E4 does. It covers the process's whole life.
# - Ingestion latency: the server's stonefly_http_request_duration_seconds histogram for
#   POST /agent/v1/observations, every status, as it grew over the window. A histogram knows
#   only how many requests fell in each bucket, so each quantile is printed as its bucket: "at
#   most 250 ms (the 100 to 250 ms bucket)". The value interpolated within that bucket, as
#   Prometheus's histogram_quantile computes it, follows, labelled: it assumes the requests
#   spread evenly inside the bucket, which nothing measured. The mean is exact (sum over count).
# - Restarts: the counters above start again from zero when their process restarts, so the
#   agent, every server pod and PostgreSQL must run as the same pods, with the same restart
#   counts, from the run's start to its end, or the run fails without a summary: its deltas
#   would be negative, or zero when they were not.
# - Dropped, refused, failed: the agent's stonefly_agent_observations_dropped_total,
#   stonefly_agent_observations_refused_total and stonefly_agent_upload_failures_total, and the
#   server's observation batches answered with anything but 200, over the whole run (from
#   before the first stream was saved).
# - Observations a second: the agent's stonefly_agent_observations_delivered_total, which counts
#   what the server confirmed it stored, over the window; rows stored: probe_polls and
#   segment_samples received in the window.
# - Database growth: pg_database_size at the window's start and end.
#
# Settings: STONEFLY_LOAD_STREAMS (300), STONEFLY_LOAD_SECONDS of measurement (900),
# STONEFLY_LOAD_WARMUP seconds after every stream is up before the window opens (60: each
# rendition's segment is then sampled once a minute), STONEFLY_LOAD_SAMPLE seconds between
# resource readings (10), STONEFLY_LOAD_OUT a directory to keep the raw readings in (none).
# Needs bash 5 (macOS's /bin/bash is 3.2: brew install bash), curl, jq, kubectl and helm.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
CONTEXT="kind-${CLUSTER}"
BASE="http://localhost:${STONEFLY_KIND_HOST_PORT:-8088}"
# shellcheck source=deploy/kind/lib.sh
. deploy/kind/lib.sh
require_bash5
STREAMS="${STONEFLY_LOAD_STREAMS:-300}"
WINDOW="${STONEFLY_LOAD_SECONDS:-900}"
WARMUP="${STONEFLY_LOAD_WARMUP:-60}"
SAMPLE="${STONEFLY_LOAD_SAMPLE:-10}"
OUT="${STONEFLY_LOAD_OUT:-}"
RELEASE=stonefly
NAMESPACE=stonefly
ORIGIN="http://stonefly-testorigin.stonefly.svc.cluster.local:8080"
ROUTE=/agent/v1/observations

for tool in curl jq kubectl helm; do
  command -v "$tool" >/dev/null || { echo "load.sh needs ${tool}" >&2; exit 2; }
done
positive() {
  case "$2" in
    "" | *[!0-9]* | 0*) echo "$1 must be a positive whole number, got '$2'" >&2; exit 2 ;;
  esac
}
positive STONEFLY_LOAD_STREAMS "$STREAMS"
positive STONEFLY_LOAD_SECONDS "$WINDOW"
positive STONEFLY_LOAD_SAMPLE "$SAMPLE"
case "$WARMUP" in "" | *[!0-9]*) echo "STONEFLY_LOAD_WARMUP must be a whole number, got '$WARMUP'" >&2; exit 2 ;; esac
# The fake origin's list sits in one ConfigMap, at most 1 MiB: about 450 bytes a stream.
if [ "$STREAMS" -gt 2000 ]; then
  echo "STONEFLY_LOAD_STREAMS above 2000 would not fit the fake origin's ConfigMap" >&2
  exit 2
fi

k() { kubectl --context "$CONTEXT" "$@"; }
api() { curl -fsS --max-time 10 "${BASE}$1"; }
sql() { k -n stonefly-deps exec deploy/postgres -- psql -U stonefly -d stonefly -At -F ' ' -c "$1"; }
since() { awk -v start="$1" -v end="$EPOCHREALTIME" 'BEGIN { printf "%.1f", end - start }'; }
# Pods matching a label selector that are not on their way out (see smoke.sh).
current_pods() {
  k -n "$NAMESPACE" get pods -l "$1" --field-selector=status.phase=Running \
    -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.metadata.deletionTimestamp}{"\n"}{end}' \
    | awk 'NF == 1 { print $1 }'
}

run="$(date +%s)-$$"
work="$(mktemp -d)"
channels="${work}/channels.tsv"
revision=""
upgraded=""
helper=""

# Deletes the run's channels, each with its endpoint. A channel's version is the one it was
# created with unless something changed it since, so a refused delete reads it again.
delete_channels() {
  local id version left=0
  while IFS="$(printf '\t')" read -r id version; do
    if ! curl -fsS -o /dev/null --max-time 10 -X DELETE \
      "${BASE}/api/v1/channels/${id}?version=${version}" 2>/dev/null; then
      version="$(api "/api/v1/channels/${id}" 2>/dev/null | jq -r '.version' || true)"
      curl -fsS -o /dev/null --max-time 10 -X DELETE \
        "${BASE}/api/v1/channels/${id}?version=${version}" 2>/dev/null || left=$((left + 1))
    fi
  done <"$channels"
  [ "$left" = 0 ] || echo "could not delete ${left} of the run's channels (label kind-load-run=${run})" >&2
}

cleanup() {
  local code=$?
  set +e
  stop_port_forwards
  if [ -n "$helper" ]; then
    k -n default delete pod "$helper" --ignore-not-found --wait=false >/dev/null 2>&1
  fi
  if [ -s "$channels" ]; then
    echo "Cleanup: deleting the run's $(grep -c . "$channels") channels"
    delete_channels
  fi
  if [ -n "$upgraded" ]; then
    echo "Cleanup: rolling release ${RELEASE} back to revision ${revision}"
    helm rollback "$RELEASE" "$revision" --namespace "$NAMESPACE" --kube-context "$CONTEXT" \
      --wait --timeout 5m >/dev/null \
      || echo "the rollback failed: run 'helm rollback ${RELEASE} ${revision}' (context ${CONTEXT})" >&2
  fi
  if [ -n "$OUT" ]; then
    mkdir -p "$OUT" && cp -R "$work"/. "$OUT"/ && echo "Raw readings kept in ${OUT}"
  fi
  rm -rf "$work"
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "E5 load against ${BASE} (cluster ${CLUSTER}): ${STREAMS} streams, one agent, ${WINDOW} s"
# The run changes the release through kubectl and helm and saves channels through BASE: both
# must be the same cluster's, checked before anything changes.
check_base_cluster || exit 1

# --- the stack as found ----------------------------------------------------------------------
release="$(helm history "$RELEASE" --namespace "$NAMESPACE" --kube-context "$CONTEXT" --max 1 -o json)"
revision="$(printf '%s' "$release" | jq -r '.[-1].revision')"
if [ "$(printf '%s' "$release" | jq -r '.[-1].status')" != deployed ]; then
  echo "release ${RELEASE} is not deployed (revision ${revision}); run up.sh first" >&2
  exit 1
fi
k -n "$NAMESPACE" get deployment/stonefly-testorigin >/dev/null \
  || { echo "no fake origin: the kind values enable it (testorigin.enabled)" >&2; exit 1; }
profile="$(api /api/v1/probe-profiles \
  | jq -r '(if type == "array" then . else .items end)[] | select(.kind == "standard" and .builtin) | .id')"
[ -n "$profile" ] || { echo "no built-in standard probe profile" >&2; exit 1; }
load_before="$(uptime | sed -E 's/.*load averages?: //')"

# --- the fake origin's streams and one agent -------------------------------------------------
# The built-in demo stream stays; load-001 to load-<n> carry its ladder, which the origin's
# rendered media matches (crates/testkit/src/origin/builtin.json). Their epochs are spread over
# one segment, as real encoders publish at their own moments; one shared epoch would have every
# stream publish in the same millisecond.
jq -n --argjson n "$STREAMS" '
  def pad(width): tostring | if length < width then ("000000"[:(width - length)] + .) else . end;
  def ladder: [
    {name: "720p", bandwidth: 2800000, resolution: "1280x720", codecs: "avc1.64001f,mp4a.40.2"},
    {name: "540p", bandwidth: 1500000, resolution: "960x540", codecs: "avc1.64001f,mp4a.40.2"},
    {name: "360p", bandwidth: 800000, resolution: "640x360", codecs: "avc1.4d401e,mp4a.40.2"}];
  def stream(name; epoch): {name: name, segment_duration: "4s", window: 6, epoch: epoch, renditions: ladder};
  {agent: {replicas: 1},
   testorigin: {config: {streams: (
     [stream("demo"; "2026-01-01T00:00:00Z")]
     + [range(1; $n + 1) as $i
        | ((($i - 1) * 4000 / $n) | floor) as $ms
        | stream("load-\($i | pad(3))";
                 "2026-01-01T00:00:0\($ms / 1000 | floor).\($ms % 1000 | pad(3))Z")])}}}' \
  >"${work}/values.json"

echo "Upgrading release ${RELEASE} (from revision ${revision}): ${STREAMS} fake origin streams, one agent"
upgraded=yes
helm upgrade "$RELEASE" deploy/helm/stonefly --namespace "$NAMESPACE" --kube-context "$CONTEXT" \
  --reuse-values -f "${work}/values.json" --wait --timeout 5m >/dev/null
k -n "$NAMESPACE" rollout status deployment/stonefly-testorigin --timeout 120s >/dev/null
k -n "$NAMESPACE" rollout status deployment/stonefly-agent --timeout 120s >/dev/null
served="$(k -n "$NAMESPACE" logs deployment/stonefly-testorigin 2>/dev/null \
  | grep '"message":"serving"' | tail -n1 | jq -r '(.streams // .fields.streams) | split(",") | length' || true)"
if [ "$served" != "$((STREAMS + 1))" ]; then
  echo "the fake origin serves ${served:-no} streams, not $((STREAMS + 1))" >&2
  exit 1
fi
for _ in $(seq 1 60); do
  live="$(api '/api/v1/agents?live=true&limit=200' | jq -r '.items | length' 2>/dev/null || true)"
  agent_pod="$(current_pods app.kubernetes.io/name=stonefly,app.kubernetes.io/component=agent)"
  [ "$live" = 1 ] && [ "$(printf '%s\n' "$agent_pod" | grep -c .)" = 1 ] && break
  sleep 1
done
if [ "$live" != 1 ] || [ "$(printf '%s\n' "$agent_pod" | grep -c .)" != 1 ]; then
  echo "want exactly one live agent and one agent pod, found ${live:-no} live and pods '${agent_pod}'" >&2
  exit 1
fi
server_pods="$(current_pods app.kubernetes.io/name=stonefly,app.kubernetes.io/component=server)"
postgres_pod="$(k -n stonefly-deps get pods -l app.kubernetes.io/name=postgres --field-selector=status.phase=Running \
  -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.metadata.deletionTimestamp}{"\n"}{end}' \
  | awk 'NF == 1 { print $1 }')"
if [ -z "$server_pods" ] || [ "$(printf '%s\n' "$postgres_pod" | grep -c .)" != 1 ]; then
  echo "want running server pods and one PostgreSQL pod, found '${server_pods}' and '${postgres_pod}'" >&2
  exit 1
fi

# The processes the run's numbers rest on: the agent (its counters), every server pod (the
# latency histogram and the request counters, summed over the pods) and PostgreSQL (the rows
# and the database's size), as "who|namespace|pod" entries.
watched=("the agent|${NAMESPACE}|${agent_pod}")
for pod in $server_pods; do watched+=("the server|${NAMESPACE}|${pod}"); done
watched+=("PostgreSQL|stonefly-deps|${postgres_pod}")
# One line per watched pod: who, the pod, its uid and its containers' restart counts ("gone"
# and "-" once the pod no longer exists).
restart_state() {
  local entry who namespace pod uid restarts
  for entry in "${watched[@]}"; do
    IFS='|' read -r who namespace pod <<<"$entry"
    uid="$(k -n "$namespace" get pod "$pod" -o jsonpath='{.metadata.uid}' 2>/dev/null || true)"
    restarts="$(k -n "$namespace" get pod "$pod" \
      -o jsonpath='{.status.containerStatuses[*].restartCount}' 2>/dev/null || true)"
    printf '%s|%s|%s|%s\n' "$who" "$pod" "${uid:-gone}" "${restarts:--}"
  done
}
# Stops the run, saying which, if a watched process restarted or its pod was replaced since
# the run began: it counts from zero again, so every delta of the run would be negative or
# falsely zero. Nothing is summarised then.
check_restarts() {
  local changed
  restart_state >"${work}/restarts-now.txt"
  changed="$(awk -F '|' '
    NR == FNR { uid[FNR] = $3; restarts[FNR] = $4; next }
    $3 != uid[FNR] { printf "  %s (pod %s) was replaced or removed\n", $1, $2; next }
    $4 != restarts[FNR] { printf "  %s (pod %s) restarted: restart count %s at the start, %s now\n", $1, $2, restarts[FNR], $4 }
  ' "${work}/restarts-start.txt" "${work}/restarts-now.txt")"
  [ -z "$changed" ] && return 0
  {
    echo "E5 FAILED: a process the measurement rests on restarted during the run:"
    printf '%s\n' "$changed"
    echo "A restarted process counts from zero again, so the run's deltas (batches, latency, dropped,"
    echo "refused, upload failures, database growth) would be negative or falsely zero. Nothing is"
    echo "summarised; run it again."
  } >&2
  exit 1
}
restart_state >"${work}/restarts-start.txt"
nodes="$(k get pods -A -o jsonpath='{range .items[*]}{.metadata.namespace} {.spec.nodeName}{"\n"}{end}' \
  | awk '$1 == "stonefly" || $1 == "stonefly-deps" { print $2 }' | sort -u)"

# Port-forwards to the operations ports (9090) of the agent and each server pod, on local
# ports the system picks (lib.sh). Each answers /livez before it is used.
forward() {
  local pod="$1"
  port_forward "$NAMESPACE" "pod/${pod}" 9090 || exit 1
  for _ in $(seq 1 40); do
    forward_alive "$PF_PID" || break
    curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:${PF_PORT}/livez" 2>/dev/null && return 0
    sleep 0.25
  done
  echo "no port-forward to ${pod}'s operations port" >&2
  exit 1
}
forward "$agent_pod"
agent_port="$PF_PORT"
agent_forward="$PF_PID"
server_ports=()
server_forwards=()
for pod in $server_pods; do
  forward "$pod"
  server_ports+=("$PF_PORT")
  server_forwards+=("$PF_PID")
done
# Stops the run if a port-forward has ended: its local port would then be anyone's, and a
# reading taken there could come from another process or another cluster.
require_forwards() {
  local pid
  for pid in "$agent_forward" "${server_forwards[@]+"${server_forwards[@]}"}"; do
    if ! forward_alive "$pid"; then
      # A forward also ends when its pod restarts or goes: say so when that is why.
      check_restarts
      echo "a port-forward to an operations port ended (process ${pid}); stopping the run" >&2
      exit 1
    fi
  done
}
agent_metrics() { curl -fsS --max-time 10 "http://127.0.0.1:${agent_port}/metrics"; }
server_metrics() {
  local port
  for port in "${server_ports[@]}"; do curl -fsS --max-time 10 "http://127.0.0.1:${port}/metrics"; done
}

# The sum of metric `$2`'s samples whose labels match the extended regular expression `$3` (all
# when empty), in the Prometheus text file `$1`; 0 when it has none.
metric() {
  awk -v name="$2" -v want="${3:-}" '
    index($0, name) == 1 {
      rest = substr($0, length(name) + 1)
      if (rest !~ /^[{ ]/) next
      labels = rest; sub(/ [^ ]+$/, "", labels)
      if (want == "" || labels ~ want) sum += $NF
    }
    END { printf "%.0f\n", sum }' "$1"
}
# The growth of a metric between two snapshots: `$1` before, `$2` after, then as for metric.
grew() { echo $(( $(metric "$2" "$3" "${4:-}") - $(metric "$1" "$3" "${4:-}") )); }

# The q quantile (`$3`) of the observations route's latency between two snapshots of the
# servers' metrics (`$1` before, `$2` after), interpolated within its bucket as Prometheus's
# histogram_quantile does, followed by the bucket's bounds in seconds.
quantile() {
  awk -v q="$3" -v route="$ROUTE" '
    FNR == 1 { file++ }
    index($0, "stonefly_http_request_duration_seconds_bucket{") == 1 \
      && index($0, "route=\"" route "\"") && index($0, "method=\"POST\"") {
      match($0, /le="[^"]*"/)
      le = substr($0, RSTART + 4, RLENGTH - 5)
      if (file == 1) before[le] += $NF; else after[le] += $NF
      seen[le] = 1
    }
    END {
      n = 0
      for (le in seen) { n++; key[n] = le; bound[n] = (le == "+Inf") ? 1e308 : le + 0 }
      for (i = 1; i <= n; i++) for (j = i + 1; j <= n; j++) if (bound[j] < bound[i]) {
        t = bound[i]; bound[i] = bound[j]; bound[j] = t; t = key[i]; key[i] = key[j]; key[j] = t
      }
      total = after[key[n]] - before[key[n]]
      if (n == 0 || total <= 0) { print "none"; exit }
      rank = q * total; low = 0; below = 0
      for (i = 1; i <= n; i++) {
        count = after[key[i]] - before[key[i]]
        if (count >= rank) {
          if (key[i] == "+Inf") { printf "over %s %s +Inf\n", low, low; exit }
          printf "%.4f %s %s\n", low + (bound[i] - low) * (rank - below) / (count - below), low, bound[i]
          exit
        }
        low = bound[i]; below = count
      }
    }' "$1" "$2"
}

# One reading of every container of the stack, from each node's kubelet: wall time, pod,
# container, the reading's own time, cumulative CPU in core-nanoseconds, working set and RSS
# in bytes.
sample_resources() {
  local node
  for node in $nodes; do
    k get --raw "/api/v1/nodes/${node}/proxy/stats/summary" | jq -r --arg wall "$EPOCHREALTIME" '
      def epoch: capture("^(?<s>[^.Z]+)(?<f>[.][0-9]+)?Z$")
        | (.s + "Z" | fromdateiso8601) + ("0" + (.f // ".0") | tonumber);
      .pods[] | select(.podRef.namespace == "stonefly" or .podRef.namespace == "stonefly-deps")
      | .podRef.name as $pod | (.containers // [])[]
      | select(.cpu.usageCoreNanoSeconds != null and (.name | startswith("smoke-") | not))
      | [$wall, $pod, .name, (.cpu.time | epoch), .cpu.usageCoreNanoSeconds,
         (.memory.workingSetBytes // 0), (.memory.rssBytes // 0)] | @tsv'
  done >>"${work}/resources.tsv"
}
# The agent's gauges at one moment: wall time, sessions, observations waiting to be sent.
sample_agent() {
  local now="$EPOCHREALTIME" text
  require_forwards
  text="$(agent_metrics 2>/dev/null || true)"
  printf '%s\t%s\t%s\n' "$now" \
    "$(printf '%s\n' "$text" | awk '$1 == "stonefly_agent_sessions" { print $2 }')" \
    "$(printf '%s\n' "$text" | awk '$1 == "stonefly_agent_upload_buffered_observations" { print $2 }')" \
    >>"${work}/agent.tsv"
}

require_forwards
agent_metrics >"${work}/agent-run-start.prom"
server_metrics >"${work}/server-run-start.prom"

# --- the streams, saved as the console saves them --------------------------------------------
echo "Saving ${STREAMS} channels, one endpoint each, at the standard probe profile (${profile})"
saving_at="$EPOCHREALTIME"
for i in $(seq 1 "$STREAMS"); do
  name="load-$(printf '%03d' "$i")"
  body="$(jq -nc --arg name "kind-load-${run}-${name}" --arg run "$run" --arg profile "$profile" \
    --arg url "${ORIGIN}/live/${name}/master.m3u8" \
    '{name: $name, labels: {"kind-load-run": $run},
      endpoints: [{name: "origin", source: {kind: "static", url: $url}, probe_profile_id: $profile}]}')"
  created="$(curl -sS --max-time 10 -w '\n%{http_code}' -H 'content-type: application/json' \
    -d "$body" "${BASE}/api/v1/channels" || true)"
  if [ "$(printf '%s\n' "$created" | tail -n1)" != 201 ]; then
    echo "saving ${name} returned: ${created}" >&2
    exit 1
  fi
  printf '%s\n' "$created" | sed '$d' | jq -r '[.id, .version] | @tsv' >>"$channels"
done
saved_at="$EPOCHREALTIME"
echo "  saved in $(since "$saving_at") s"

counts() { api "/api/v1/status?labels=kind-load-run=${run}&limit=1" | jq -c '.counts'; }
up_count() { counts | jq -r '.up'; }
for _ in $(seq 1 360); do
  [ "$(up_count 2>/dev/null || true)" = "$STREAMS" ] && break
  sleep 0.5
done
if [ "$(up_count)" != "$STREAMS" ]; then
  echo "not every stream came up within 180 s of saving the last: $(counts)" >&2
  exit 1
fi
all_up="$(since "$saved_at")"
echo "  every stream up ${all_up} s after the last was saved"
if [ "$WARMUP" -gt 0 ]; then
  echo "Warming up for ${WARMUP} s"
  sleep "$WARMUP"
fi

# --- the window ------------------------------------------------------------------------------
read -r db_start size_start <<<"$(sql 'select extract(epoch from clock_timestamp()), pg_database_size(current_database())')"
counts_start="$(counts)"
require_forwards
agent_metrics >"${work}/agent-start.prom"
server_metrics >"${work}/server-start.prom"
window_start="$EPOCHREALTIME"
echo "Measuring for ${WINDOW} s (a reading every ${SAMPLE} s)"
while :; do
  tick="$EPOCHREALTIME"
  sample_resources
  sample_agent
  awk -v s="$window_start" -v w="$WINDOW" -v now="$EPOCHREALTIME" 'BEGIN { exit !(now - s >= w) }' && break
  sleep "$(awk -v t="$tick" -v p="$SAMPLE" -v now="$EPOCHREALTIME" -v s="$window_start" -v w="$WINDOW" \
    'BEGIN { d = p - (now - t); r = w - (now - s); if (r < d) d = r; print (d > 0 ? d : 0) }')"
done
require_forwards
agent_metrics >"${work}/agent-end.prom"
server_metrics >"${work}/server-end.prom"
window_end="$EPOCHREALTIME"
read -r db_end size_end <<<"$(sql 'select extract(epoch from clock_timestamp()), pg_database_size(current_database())')"
counts_end="$(counts)"
check_restarts
load_after="$(uptime | sed -E 's/.*load averages?: //')"
elapsed="$(awk -v a="$window_start" -v b="$window_end" 'BEGIN { printf "%.1f", b - a }')"

# --- the database's view of the window -------------------------------------------------------
between="received_at >= to_timestamp(${db_start}) and received_at < to_timestamp(${db_end})"
read -r polls samples failed_samples <<<"$(sql "select
  (select count(*) from probe_polls where ${between}),
  (select count(*) from segment_samples where ${between}),
  (select count(*) from segment_samples where ${between} and outcome = 'failed')")"
read -r to_down to_unknown to_degraded <<<"$(sql "select
  count(*) filter (where s.to_status = 'down'), count(*) filter (where s.to_status = 'unknown'),
  count(*) filter (where s.to_status = 'degraded')
  from status_changes s join channels c on c.id = s.channel_id
  where c.labels @> '{\"kind-load-run\": \"${run}\"}'
    and s.recorded_at >= to_timestamp(${db_start}) and s.recorded_at < to_timestamp(${db_end})")"

# --- peak resident sets, from the kernel ------------------------------------------------------
# A pod in the node's process namespace (the default namespace allows one; the stonefly one's
# restricted Pod Security level does not) finds each process by its pod's uid in its cgroup and
# prints its VmHWM and VmRSS in kB. Every pod of the stack is on the one kind node. An empty or
# malformed uid would match every agent and server process on the node, so each must be a
# pod's uid before the pod is made, or nothing is read and the run fails.
# hostPID is what lets the pod see those processes at all. It is safe here because the pod runs
# on kind only, for at most activeDeadlineSeconds, and only reads what any process may read of
# /proc (comm, cgroup, status): as the nobody user, with every capability dropped, no privilege
# escalation and a read-only root, so it can signal or trace nothing.
rss_problem=""
uids=""
node=""
for pod in "$agent_pod" $server_pods; do
  uid="$(k -n "$NAMESPACE" get pod "$pod" -o jsonpath='{.metadata.uid}' 2>/dev/null || true)"
  if ! [[ "$uid" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]]; then
    rss_problem="pod '${pod}' has no usable uid ('${uid}')"
    break
  fi
  uids="${uids} ${pod}=${uid}"
done
if [ -z "$rss_problem" ]; then
  node="$(k -n "$NAMESPACE" get pod "$agent_pod" -o jsonpath='{.spec.nodeName}' 2>/dev/null || true)"
  [ -n "$node" ] || rss_problem="agent pod '${agent_pod}' has no node"
fi
busybox="$(awk '$1 == "image:" { print $2; exit }' deploy/kind/smoke-clients.yaml)"
if [ -n "$rss_problem" ]; then
  echo "Not reading peak resident sets: ${rss_problem}; no helper pod was created" >&2
  : >"${work}/vmhwm.txt"
else
  helper="kind-load-rss-${run}"
  k -n default create -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: ${helper}
  labels:
    app.kubernetes.io/name: kind-load
spec:
  nodeName: ${node}
  hostPID: true
  restartPolicy: Never
  automountServiceAccountToken: false
  enableServiceLinks: false
  terminationGracePeriodSeconds: 1
  # The kubelet stops the pod this long after it starts, whatever became of this script. Its
  # work takes a second or two.
  activeDeadlineSeconds: 120
  securityContext:
    runAsNonRoot: true
    runAsUser: 65534
    runAsGroup: 65534
    seccompProfile:
      type: RuntimeDefault
  containers:
    - name: rss
      image: ${busybox}
      env:
        - name: PODS
          value: "${uids# }"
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
          for proc in /proc/[0-9]*; do
            case "\$(cat "\$proc/comm" 2>/dev/null)" in stonefly-agent | stonefly-server) ;; *) continue ;; esac
            for entry in \$PODS; do
              uid="\${entry#*=}"
              [ -n "\$uid" ] || continue
              alt="\$(echo "\$uid" | tr - _)"
              grep -qE "pod(\$uid|\$alt)" "\$proc/cgroup" 2>/dev/null || continue
              echo "\${entry%%=*} \$(awk '\$1 == "VmHWM:" { h = \$2 } \$1 == "VmRSS:" { r = \$2 } END { print h, r }' "\$proc/status")"
            done
          done
EOF
  for _ in $(seq 1 120); do
    phase="$(k -n default get pod "$helper" -o jsonpath='{.status.phase}' 2>/dev/null || true)"
    case "$phase" in Succeeded | Failed) break ;; esac
    sleep 0.5
  done
  k -n default logs "$helper" >"${work}/vmhwm.txt" 2>/dev/null || true
  k -n default delete pod "$helper" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  helper=""
fi

# --- the summary -----------------------------------------------------------------------------
mib() { awk -v b="$1" 'BEGIN { printf "%.1f MiB", b / 1048576 }'; }
per_second() { awk -v n="$1" -v s="$elapsed" 'BEGIN { printf "%.1f", n / s }'; }
before="${work}/server-start.prom"
after="${work}/server-end.prom"
batches="$(grew "$before" "$after" stonefly_http_requests_total "route=\"${ROUTE}\"")"
batches_ok="$(grew "$before" "$after" stonefly_http_requests_total "route=\"${ROUTE}\".*status=\"200\"")"
run_batches="$(grew "${work}/server-run-start.prom" "$after" stonefly_http_requests_total "route=\"${ROUTE}\"")"
run_batches_ok="$(grew "${work}/server-run-start.prom" "$after" stonefly_http_requests_total "route=\"${ROUTE}\".*status=\"200\"")"
# The histogram's sum is in seconds with decimals, which metric would round: summed exactly here.
latency_sum="$(awk -v name=stonefly_http_request_duration_seconds_sum -v route="route=\"${ROUTE}\"" '
  FNR == 1 { file++ }
  index($0, name) == 1 && index($0, route) { if (file == 1) a += $NF; else b += $NF }
  END { printf "%.6f", b - a }' "$before" "$after")"
p50="$(quantile "$before" "$after" 0.50)"
p95="$(quantile "$before" "$after" 0.95)"
p99="$(quantile "$before" "$after" 0.99)"
# A quantile from quantile(), as the bucket it falls in, which is all the histogram can say,
# then the value interpolated within that bucket, labelled as such.
quantile_text() {
  set -- $1
  case "${1:-none}" in
    none) echo none ;;
    over) awk -v l="$2" 'BEGIN { printf "over %g ms (above the largest bucket bound)", l * 1000 }' ;;
    *) awk -v v="$1" -v l="$2" -v h="$3" 'BEGIN {
         printf "at most %g ms (the %g to %g ms bucket; %.1f ms interpolated within it)", h * 1000, l * 1000, h * 1000, v * 1000 }' ;;
  esac
}

a_run="${work}/agent-run-start.prom"
a_start="${work}/agent-start.prom"
a_end="${work}/agent-end.prom"
delivered="$(grew "$a_start" "$a_end" stonefly_agent_observations_delivered_total)"
dropped="$(grew "$a_run" "$a_end" stonefly_agent_observations_dropped_total)"
refused="$(grew "$a_run" "$a_end" stonefly_agent_observations_refused_total)"
upload_failures="$(grew "$a_run" "$a_end" stonefly_agent_upload_failures_total)"
late_reads="$(grew "$a_start" "$a_end" stonefly_agent_late_reads_total)"
skipped="$(grew "$a_start" "$a_end" stonefly_agent_samples_skipped_total)"
fetches="$(grew "$a_start" "$a_end" stonefly_agent_fetches_total)"
fetches_failed=$((fetches - $(grew "$a_start" "$a_end" stonefly_agent_fetches_total 'outcome="ok"')))
sessions_seen="$(awk -F '\t' '{ print $2 }' "${work}/agent.tsv" | sort -n | uniq | paste -sd ' ' -)"
buffer_peak="$(awk -F '\t' '$3 > m { m = $3 } END { printf "%.0f", m }' "${work}/agent.tsv")"

echo
echo "================================================================================================"
echo "E5: one agent, ${STREAMS} fake origin streams (3 renditions, 4 s segments), standard probe profile"
echo "Window: ${elapsed} s, opened ${WARMUP} s after every stream was up; readings every ${SAMPLE} s"
echo "Host load average (1, 5, 15 min): ${load_before} at the start, ${load_after} at the end"
echo "------------------------------------------------------------------------------------------------"
echo "CPU (cores) and memory, kubelet Summary API (cAdvisor reading each container's cgroup)"
printf '  %-38s %-10s %9s %9s %12s %12s\n' pod container "CPU mean" "CPU peak" "working set" "anon RSS"
sort -t "$(printf '\t')" -k2,2 -k3,3 -k4,4n "${work}/resources.tsv" | awk -F '\t' '
  function flush() {
    if (key == "") return
    mean = (t1 > t0) ? (u1 - u0) / (t1 - t0) / 1e9 : 0
    printf "  %-38s %-10s %9.3f %9.3f %8.1f MiB %8.1f MiB\n", pod, container, mean, peak, ws / 1048576, rss / 1048576
  }
  {
    k = $2 "\t" $3
    if (k != key) { flush(); key = k; pod = $2; container = $3; t0 = $4; u0 = $5; tp = $4; up = $5; peak = 0; ws = 0; rss = 0 }
    if ($4 - tp >= 1) { rate = ($5 - up) / ($4 - tp) / 1e9; if (rate > peak) peak = rate; tp = $4; up = $5 }
    t1 = $4; u1 = $5
    if ($6 > ws) ws = $6
    if ($7 > rss) rss = $7
  }
  END { flush() }'
echo "  (CPU peak: the fastest between two consecutive cAdvisor readings, 10 to 15 s apart. Working"
echo "   set and anon RSS, the cgroup's anonymous memory: the largest reading. The kernel's figures"
echo "   below also count the mapped binary and libraries, so they read higher.)"
echo "Peak resident set since each process started (VmHWM, kernel), now (VmRSS):"
if [ -n "$rss_problem" ]; then
  echo "  not read: ${rss_problem}"
elif ! [ -s "${work}/vmhwm.txt" ]; then
  echo "  not read: the helper pod printed nothing"
fi
while read -r pod hwm rss; do
  printf '  %-38s %8.1f MiB peak, %8.1f MiB now\n' "$pod" "$(awk -v k="$hwm" 'BEGIN { print k / 1024 }')" \
    "$(awk -v k="$rss" 'BEGIN { print k / 1024 }')"
done <"${work}/vmhwm.txt"
echo "------------------------------------------------------------------------------------------------"
echo "Ingestion: POST ${ROUTE}, the servers' stonefly_http_request_duration_seconds"
echo "  batches in the window: ${batches} ($(per_second "$batches")/s), answered 200: ${batches_ok}, other: $((batches - batches_ok))"
mean_text="$(awk -v s="$latency_sum" -v n="$batches" 'BEGIN { if (n > 0) printf "%.1f ms", s / n * 1000; else print "none" }')"
echo "  latency: mean ${mean_text} (exact: the histogram's sum over its count)"
echo "  p50 $(quantile_text "$p50")"
echo "  p95 $(quantile_text "$p95")"
echo "  p99 $(quantile_text "$p99")"
echo "------------------------------------------------------------------------------------------------"
echo "Agent (${agent_pod})"
echo "  observations delivered in the window: ${delivered} ($(per_second "$delivered")/s, stonefly_agent_observations_delivered_total)"
echo "  over the whole run: dropped ${dropped} (stonefly_agent_observations_dropped_total), refused ${refused}, upload failures ${upload_failures}, batches not answered 200: $((run_batches - run_batches_ok))"
echo "  fetches in the window: ${fetches} ($(per_second "$fetches")/s), failed ${fetches_failed}; late reads ${late_reads}, samples skipped ${skipped}"
echo "  sessions seen: ${sessions_seen}; upload buffer peak: ${buffer_peak} observations"
echo "  restarts during the run: none (the agent, $(printf '%s\n' $server_pods | grep -c .) server pod(s) and PostgreSQL kept their pods and restart counts)"
echo "------------------------------------------------------------------------------------------------"
echo "Database"
echo "  size: $(mib "$size_start") to $(mib "$size_end") (+$(mib $((size_end - size_start))), $(awk -v d=$((size_end - size_start)) -v s="$elapsed" 'BEGIN { printf "%.2f MiB a minute", d / 1048576 / s * 60 }'))"
echo "  stored in the window: probe_polls ${polls} ($(per_second "$polls")/s), segment_samples ${samples} ($(per_second "$samples")/s, ${failed_samples} failed)"
echo "  status changes in the window: ${to_down} to down, ${to_unknown} to unknown, ${to_degraded} to degraded"
echo "  channels by status at the start ${counts_start}, at the end ${counts_end}"
echo "Every stream up ${all_up} s after the last was saved"
echo "================================================================================================"

failed=()
[ "$dropped" = 0 ] || failed+=("${dropped} observations dropped")
[ "$refused" = 0 ] || failed+=("${refused} observations refused")
[ "$upload_failures" = 0 ] || failed+=("${upload_failures} upload failures")
[ "$((run_batches - run_batches_ok))" = 0 ] || failed+=("$((run_batches - run_batches_ok)) batches not answered 200")
[ -z "$rss_problem" ] || failed+=("peak resident sets not read: ${rss_problem}")
# The streams themselves. An agent that falls behind need not drop or refuse anything: it reads
# late, skips samples, and its streams turn down or unknown while every counter above stays 0.
# The run measures one agent holding every stream, so each must be up at the window's end and
# none may have turned down or unknown in it.
up_end="$(printf '%s' "$counts_end" | jq -r '.up // empty' 2>/dev/null || true)"
[ "$up_end" = "$STREAMS" ] || failed+=("${up_end:-no} of ${STREAMS} streams up at the window's end")
[ "$to_down" = 0 ] || failed+=("${to_down} change(s) to down in the window")
[ "$to_unknown" = 0 ] || failed+=("${to_unknown} change(s) to unknown in the window")
# Late reads and skipped samples are the agent falling behind before any stream changes. A late
# read is a playlist read that took longer than its round's wait (half a target duration, 2 s
# here), so the round was reported without it; a skipped sample is a segment download not
# started because the rendition's earlier ones were still under way. Healthy runs measured none
# of either: 300 streams for 15 minutes (224,866 fetches) read 0 late and skipped 0 samples, and
# every shorter run read 0 and 0. An agent that cannot keep up reads late and skips on most
# rounds. The bound is 1 in 100 (late reads over the window's playlist reads, skipped samples
# over the samples tried, stored plus skipped): far above the healthy 0 and far below an agent
# falling behind, and above what one pause of the host costs a 15-minute window at 300 streams
# (each session's reads in flight late once, about 4 a stream: 1,200 of some 211,000, 0.6%).
playlist_reads="$(grew "$a_start" "$a_end" stonefly_agent_fetches_total 'kind="playlist"')"
if awk -v n="$late_reads" -v d="$playlist_reads" 'BEGIN { exit !(n * 100 > d) }'; then
  failed+=("${late_reads} late reads, over 1 in 100 of the window's ${playlist_reads} playlist reads")
fi
tried=$((samples + skipped))
if awk -v n="$skipped" -v d="$tried" 'BEGIN { exit !(n * 100 > d) }'; then
  failed+=("${skipped} samples skipped, over 1 in 100 of the ${tried} tried")
fi
if [ "${#failed[@]}" -ne 0 ]; then
  joined="$(printf '%s; ' "${failed[@]}")"
  printf 'E5 FAILED: %s\n' "${joined%; }" >&2
  exit 1
fi
echo "E5 passed: every stream up at the end, none down or unknown in the window, nothing dropped, refused or failed, late reads and skipped samples under 1 in 100."

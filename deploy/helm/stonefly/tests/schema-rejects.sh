#!/usr/bin/env bash
# The values schema must reject bad input before anything reaches the cluster. Each case
# below is a mistake someone could plausibly make; `helm template` must fail on every one.
# Cases marked "template guard" skip the schema, to prove the templates refuse the same
# input on their own when a schema is bypassed or loosened.
set -euo pipefail

chart="$(cd "$(dirname "$0")/.." && pwd)"
kind_values="$chart/../../kind/values.yaml"
failures=0

expect_rejected() {
  local description="$1"; shift
  if helm template stonefly "$chart" "$@" >/dev/null 2>&1; then
    echo "NOT REJECTED: $description" >&2
    failures=$((failures + 1))
  else
    echo "rejected as expected: $description"
  fi
}

expect_accepted() {
  local description="$1"; shift
  if helm template stonefly "$chart" "$@" >/dev/null; then
    echo "accepted as expected: $description"
  else
    echo "WRONGLY REJECTED: $description" >&2
    failures=$((failures + 1))
  fi
}

# Like expect_rejected, but the values schema must be what refuses, so each schema rule is
# proven on its own, apart from any template guard behind it.
expect_schema_rejected() {
  local description="$1" output
  shift
  if output="$(helm template stonefly "$chart" "$@" 2>&1)"; then
    echo "NOT REJECTED: $description" >&2
    failures=$((failures + 1))
  elif printf '%s\n' "$output" | grep -q "values don't meet the specifications of the schema"; then
    echo "rejected by the schema as expected: $description"
  else
    echo "NOT REJECTED BY THE SCHEMA: $description: $output" >&2
    failures=$((failures + 1))
  fi
}

# Like expect_rejected, with the refusal saying what is wrong: its message must match an
# extended regular expression, so a guard that only an unrelated rule happens to back up
# still fails its case when removed.
expect_rejected_saying() {
  local description="$1" pattern="$2" output
  shift 2
  if output="$(helm template stonefly "$chart" "$@" 2>&1)"; then
    echo "NOT REJECTED: $description" >&2
    failures=$((failures + 1))
  elif printf '%s\n' "$output" | grep -Eq -- "$pattern"; then
    echo "rejected as expected: $description"
  else
    echo "REJECTED FOR ANOTHER REASON: $description: $output" >&2
    failures=$((failures + 1))
  fi
}

# Renders with the given arguments and checks whether the output has a line matching an
# extended regular expression: `yes` when it must, `no` when it must not.
expect_rendered() {
  local description="$1" want="$2" pattern="$3" rendered found
  shift 3
  if ! rendered="$(helm template stonefly "$chart" "$@" 2>&1)"; then
    echo "RENDER FAILED: $description: $rendered" >&2
    failures=$((failures + 1))
    return
  fi
  if printf '%s\n' "$rendered" | grep -Eq -- "$pattern"; then found=yes; else found=no; fi
  if [ "$found" = "$want" ]; then
    echo "rendered as expected: $description"
  else
    echo "WRONG RENDER: $description (pattern '$pattern' found: $found)" >&2
    failures=$((failures + 1))
  fi
}

# Renders with the given arguments and counts the lines matching an extended regular
# expression, which must come to exactly `want`.
expect_count() {
  local description="$1" want="$2" pattern="$3" rendered found
  shift 3
  if ! rendered="$(helm template stonefly "$chart" "$@" 2>&1)"; then
    echo "RENDER FAILED: $description: $rendered" >&2
    failures=$((failures + 1))
    return
  fi
  found="$(printf '%s\n' "$rendered" | grep -Ec -- "$pattern" || true)"
  if [ "$found" = "$want" ]; then
    echo "rendered as expected: $description"
  else
    echo "WRONG RENDER: $description (pattern '$pattern' found $found times, want $want)" >&2
    failures=$((failures + 1))
  fi
}

# Renders with the given arguments and counts the container env entries named `name` whose
# value is `value`, which must come to exactly `want`.
expect_env() {
  local description="$1" name="$2" value="$3" want="$4" rendered found
  shift 4
  if ! rendered="$(helm template stonefly "$chart" "$@" 2>&1)"; then
    echo "RENDER FAILED: $description: $rendered" >&2
    failures=$((failures + 1))
    return
  fi
  found="$(printf '%s\n' "$rendered" | grep -A1 -E "^ +- name: ${name}$" \
    | grep -Ec "^ +value: \"${value}\"$" || true)"
  if [ "$found" = "$want" ]; then
    echo "rendered as expected: $description"
  else
    echo "WRONG RENDER: $description (${name}=${value} found $found times, want $want)" >&2
    failures=$((failures + 1))
  fi
}

# One rendered document, the one whose metadata name is $1, from the manifests on stdin.
document_named() {
  awk -v name="$1" '
    function flush() { if (keep) printf "%s", buf; buf = ""; keep = 0 }
    /^---$/ { flush(); next }
    { buf = buf $0 "\n"; if ($0 == "  name: " name) keep = 1 }
    END { flush() }
  '
}

expect_accepted "the defaults"
expect_accepted "the kind values" -f "$kind_values"
expect_rejected "an unknown top-level key" --set unknownKey=1
expect_rejected "a misspelled server key" --set server.replica=3
expect_rejected "zero replicas" --set server.replicas=0
expect_rejected "an unknown environment" --set server.environment=staging
expect_rejected "an unknown auth mode" --set server.auth=none
expect_rejected "a malformed duration" --set server.http.requestTimeout=thirty
expect_rejected "a zero request timeout" --set server.http.requestTimeout=0s
expect_rejected "a zero database wait for migrations" --set migrations.waitForDatabase=0s
expect_rejected "a body limit below 1 KiB" --set server.http.bodyLimitBytes=10
expect_rejected "an extra env var outside the STONEFLY_ namespace" \
  --set 'server.extraEnv[0].name=DATABASE_URL' --set 'server.extraEnv[0].value=x'
expect_rejected "a Gateway route with no parent" --set gateway.enabled=true
expect_rejected "a shutdown grace longer than the pod's termination budget" \
  --set server.shutdownGraceSeconds=40

# --- the secrets key (ADR 0014) --------------------------------------------------------------
# A production server refuses to start without it, so the chart refuses to render that first.
expect_rejected "production without a secrets key Secret" --set server.secretsKey.existingSecret=
expect_rejected "production without a secrets key Secret (template guard)" \
  --skip-schema-validation --set server.secretsKey.existingSecret=
expect_accepted "a local server without a secrets key (auth profiles answer 503)" \
  --set server.environment=local --set server.secretsKey.existingSecret=
expect_rejected "an empty active key entry" --set server.secretsKey.activeKey=
expect_rejected "a key entry name that is not a Secret key" --set server.secretsKey.activeKey=keys/active
expect_rejected "the same retired key twice" --set-json 'server.secretsKey.retiredKeys=["old","old"]'
expect_rejected "the active key listed as retired too" --set-json 'server.secretsKey.retiredKeys=["key"]'
expect_rendered "production mounts the key file and names it" yes \
  '^ +value: "/var/run/secrets/stonefly/key"$'
expect_rendered "the key volume is readable by its owner only (0400)" yes '^ +defaultMode: 256$'
expect_rendered "retired keys become a comma-separated list of files" yes \
  '^ +value: "/var/run/secrets/stonefly/old-1,/var/run/secrets/stonefly/old-2"$' \
  --set-json 'server.secretsKey.retiredKeys=["old-1","old-2"]'
expect_rendered "no key file without a Secret" no 'STONEFLY_SECRETS_KEY_FILE' \
  --set server.environment=local --set server.secretsKey.existingSecret=

# --- the fake origin: kind and CI only ---------------------------------------------------------
expect_rendered "the defaults deploy no fake origin" no 'stonefly-testorigin'
expect_rejected "the fake origin in production" --set testorigin.enabled=true
expect_rejected "the fake origin in production (template guard)" \
  --skip-schema-validation --set testorigin.enabled=true
expect_accepted "the fake origin with a local server" \
  --set testorigin.enabled=true --set server.environment=local --set testorigin.clusterIP=10.96.0.240
# Faults live in the process's memory: a second replica would answer differently.
expect_rejected "a replica count for the fake origin" -f "$kind_values" --set testorigin.replicas=2
expect_rendered "the fake origin runs exactly one replica" yes '^  replicas: 1$' \
  -f "$kind_values" --show-only templates/testorigin.yaml
expect_rendered "the fake origin's control API listens on the pod network" yes \
  '^ +value: "0.0.0.0:8081"$' -f "$kind_values" --show-only templates/testorigin.yaml
expect_rejected "an unknown segment source" -f "$kind_values" --set testorigin.segments=real
expect_rejected "an unknown fake origin key" -f "$kind_values" --set testorigin.port=9000
# Its control API listens on the pod network; only the NetworkPolicy keeps it to test runners.
expect_rejected "the fake origin without NetworkPolicies" -f "$kind_values" --set networkPolicy.enabled=false
expect_rejected "the fake origin without NetworkPolicies (template guard)" \
  -f "$kind_values" --skip-schema-validation --set networkPolicy.enabled=false

# Its streams: the built-in demo stream, unless testorigin.config lists others (E5 serves 300,
# deploy/kind/load.sh). The list reaches the origin as a file from a ConfigMap, which it reads
# only at start, so a new list must restart it.
origin=(-f "$kind_values" --show-only templates/testorigin.yaml)
origin_stream() {
  printf '{"name":"%s","epoch":"2026-01-01T00:00:00.013Z","renditions":[{"name":"720p","bandwidth":2800000,"resolution":"1280x720","codecs":"avc1.64001f,mp4a.40.2"}]}' "$1"
}
origin_config="{\"streams\":[$(origin_stream load-001)]}"
expect_rendered "the fake origin serves its built-in stream without a configuration" no \
  'STONEFLY_TESTORIGIN_CONFIG|kind: ConfigMap|checksum/config' "${origin[@]}"
expect_env "a configuration reaches the fake origin as a file" STONEFLY_TESTORIGIN_CONFIG \
  /etc/stonefly-testorigin/config.json 1 "${origin[@]}" --set-json "testorigin.config=${origin_config}"
expect_count "the configuration is one ConfigMap" 1 '^kind: ConfigMap$' \
  "${origin[@]}" --set-json "testorigin.config=${origin_config}"
# The origin reads JSON, and reads a bandwidth as an integer: 2.8e+06 would be refused.
expect_rendered "the ConfigMap holds the configuration as JSON, bandwidths as integers" yes \
  '^    \{"streams":\[\{.*"name":"load-001",.*"bandwidth":2800000,' \
  "${origin[@]}" --set-json "testorigin.config=${origin_config}"
expect_rendered "the configuration is mounted read-only" yes '^ +readOnly: true$' \
  "${origin[@]}" --set-json "testorigin.config=${origin_config}"
checksum_of() {
  { helm template stonefly "$chart" "${origin[@]}" --set-json "testorigin.config=$1" 2>/dev/null || true; } \
    | sed -nE 's/^ +checksum\/config: ([0-9a-f]{64})$/\1/p'
}
first_checksum="$(checksum_of "$origin_config")"
other_checksum="$(checksum_of "{\"streams\":[$(origin_stream load-002)]}")"
if [ -n "$first_checksum" ] && [ -n "$other_checksum" ] && [ "$first_checksum" != "$other_checksum" ]; then
  echo "rendered as expected: another configuration restarts the fake origin (its checksum moves)"
else
  echo "WRONG RENDER: the pod's checksum/config does not follow the configuration ('${first_checksum}', '${other_checksum}')" >&2
  failures=$((failures + 1))
fi
expect_rendered "the configuration's checksum sits beside the pod's own annotations" yes \
  '^ +team: noc$' "${origin[@]}" --set-json "testorigin.config=${origin_config}" \
  --set testorigin.podAnnotations.team=noc
expect_schema_rejected "a fake origin configuration with no stream" -f "$kind_values" \
  --set-json 'testorigin.config={"streams":[]}'
expect_schema_rejected "a misspelt fake origin configuration key" -f "$kind_values" \
  --set-json "testorigin.config={\"stream\":[$(origin_stream load-001)]}"
expect_schema_rejected "an unknown key beside the fake origin's streams" -f "$kind_values" \
  --set-json "testorigin.config={\"streams\":[$(origin_stream load-001)],\"colour\":\"blue\"}"
expect_schema_rejected "a fake origin stream without renditions" -f "$kind_values" \
  --set-json 'testorigin.config={"streams":[{"name":"load-001"}]}'
expect_schema_rejected "a fake origin configuration that is not an object" -f "$kind_values" \
  --set testorigin.config=streams

# --- NetworkPolicy peers -----------------------------------------------------------------------
# An empty peer list in a NetworkPolicy rule matches every address, inside or outside the
# cluster: every source for ingress, every destination for egress.
expect_rejected "an empty ingressFrom" --set-json 'networkPolicy.ingressFrom=[]'
expect_rejected "an empty ingressFrom (template guard)" \
  --skip-schema-validation --set-json 'networkPolicy.ingressFrom=[]'
expect_rejected "an empty metricsFrom" --set-json 'networkPolicy.metricsFrom=[]'
expect_rejected "an empty peer object" --set-json 'networkPolicy.ingressFrom=[{}]'
expect_rejected "an empty dnsTo" --set-json 'networkPolicy.dnsTo=[]'
expect_rejected "an empty databaseTo" --set-json 'networkPolicy.databaseTo=[]'
expect_rejected "an empty databaseTo (template guard)" \
  --skip-schema-validation --set-json 'networkPolicy.databaseTo=[]'
expect_rejected "database port 0" --set networkPolicy.databasePort=0
expect_rejected "an empty fake origin mediaFrom" \
  -f "$kind_values" --set-json 'networkPolicy.testorigin.mediaFrom=[]'
expect_rejected "an empty fake origin controlFrom" \
  -f "$kind_values" --set-json 'networkPolicy.testorigin.controlFrom=[]'
expect_rejected "an empty fake origin controlFrom (template guard)" \
  -f "$kind_values" --skip-schema-validation --set-json 'networkPolicy.testorigin.controlFrom=[]'
expect_accepted "a peer narrowed to one namespace" \
  --set-json 'networkPolicy.ingressFrom=[{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"gw"}}}]'
expect_rendered "the server's egress is limited" yes '^  policyTypes: \["Ingress", "Egress"\]$' \
  --show-only templates/networkpolicy.yaml

# --- the engine (stonefly-server engine) -------------------------------------------------------
# Two replicas side by side with no leader: every loop claims its work with a lock.
engine=(--show-only templates/engine.yaml)
expect_rendered "the engine runs stonefly-server engine" yes '^ +args: \["engine"\]$' "${engine[@]}"
expect_rendered "the engine runs two replicas by default" yes '^  replicas: 2$' "${engine[@]}"
expect_rendered "the engine serves its operations port" yes '^ +containerPort: 9090$' "${engine[@]}"
expect_count "the engine listens on no other port" 1 '^ +containerPort: ' "${engine[@]}"
expect_count "the engine is probed on its operations port like the server" 3 '^ +port: ops$' "${engine[@]}"
expect_rendered "the engine reads the database Secret" yes '^ +name: stonefly-database$' "${engine[@]}"
expect_env "the engine has its own pool" STONEFLY_DB_MAX_CONNECTIONS 9 1 \
  --set engine.database.maxConnections=9 "${engine[@]}"
# The engine never opens a credential, so the key is not readable there.
expect_rendered "the engine does not mount the secrets key" no 'secrets-key|STONEFLY_SECRETS' "${engine[@]}"
# A Helm hook would race the migration job; a plain Deployment starts after it.
expect_rendered "the engine is no Helm hook, so it starts after the migration job" no 'helm.sh/hook' \
  "${engine[@]}"
expect_rendered "the engine's operations port has a Service for metrics scrapers" yes \
  '^  name: stonefly-engine-ops$' "${engine[@]}"
expect_schema_rejected "zero engine replicas" --set engine.replicas=0
expect_schema_rejected "a misspelled engine key" --set engine.replica=3
expect_schema_rejected "an engine pool of no connections" --set engine.database.maxConnections=0
expect_rejected_saying "an engine shutdown grace longer than its termination budget" \
  'engine.shutdownGraceSeconds must be less' --set engine.shutdownGraceSeconds=40
expect_schema_rejected "an extra engine env var outside the STONEFLY_ namespace" \
  --set 'engine.extraEnv[0].name=DATABASE_URL' --set 'engine.extraEnv[0].value=x'

# --- ingestion's share of the API's pool (ADR 0015) ---------------------------------------------
# The API refuses to start unless ingestion leaves 2 connections of the pool and a batch runs
# within ingestion's connections; the chart refuses to render that first.
server=(--show-only templates/server.yaml)
expect_env "ingestion's connections reach the API" STONEFLY_INGEST_CONNECTIONS 5 1 \
  --set server.ingest.connections=5 --set server.ingest.batchConcurrency=3 "${server[@]}"
expect_env "a batch's concurrency reaches the API" STONEFLY_INGEST_BATCH_CONCURRENCY 3 1 \
  --set server.ingest.connections=5 --set server.ingest.batchConcurrency=3 "${server[@]}"
# The schema cannot compare two values, so the templates refuse these with the schema on.
expect_rejected_saying "a pool that leaves ingestion's 6 connections no reserve of 2" \
  'must leave at least 2 of server.database.maxConnections' --set server.database.maxConnections=7
expect_accepted "a smaller pool with ingestion's share lowered to match" \
  --set server.database.maxConnections=4 --set server.ingest.connections=2 \
  --set server.ingest.batchConcurrency=2
expect_rejected_saying "a batch concurrency above ingestion's connections" \
  'batchConcurrency \(7\) must be at most' --set server.ingest.batchConcurrency=7
expect_schema_rejected "a pool too small for any ingestion" --set server.database.maxConnections=2 \
  --set server.ingest.connections=1 --set server.ingest.batchConcurrency=1
expect_schema_rejected "no ingestion connections" --set server.ingest.connections=0
expect_schema_rejected "no batch concurrency" --set server.ingest.batchConcurrency=0
expect_schema_rejected "a misspelled ingest key" --set server.ingest.connection=6

# --- the agent listener (/agent/v1, port 8081) ---------------------------------------------------
# Assignments carry opened credentials: its own Service, never on the Gateway, and only agent
# pods of the release's namespace admitted.
expect_env "the API listens for agents on 8081" STONEFLY_AGENT_LISTEN 0.0.0.0:8081 1 "${server[@]}"
expect_rendered "the agent listener has a Service of its own" yes '^  name: stonefly-server-agent$' \
  "${server[@]}"
expect_count "only the agent Service exposes 8081" 1 '^ +port: 8081$' "${server[@]}"
expect_rendered "no HTTPRoute sends anything to the agent listener" no 'stonefly-server-agent|8081' \
  -f "$kind_values" --show-only templates/httproute.yaml
expect_schema_rejected "an empty agentFrom" --set-json 'networkPolicy.agentFrom=[]'
expect_rejected_saying "an empty agentFrom (template guard)" 'networkPolicy.agentFrom must list' \
  --skip-schema-validation --set-json 'networkPolicy.agentFrom=[]'
agent_rule="$(helm template stonefly "$chart" --show-only templates/networkpolicy.yaml \
  | document_named stonefly-server | grep -A6 -E '^        - port: agent$' || true)"
if printf '%s\n' "$agent_rule" | grep -Eq '^              app.kubernetes.io/component: agent$' \
  && ! printf '%s\n' "$agent_rule" | grep -q 'namespaceSelector'; then
  echo "rendered as expected: the agent port admits only agent pods of the release's namespace"
else
  echo "WRONG RENDER: the agent port's peers are not the release namespace's agent pods: ${agent_rule}" >&2
  failures=$((failures + 1))
fi

# One liveness timeout for the API (which holds polls for it less 5 s) and the engine (which
# declares agents dead after it): two different values would let a held poll outlast it.
expect_env "the API and the engine read the same liveness timeout" \
  STONEFLY_AGENT_LIVENESS_TIMEOUT 20s 2 --set server.agents.livenessTimeout=20s
expect_count "no other workload is told a liveness timeout" 2 \
  '^ +- name: STONEFLY_AGENT_LIVENESS_TIMEOUT$' -f "$kind_values"
expect_schema_rejected "a liveness timeout of 5 s, which leaves a held poll no time" \
  --set server.agents.livenessTimeout=5s
expect_rejected_saying "a liveness timeout of 5 s (template guard)" 'must be above 5s' \
  --skip-schema-validation --set server.agents.livenessTimeout=5s
expect_schema_rejected "a liveness timeout not in whole seconds" --set server.agents.livenessTimeout=1m
expect_rejected_saying "a liveness timeout not in whole seconds (template guard)" 'whole seconds' \
  --skip-schema-validation --set server.agents.livenessTimeout=15000ms
expect_accepted "a liveness timeout of 6 s" --set server.agents.livenessTimeout=6s
expect_schema_rejected "a misspelled agents key" --set server.agents.liveness=15s

# --- the engine's NetworkPolicy -----------------------------------------------------------------
# The operations port only, and the server's egress: DNS and PostgreSQL, nothing else.
policies="$(helm template stonefly "$chart" -f "$kind_values" --show-only templates/networkpolicy.yaml)"
engine_policy="$(printf '%s\n' "$policies" | document_named stonefly-engine)"
server_egress="$(printf '%s\n' "$policies" | document_named stonefly-server | sed -n '/^  egress:$/,$p')"
engine_egress="$(printf '%s\n' "$engine_policy" | sed -n '/^  egress:$/,$p')"
if [ -n "$engine_egress" ] && [ "$engine_egress" = "$server_egress" ] \
  && printf '%s\n' "$engine_policy" | grep -q '^  policyTypes: \["Ingress", "Egress"\]$'; then
  echo "rendered as expected: the engine's egress is the server's (DNS and PostgreSQL)"
else
  echo "WRONG RENDER: the engine's egress differs from the server's: ${engine_egress:-none}" >&2
  failures=$((failures + 1))
fi
engine_ports="$(printf '%s\n' "$engine_policy" | sed -n '/^  ingress:$/,/^  egress:$/p' \
  | grep -E '^        - port: ' || true)"
if [ "$engine_ports" = "        - port: ops" ]; then
  echo "rendered as expected: the engine admits connections on its operations port only"
else
  echo "WRONG RENDER: the engine admits connections on: ${engine_ports:-nothing}" >&2
  failures=$((failures + 1))
fi

# --- the probe agent (stonefly-agent) -----------------------------------------------------------
# Probes the streams the control plane assigns it, which it reaches only through the server's
# agent Service; its token comes from a Secret as a file, and it never sees the database.
agent=(--show-only templates/agent.yaml)
expect_rendered "the agent runs stonefly-agent's image" yes '^ +image: ghcr.io/rahulbalajee/stonefly-agent:' \
  "${agent[@]}"
expect_rendered "the agent runs two replicas by default" yes '^  replicas: 2$' "${agent[@]}"
expect_rendered "the kind values run two agents, which E4 needs" yes '^  replicas: 2$' \
  -f "$kind_values" "${agent[@]}"
expect_accepted "no agents at all (0 replicas)" --set agent.replicas=0
expect_schema_rejected "a negative agent replica count" --set agent.replicas=-1
# One token fields at most 16 live agents (ADR 0013), and a rollout surges one pod beside the
# replicas, which registers before an old one stops: 16 replicas would leave the surge pod
# refused (too_many_agents), never Ready, and the rollout stuck. The template guard takes the
# surge from the value it renders, so a changed surge fails the 15 case until the schema's
# maximum follows it.
expect_accepted "15 agents, the token's 16 less the rollout's surge pod" --set agent.replicas=15
expect_schema_rejected "16 agents, whose rollout's surge pod the token would refuse" --set agent.replicas=16
expect_rejected_saying "16 agents (template guard)" 'agent.replicas must be at most 15' \
  --skip-schema-validation --set agent.replicas=16
expect_rendered "the agents' rollout surges one pod, which the cap above allows for" yes \
  '^      maxSurge: 1$' "${agent[@]}"
expect_schema_rejected "a misspelled agent key" --set agent.replica=3
expect_env "the agent reaches the control plane through the agent Service" \
  STONEFLY_AGENT_CONTROL_PLANE_URL 'http://stonefly-server-agent:8081' 1 "${agent[@]}"
expect_env "the agent reads its token from the mounted file" \
  STONEFLY_AGENT_TOKEN_FILE /var/run/secrets/stonefly-agent/token 1 "${agent[@]}"
expect_rendered "the agent token comes from its Secret" yes '^ +secretName: stonefly-agent-token$' \
  "${agent[@]}"
expect_rendered "the token Secret's entry is mounted by name" yes '^ +- key: token$' "${agent[@]}"
expect_rendered "the token file is readable by its owner only (0400)" yes '^ +defaultMode: 256$' \
  "${agent[@]}"
expect_rendered "the token is mounted read-only" yes '^ +readOnly: true$' "${agent[@]}"
expect_rendered "the agent gets no token in its environment" no 'name: STONEFLY_AGENT_TOKEN$' \
  "${agent[@]}"
expect_schema_rejected "no agent token Secret" --set agent.token.existingSecret=
expect_rejected_saying "no agent token Secret (template guard)" 'agent.token.existingSecret is required' \
  --skip-schema-validation --set agent.token.existingSecret=
expect_schema_rejected "a token entry name that is not a Secret key" --set agent.token.key=agent/token
# The agent reaches the control plane only through its API: no database, no secrets key.
expect_rendered "the agent gets no database URL" no 'DATABASE_URL|stonefly-database' \
  -f "$kind_values" "${agent[@]}"
expect_rendered "the agent never sees the secrets key" no 'secrets-key|STONEFLY_SECRETS' \
  -f "$kind_values" "${agent[@]}"
expect_env "the agent serves its operations port" STONEFLY_AGENT_OPS_LISTEN 0.0.0.0:9090 1 "${agent[@]}"
expect_count "the agent listens on its operations port only" 1 '^ +containerPort: ' "${agent[@]}"
expect_count "the agent is probed on its operations port" 3 '^ +port: ops$' "${agent[@]}"
expect_rendered "the agent's operations port has a Service for metrics scrapers" yes \
  '^  name: stonefly-agent-ops$' "${agent[@]}"
expect_rendered "the agent pods carry the label the agent port admits" yes \
  '^        app.kubernetes.io/component: agent$' "${agent[@]}"
expect_env "the agent's shutdown grace reaches it" STONEFLY_AGENT_SHUTDOWN_GRACE 7s 1 \
  --set agent.shutdownGraceSeconds=7 "${agent[@]}"
expect_rejected_saying "an agent shutdown grace as long as its termination budget" \
  'agent.shutdownGraceSeconds must be less' --set agent.shutdownGraceSeconds=20
expect_schema_rejected "an extra agent env var outside the STONEFLY_ namespace" \
  --set 'agent.extraEnv[0].name=HTTPS_PROXY' --set 'agent.extraEnv[0].value=x'
# agent.extraEnv may not set what the chart sets (the name would be set twice, and which value
# wins depends on how the release is applied: Helm 4's server-side apply refuses the duplicate,
# a client-side apply or Argo CD may keep extraEnv's), nor what widens the agents' reach or
# exposes their token: the token itself (it would sit in the release, the Deployment and
# `kubectl describe`), a fetch allowance or deny list without the chart's checks. The template
# takes the names it refuses from the environment it renders; the schema lists them, so every
# name the agent Deployment renders is tried against both.
agent_env_names="$(helm template stonefly "$chart" -f "$kind_values" "${agent[@]}" \
  | sed -nE 's/^ +- name: (STONEFLY_[A-Z0-9_]+)$/\1/p' | sort -u)"
if [ "$(printf '%s\n' "$agent_env_names" | grep -c .)" -ge 8 ]; then
  echo "rendered as expected: the agent Deployment sets $(printf '%s\n' "$agent_env_names" | grep -c .) variables of its own"
else
  echo "WRONG RENDER: the agent Deployment sets only: ${agent_env_names}" >&2
  failures=$((failures + 1))
fi
for name in $agent_env_names STONEFLY_AGENT_TOKEN; do
  expect_schema_rejected "agent.extraEnv setting ${name}" -f "$kind_values" \
    --set "agent.extraEnv[0].name=${name}" --set 'agent.extraEnv[0].value=x'
  expect_rejected_saying "agent.extraEnv setting ${name} (template guard)" \
    "agent.extraEnv must not set ${name}:" -f "$kind_values" --skip-schema-validation \
    --set "agent.extraEnv[0].name=${name}" --set 'agent.extraEnv[0].value=x'
done
expect_rejected_saying "agent.extraEnv setting a fetch allowance with no fake origin (template guard)" \
  'agent.extraEnv must not set STONEFLY_AGENT_FETCH_ALLOW_CIDR:' --skip-schema-validation \
  --set 'agent.extraEnv[0].name=STONEFLY_AGENT_FETCH_ALLOW_CIDR' --set 'agent.extraEnv[0].value=10.0.0.0/8'
expect_rejected_saying "agent.extraEnv setting a deny list where the chart renders none (template guard)" \
  'agent.extraEnv must not set STONEFLY_AGENT_FETCH_DENY_CIDR:' --skip-schema-validation \
  --set agent.fetch.allowNat64=true \
  --set 'agent.extraEnv[0].name=STONEFLY_AGENT_FETCH_DENY_CIDR' --set 'agent.extraEnv[0].value=2600::/16'
expect_rejected_saying "agent.extraEnv setting the token after a harmless entry (template guard)" \
  'agent.extraEnv must not set STONEFLY_AGENT_TOKEN:' --skip-schema-validation \
  --set 'agent.extraEnv[0].name=STONEFLY_AGENT_NAME' --set 'agent.extraEnv[0].value=probe' \
  --set 'agent.extraEnv[1].name=STONEFLY_AGENT_TOKEN' --set 'agent.extraEnv[1].value=x'
expect_env "agent.extraEnv tunes the agent" STONEFLY_AGENT_MAX_RENDITIONS 96 1 "${agent[@]}" \
  --set 'agent.extraEnv[0].name=STONEFLY_AGENT_MAX_RENDITIONS' --set-string 'agent.extraEnv[0].value=96'
# A network-specific NAT64 prefix narrows the fetch policy (addresses under it are judged by
# the IPv4 address they embed), so it stays a setting of its own.
expect_accepted "agent.extraEnv naming a network-specific NAT64 prefix" \
  --set 'agent.extraEnv[0].name=STONEFLY_AGENT_FETCH_NAT64_PREFIX' \
  --set 'agent.extraEnv[0].value=2600:1f18:6464::/96'
# The agents' NetworkPolicy keeps them from the database and the metadata address should the
# fetch policy fail, so a production release has its NetworkPolicies.
expect_schema_rejected "production without NetworkPolicies" --set networkPolicy.enabled=false
expect_rejected_saying "production without NetworkPolicies (template guard)" \
  'networkPolicy.enabled must be true when server.environment is production' \
  --skip-schema-validation --set networkPolicy.enabled=false
expect_accepted "a local server without NetworkPolicies" \
  --set server.environment=local --set networkPolicy.enabled=false
# The hardening every workload has: non-root, read-only root filesystem, no capabilities.
expect_count "the agent runs as non-root" 2 '^ +runAsNonRoot: true$' "${agent[@]}"
expect_rendered "the agent's root filesystem is read-only" yes '^ +readOnlyRootFilesystem: true$' \
  "${agent[@]}"
expect_rendered "the agent drops every capability" yes '^ +drop: \["ALL"\]$' "${agent[@]}"
expect_rendered "the agent cannot escalate its privileges" yes '^ +allowPrivilegeEscalation: false$' \
  "${agent[@]}"
expect_rendered "the agent mounts no Kubernetes API token" yes '^ +automountServiceAccountToken: false$' \
  "${agent[@]}"

# --- the agent's fetch allowance: the fake origin's own address, never a range ------------------
# The agent's fetch policy refuses private addresses (ADR 0016). On kind it admits exactly the
# fake origin's Service address, pinned so it is known before the Service exists; production
# admits nothing.
expect_rendered "the defaults give the agent no fetch allowance" no 'STONEFLY_AGENT_FETCH_ALLOW_CIDR' \
  "${agent[@]}"
expect_env "kind admits exactly the fake origin's address" STONEFLY_AGENT_FETCH_ALLOW_CIDR \
  10.96.0.240/32 1 -f "$kind_values" "${agent[@]}"
expect_rendered "the fake origin's Service listens on the pinned address" yes '^  clusterIP: 10.96.0.240$' \
  -f "$kind_values" --show-only templates/testorigin.yaml
expect_schema_rejected "the fake origin without its address" -f "$kind_values" --set testorigin.clusterIP=
expect_rejected_saying "the fake origin without its address (template guard)" \
  'testorigin.clusterIP must be' -f "$kind_values" --skip-schema-validation --set testorigin.clusterIP=
expect_schema_rejected "the fake origin's address given as a range" -f "$kind_values" \
  --set testorigin.clusterIP=10.96.0.0/16
expect_rejected_saying "the fake origin's address given as a range (template guard)" \
  'testorigin.clusterIP must be' -f "$kind_values" --skip-schema-validation \
  --set testorigin.clusterIP=10.96.0.0/16
expect_schema_rejected "a fake origin address that is no IPv4 address" -f "$kind_values" \
  --set testorigin.clusterIP=10.96.0.256
expect_schema_rejected "a fake origin address given as a range while it is off" \
  --set testorigin.clusterIP=10.96.0.0/16

# --- the agent's NetworkPolicy ------------------------------------------------------------------
# Ingress: its operations port. Egress: DNS, the server's agent port, the fake origin's media
# port on kind, and the internet minus private and special ranges: never the database, the
# cluster's other pods or the cloud metadata address.
agent_policy="$(helm template stonefly "$chart" -f "$kind_values" --show-only templates/networkpolicy.yaml \
  | document_named stonefly-agent)"
default_agent_policy="$(helm template stonefly "$chart" --show-only templates/networkpolicy.yaml \
  | document_named stonefly-agent)"
agent_ingress="$(printf '%s\n' "$agent_policy" | sed -n '/^  ingress:$/,/^  egress:$/p')"
agent_egress="$(printf '%s\n' "$agent_policy" | sed -n '/^  egress:$/,$p')"
policy_case() {
  local description="$1" ok="$2" detail="$3"
  if [ "$ok" = yes ]; then
    echo "rendered as expected: $description"
  else
    echo "WRONG RENDER: $description: $detail" >&2
    failures=$((failures + 1))
  fi
}
has() { if printf '%s\n' "$1" | grep -Eq -- "$2"; then echo yes; else echo no; fi; }
lacks() { if printf '%s\n' "$1" | grep -Eq -- "$2"; then echo no; else echo yes; fi; }
policy_case "the agent has a NetworkPolicy limiting ingress and egress" \
  "$(has "$agent_policy" '^  policyTypes: \["Ingress", "Egress"\]$')" "${agent_policy:-none}"
policy_case "the agent admits connections on its operations port only" \
  "$( [ "$(printf '%s\n' "$agent_ingress" | grep -E '^        - port: ' || true)" = "        - port: ops" ] \
    && echo yes || echo no)" "$agent_ingress"
policy_case "the agent reaches the server on its agent port" \
  "$(has "$(printf '%s\n' "$agent_egress" | grep -B2 -A8 -E '^        - port: 8081$')" \
    '^              app.kubernetes.io/component: server$')" "$agent_egress"
policy_case "the agent reaches the fake origin's media port on kind" \
  "$(has "$(printf '%s\n' "$agent_egress" | grep -B2 -A8 -E '^        - port: 8080$')" \
    '^              app.kubernetes.io/component: testorigin$')" "$agent_egress"
policy_case "the agent's egress names no fake origin without one" \
  "$(lacks "$default_agent_policy" 'testorigin|port: 8080$')" "$default_agent_policy"
policy_case "the agent's egress opens no namespace or pod beyond those" \
  "$( [ "$(printf '%s\n' "$agent_egress" | grep -Ec 'podSelector:' || true)" = 3 ] \
    && [ "$(printf '%s\n' "$agent_egress" | grep -c 'namespaceSelector: {}' || true)" = 0 ] \
    && echo yes || echo no)" "$agent_egress"
policy_case "the agent reaches the database port nowhere" \
  "$(lacks "$agent_egress" '^        - port: 5432$')" "$agent_egress"
policy_case "the agent's internet is every IPv4 address but the ranges below" \
  "$(has "$agent_egress" '^            cidr: 0\.0\.0\.0/0$')" "$agent_egress"
policy_case "the agent's internet is IPv6 global unicast only (no ULA, link-local or loopback)" \
  "$(has "$agent_egress" '^            cidr: 2000::/3$')" "$agent_egress"
for range in 0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 \
  192.0.0.0/24 192.0.2.0/24 192.88.99.0/24 192.168.0.0/16 198.18.0.0/15 198.51.100.0/24 \
  203.0.113.0/24 224.0.0.0/4 240.0.0.0/4 2001::/23 2001:db8::/32 2002::/16 3fff::/20; do
  pattern="^              - ${range//./\\.}$"
  policy_case "the agent's internet excludes ${range}" "$(has "$agent_egress" "$pattern")" "$agent_egress"
done
policy_case "the agent's internet rule is the only ipBlock" \
  "$( [ "$(printf '%s\n' "$agent_egress" | grep -c 'ipBlock:' || true)" = 2 ] && echo yes || echo no)" \
  "$agent_egress"
# Empty when the render fails, so the cases that use it fail one by one instead of ending the script.
agent_policy_with() {
  { helm template stonefly "$chart" --show-only templates/networkpolicy.yaml "$@" 2>/dev/null || true; } \
    | document_named stonefly-agent
}
# The egress rule of policy `$1` holding the text `$2`, from its `- ` line to the next rule's.
rule_with() {
  printf '%s\n' "$1" | sed -n '/^  egress:$/,$p' | awk -v want="$2" '
    function flush() { if (index(rule, want)) printf "%s", rule; rule = "" }
    /^    - / { flush() }
    /^  egress:$/ { next }
    { rule = rule $0 "\n" }
    END { flush() }'
}
# Its ports, from the rule's first line to its `to:`.
ports_of() { printf '%s\n' "$1" | sed -n '/^    - ports:$/,/^      to:$/p'; }
tcp_only="$(printf '    - ports:\n        - protocol: TCP\n      to:')"
internet_rule="$(rule_with "$agent_policy" 'cidr: 0.0.0.0/0')"
# Stream URLs are HTTP and HTTPS over TCP, on any port they name. Without a protocol the rule
# would let UDP and SCTP out too: DNS to a public resolver, bypassing the cluster's.
policy_case "the agents' internet rule admits TCP only, on any port" \
  "$( [ "$(ports_of "$internet_rule")" = "$tcp_only" ] && echo yes || echo no)" "${internet_rule:-none}"
policy_case "the agents' internet rule holds both families" \
  "$(has "$internet_rule" '^            cidr: 2000::/3$')" "${internet_rule:-none}"
nat64_rule="$(rule_with "$(agent_policy_with --set agent.fetch.allowNat64=true)" 'cidr: 64:ff9b::/96')"
policy_case "NAT64, when admitted, is in the same TCP-only rule" \
  "$( [ "$(ports_of "$nat64_rule")" = "$tcp_only" ] \
    && printf '%s\n' "$nat64_rule" | grep -q '^            cidr: 0\.0\.0\.0/0$' && echo yes || echo no)" \
  "${nat64_rule:-none}"
dns_rule="$(rule_with "$agent_policy" 'port: 53')"
policy_case "DNS keeps its own rule: port 53 over UDP and TCP, to dnsTo only" \
  "$( [ "$(ports_of "$dns_rule")" = "$(printf '    - ports:\n        - port: 53\n          protocol: UDP\n        - port: 53\n          protocol: TCP\n      to:')" ] \
    && printf '%s\n' "$dns_rule" | grep -q '^              k8s-app: kube-dns$' \
    && ! printf '%s\n' "$dns_rule" | grep -q 'ipBlock' && echo yes || echo no)" "${dns_rule:-none}"

# --- the agents' fetch deny list and NAT64 (agent.fetch) ---------------------------------------
# On an IPv6 cluster the pods, nodes, Services, load balancers and RDS have global unicast
# addresses, inside the agents' 2000::/3: agent.fetch.denyCIDRs names them, and every entry
# reaches both layers, the fetch policy (STONEFLY_AGENT_FETCH_DENY_CIDR, ADR 0016) and the
# except list of its own family's block in the agents' NetworkPolicy. NAT64 (64:ff9b::/96) is
# refused by both layers unless agent.fetch.allowNat64 admits it, and then both judge it by the
# IPv4 address it embeds: the NetworkPolicy refuses the NAT64 form of every IPv4 range the
# agents never reach, deny entries included.
# The except list of the agents' ipBlock whose cidr is `$2`, one entry a line, from policy `$1`.
except_of() {
  printf '%s\n' "$1" | awk -v cidr="$2" '
    $1 == "cidr:" { inside = ($2 == cidr); next }
    $1 == "-" && $2 == "ipBlock:" { inside = 0 }
    inside && $1 == "-" && $2 ~ /^[0-9a-f.:]+\/[0-9]+$/ { print $2 }'
}
in_list() { if printf '%s\n' "$1" | grep -qxF -- "$2"; then echo yes; else echo no; fi; }
not_in_list() { if printf '%s\n' "$1" | grep -qxF -- "$2"; then echo no; else echo yes; fi; }
deny_both='["2600:1f18:aaaa::/56","52.0.0.0/16"]'
expect_env "the defaults refuse NAT64 in the fetch policy, as the NetworkPolicy does" \
  STONEFLY_AGENT_FETCH_DENY_CIDR '64:ff9b::/96' 1 "${agent[@]}"
expect_env "the deny list reaches the fetch policy, NAT64 still refused" STONEFLY_AGENT_FETCH_DENY_CIDR \
  '2600:1f18:aaaa::/56,52.0.0.0/16,64:ff9b::/96' 1 "${agent[@]}" --set-json "agent.fetch.denyCIDRs=${deny_both}"
expect_rendered "with NAT64 admitted and no deny entry, the fetch policy gets no deny list" no \
  'STONEFLY_AGENT_FETCH_DENY_CIDR' "${agent[@]}" --set agent.fetch.allowNat64=true
expect_env "with NAT64 admitted, the fetch policy denies the deny list alone" STONEFLY_AGENT_FETCH_DENY_CIDR \
  '2600:1f18:aaaa::/56,52.0.0.0/16' 1 "${agent[@]}" --set-json "agent.fetch.denyCIDRs=${deny_both}" \
  --set agent.fetch.allowNat64=true
denied_policy="$(agent_policy_with --set-json "agent.fetch.denyCIDRs=${deny_both}")"
policy_case "an IPv4 deny entry joins the IPv4 block's except list" \
  "$(in_list "$(except_of "$denied_policy" 0.0.0.0/0)" 52.0.0.0/16)" "$denied_policy"
policy_case "an IPv6 deny entry joins the IPv6 block's except list" \
  "$(in_list "$(except_of "$denied_policy" 2000::/3)" 2600:1f18:aaaa::/56)" "$denied_policy"
policy_case "an IPv6 deny entry stays out of the IPv4 block, which could not hold it" \
  "$(not_in_list "$(except_of "$denied_policy" 0.0.0.0/0)" 2600:1f18:aaaa::/56)" "$denied_policy"
policy_case "an IPv4 deny entry stays out of the IPv6 block, which could not hold it" \
  "$(not_in_list "$(except_of "$denied_policy" 2000::/3)" 52.0.0.0/16)" "$denied_policy"
policy_case "the deny list keeps every fixed exception of both blocks" \
  "$( [ "$(except_of "$denied_policy" 0.0.0.0/0 | grep -c .)" = 16 ] \
    && [ "$(except_of "$denied_policy" 2000::/3 | grep -c .)" = 5 ] && echo yes || echo no)" "$denied_policy"
policy_case "the defaults admit no NAT64 address" \
  "$(lacks "$default_agent_policy" '64:ff9b')" "$default_agent_policy"
nat64_policy="$(agent_policy_with --set agent.fetch.allowNat64=true --set-json "agent.fetch.denyCIDRs=${deny_both}")"
nat64_except="$(except_of "$nat64_policy" 64:ff9b::/96)"
policy_case "agent.fetch.allowNat64 admits the well-known NAT64 prefix" \
  "$(has "$nat64_policy" '^            cidr: 64:ff9b::/96$')" "$nat64_policy"
# Each refused IPv4 range in its NAT64 form, the IPv4 address in the last 32 bits (RFC 6052).
for mapped in 64:ff9b::/104 64:ff9b::a00:0/104 64:ff9b::6440:0/106 64:ff9b::7f00:0/104 \
  64:ff9b::a9fe:0/112 64:ff9b::ac10:0/108 64:ff9b::c0a8:0/112 64:ff9b::c000:0/120 \
  64:ff9b::c000:200/120 64:ff9b::c058:6300/120 64:ff9b::c612:0/111 64:ff9b::c633:6400/120 \
  64:ff9b::cb00:7100/120 64:ff9b::e000:0/100 64:ff9b::f000:0/100 64:ff9b::3400:0/112; do
  policy_case "NAT64 excludes ${mapped}" "$(in_list "$nat64_except" "$mapped")" "$nat64_policy"
done
policy_case "NAT64 excludes the refused IPv4 ranges and the IPv4 deny entry, nothing else" \
  "$( [ "$(printf '%s\n' "$nat64_except" | grep -c .)" = 16 ] && echo yes || echo no)" "$nat64_policy"
expect_accepted "deny entries of both families with NAT64 admitted" \
  --set-json "agent.fetch.denyCIDRs=${deny_both}" --set agent.fetch.allowNat64=true
expect_accepted "a deny entry of one IPv6 address" \
  --set-json 'agent.fetch.denyCIDRs=["2600:1f18:aaaa:bbbb:cccc:dddd:eeee:ffff/128"]'
expect_schema_rejected "a deny entry that is no CIDR" --set-json 'agent.fetch.denyCIDRs=["52.0.0.1"]'
expect_schema_rejected "an IPv4 deny entry of /0, every address" \
  --set-json 'agent.fetch.denyCIDRs=["0.0.0.0/0"]'
expect_schema_rejected "an IPv4 deny entry longer than /32" --set-json 'agent.fetch.denyCIDRs=["52.0.0.0/33"]'
expect_schema_rejected "an IPv4 deny entry with a leading zero" \
  --set-json 'agent.fetch.denyCIDRs=["52.01.0.0/16"]'
expect_schema_rejected "an IPv6 deny entry outside global unicast, which the agents never reach" \
  --set-json 'agent.fetch.denyCIDRs=["fd00:ec2::/32"]'
expect_schema_rejected "an IPv6 deny entry as wide as global unicast" \
  --set-json 'agent.fetch.denyCIDRs=["2000::/3"]'
expect_schema_rejected "an IPv6 deny entry with two ::" --set-json 'agent.fetch.denyCIDRs=["2600:1f18::1::/64"]'
expect_schema_rejected "an IPv6 deny entry with nine groups" \
  --set-json 'agent.fetch.denyCIDRs=["2600:1:2:3:4:5:6:7:8/128"]'
expect_schema_rejected "an IPv6 deny entry in upper case" --set-json 'agent.fetch.denyCIDRs=["2600:1F18::/32"]'
expect_schema_rejected "the same deny entry twice" \
  --set-json 'agent.fetch.denyCIDRs=["52.0.0.0/16","52.0.0.0/16"]'
expect_schema_rejected "a deny list that is not a list" --set agent.fetch.denyCIDRs=52.0.0.0/16
expect_schema_rejected "allowNat64 that is not a boolean" --set-string agent.fetch.allowNat64=yes
expect_schema_rejected "a misspelt fetch key" --set-json 'agent.fetch.denyCidrs=["52.0.0.0/16"]'
expect_rejected_saying "a deny entry that is no CIDR (template guard)" \
  'agent.fetch.denyCIDRs: "52.0.0.1" is not' --skip-schema-validation \
  --set-json 'agent.fetch.denyCIDRs=["52.0.0.1"]'
expect_rejected_saying "an IPv4 deny entry of /0 (template guard)" \
  'agent.fetch.denyCIDRs: "0.0.0.0/0" is not' --skip-schema-validation \
  --set-json 'agent.fetch.denyCIDRs=["0.0.0.0/0"]'
expect_rejected_saying "an IPv6 deny entry outside global unicast (template guard)" \
  'agent.fetch.denyCIDRs: "fd00:ec2::/32" is not' --skip-schema-validation \
  --set-json 'agent.fetch.denyCIDRs=["fd00:ec2::/32"]'
expect_rejected_saying "an IPv6 deny entry as wide as global unicast (template guard)" \
  'agent.fetch.denyCIDRs: "2000::/3" is not' --skip-schema-validation \
  --set-json 'agent.fetch.denyCIDRs=["2000::/3"]'
# Deny wins over allow in the fetch policy, so an entry over the fake origin's address would
# refuse the one address kind admits. The schema cannot compare two values.
expect_rejected_saying "a deny entry over the fake origin's address" 'covers the fake origin' \
  -f "$kind_values" --set-json 'agent.fetch.denyCIDRs=["10.96.0.0/16"]'
expect_rejected_saying "a deny entry of exactly the fake origin's address" 'covers the fake origin' \
  -f "$kind_values" --set-json 'agent.fetch.denyCIDRs=["10.96.0.240/32"]'
expect_rejected_saying "a deny entry whose last 16 addresses hold the fake origin's" \
  'covers the fake origin' -f "$kind_values" --set-json 'agent.fetch.denyCIDRs=["10.96.0.240/28"]'
expect_accepted "a deny entry ending just before the fake origin's address" -f "$kind_values" \
  --set-json 'agent.fetch.denyCIDRs=["10.96.0.224/28"]'
expect_accepted "a deny entry starting just after the fake origin's address" -f "$kind_values" \
  --set-json 'agent.fetch.denyCIDRs=["10.96.0.241/32"]'
expect_accepted "without a fake origin, a deny entry over its usual address" \
  --set-json 'agent.fetch.denyCIDRs=["10.96.0.0/16"]'

# --- the live events route (Server-Sent Events) --------------------------------------------------
# Envoy's default route timeout of 15 s would cut every event stream; Gateway API reads a
# request timeout of 0s as none.
route=(-f "$kind_values" --show-only templates/httproute.yaml)
events_rule="$(helm template stonefly "$chart" "${route[@]}" \
  | awk '/^    - matches:$/ { rule = "" } { rule = rule $0 "\n" } /value: \/api\/v1\/events$/ { found = 1 }
         found && /^ +port: / { printf "%s", rule; exit }')"
policy_case "the events route matches /api/v1/events exactly" \
  "$(has "$events_rule" '^            type: Exact$')" "${events_rule:-none}"
policy_case "the events route has no request timeout" \
  "$(has "$events_rule" '^        request: 0s$')" "${events_rule:-none}"
policy_case "the events route goes to the server's API port" \
  "$( printf '%s\n' "$events_rule" | grep -A1 -E '^        - name: stonefly-server$' \
    | grep -Eq '^          port: 8080$' && echo yes || echo no)" "${events_rule:-none}"
expect_count "no other route goes without a request timeout" 1 '^ +request: 0s$' "${route[@]}"

# Every rendered NetworkPolicy rule, ingress or egress, names its peers: each rule carries a
# `from` or a `to` list, after its ports or as its first field.
for values in defaults kind; do
  args=()
  [ "$values" = kind ] && args=(-f "$kind_values")
  rendered="$(helm template stonefly "$chart" "${args[@]+"${args[@]}"}")"
  rules="$(printf '%s\n' "$rendered" | grep -Ec '^    - (ports|from|to):$' || true)"
  peers="$(printf '%s\n' "$rendered" | grep -Ec '^(      |    - )(from|to):$' || true)"
  if [ "$rules" -gt 0 ] && [ "$rules" -eq "$peers" ]; then
    echo "rendered as expected: all ${rules} NetworkPolicy rules with the ${values} values name their peers"
  else
    echo "RULE WITHOUT PEERS with the ${values} values: ${rules} rules, ${peers} peer lists" >&2
    failures=$((failures + 1))
  fi
done

if [ "$failures" -ne 0 ]; then
  echo "$failures schema case(s) failed" >&2
  exit 1
fi

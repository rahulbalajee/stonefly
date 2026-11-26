#!/usr/bin/env bash
# Creates (or reuses) the kind cluster, installs the Gateway and PostgreSQL, creates the
# secrets key, loads the locally built images, installs the chart and gives the probe agents
# their token. Safe to re-run: every step converges, and a re-run on a healthy cluster restarts
# nothing. A cluster whose PostgreSQL lost its data (a replaced pod starts empty) recovers too:
# the chart migrates it again, the server and the engine are restarted, and the agents get a new
# token (restart_what_outlived_the_database says why).
#
# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT (defaults stonefly and 8088) run a second
# cluster beside the usual one, for example to try a branch without touching it:
#   STONEFLY_KIND_CLUSTER=stonefly-try STONEFLY_KIND_HOST_PORT=8098 deploy/kind/up.sh
# kind-smoke and kind-down read the same variables. An existing cluster keeps the port it was
# created with; up.sh, kind-smoke and kind-load stop unless the API on the port given is that
# cluster's own.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
HOST_PORT="${STONEFLY_KIND_HOST_PORT:-8088}"
CONTEXT="kind-${CLUSTER}"
BASE="http://localhost:${HOST_PORT}"
# shellcheck source=deploy/kind/lib.sh
. deploy/kind/lib.sh
ENVOY_GATEWAY_VERSION=v1.10.0
# The Secret and entry the chart reads the secrets key from by default
# (server.secretsKey.existingSecret and activeKey).
SECRETS_KEY_SECRET=stonefly-secrets-key
SECRETS_KEY_ENTRY=key
# The Secret and entry the agents read their token from (agent.token.existingSecret and key),
# and the token behind it: the dev user's tenant, a name for people, and the region every agent
# presenting it probes from (the token decides the region, not the agent).
AGENT_TOKEN_SECRET=stonefly-agent-token
AGENT_TOKEN_ENTRY=token
AGENT_TOKEN_TENANT=default
AGENT_TOKEN_NAME=kind-agents
AGENT_REGION=home

step() { printf '\n==> %s\n' "$*"; }

case "$HOST_PORT" in
  "" | *[!0-9]*) echo "STONEFLY_KIND_HOST_PORT must be a port number, got '$HOST_PORT'" >&2; exit 2 ;;
esac
if [ "$HOST_PORT" -lt 1 ] || [ "$HOST_PORT" -gt 65535 ]; then
  echo "STONEFLY_KIND_HOST_PORT must be between 1 and 65535, got $HOST_PORT" >&2
  exit 2
fi

step "Cluster"
if kind get clusters 2>/dev/null | grep -qx "$CLUSTER"; then
  echo "kind cluster '$CLUSTER' already exists"
else
  # cluster.yaml publishes the Gateway on 8088; another port is the same file with that one
  # line changed, so the two can never drift apart.
  config="$(sed -E "s/^( *hostPort:) 8088$/\1 ${HOST_PORT}/" deploy/kind/cluster.yaml)"
  if ! printf '%s\n' "$config" | grep -Eq "^ *hostPort: ${HOST_PORT}$"; then
    echo "deploy/kind/cluster.yaml no longer publishes hostPort 8088; update up.sh" >&2
    exit 1
  fi
  printf '%s\n' "$config" | kind create cluster --name "$CLUSTER" --config - --wait 120s
fi
kubectl config use-context "$CONTEXT" >/dev/null

step "Envoy Gateway ${ENVOY_GATEWAY_VERSION} (installs the Gateway API CRDs)"
helm upgrade --install eg oci://docker.io/envoyproxy/gateway-helm \
  --version "$ENVOY_GATEWAY_VERSION" \
  --namespace envoy-gateway-system --create-namespace \
  --kube-context "$CONTEXT" --wait --timeout 5m
kubectl --context "$CONTEXT" apply -f deploy/kind/gateway.yaml

step "PostgreSQL"
kubectl --context "$CONTEXT" apply -f deploy/kind/postgres.yaml
kubectl --context "$CONTEXT" -n stonefly-deps rollout status deployment/postgres --timeout 180s

step "Secrets key"
# The key that encrypts auth profile credentials at rest (ADR 0014): 32 random bytes per
# cluster, written as the 64 hexadecimal characters the server reads. Created once and never
# replaced, since a new key would leave every stored credential unreadable. The key goes from
# openssl into the Secret through a pipe: never a file, a shell variable, an argument or the
# terminal. `create`, not `apply`, which would copy it into an annotation.
existing="$(kubectl --context "$CONTEXT" -n stonefly get secret "$SECRETS_KEY_SECRET" \
  --ignore-not-found -o name)"
if [ -n "$existing" ]; then
  echo "Secret ${SECRETS_KEY_SECRET} already exists; keeping its key"
else
  openssl rand -hex 32 | kubectl --context "$CONTEXT" -n stonefly create secret generic \
    "$SECRETS_KEY_SECRET" --from-file="${SECRETS_KEY_ENTRY}=/dev/stdin"
fi

step "Images"
# Tag by content, so a rebuilt image always rolls the pods and an unchanged one never does.
images=(stonefly-server stonefly-web stonefly-testorigin stonefly-agent)
ids=()
for image in "${images[@]}"; do
  ids+=("$(docker image inspect "${image}:dev" --format '{{.Id}}')")
done
tag="dev-$(printf '%s ' "${ids[@]}" | shasum -a 256 | cut -c1-12)"
tagged=()
for image in "${images[@]}"; do
  docker tag "${image}:dev" "${image}:${tag}"
  tagged+=("${image}:${tag}")
done
kind load docker-image --name "$CLUSTER" "${tagged[@]}"
echo "loaded tag ${tag}"

step "Fake origin address"
# The fake origin's media Service has a pinned address (testorigin.clusterIP), which the agents'
# fetch policy admits as a /32. A cluster set up before the pin gave the Service another one,
# and a Service's address cannot change in place: delete it, and the chart recreates it.
wanted_ip="$(helm template stonefly deploy/helm/stonefly -f deploy/kind/values.yaml \
  --show-only templates/testorigin.yaml | awk '$1 == "clusterIP:" { print $2; exit }')"
current_ip="$(kubectl --context "$CONTEXT" -n stonefly get service stonefly-testorigin \
  --ignore-not-found -o jsonpath='{.spec.clusterIP}')"
if [ -z "$wanted_ip" ]; then
  echo "deploy/kind/values.yaml pins no address for the fake origin (testorigin.clusterIP)" >&2
  exit 1
elif [ -n "$current_ip" ] && [ "$current_ip" != "$wanted_ip" ]; then
  echo "the fake origin's Service has ${current_ip}, not ${wanted_ip}: recreating it"
  kubectl --context "$CONTEXT" -n stonefly delete service stonefly-testorigin
else
  echo "the fake origin's Service is at ${wanted_ip} or not created yet"
fi

# Runs one query in kind's PostgreSQL. Sets query_out to its answer and returns 0, or returns 1
# with query_error holding the last line kubectl or psql wrote to stderr: a query that failed
# says nothing about the data, so callers never read it as an answer.
sql_answer() {
  local err
  err="$(mktemp)"
  query_out=""
  query_error=""
  if query_out="$(kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    psql -U stonefly -d stonefly -v ON_ERROR_STOP=1 -Atc "$1" 2>"$err")"; then
    rm -f "$err"
    return 0
  fi
  query_error="$(tail -n1 "$err")"
  rm -f "$err"
  return 1
}

# Reads whether the agent token Secret holds a token the database knows and has not revoked,
# into token_state:
#   live      it does;
#   wiped     the Secret holds a token but the database has no agent_tokens table: kind's
#             PostgreSQL lost its data (postgres.yaml keeps it in an emptyDir, so a replaced
#             pod starts empty), and the token went with it;
#   not live  the Secret or its entry is missing (a fresh cluster), or no unrevoked row has the
#             token's SHA-256 (a revoked token, or a wiped database that an earlier run
#             migrated again).
# Returns 1, with token_problem saying why, when it could not find out: a kubectl or psql call
# failed or answered something unexpected. Only the token's SHA-256 leaves the Secret, which is
# all the database stores of it anyway; the token itself is never printed.
read_agent_token_state() {
  local secret digest
  token_state=""
  token_problem=""
  if ! secret="$(kubectl --context "$CONTEXT" -n stonefly get secret "$AGENT_TOKEN_SECRET" \
    --ignore-not-found -o name 2>&1)"; then
    token_problem="reading Secret ${AGENT_TOKEN_SECRET} failed: ${secret}"
    return 1
  fi
  if [ -z "$secret" ]; then
    token_state="not live"
    return 0
  fi
  # pipefail: a failed read fails the whole pipeline instead of hashing nothing.
  if ! digest="$(kubectl --context "$CONTEXT" -n stonefly get secret "$AGENT_TOKEN_SECRET" \
    -o "jsonpath={.data.${AGENT_TOKEN_ENTRY}}" | base64 -d | shasum -a 256 | cut -c1-64)" \
    || ! [[ "$digest" =~ ^[0-9a-f]{64}$ ]]; then
    token_problem="reading the token's digest from Secret ${AGENT_TOKEN_SECRET} failed"
    return 1
  fi
  if ! sql_answer "select to_regclass('public.agent_tokens') is not null"; then
    token_problem="asking PostgreSQL for the agent_tokens table failed: ${query_error}"
    return 1
  fi
  case "$query_out" in
    f) token_state="wiped"; return 0 ;;
    t) ;;
    *) token_problem="PostgreSQL answered '${query_out}' when asked for the agent_tokens table"; return 1 ;;
  esac
  if ! sql_answer "select count(*) from agent_tokens
      where token_hash = decode('${digest}', 'hex') and revoked_at is null"; then
    token_problem="asking PostgreSQL whether the token is live failed: ${query_error}"
    return 1
  fi
  case "$query_out" in
    1) token_state="live" ;;
    0) token_state="not live" ;;
    *) token_problem="PostgreSQL answered '${query_out}' when asked whether the token is live"; return 1 ;;
  esac
}

# Whether the agent token Secret holds a live token: 0 if it does, 1 if the cluster answered
# that it does not. A read that failed is not an answer: it is tried again, and after five
# failures up.sh stops without revoking or replacing anything. Taking a brief failure on a
# re-run for "not live" would scale the agents to zero, revoke a valid token and mint another.
agent_token_live() {
  local attempt
  for attempt in 1 2 3 4 5; do
    if read_agent_token_state; then
      [ "$token_state" = live ]
      return
    fi
    echo "could not tell whether the agent token is live (attempt ${attempt} of 5): ${token_problem}" >&2
    [ "$attempt" = 5 ] || sleep 3
  done
  echo "stopping: could not read whether Secret ${AGENT_TOKEN_SECRET} holds a live agent token, so nothing was revoked or replaced; run up.sh again once the cluster answers" >&2
  exit 1
}

# stonefly-server's agent-token command, run in the server's pod: it has the database URL and
# the network path to PostgreSQL (ADR 0013: tokens are made by whoever may reach the database).
agent_token_command() {
  kubectl --context "$CONTEXT" -n stonefly exec deploy/stonefly-server -c server -- \
    /usr/local/bin/stonefly-server agent-token "$@"
}

# Revokes every unrevoked agent token of the tenant named AGENT_TOKEN_NAME, through the
# agent-token command, which records each in the audit log. `$1` says which they are, for the
# messages. The ids come from the table, by an exact column list: `agent-token list` prints a
# table for people only, with no machine-readable form, and its columns are not a contract.
# Returns 1, saying why, when the lookup or a revoke fails.
revoke_tokens_named() {
  local id
  if ! sql_answer "select t.id from agent_tokens t join tenants n on n.id = t.tenant_id
      where n.slug = '${AGENT_TOKEN_TENANT}' and t.name = '${AGENT_TOKEN_NAME}'
        and t.revoked_at is null order by t.created_at"; then
    echo "could not list the agent tokens named ${AGENT_TOKEN_NAME}: ${query_error}" >&2
    return 1
  fi
  for id in $query_out; do
    if ! [[ "$id" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]]; then
      echo "listing the agent tokens named ${AGENT_TOKEN_NAME} answered '${id}', not a token id" >&2
      return 1
    fi
  done
  for id in $query_out; do
    echo "revoking $1 agent token ${id}"
    if ! agent_token_command revoke --tenant "$AGENT_TOKEN_TENANT" --id "$id" >/dev/null; then
      echo "could not revoke agent token ${id}" >&2
      return 1
    fi
  done
}

# Creates the agent token and puts it straight into its Secret: from the command's output
# through a pipe into `kubectl create secret`, never a file, a variable, an argument or the
# terminal. `create`, not `apply`, which would copy it into an annotation. The token is the
# only output line of its shape (sfa_ and 64 hexadecimal characters).
create_agent_token() {
  # The tenant the token belongs to is the dev user's, which the API provisions on its first
  # request.
  wait_for_api
  # An existing cluster keeps the port it was created with: a BASE that another cluster
  # answers would provision the tenant there, and no token is made here until it is this one.
  check_base_cluster || exit 1
  # A live token of the same name is left over from an earlier run whose Secret went stale or
  # missing. Revoke it, so its name is free and nothing it granted outlives it.
  revoke_tokens_named "the stale" || exit 1
  kubectl --context "$CONTEXT" -n stonefly delete secret "$AGENT_TOKEN_SECRET" --ignore-not-found
  if ! agent_token_command create --tenant "$AGENT_TOKEN_TENANT" --name "$AGENT_TOKEN_NAME" \
    --region "$AGENT_REGION" \
    | grep -Ex 'sfa_[0-9a-f]{64}' | tr -d '\n' \
    | kubectl --context "$CONTEXT" -n stonefly create secret generic "$AGENT_TOKEN_SECRET" \
      --from-file="${AGENT_TOKEN_ENTRY}=/dev/stdin" >/dev/null \
    || ! agent_token_live; then
    kubectl --context "$CONTEXT" -n stonefly delete secret "$AGENT_TOKEN_SECRET" --ignore-not-found
    # The token may have been made although no Secret holds it now: the Secret write failed,
    # or the exec's stream broke after the server had stored it. Nobody could ever present
    # it, so it must not stay live. Every live token of this name was revoked just above, so
    # any live one now is the one just made.
    revoke_tokens_named "the unused" \
      || echo "a token named ${AGENT_TOKEN_NAME} may still be live; the next run of up.sh revokes it" >&2
    echo "could not put a live agent token into Secret ${AGENT_TOKEN_SECRET}" >&2
    exit 1
  fi
  echo "created agent token ${AGENT_TOKEN_NAME} (region ${AGENT_REGION}) into Secret ${AGENT_TOKEN_SECRET}"
}

# Waits up to 2 minutes for the API to answer through the Gateway at BASE.
wait_for_api() {
  for _ in $(seq 1 60); do
    if curl -fsS -o /dev/null "${BASE}/api/v1/me"; then return 0; fi
    sleep 2
  done
  curl -fsS -o /dev/null "${BASE}/api/v1/me"
}

install_chart() {
  helm upgrade --install stonefly deploy/helm/stonefly \
    --namespace stonefly \
    --kube-context "$CONTEXT" \
    -f deploy/kind/values.yaml \
    --set image.tag="$tag" \
    --wait --timeout 5m \
    "$@"
}

# Restarts the server and the engine when a process of theirs started before the database's
# schema was created: kind's PostgreSQL lost its data (postgres.yaml keeps it in an emptyDir,
# so a replaced pod starts empty) and the chart's migration hook made the schema again. Both
# keep, for the life of the process, what they read from the database once. The API's
# development sign-in provisions the dev user at its first request and keeps it
# (crates/api/src/auth.rs), so on the new database /api/v1/me answers 404 "user not found" and
# wait_for_api never gets through. The engine creates the observation partitions at start and
# then hourly, so ingestion has no partition to write to until its next pass. An upgrade that
# changes no pod template rolls neither. Nothing else needs it: the console and the fake origin
# never read the database, and the agents talk only to the server. A wiped database lost their
# token too, so up.sh scales them to zero and starts them again with the new one, and an agent
# the server no longer knows registers again on its own.
#
# Start times are compared with the schema's, instead of acting only when the schema is found
# missing, so a cluster that an earlier run already migrated again (and that then stopped in
# wait_for_api, or was interrupted) recovers as well. On a healthy cluster every process started
# after the schema was created, and nothing is restarted. Kubernetes keeps start times to the
# second, so both are compared in whole seconds, and only a process that started in an earlier
# second than the schema counts as older: one started just after the migration is never
# restarted for it. Returns 1, saying why, when it cannot tell.
restart_what_outlived_the_database() {
  local schema schema_text component starts started deployment stale=()
  if ! sql_answer "select to_char(min(installed_on) at time zone 'UTC',
      'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') from _sqlx_migrations"; then
    echo "could not read when the database's schema was created: ${query_error}" >&2
    return 1
  fi
  schema_text="$query_out"
  if ! [[ "$schema_text" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]]; then
    echo "PostgreSQL answered '${schema_text}' when asked when the schema was created" >&2
    return 1
  fi
  schema="${schema_text//[^0-9]/}"
  for component in server engine; do
    # Each running container's start, leaving out pods on their way out: a rollout's old pods
    # get no more traffic and need no restart.
    if ! starts="$(kubectl --context "$CONTEXT" -n stonefly get pods \
      -l "app.kubernetes.io/instance=stonefly,app.kubernetes.io/component=${component}" \
      -o go-template="{{range .items}}{{if not .metadata.deletionTimestamp}}{{range .status.containerStatuses}}{{if eq .name \"${component}\"}}{{with .state.running}}{{.startedAt}}{{\"\n\"}}{{end}}{{end}}{{end}}{{end}}{{end}}")"; then
      echo "could not read when the ${component}'s processes started" >&2
      return 1
    fi
    # Empty would mean the labels or the container name changed, and the check would quietly
    # never fire again.
    if [ -z "$starts" ]; then
      echo "found no running ${component} container in the pods of deployment/stonefly-${component}" >&2
      return 1
    fi
    for started in $starts; do
      if ! [[ "$started" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]]; then
        echo "a ${component} container's start time reads '${started}'" >&2
        return 1
      fi
      if [ "${started//[^0-9]/}" -lt "$schema" ]; then
        echo "deployment/stonefly-${component} has a process that started at ${started}, before the database's schema was created at ${schema_text}: it holds what it read from the database that was lost"
        stale+=("deployment/stonefly-${component}")
        break
      fi
    done
  done
  if [ "${#stale[@]}" = 0 ]; then
    echo "the server and the engine started after the database's schema was created (${schema_text}); nothing to restart"
    return 0
  fi
  # Checked explicitly: called as `... || exit 1`, this function runs without errexit.
  if ! kubectl --context "$CONTEXT" -n stonefly rollout restart "${stale[@]}"; then
    echo "could not restart ${stale[*]}" >&2
    return 1
  fi
  for deployment in "${stale[@]}"; do
    if ! kubectl --context "$CONTEXT" -n stonefly rollout status "$deployment" --timeout 180s; then
      echo "${deployment} did not finish restarting within 3 minutes" >&2
      return 1
    fi
  done
}

step "Agent token"
if agent_token_live; then
  echo "Secret ${AGENT_TOKEN_SECRET} holds a live agent token; keeping it"
  token_ready=yes
elif [ "$token_state" = wiped ]; then
  echo "the database has no schema although Secret ${AGENT_TOKEN_SECRET} holds a token: PostgreSQL lost its data. Installing without agents (the chart migrates it again), restarting what still holds the lost database's state, then creating a new token"
  token_ready=no
else
  echo "no live agent token yet: installing without agents, then creating it"
  token_ready=no
fi

step "Stonefly chart"
if [ "$token_ready" = no ]; then
  # The token needs the migrated database and the dev tenant, so the server must run first; the
  # agents need the token. Install without agents, create it, then install them.
  install_chart --set agent.replicas=0
  # Before wait_for_api, which a server still holding a lost database's dev user never passes.
  restart_what_outlived_the_database || exit 1
  kubectl --context "$CONTEXT" -n stonefly wait --for=condition=Programmed gateway/stonefly --timeout 120s
  create_agent_token
  install_chart
else
  install_chart
  # A live token means the database kept its data, so nothing should be older than its schema.
  # Checked all the same, for two reads: whatever path a run takes, it ends with no server or
  # engine process older than the database.
  restart_what_outlived_the_database || exit 1
fi

step "Gateway route"
kubectl --context "$CONTEXT" -n stonefly wait --for=condition=Programmed gateway/stonefly --timeout 120s
wait_for_api
check_base_cluster || exit 1
echo "${BASE} is cluster ${CLUSTER}'s API"

cat <<EOF

Stonefly is running on kind (cluster ${CLUSTER}).
  Console    http://localhost:${HOST_PORT}/
  API        http://localhost:${HOST_PORT}/api/v1/me
  API docs   http://localhost:${HOST_PORT}/api/docs
  Fake origin, in the cluster:
             http://stonefly-testorigin.stonefly.svc.cluster.local:8080/live/demo/master.m3u8
  Probe agents: kubectl --context ${CONTEXT} -n stonefly get pods -l app.kubernetes.io/component=agent
Check it:    just kind-smoke
Remove it:   just kind-down
EOF

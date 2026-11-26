#!/usr/bin/env bash
# Creates (or reuses) the kind cluster, installs the Gateway and PostgreSQL, creates the
# secrets key, loads the locally built images, installs the chart and gives the probe agents
# their token. Safe to re-run: every step converges.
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

# Whether the agent token Secret holds a token the database knows and has not revoked. Only the
# token's SHA-256 leaves the Secret, which is all the database stores of it anyway; the token
# itself is never printed. False when the Secret or the agent_tokens table is missing (a fresh
# cluster, or a PostgreSQL pod that lost its emptyDir).
agent_token_live() {
  local digest live
  if [ -z "$(kubectl --context "$CONTEXT" -n stonefly get secret "$AGENT_TOKEN_SECRET" \
    --ignore-not-found -o name)" ]; then
    return 1
  fi
  digest="$(kubectl --context "$CONTEXT" -n stonefly get secret "$AGENT_TOKEN_SECRET" \
    -o "jsonpath={.data.${AGENT_TOKEN_ENTRY}}" | base64 -d | shasum -a 256 | cut -c1-64)"
  live="$(kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    psql -U stonefly -d stonefly -Atc "select count(*) from agent_tokens
      where token_hash = decode('${digest}', 'hex') and revoked_at is null" 2>/dev/null || true)"
  [ "$live" = 1 ]
}

# stonefly-server's agent-token command, run in the server's pod: it has the database URL and
# the network path to PostgreSQL (ADR 0013: tokens are made by whoever may reach the database).
agent_token_command() {
  kubectl --context "$CONTEXT" -n stonefly exec deploy/stonefly-server -c server -- \
    /usr/local/bin/stonefly-server agent-token "$@"
}

# Creates the agent token and puts it straight into its Secret: from the command's output
# through a pipe into `kubectl create secret`, never a file, a variable, an argument or the
# terminal. `create`, not `apply`, which would copy it into an annotation. The token is the
# only output line of its shape (sfa_ and 64 hexadecimal characters).
create_agent_token() {
  local stale
  # The tenant the token belongs to is the dev user's, which the API provisions on its first
  # request.
  wait_for_api
  # An existing cluster keeps the port it was created with: a BASE that another cluster
  # answers would provision the tenant there, and no token is made here until it is this one.
  check_base_cluster || exit 1
  # A live token of the same name is left over from an earlier run whose Secret went stale or
  # missing. Revoke it, so its name is free and nothing it granted outlives it.
  stale="$(agent_token_command list --tenant "$AGENT_TOKEN_TENANT" \
    | awk -v name="$AGENT_TOKEN_NAME" 'NR > 1 && $4 == "-" && $5 == name { print $1 }')"
  for id in $stale; do
    echo "revoking the stale agent token ${id}"
    agent_token_command revoke --tenant "$AGENT_TOKEN_TENANT" --id "$id" >/dev/null
  done
  kubectl --context "$CONTEXT" -n stonefly delete secret "$AGENT_TOKEN_SECRET" --ignore-not-found
  if ! agent_token_command create --tenant "$AGENT_TOKEN_TENANT" --name "$AGENT_TOKEN_NAME" \
    --region "$AGENT_REGION" \
    | grep -Ex 'sfa_[0-9a-f]{64}' | tr -d '\n' \
    | kubectl --context "$CONTEXT" -n stonefly create secret generic "$AGENT_TOKEN_SECRET" \
      --from-file="${AGENT_TOKEN_ENTRY}=/dev/stdin" >/dev/null \
    || ! agent_token_live; then
    kubectl --context "$CONTEXT" -n stonefly delete secret "$AGENT_TOKEN_SECRET" --ignore-not-found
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

step "Agent token"
if agent_token_live; then
  echo "Secret ${AGENT_TOKEN_SECRET} holds a live agent token; keeping it"
  token_ready=yes
else
  echo "no live agent token yet: installing without agents, then creating it"
  token_ready=no
fi

step "Stonefly chart"
if [ "$token_ready" = no ]; then
  # The token needs the migrated database and the dev tenant, so the server must run first; the
  # agents need the token. Install without agents, create it, then install them.
  install_chart --set agent.replicas=0
  kubectl --context "$CONTEXT" -n stonefly wait --for=condition=Programmed gateway/stonefly --timeout 120s
  create_agent_token
fi
install_chart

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

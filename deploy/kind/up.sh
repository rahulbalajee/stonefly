#!/usr/bin/env bash
# Creates (or reuses) the kind cluster, installs the Gateway and PostgreSQL, creates the
# secrets key, loads the locally built images and installs the chart. Safe to re-run: every
# step converges.
#
# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT (defaults stonefly and 8088) run a second
# cluster beside the usual one, for example to try a branch without touching it:
#   STONEFLY_KIND_CLUSTER=stonefly-try STONEFLY_KIND_HOST_PORT=8098 deploy/kind/up.sh
# kind-smoke and kind-down read the same variables. An existing cluster keeps the port it was
# created with.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
HOST_PORT="${STONEFLY_KIND_HOST_PORT:-8088}"
CONTEXT="kind-${CLUSTER}"
ENVOY_GATEWAY_VERSION=v1.10.0
# The Secret and entry the chart reads the secrets key from by default
# (server.secretsKey.existingSecret and activeKey).
SECRETS_KEY_SECRET=stonefly-secrets-key
SECRETS_KEY_ENTRY=key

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
images=(stonefly-server stonefly-web stonefly-testorigin)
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

step "Stonefly chart"
helm upgrade --install stonefly deploy/helm/stonefly \
  --namespace stonefly \
  --kube-context "$CONTEXT" \
  -f deploy/kind/values.yaml \
  --set image.tag="$tag" \
  --wait --timeout 5m

step "Gateway route"
kubectl --context "$CONTEXT" -n stonefly wait --for=condition=Programmed gateway/stonefly --timeout 120s

cat <<EOF

Stonefly is running on kind (cluster ${CLUSTER}).
  Console    http://localhost:${HOST_PORT}/
  API        http://localhost:${HOST_PORT}/api/v1/me
  API docs   http://localhost:${HOST_PORT}/api/docs
  Fake origin, in the cluster:
             http://stonefly-testorigin.stonefly.svc.cluster.local:8080/live/demo/master.m3u8
Check it:    just kind-smoke
Remove it:   just kind-down
EOF

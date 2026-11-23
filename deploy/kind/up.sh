#!/usr/bin/env bash
# Creates (or reuses) the kind cluster, installs the Gateway and PostgreSQL, loads the locally
# built images and installs the chart. Safe to re-run: every step converges.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER=stonefly
CONTEXT="kind-${CLUSTER}"
ENVOY_GATEWAY_VERSION=v1.10.0

step() { printf '\n==> %s\n' "$*"; }

step "Cluster"
if kind get clusters 2>/dev/null | grep -qx "$CLUSTER"; then
  echo "kind cluster '$CLUSTER' already exists"
else
  kind create cluster --config deploy/kind/cluster.yaml --wait 120s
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

step "Images"
# Tag by content, so a rebuilt image always rolls the pods and an unchanged one never does.
server_id="$(docker image inspect stonefly-server:dev --format '{{.Id}}')"
web_id="$(docker image inspect stonefly-web:dev --format '{{.Id}}')"
tag="dev-$(printf '%s %s' "$server_id" "$web_id" | shasum -a 256 | cut -c1-12)"
docker tag stonefly-server:dev "stonefly-server:${tag}"
docker tag stonefly-web:dev "stonefly-web:${tag}"
kind load docker-image --name "$CLUSTER" "stonefly-server:${tag}" "stonefly-web:${tag}"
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

Stonefly is running on kind.
  Console    http://localhost:8088/
  API        http://localhost:8088/api/v1/me
  API docs   http://localhost:8088/api/docs
Check it:    just kind-smoke
Remove it:   just kind-down
EOF

#!/usr/bin/env bash
# End-to-end check of a running kind stack (`just kind-up`): the route, the API backed by
# PostgreSQL, the console's security headers, readiness, and the browser flow with the real
# API and the real web server.
# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT pick another cluster, as for up.sh.
set -euo pipefail

cd "$(dirname "$0")/../.."

CLUSTER="${STONEFLY_KIND_CLUSTER:-stonefly}"
CONTEXT="kind-${CLUSTER}"
BASE="http://localhost:${STONEFLY_KIND_HOST_PORT:-8088}"
failures=0

pass() { printf '  ok    %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*" >&2; failures=$((failures + 1)); }

echo "Smoke test against ${BASE} (cluster ${CLUSTER})"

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
trap 'kill "$forward" 2>/dev/null || true' EXIT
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

# Kubelet probes come from the node, which the policies do not list. Ready pods with no
# restarts mean the CNI lets them through.
unready="$(kubectl --context "$CONTEXT" -n stonefly get pods -l app.kubernetes.io/part-of=stonefly \
  --field-selector=status.phase=Running \
  -o jsonpath='{range .items[*]}{.metadata.name} ready={.status.containerStatuses[0].ready} restarts={.status.containerStatuses[0].restartCount}{"\n"}{end}')"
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

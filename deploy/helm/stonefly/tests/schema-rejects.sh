#!/usr/bin/env bash
# The values schema must reject bad input before anything reaches the cluster. Each case
# below is a mistake someone could plausibly make; `helm template` must fail on every one.
set -euo pipefail

chart="$(cd "$(dirname "$0")/.." && pwd)"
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

expect_accepted "the defaults"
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
# An empty peer list in a NetworkPolicy admits every source, including outside the cluster.
expect_rejected "an empty ingressFrom" --set-json 'networkPolicy.ingressFrom=[]'
expect_rejected "an empty metricsFrom" --set-json 'networkPolicy.metricsFrom=[]'
expect_rejected "an empty peer object" --set-json 'networkPolicy.ingressFrom=[{}]'
expect_accepted "a peer narrowed to one namespace" \
  --set-json 'networkPolicy.ingressFrom=[{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"gw"}}}]'

# Every rendered ingress rule names its peers.
rendered="$(helm template stonefly "$chart")"
rules="$(printf '%s\n' "$rendered" | grep -c -- '- ports:' || true)"
peers="$(printf '%s\n' "$rendered" | grep -c -- '      from:' || true)"
if [ "$rules" -gt 0 ] && [ "$rules" -eq "$peers" ]; then
  echo "accepted as expected: all ${rules} ingress rules render an explicit from"
else
  echo "INGRESS RULE WITHOUT PEERS: ${rules} rules, ${peers} from blocks" >&2
  failures=$((failures + 1))
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures schema case(s) failed" >&2
  exit 1
fi

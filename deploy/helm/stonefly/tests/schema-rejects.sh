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
expect_rejected "a body limit below 1 KiB" --set server.http.bodyLimitBytes=10
expect_rejected "an extra env var outside the STONEFLY_ namespace" \
  --set 'server.extraEnv[0].name=DATABASE_URL' --set 'server.extraEnv[0].value=x'
expect_rejected "a Gateway route with no parent" --set gateway.enabled=true
expect_rejected "a shutdown grace longer than the pod's termination budget" \
  --set server.shutdownGraceSeconds=40

if [ "$failures" -ne 0 ]; then
  echo "$failures schema case(s) failed" >&2
  exit 1
fi

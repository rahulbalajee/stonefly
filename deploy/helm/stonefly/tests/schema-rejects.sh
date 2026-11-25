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
  --set testorigin.enabled=true --set server.environment=local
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

# Every rendered NetworkPolicy rule, ingress or egress, names its peers: each rule starts
# with its ports and carries a `from` or a `to` list.
for values in defaults kind; do
  args=()
  [ "$values" = kind ] && args=(-f "$kind_values")
  rendered="$(helm template stonefly "$chart" "${args[@]+"${args[@]}"}")"
  rules="$(printf '%s\n' "$rendered" | grep -Ec '^    - ports:$' || true)"
  peers="$(printf '%s\n' "$rendered" | grep -Ec '^      (from|to):$' || true)"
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

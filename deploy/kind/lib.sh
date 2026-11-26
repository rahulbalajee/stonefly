#!/usr/bin/env bash
# Helpers shared by up.sh, smoke.sh and load.sh, sourced after each sets CLUSTER, CONTEXT and
# BASE. Not run on its own. Written for bash 3.2 as well, so require_bash5 can run under it.

# Stops the script at once unless it runs under bash 5 or newer. smoke.sh and load.sh time what
# they check with EPOCHREALTIME, which bash has had since 5.0. macOS's own /bin/bash is 3.2,
# where the variable is unset: `set -u` would stop smoke.sh at its first use with a message that
# names neither the cause nor the fix, and load.sh only after it has upgraded the release.
require_bash5() {
  if [ "${BASH_VERSINFO[0]:-0}" -ge 5 ]; then return 0; fi
  echo "${0} needs bash 5 or newer (it reads EPOCHREALTIME), but runs under bash ${BASH_VERSION:-unknown} (${BASH:-unknown})." >&2
  echo "macOS's /bin/bash is 3.2. Install a current bash with 'brew install bash' and put Homebrew's bin directory before /bin on PATH (the script's '#!/usr/bin/env bash' and just then pick it), or run it as: \"\$(brew --prefix)/bin/bash\" ${0}" >&2
  exit 2
}

# Port-forwards started by port_forward, and kubectl's output for each; stop_port_forwards
# (called from the scripts' EXIT traps) ends them and removes the files.
PF_PIDS=()
PF_LOGS=()
PF_PID=""
PF_PORT=""

# `kubectl port-forward` to `$2` (svc/NAME or pod/NAME) in namespace `$1`, remote port `$3`,
# on a local port the operating system picks. A fixed local port may already be held, often by
# another run's forward to another cluster: kubectl then fails to bind it without a word
# (output discarded) or binds only [::1], and the caller talks to whatever holds 127.0.0.1.
# Waits for kubectl to say which port it took, then sets PF_PORT to it and PF_PID to its
# process. Returns 1, with kubectl's last words, if it never says so or exits first.
port_forward() {
  local namespace="$1" target="$2" remote="$3" log
  log="$(mktemp)"
  PF_LOGS+=("$log")
  kubectl --context "$CONTEXT" -n "$namespace" port-forward "$target" ":${remote}" >"$log" 2>&1 &
  PF_PID=$!
  PF_PIDS+=("$PF_PID")
  PF_PORT=""
  for _ in $(seq 1 80); do
    PF_PORT="$(sed -nE 's/^Forwarding from 127\.0\.0\.1:([0-9]+) -> [0-9]+$/\1/p' "$log" | head -n1)"
    [ -n "$PF_PORT" ] && return 0
    kill -0 "$PF_PID" 2>/dev/null || break
    sleep 0.25
  done
  echo "kubectl port-forward ${target} :${remote} (context ${CONTEXT}) did not start: $(tail -n1 "$log")" >&2
  return 1
}

# Whether the port-forward whose process is `$1` still runs. Once it has ended, its local
# port is free for any other process to take, so nothing may be sent there.
forward_alive() { [ -n "$1" ] && kill -0 "$1" 2>/dev/null; }

stop_port_forwards() {
  local pid log
  for pid in "${PF_PIDS[@]+"${PF_PIDS[@]}"}"; do kill "$pid" 2>/dev/null || true; done
  for log in "${PF_LOGS[@]+"${PF_LOGS[@]}"}"; do rm -f "$log"; done
}

# Fails unless the API at BASE belongs to the cluster CONTEXT names. BASE's port is published
# by whichever cluster was created with it, and STONEFLY_KIND_HOST_PORT does not prove that is
# STONEFLY_KIND_CLUSTER: set the cluster without its port and kubectl would act on one
# cluster while curl acts on another. So the user the API at BASE signs in (the dev user, made
# on its first request) must be a row of that cluster's own PostgreSQL. User ids are random per
# database, so another cluster's API never passes. Prints why on failure.
check_base_cluster() {
  local me id tenant found
  me="$(curl -fsS --max-time 10 "${BASE}/api/v1/me" 2>/dev/null || true)"
  id="$(printf '%s' "$me" | sed -nE 's/.*"id":"([0-9a-f-]{36})".*/\1/p')"
  tenant="$(printf '%s' "$me" | sed -nE 's/.*"tenant_id":"([0-9a-f-]{36})".*/\1/p')"
  if [ -z "$id" ] || [ -z "$tenant" ]; then
    echo "no Stonefly API answers at ${BASE}/api/v1/me; is STONEFLY_KIND_HOST_PORT the port cluster ${CLUSTER} was created with?" >&2
    return 1
  fi
  found="$(kubectl --context "$CONTEXT" -n stonefly-deps exec deploy/postgres -- \
    psql -U stonefly -d stonefly -Atc \
    "select count(*) from users where id = '${id}' and tenant_id = '${tenant}'" 2>/dev/null || true)"
  if [ "$found" != 1 ]; then
    echo "the API at ${BASE} belongs to another cluster than ${CONTEXT}: the user it signs in (${id}) is not in ${CONTEXT}'s database. Set STONEFLY_KIND_HOST_PORT to the port cluster ${CLUSTER} was created with." >&2
    return 1
  fi
}

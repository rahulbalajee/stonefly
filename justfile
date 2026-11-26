# Every developer command goes through here. `just` lists them.
#
# Local defaults point at the dependency containers from `just deps-up`. Override any of
# them in the environment (or a git-ignored `.env`, which `just` loads).

set dotenv-load := true
set shell := ["bash", "-euo", "pipefail", "-c"]

export DATABASE_URL := env("DATABASE_URL", "postgres://stonefly:stonefly@localhost:55432/stonefly")

compose := "docker compose -f deploy/local/compose.yaml"

# List the recipes.
default:
    @just --list --unsorted

# Print every tool this repo needs with its version. Fails on the first one missing.
doctor:
    #!/usr/bin/env bash
    set -uo pipefail
    missing=0
    check() {
        local name="$1"; shift
        if out="$("$@" 2>/dev/null | head -n1)" && [ -n "$out" ]; then
            printf '  %-16s %s\n' "$name" "$out"
        else
            printf '  %-16s MISSING\n' "$name"; missing=1
        fi
    }
    echo "Shell"
    # deploy/kind/smoke.sh and load.sh need bash 5 (EPOCHREALTIME). They run the first bash on
    # PATH ('#!/usr/bin/env bash'), which is what `bash` finds here; macOS's /bin/bash is 3.2.
    bash_major="$(bash -c 'echo "${BASH_VERSINFO[0]}"' 2>/dev/null)"
    bash_text="$(bash -c 'echo "${BASH_VERSION} (${BASH})"' 2>/dev/null)"
    if [ "${bash_major:-0}" -ge 5 ] 2>/dev/null; then
        printf '  %-16s %s\n' bash "$bash_text"
    else
        printf '  %-16s %s: need 5 or newer (brew install bash; Homebrew before /bin on PATH)\n' \
            bash "${bash_text:-MISSING}"
        missing=1
    fi
    echo "Rust"
    check rustc           rustc --version
    check cargo           cargo --version
    check cargo-nextest   cargo nextest --version
    check cargo-deny      cargo deny --version
    check cargo-machete   cargo machete --version
    check cargo-llvm-cov  cargo llvm-cov --version
    check sqlx-cli        sqlx --version
    echo "Web"
    check node            node --version
    check pnpm            pnpm --version
    echo "Containers and Kubernetes"
    check docker          docker version --format '{{"{{"}}.Server.Version{{"}}"}}'
    check kind            kind version
    check kubectl         kubectl version --client
    check helm            helm version --short
    check kubeconform     kubeconform -v
    check jq              jq --version
    echo "Database client"
    check psql            psql --version
    if [ "$missing" -ne 0 ]; then
        echo; echo "Install what is missing: see CONTRIBUTING.md, section Tooling." >&2
        exit 1
    fi

# --- local dependencies -------------------------------------------------------------

# Start PostgreSQL for development and tests, and wait until it accepts connections. Creates
# the development secrets key on first use.
deps-up: dev-secrets-key
    {{ compose }} up -d --wait

# Create the git-ignored development secrets key in `.secrets/` if it is missing. Never
# replaces one: a new key would leave every stored credential unreadable.
dev-secrets-key:
    #!/usr/bin/env bash
    set -euo pipefail
    key=.secrets/dev.key
    if [ -s "$key" ]; then exit 0; fi
    mkdir -p .secrets
    chmod 700 .secrets
    (umask 077 && openssl rand -hex 32 > "$key")
    echo "created the development secrets key $key"

# Stop the dependency containers. Data survives in a named volume.
deps-down:
    {{ compose }} down

# Stop the dependency containers and delete their data.
deps-reset:
    {{ compose }} down --volumes

# Apply migrations to the local database.
migrate:
    cargo run -q -p stonefly-server -- migrate

# Run the API locally against the dependency containers.
run-api: dev-secrets-key
    STONEFLY_ENVIRONMENT=local STONEFLY_AUTH=dev STONEFLY_LOG_FORMAT=pretty \
        STONEFLY_SECRETS_KEY_FILE="${STONEFLY_SECRETS_KEY_FILE:-.secrets/dev.key}" \
        cargo run -p stonefly-server -- api

# Run a probe agent locally against `just run-api`'s agent listener. It needs an agent token
# in .secrets/agent.token (or STONEFLY_AGENT_TOKEN_FILE): `cargo run -q -p stonefly-server --
# agent-token create --tenant default --name local --region home` prints one on its last line.
# Loopback is allowed so it can probe a local `stonefly-testorigin`.
run-agent:
    STONEFLY_LOG_FORMAT=pretty \
        STONEFLY_AGENT_CONTROL_PLANE_URL="${STONEFLY_AGENT_CONTROL_PLANE_URL:-http://127.0.0.1:8081}" \
        STONEFLY_AGENT_TOKEN_FILE="${STONEFLY_AGENT_TOKEN_FILE:-.secrets/agent.token}" \
        STONEFLY_AGENT_OPS_LISTEN="${STONEFLY_AGENT_OPS_LISTEN:-127.0.0.1:9091}" \
        STONEFLY_AGENT_FETCH_ALLOW_CIDR="${STONEFLY_AGENT_FETCH_ALLOW_CIDR:-127.0.0.1/32}" \
        cargo run -p stonefly-agent

# --- quality gates --------------------------------------------------------------------

# Runs in the order that fails fastest and needs `just deps-up`. The two Docker-based CI jobs
# stay separate because they take minutes: `just images`, then `just kind-up && just kind-smoke`.
# Every gate of the rust, contracts, web and chart CI jobs.
check: fmt-check lint sqlx-check openapi-check web-client-check test coverage-floor deny machete web-check web-build web-e2e helm-check

# Format all Rust code.
fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all --check

# Clippy with warnings as errors, across every target.
lint:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# Unit, integration and doc tests. Database tests create their own throwaway databases.
test:
    cargo nextest run --workspace --locked --no-tests=warn
    cargo test --workspace --locked --doc

# Line coverage for the workspace, then the floored crates' floors.
coverage: && coverage-floor
    cargo llvm-cov nextest --workspace --locked --summary-only

# The line-coverage floor on each rule crate, the secrets cipher, the fetcher and the agent
# (the same floors as CI).
coverage-floor:
    cargo llvm-cov nextest -p stonefly-domain --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-infra-media --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-infra-crypto --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-infra-http --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-agent-core --locked --fail-under-lines 90 --summary-only

# Advisories, licences, banned crates and sources.
deny:
    cargo deny --log-level error check

# Dependencies declared but never used.
machete:
    cargo machete

# Refresh the committed query metadata after changing a query or a migration.
sqlx-prepare:
    SQLX_OFFLINE=false cargo sqlx prepare --workspace

# Fail when the committed query metadata is stale.
sqlx-check:
    SQLX_OFFLINE=false cargo sqlx prepare --workspace --check

# Regenerate the committed OpenAPI document.
openapi:
    cargo run -q -p stonefly-server -- openapi > api/openapi.json

# Fail when a handler changed without regenerating the OpenAPI document.
openapi-check:
    #!/usr/bin/env bash
    set -euo pipefail
    generated="$(mktemp)"
    trap 'rm -f "$generated"' EXIT
    cargo run -q -p stonefly-server -- openapi > "$generated"
    if ! diff -u api/openapi.json "$generated"; then
        echo "api/openapi.json is stale: run 'just openapi' and commit the result." >&2
        exit 1
    fi

# --- web --------------------------------------------------------------------------------

# Install the frontend dependencies exactly as locked.
web-install:
    cd web && pnpm install --frozen-lockfile

# Regenerate the typed API client from api/openapi.json.
web-client:
    cd web && pnpm run generate:api

# Fail when api/openapi.json changed without regenerating the TypeScript client.
web-client-check:
    #!/usr/bin/env bash
    set -euo pipefail
    generated="$(mktemp -t schema.gen.XXXXXX).ts"
    trap 'rm -f "$generated"' EXIT
    cd web
    pnpm --silent --filter @stonefly/codegen exec openapi-typescript ../../api/openapi.json --output "$generated" >/dev/null
    if ! diff -u src/api/schema.gen.ts "$generated"; then
        echo "web/src/api/schema.gen.ts is stale: run 'just web-client' and commit the result." >&2
        exit 1
    fi

# Lint, format check, type check and unit tests for the frontend.
web-check:
    cd web && pnpm run check && pnpm run test

# The build regenerates src/routeTree.gen.ts; a change means a route was edited without
# committing the regenerated file.
# Production build; fails when the committed route tree is stale.
web-build:
    #!/usr/bin/env bash
    set -euo pipefail
    cd web
    before="$(mktemp)"
    trap 'rm -f "$before"' EXIT
    cp src/routeTree.gen.ts "$before"
    pnpm run build
    if ! diff -u "$before" src/routeTree.gen.ts; then
        echo "web/src/routeTree.gen.ts was stale and the build regenerated it: commit it." >&2
        exit 1
    fi

# Browser tests against the production build with a mocked API (as in CI).
web-e2e:
    cd web && pnpm run e2e

# Vite dev server, proxying /api to `just run-api`.
web-dev:
    cd web && pnpm run dev

# --- images, chart and kind -----------------------------------------------------------

revision := `git rev-parse --short=12 HEAD 2>/dev/null || echo dev`

# Build the images for the local architecture: server, console, probe agent and the fake
# origin.
images: testorigin-image agent-image
    docker build -f Dockerfile.server --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-server:dev .
    docker build -f Dockerfile.web -t stonefly-web:dev .

# Build the probe agent's image for the local architecture.
agent-image:
    docker build -f Dockerfile.agent --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-agent:dev .

# Build the fake origin's image for the local architecture.
testorigin-image:
    docker build -f Dockerfile.testorigin --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-testorigin:dev .

# Builds the image, runs it, follows the live playlist with ffprobe (and ffmpeg, which reports
# non-monotonic timestamps) for 30 s across a wrap of the media loop, and fails on any error,
# corrupt packet or a process running as root. Removes its containers however it ends.
# The fake origin image's acceptance check (task 1.2.4), repeatable.
testorigin-smoke: testorigin-image
    #!/usr/bin/env bash
    set -euo pipefail
    image=stonefly-testorigin:dev
    rendition=720p
    follow=30
    work="$(mktemp -d)"
    containers=()
    cleanup() {
        for container in "${containers[@]}"; do docker rm -f "$container" >/dev/null 2>&1 || true; done
        rm -rf "$work"
    }
    trap cleanup EXIT
    trap 'exit 130' INT TERM
    fail() {
        echo "FAIL: $*" >&2
        for container in "${containers[@]}"; do
            echo "--- logs of $container" >&2
            docker logs "$container" >&2 || true
        done
        exit 1
    }
    # Starts the image with the given arguments and prints its media and control addresses.
    start() {
        local name="stonefly-testorigin-smoke-$$-${#containers[@]}"
        docker run -d --name "$name" -p 127.0.0.1::8080 -p 127.0.0.1::8081 \
            -e STONEFLY_TESTORIGIN_CONTROL_LISTEN=0.0.0.0:8081 "$image" "$@" >/dev/null
        containers+=("$name")
        media="$(docker port "$name" 8080/tcp | head -n1)"
        control="$(docker port "$name" 8081/tcp | head -n1)"
        for _ in $(seq 1 50); do
            curl -fsS --max-time 2 "http://$media/healthz" >/dev/null 2>&1 && return 0
            sleep 0.2
        done
        fail "$name did not answer /healthz"
    }
    newest() {
        curl -fsS --max-time 5 "http://$control/control/streams/demo/faults" \
            | sed -E 's/.*"newest_sequence":([0-9]+).*/\1/'
    }

    start
    container="${containers[0]}"
    docker logs "$container" 2>&1 | grep -q '"segments":"media-directory"' \
        || fail "the image did not serve its rendered media"

    # Non-root: the image's configured user and the process actually running.
    user="$(docker inspect --format '{{{{.Config.User}}' "$container")"
    uid="$(docker top "$container" -o pid,uid | awk 'NR == 2 { print $2 }')"
    [ "$user" = "65532:65532" ] || fail "image user is '$user', expected 65532:65532"
    [ "$uid" = "65532" ] || fail "the process runs as uid '$uid', expected 65532"
    echo "ok: runs as $user (process uid $uid)"

    # Start following when the loop's next wrap (every 16 segments) is 1 to 6 segments past
    # the live edge: the demuxer starts 3 segments back, so the wrap falls inside the window.
    for _ in $(seq 1 80); do
        distance=$(( (16 - $(newest) % 16) % 16 ))
        [ "$distance" -ge 1 ] && [ "$distance" -le 6 ] && break
        sleep 1
    done
    url="http://$media/live/demo/$rendition/index.m3u8"
    ffprobe -v warning -hide_banner -show_entries packet=stream_index,pts_time,flags \
        -of csv=p=0 "$url" >"$work/packets.csv" 2>"$work/ffprobe.log" &
    probe=$!
    ffmpeg -v warning -hide_banner -nostdin -i "$url" -map 0 -c copy -f null - \
        2>"$work/ffmpeg.log" &
    remux=$!
    sleep "$follow"
    # TERM, not INT: a non-interactive shell starts background jobs with SIGINT ignored. Twice:
    # ffmpeg takes the first as "finish up" and only a second one ends a read that is waiting
    # for the next segment. KILL if either is still there after that.
    for signal in TERM TERM KILL; do
        alive=()
        for pid in "$probe" "$remux"; do kill -0 "$pid" 2>/dev/null && alive+=("$pid"); done
        [ "${#alive[@]}" -eq 0 ] && break
        kill -"$signal" "${alive[@]}" 2>/dev/null || true
        sleep 1
    done
    wait "$probe" "$remux" 2>/dev/null || true

    packets=$(wc -l <"$work/packets.csv" | tr -d ' ')
    corrupt=$(awk -F, '$3 ~ /C/' "$work/packets.csv" | wc -l | tr -d ' ')
    # A wrap restarts the timestamps: the video's pts drops by about the loop's 64 s.
    wraps=$(awk -F, '$1 == 0 && $2 != "N/A" { if (seen && $2 < last - 30) n++; last = $2; seen = 1 } END { print n + 0 }' "$work/packets.csv")
    # ffmpeg notes each wrap it rebases (the timestamps restart where the playlist marks
    # EXT-X-DISCONTINUITY); anything else it or ffprobe says is a failure.
    rebased=$(grep -c 'timestamp discontinuity' "$work/ffmpeg.log" || true)
    grep -v 'timestamp discontinuity' "$work/ffmpeg.log" >"$work/ffmpeg-other.log" || true
    [ -s "$work/ffprobe.log" ] && { cat "$work/ffprobe.log" >&2; fail "ffprobe reported problems"; }
    [ -s "$work/ffmpeg-other.log" ] && { cat "$work/ffmpeg-other.log" >&2; fail "ffmpeg reported problems"; }
    [ "$packets" -gt 1000 ] || fail "only $packets packets in ${follow} s"
    [ "$corrupt" -eq 0 ] || fail "$corrupt corrupt packets"
    [ "$wraps" -ge 1 ] || fail "the ${follow} s window did not cross a wrap of the loop"
    [ "$rebased" -eq "$wraps" ] || fail "ffmpeg rebased $rebased times for $wraps wrap(s)"
    echo "ok: followed $url for ${follow} s: $packets packets, $corrupt corrupt, $wraps loop wrap(s); no errors, no non-monotonic timestamps"

    # Synthetic segments, for streams the media was not rendered for.
    start --segments synthetic
    synthetic="${containers[1]}"
    docker logs "$synthetic" 2>&1 | grep -q '"segments":"synthetic"' \
        || fail "--segments synthetic did not take"
    curl -fsS --max-time 5 "http://$media/live/demo/$rendition/index.m3u8" >"$work/synthetic.m3u8"
    segment="$(grep -v '^#' "$work/synthetic.m3u8" | tail -n1)"
    bytes=$(curl -fsS --max-time 10 "http://$media/live/demo/$rendition/$segment" | wc -c | tr -d ' ')
    [ "$bytes" -eq 1399848 ] || fail "synthetic segment $segment is $bytes bytes, expected 1399848"
    echo "ok: --segments synthetic serves $bytes-byte null-packet segments"
    echo "testorigin-smoke passed"

# Lint the chart and validate the rendered manifests against the Kubernetes schemas.
helm-check:
    helm lint deploy/helm/stonefly --strict -f deploy/kind/values.yaml
    helm template stonefly deploy/helm/stonefly -f deploy/kind/values.yaml \
        | kubeconform -strict -summary -kubernetes-version 1.37.0 \
            -schema-location default \
            -schema-location 'https://raw.githubusercontent.com/datreeio/CRDs-catalog/main/{{{{.Group}}/{{{{.ResourceKind}}_{{{{.ResourceAPIVersion}}.json'
    deploy/helm/stonefly/tests/schema-rejects.sh

# STONEFLY_KIND_CLUSTER and STONEFLY_KIND_HOST_PORT (defaults stonefly and 8088) run a second
# cluster beside the usual one; kind-smoke and kind-down read them too.
# The agents' token comes from `stonefly-server agent-token create`, piped into its Secret.
# Create the kind cluster, build and load the images, create the secrets key, install the chart.
kind-up: images
    deploy/kind/up.sh

# End-to-end smoke test against the kind cluster.
kind-smoke:
    deploy/kind/smoke.sh

# STONEFLY_LOAD_STREAMS and STONEFLY_LOAD_SECONDS change the size; the release is restored after.
# E5, a measurement: one agent probes 300 fake origin streams for 15 minutes; prints the cost.
kind-load:
    deploy/kind/load.sh

# Delete the kind cluster.
kind-down:
    kind delete cluster --name "${STONEFLY_KIND_CLUSTER:-stonefly}"

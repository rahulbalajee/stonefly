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

# Line coverage for the workspace, then the rule crates' floors.
coverage: && coverage-floor
    cargo llvm-cov nextest --workspace --locked --summary-only

# The line-coverage floor on each rule crate and on the secrets cipher (the same floors as CI).
coverage-floor:
    cargo llvm-cov nextest -p stonefly-domain --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-infra-media --locked --fail-under-lines 90 --summary-only
    cargo llvm-cov nextest -p stonefly-infra-crypto --locked --fail-under-lines 90 --summary-only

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

# Build the images for the local architecture: server, console, and the fake origin.
images:
    docker build -f Dockerfile.server --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-server:dev .
    docker build -f Dockerfile.web -t stonefly-web:dev .
    docker build -f Dockerfile.testorigin --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-testorigin:dev .

# Lint the chart and validate the rendered manifests against the Kubernetes schemas.
helm-check:
    helm lint deploy/helm/stonefly --strict -f deploy/kind/values.yaml
    helm template stonefly deploy/helm/stonefly -f deploy/kind/values.yaml \
        | kubeconform -strict -summary -kubernetes-version 1.37.0 \
            -schema-location default \
            -schema-location 'https://raw.githubusercontent.com/datreeio/CRDs-catalog/main/{{{{.Group}}/{{{{.ResourceKind}}_{{{{.ResourceAPIVersion}}.json'
    deploy/helm/stonefly/tests/schema-rejects.sh

# Create the kind cluster, build and load the images, install the chart.
kind-up: images
    deploy/kind/up.sh

# End-to-end smoke test against the kind cluster.
kind-smoke:
    deploy/kind/smoke.sh

# Delete the kind cluster.
kind-down:
    kind delete cluster --name stonefly

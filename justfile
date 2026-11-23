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

# Start PostgreSQL for development and tests, and wait until it accepts connections.
deps-up:
    {{ compose }} up -d --wait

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
run-api:
    STONEFLY_ENVIRONMENT=local STONEFLY_AUTH=dev STONEFLY_LOG_FORMAT=pretty \
        cargo run -p stonefly-server -- api

# --- quality gates --------------------------------------------------------------------

# Every gate CI runs, in the order that fails fastest. Needs `just deps-up`.
check: fmt-check lint sqlx-check openapi-check test deny machete web-check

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

# Line coverage, with a floor on the domain crate (same floor as CI).
coverage:
    cargo llvm-cov nextest --workspace --locked --summary-only
    cargo llvm-cov nextest -p stonefly-domain --locked --fail-under-lines 70 --summary-only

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

# Lint, format check, type check and unit tests for the frontend.
web-check:
    cd web && pnpm run check && pnpm run test

# Vite dev server, proxying /api to `just run-api`.
web-dev:
    cd web && pnpm run dev

# --- images, chart and kind -----------------------------------------------------------

revision := `git rev-parse --short=12 HEAD 2>/dev/null || echo dev`

# Build both images for the local architecture.
images:
    docker build -f Dockerfile.server --build-arg STONEFLY_BUILD_REVISION={{ revision }} -t stonefly-server:dev .
    docker build -f Dockerfile.web -t stonefly-web:dev .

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

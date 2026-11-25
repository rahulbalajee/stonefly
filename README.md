# Stonefly

Stonefly watches live video streams from the outside, the way a viewer would, and tells you
within seconds when one stops working.

The stonefly is the insect biologists use to judge the health of a stream: it is the first
to disappear when the water goes bad.

## Status

Phase 0, foundations: the workspace, quality gates, CI, and one vertical slice through every
layer (a signed-in user read from PostgreSQL and shown in the console). Stream probing
arrives in Phase 1. The plan and its phases are summarised in
[docs/architecture.md](docs/architecture.md).

## Quick start

You need Docker running and the tools that `just doctor` lists
([CONTRIBUTING.md](CONTRIBUTING.md#tooling) says how to install them).

```sh
just doctor          # every tool present, with its version
just deps-up         # PostgreSQL on localhost:55432, a dev secrets key in .secrets/
just migrate         # apply the schema
just run-api         # API on :8080, operations endpoints on :9090
just web-install     # once
just web-dev         # console on http://localhost:5173, proxying /api to :8080
```

The whole stack on a local Kubernetes cluster, built from the same Helm chart as a deployed
environment:

```sh
just kind-up         # cluster, Gateway, PostgreSQL, secrets key, images, chart, fake origin
just kind-smoke      # end-to-end checks, including a real browser
open http://localhost:8088
just kind-down       # remove the cluster
```

Before you push: `just check` runs every gate of the rust, contracts, web and chart CI
jobs. The two Docker-based jobs take minutes and run separately: `just images`, then
`just kind-up && just kind-smoke`.

## Layout

```
crates/
  domain/           pure types and rules: no I/O, no async
  application/      use cases and the ports (traits) they need
  infra-postgres/   PostgreSQL adapters, migrations runner
  infra-crypto/     the cipher that seals auth profile credentials (ADR 0014)
  api/              HTTP transport: routes, problem documents, middleware, OpenAPI
  telemetry/        logging, metrics, shutdown signals
  testkit/          fakes for every port, and the fake origin (synthetic live HLS with faults)
bins/
  stonefly-server/  composition root: `api`, `migrate`, `openapi`
  stonefly-testorigin/  the fake origin as a process, for kind, demos and the soak test
migrations/         SQL migrations, forward only
.sqlx/              offline query metadata (`just sqlx-prepare`)
api/openapi.json    the API contract, generated and committed (`just openapi`)
web/                the console: React, TypeScript, Vite
deploy/
  helm/stonefly/    the Helm chart, with a strict values schema
  kind/             local cluster: config, Gateway, PostgreSQL, scripts
  local/            dependency containers for the inner loop
docs/               architecture and decision records
```

## Endpoints

| Path | Port | Purpose |
|---|---|---|
| `/api/v1/*` | 8080 | the public API |
| `/api/openapi.json`, `/api/docs` | 8080 | the API contract and its reference page |
| `/livez` | 9090 | the process is up (never checks dependencies) |
| `/readyz` | 9090 | ready for traffic: database reachable, not shutting down |
| `/metrics` | 9090 | Prometheus metrics |

Port 9090 is never routed through the Gateway.

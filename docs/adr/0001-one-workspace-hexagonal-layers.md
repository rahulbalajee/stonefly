# 0001. One Cargo workspace, hexagonal layers, two binaries

- Status: accepted
- Date: 2026-11-23

## Context

Stonefly has four runtime roles with different scaling and failure profiles: the API, the
engine (timers, outbox, rollups), the probe agent and the analyze agent. One person maintains
it. Separate repositories or services per role would add version skew between parts that
share one domain model.

## Decision

- One Cargo workspace and one release. Two binaries: `stonefly-server` (roles `api`,
  `engine`, plus `migrate` and `openapi`) and `stonefly-agent` (roles `probe`, `analyze`).
- Crates follow ports and adapters. `domain` holds pure types and rules (no I/O, no async).
  `application` holds use cases and the port traits they need. `infra-*` crates implement
  ports. `api` is the HTTP transport. `testkit` holds fakes for every port.
- Dependencies point inward. The compiler enforces it: `domain` and `application` do not
  depend on sqlx, axum or reqwest.
- Ports are object safe (`Arc<dyn Port>`, via `async-trait`), so the composition root picks
  adapters at runtime and tests swap in fakes.
- Every mutating repository method takes its audit entry and writes it in the same
  transaction.

## Consequences

The agent binary links no database code, and the API image carries no ffmpeg. Adding a role
is a subcommand, not a service. `async-trait` boxes futures on port calls; the cost is
negligible next to network and database latency, and it goes away when native async trait
objects stabilise.

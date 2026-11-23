# 0009. Use jiff for dates, times and durations

- Status: accepted
- Date: 2026-11-23

## Context

The plan chose chrono. During Phase 0, `cargo deny` reported chrono as unmaintained
(RUSTSEC-2026-0543) and humantime with it (RUSTSEC-2026-0542). The advisory recommends jiff
or time. Phase 2 needs schedules in local time zones that stay correct across daylight saving
changes.

## Decision

jiff everywhere: `jiff::Timestamp` in the domain, `jiff::SignedDuration` for configuration
durations (it parses `500ms`, `5s`, `2m 30s`). The `jiff-sqlx` crate converts at the
PostgreSQL adapter only. The OpenAPI schema describes timestamps explicitly
(`#[schema(value_type = String, format = DateTime)]`) because utoipa has no jiff 1.x
integration yet.

`time` was the alternative. It has native sqlx and utoipa support but no time zone database,
which the schedule feature would then need from another crate.

## Consequences

A maintained, time zone aware library with one type per concept. Queries name the jiff-sqlx
type in column overrides (`created_at as "created_at: Timestamp"`) and bind with
`.to_sqlx() as _`. A crate added later that depends on chrono will fail `cargo deny` and needs
a decision then.

# 0002. PostgreSQL is the only stateful dependency

- Status: accepted
- Date: 2026-11-23

## Context

The tool stores configuration, current state, incidents, an outbox and time series of probe
observations. The expected scale (about 2,000 endpoints polled every 6 seconds) is roughly 29
million raw rows a day, kept 48 hours.

## Decision

PostgreSQL holds everything durable: configuration, state, incidents, the outbox, sessions,
and observations in daily partitions with rollups computed by the engine. Live updates use
`LISTEN/NOTIFY`. Observation storage sits behind a repository trait.

No Kafka, NATS, Redis or ClickHouse until a measurement shows PostgreSQL cannot carry the load.

## Consequences

One thing to operate, back up and secure. Health is judged inside one transaction, so there
is no consumer lag and no duplicate transition. If observation volume outgrows PostgreSQL, a
column store becomes an adapter behind the existing trait.

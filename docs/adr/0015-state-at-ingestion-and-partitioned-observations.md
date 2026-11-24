# 0015. Judge at ingestion from stored state; partition observations by time

- Status: accepted
- Date: 2026-11-24

## Context

Health is judged at ingestion (master plan 4.2): the API replica that receives a report runs the
pure state machine on it and records any status change in the same transaction. The state
machine needs memory between reports (recent reads per rendition, live-edge lag history, runs
of failures), and any replica may receive the next report, so that memory cannot live in one
process.

Observations are the largest data by far. At 2,000 endpoints, one row per reload round and one
per sampled segment come to about 29 million polls and 17 million samples a day. The console
needs recent detail (the last hours, per poll), longer trends (per minute for weeks, per hour
for years), and the probe's egress (bytes downloaded). Deleting expired rows one by one at that
rate would cost more than writing them.

## Decision

**State in a row.** `endpoint_state` holds each endpoint's status, reason, check results, the
time it goes stale, and the state machine's memory as JSON in a versioned format
(`EndpointState::MEMORY_FORMAT`). Ingestion, per endpoint and batch, in one transaction:

1. share-lock the assignment row and check the report's agent and generation (ADR 0013);
2. create the state row if the endpoint has none, then lock it `FOR UPDATE`;
3. skip a batch id already stored;
4. restore the state, run the state machine, and write the polls and samples, the new state,
   one `status_changes` row per transition, the channel's status (under the channel state
   row's lock), and a `pg_notify` per change, delivered only if the transaction commits.

Two replicas ingesting for one endpoint take turns on the row, so a transition is recorded
once. A memory in another format resumes from the status alone (`EndpointState::resume`): no
transition is invented, and nothing is judged across what was lost. JSON numbers are written
and read back exactly (`serde_json`'s `float_roundtrip`): a speed ratio one bit off can land on
the other side of a threshold, which the round-trip property test found.

**Staleness.** Each state row carries `stale_after`: its last observation plus the staleness
window, max(3 x target duration, 15 s). The engine claims rows past it one per transaction with
`FOR UPDATE SKIP LOCKED`, so it never waits for an ingestion and two engines never expire one
endpoint twice, and turns them `unknown`, stamped at the end of the window.

**Observations.** `probe_polls` has one row per endpoint and reload round: the ladder read (when
the round had one) and the round's rendition reads as a JSON array, as the agent sent them
(already redacted), with the status judged after the round, the largest live-edge lag, failed
reads and bytes. `segment_samples` has one row per timed segment download. Both are range
partitioned by day on the observation time and kept 48 hours.

**Rollups.** `endpoint_minute` (daily partitions, 90 days) and `endpoint_hour` (monthly
partitions, 24 months) hold the worst status, the polls at each status, failed reads, samples
and failed samples, the largest lag and speed ratio, and bytes downloaded. A minute is computed
from the raw rows 2 minutes after it closes and the last 5 minutes are recomputed on each pass
for late observations; an hour from its minutes once all of them are done. Every write is an
upsert of a whole bucket, so recomputing gives the same row; each rollup's progress row is
locked with `SKIP LOCKED`, so one engine does a turn and the other skips it. A pass covers at
most an hour of minutes, so catching up after an outage never becomes one huge statement.

**Partitions.** The engine creates partitions from two days behind to three days ahead, and
drops a partition once its whole range is past retention: retention is a `DROP TABLE`, never a
`DELETE`. There is no default partition: a row outside every partition fails loudly instead of
landing where retention never reaches. Partition names are computed, never taken from input,
and checked to be plain identifiers before they reach DDL. Maintenance runs at engine start and
hourly, under an advisory lock.

## Consequences

- Any replica can ingest any report, and a replica that dies mid-transaction loses nothing: the
  transaction rolls back and the agent retries the batch.
- Each report costs a row lock and a JSON read and write of the memory (a few kilobytes). At
  2,000 endpoints reporting every few seconds that is hundreds of small transactions per second.
  Polls and samples are inserted one statement per table per report: one report of 500 polls
  and 500 samples took about 50 ms in a debug build against a local PostgreSQL (the ingestion
  test prints it).
- Changing the memory format bumps `MEMORY_FORMAT`; endpoints then resume from their status
  once, with no false transitions.
- A fresh install has no partitions until the engine first runs, so ingestion fails until
  then; the engine creates them at start.
- Revisit the raw retention or the partition size if a day's partition grows past what a
  vacuum handles comfortably, or move raw observations out of PostgreSQL (ADR 0002) if a
  measurement says so.

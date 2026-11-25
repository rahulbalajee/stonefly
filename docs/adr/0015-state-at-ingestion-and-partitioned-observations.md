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
once. JSON numbers are written and read back exactly (`serde_json`'s `float_roundtrip`): a
speed ratio one bit off can land on the other side of a threshold, which the round-trip
property test found.

**The memory's format.** The memory is the serde form of `EndpointState` and of everything it
holds, and `EndpointState::MEMORY_FORMAT` names that form: the row stores the number beside the
JSON. The rule: any change to the stored form raises the number in the same change. That is a
field added, removed, renamed or retyped, an enum variant added, a serde attribute changed, or a
stored value that keeps its shape but changes its meaning; a rule that only reads the memory
differently does not need it. No deployed build has stored a memory yet, so format 1 is the
form this ADR first stores, timeline breaks included, and the rule binds every change from
here on (the per-rendition high-water marks in flight among them).

A test enforces it (`crates/domain/src/probe/state/memory_format.rs`). It builds a
representative state with struct literals, so a stored field added, removed or renamed stops it
compiling; it matches every stored enum without a wildcard, so a new variant does too; it pins
the stored JSON in an insta snapshot named after the format; and it pins a digest of that JSON
per format in a list that is appended to, never edited. Re-recording the snapshot alone cannot
make a changed form pass.

Reading a row back, only this build's number is decoded. A row of a format above this
build's that a newer build wrote within the last 60 s belongs to that build (a rollout in
progress): this build neither reads nor writes it. Ingestion refuses the report with 503
`unavailable`, logged and counted in `stonefly_state_newer_format_refusals_total`, so the
agent sends the batch again (to a replica of the newer build, or here later; what was stored
of the batch is then a duplicate), and the staleness pass leaves the row to the newer build's
engine. Setting it aside instead would have the newer build set this build's memory aside in
turn, each time a report moved between them. A row of an earlier format, one a newer build
stopped writing more than 60 s ago (it was rolled back), one of a number below 1, or one of
this build's number that does not decode is never decoded blindly: it is set aside, and the
endpoint resumes with a fresh state (`EndpointState::resume`). It reads
`unknown` while its checks measure afresh and is never left `down`, or `up`, on measurements
it can no longer show. Leaving the stored status is a status change like any other, recorded
in the same transaction with the reason "measuring afresh: ..." and stamped at the last
observation the lost memory had seen, so the history of changes stays continuous, the next
report's changes come after it, and the channel's status follows. Each set-aside is logged (a
warning with the endpoint, the stored and current formats and the cause) and counted in
`stonefly_state_memory_resets_total`, labelled `cause` (`older_format`, `unknown_format`,
`undecodable`, and `config_changed`, below) and `source` (`ingest`, `staleness`, `config`). The
decoding error itself is not logged:
it can quote stored values, rendition URIs among them, and those may carry a path token.

Old memories are set aside rather than migrated: an upgrade per format would be code to write
and test for every rule change, to save memory that rebuilds itself within minutes, and
measuring afresh is already what happens after a gap in observations.

**A new probe configuration measures afresh.** The memory describes what the endpoint's
configuration read, so an update that changes what is read, or how it is judged, sets it aside
in the update's own transaction, as an unreadable memory is set aside: the endpoint reads
`unknown` ("measuring afresh: the endpoint's probe configuration changed"), never `down` or
`up` on measurements of the old configuration, with the change recorded (source `config`,
stamped at the update, never before the status it leaves began) and the channel's status in
step, logged and counted in `stonefly_state_memory_resets_total{cause="config_changed",
source="config"}`. The same transaction moves the assignment's generation on (ADR 0013), so
reports of sessions still running the old configuration, a batch in flight included, are
fenced instead of being judged into the fresh memory; the agent restarts the session on the
new assignment. Probe-relevant (`Endpoint::probes_differently`) are:

- the source: its kind and its configuration, the stream URL among them. Another URL may be
  another stream, origin or CDN, and nothing tells the server when it is not, so sequence
  numbers, lag history and failure runs read from the old one say nothing of it;
- the format: another reader, another snapshot (fixed when the endpoint is created today, and
  listed so that an update path added later cannot miss it);
- the probe profile: it decides which renditions are read and every threshold the memory was
  judged against, and one profile's verdicts over another's history is how a Light profile
  once counted renditions it never read.

Not probe-relevant, so the measurements and the generation stay: the name and labels (what
people call and group it), `enabled` (disabling stops the reports, and the staleness pass
already forgets the measurements; enabling assigns it with a new generation), and the auth
profile, which profile it is and what that profile holds. A credential decides whether the
origin answers, not what the stream is: measurements of the live edge stay true under another
token, a failure run caused by a wrong credential ends at the first successful read after the
fix, and rotating a credential, routine on some CDNs, must not blind the live-edge trend for
minutes each time. The agent still restarts its session on any change of the assignment's
`config_version`, credentials included. A memory a newer build wrote is set aside all the
same (the change voids it whatever its format); that build then sets this build's fresh memory
aside once more, an extra count during a rollout only.

**Staleness.** Staleness is counted on the server's clock, because the engine compares it with
its own. Each state row carries `last_heard_at`, the newest observation on the server's clock:
its time corrected by the clock offset the agent reported (ADR 0013), never later than when the
report arrived, and never moved back by an older batch. `stale_after` is that plus the
staleness window, max(3 x target duration, 15 s). Counted from the agent's own times instead,
an agent whose clock ran 10 to 15 s behind had its endpoints expired between two reports, which
wipes the history a slow starve is caught by; counted from arrival, a batch retried after an
outage would make an endpoint look fresh for a window it has no news of. A delayed batch is
still judged (its reads are real) and is stale again at the next pass. The engine claims rows
past `stale_after` one per transaction with `FOR UPDATE SKIP LOCKED`, so it never waits for an
ingestion and two engines never expire one endpoint twice, and turns them `unknown`, stamped
at the end of the window.

**Status history stays in order.** A change is stamped with the time of the observation that
caused it, but never before the status it leaves began: a batch delayed past a change to
unknown records its change at that change, so the history ordered by time ends on the status
in force and `status_since` never moves backwards.

**Change ids are not a commit-order cursor.** A `status_changes` id is a UUIDv7 minted inside
the transaction that records the change, and it is the live event stream's event id. Two such
transactions commit in either order, so a change can become visible after one with a later id
was already read: "every change with `id > X`" misses it. A reader resuming after event X
therefore reads from X's time less a lookback window (60 s) and drops the changes it already
has (ADR 0017, on the event stream's branch). That holds only while every change commits within
the window after its id's time, so the window rests on a bound, not on luck: every transaction
that may record a change (ingestion, the staleness pass, an endpoint update or delete) runs
under `SET LOCAL transaction_timeout` at `STATUS_TRANSACTION_TIMEOUT`, 15 s
(`crates/infra-postgres/src/state.rs`), set as its first statement, before any id is minted.
PostgreSQL (17 and later; we run 18) ends a transaction that runs past it by closing its
session, so it rolls back and nothing of it is announced; the caller retries as after any
outage: the agent sends the batch again (503), the engine's next pass takes the endpoint
again, an operator's write answers 503. Lock queues, a stalled connection or a slow failover
then cost a retry, never a change committed late enough to fall outside a resume. The window
also covers the clock skew between the replicas that mint ids (45 s of room; NTP keeps it to
milliseconds). The real lag is measured: `stonefly_status_change_commit_lag_seconds`, a
histogram of the time from each change's id to its transaction's commit, on the minting
process's monotonic clock. A lag nearing the bound means transactions are close to being cut
(each cut costs a retry): revisit the bound and the lookback together then. The exact fix,
should a bound stop being enough, is to store `pg_current_xact_id()` with each change and
resume from a `pg_snapshot_xmin` watermark.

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
hourly, one engine at a time (a session advisory lock).

Upkeep never asks for a lock that inserts or reads of a partitioned table conflict with. Such a
request waits behind any long reader, and every insert then queues behind the request, so
ingestion would stall for as long as the reader runs. A new partition is created as a table of
its own and then attached: `ATTACH PARTITION` takes SHARE UPDATE EXCLUSIVE on the parent, where
`CREATE TABLE ... PARTITION OF` takes ACCESS EXCLUSIVE. An expired partition is detached with
`DETACH PARTITION ... CONCURRENTLY` (SHARE UPDATE EXCLUSIVE, then a wait for the transactions
already using the table, which blocks no new one), and its table is then dropped on its own; a
plain detach, or dropping an attached partition, would take ACCESS EXCLUSIVE on the parent.
Each table's creates are one short transaction and each detach and drop is its own statement
(a concurrent detach cannot run inside a transaction block), on a session of their own with
`lock_timeout` at 1 s. A step that waits longer (a detach held up by a long reader, a DBA's
DDL) gives up and is left for the next pass, listed as deferred and logged as a
warning. A detach that gave up stays pending; a table has at most one, and its other detaches
wait until the next pass finishes it with `DETACH PARTITION ... FINALIZE`. Creating partitions
goes on meanwhile. A table a pass left detached but not dropped (it was interrupted) is dropped
by a later pass once its range is past retention, or attached again if it is still inside it.
A test holds a reader open on the raw table: upkeep queues no lock on any partitioned table,
an insert meanwhile is not held up, and the drops complete on the pass after the reader ends.

## Consequences

- Any replica can ingest any report, and a replica that dies mid-transaction loses nothing: the
  transaction rolls back and the agent retries the batch.
- Each report costs a row lock and a JSON read and write of the memory (a few kilobytes). At
  2,000 endpoints reporting every few seconds that is hundreds of small transactions per second.
  Polls and samples are inserted one statement per table per report: one report of 500 polls
  and 500 samples took about 50 ms in a debug build against a local PostgreSQL (the ingestion
  test prints it).
- Raising `MEMORY_FORMAT` costs every endpoint its measurements once, at its first report
  after the deploy: each reads `unknown` and measures afresh, which takes minutes (the
  live-edge trend needs up to its 150 target duration window). A stream that is down shows
  `unknown`, then `down` again once its checks have measured it. Such a deploy shows as a burst
  of `stonefly_state_memory_resets_total{cause="older_format"}`; any other cause outside a
  rollout is a stored form changed without a new number, or a damaged row.
- While builds of two formats run side by side (a rolling deploy), the older build refuses
  the reports of endpoints the newer one judges, and an agent sends one batch at a time, so an
  agent whose connection stays on an older replica stops delivering until the retry reaches a
  newer one, the older replica goes, or the newer build has not written the row for 60 s and
  the older takes it over (setting it aside once, `unknown`, never `down`). Its endpoints can
  read `unknown` meanwhile once their staleness window passes. After a rollback the older
  build takes every such row over 60 s after the newer build last wrote it.
- A fresh install has no partitions until the engine first runs, so ingestion fails until
  then; the engine creates them at start.
- A reader that never ends (a stuck console query, a session left idle in a transaction) holds
  the expired raw partitions back: each pass warns, and the drops finish on the first pass
  after it ends. Creating is not held back, and partitions exist three days ahead, so
  ingestion does not notice.
- Revisit the raw retention or the partition size if a day's partition grows past what a
  vacuum handles comfortably, or move raw observations out of PostgreSQL (ADR 0002) if a
  measurement says so.

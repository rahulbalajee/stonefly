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
per sampled segment come to about 35 to 63 million polls and 17 million samples a day (sizing
below). The console needs recent detail (the last hours, per poll), longer trends (per minute
for weeks, per hour for years), and the probe's egress (bytes downloaded). Deleting expired
rows one by one at that rate would cost more than writing them.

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
differently does not need it. No deployed build has stored a memory yet; format 1 was the form
this ADR first stored, timeline breaks included, format 2 stores the live-edge history
(progress points and lag samples) as arrays of nanoseconds ("Ingestion's throughput"), and
format 3 adds what telling stale CDN copies from restarts remembers (ADR 0012): whether copies
were seen out of step, the latest stale copy, where reads placed each newest segment, when the
newest segment was last listed, and each progress point's two arrival bounds, stored as
nanoseconds from the read's start. Format 4 keeps format 3's shape and changes what a rendition
key means: no longer the URI as the ladder lists it, but its last two path segments with any
that may carry a credential replaced (ADR 0016, "Rendition keys"), so a format 3 memory would
name renditions by keys this build never makes, and may hold a path token in them; setting it
aside also drops those tokens from the row at the endpoint's next report. Format 5 adds what
the severity model stores (ADR 0012, "Severity"): each check result keeps the severity it was
judged with, under the six check kinds that came with it (`timestamps_ahead`, `latency_high`,
`window_short`, `target_duration_inflated`, `segment_exceeds_target`, `spec_breach`), each
specification warning keeps its code, and each read the longest segment it lists and the
segments a delta update skipped; a format 4 memory holds none of these, so its endpoints
measure afresh once, as the consequences below describe. The rule binds every change from
here on.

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
new assignment. Probe-relevant (`Endpoint::probing_change`) are:

- the source: its kind and its configuration, the stream URL among them. Another URL may be
  another stream, origin or CDN, and nothing tells the server when it is not, so sequence
  numbers, lag history and failure runs read from the old one say nothing of it;
- the format: another reader, another snapshot (fixed when the endpoint is created today, and
  listed so that an update path added later cannot miss it);
- the probe profile's kind: it decides which renditions are read and every threshold the
  memory was judged against, and one profile's verdicts over another's history is how a Light
  profile once counted renditions it never read.

A move between two probe profiles of one kind, like a change of a profile's severities, is
judgement only and skips this reset: ADR 0022.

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
has (ADR 0017). That holds only while every change commits within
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
(already redacted) once ingestion has scrubbed them (below), with the status judged after the
round, the largest live-edge lag, failed reads and bytes. `segment_samples` has one row per
timed segment download. Both are range partitioned by day on the observation time and kept 48
hours.

**Records are scrubbed before they are stored.** The agent redacts and scrubs every record it
sends (ADR 0016); ingestion is the server's line behind it, for an agent that missed a value (an
older or faulty build, a field its scrub does not cover). Before a report is judged, every
record stored (each ladder and rendition read, each sample's request) and the free text the
state machine keeps (a failure's detail and a playlist warning, which reach the endpoint's
reason, checks and memory) has every value of the endpoint's auth profile credential replaced
by `REDACTED`, as sent or percent-encoded once, ignoring ASCII case: the redactor the public
reads use. The public reads still scrub on read, so a row an earlier build stored is shown
clean too. The ingestion window (ADR 0013) is applied first: an observation it drops is neither
scrubbed nor stored, and a report it leaves empty opens no credential.

Opening a credential costs a database read and an AES-GCM open, more than a report should pay,
so `IngestScrubber` caches each one it opens by tenant, auth profile and the generation of its
sealed secret (`secret_generation`, which moves only when the credential is replaced). One
statement per batch (`IngestStore::credential_keys`, by primary key, outside ingestion's
connection limit) reads every reporting endpoint's profile and generation; only a generation
not yet cached is opened. The cache keeps the generation it actually opened, so a credential
replaced between that read and the open is found by the next batch instead of opened again.
Neither a replaced credential nor another auth profile moves the assignment's generation
(above), so reports a session made with the previous credential are still accepted for a
while: for `RETIRED_CREDENTIAL_KEPT`, 6 minutes (past the 5-minute ingestion window), after this
process first sees an endpoint move off a credential (replaced, another profile, or none), that
credential's values are looked for too. Only values this process opened can be: a replica
started after the move never knew them and has the agent's redaction alone for those reports.

A credential that does not open (no key for it, a damaged row) never stops ingestion: the
observation is judged and stored with its status and counts, and the parts of its records that
can carry a value are withheld, never stored as they came (each request record null, each
failure's detail and warning's message empty; times, statuses, kinds and rendition keys stay).
The same holds while reports made with a credential that never opened may still arrive. Each
such report is logged and counted in `stonefly_ingest_records_withheld_total`, and the open is
retried after `UNOPENED_CREDENTIAL_RETRY` (30 s), not on every batch. Past 4,096 cached
credentials the cache starts afresh, and past 65,536 endpoints it forgets which credential each
used before, as a restart would.

The scrub's own cost is measured apart from the database, where the end-to-end benchmark's
noise would hide it: `what_the_ingestion_scrub_costs_per_report` (in `ingestion_load`, ignored
by default, no database) scrubs a fixed live report of 8 observations, which the agent already
redacted, of a credential with a query value, a header, a cookie and a bearer token. In a
release build on an Apple laptop the best of five runs of 2,000 takes 10.7 to 11.0
microseconds a report (about 1.4 a record), against about 1.3 ms of a connection per report
("Ingestion's throughput"): under 1 %. After a move, the union of the current and retired
credentials is built again for each report until the retired ones expire, a few microseconds
more.

**Rollups.** `endpoint_minute` (daily partitions, 90 days) and `endpoint_hour` (monthly
partitions, 24 months) hold the worst status, the polls at each status, failed reads, samples
and failed samples, the largest lag and speed ratio, and bytes downloaded. A minute is computed
from the raw rows 2 minutes after it closes and the last 5 minutes are recomputed on each pass
for late observations; an hour from its minutes once all of them are done. Every write is an
upsert of a whole bucket, so recomputing gives the same row; each rollup's progress row is
locked with `SKIP LOCKED`, so one engine does a turn and the other skips it.

A pass reads every endpoint's raw rows of its minutes in one statement, under the engine's
statement timeout (10 s by default), so it is bounded by work: it recomputes the 5-minute window
behind its progress and moves on by at most 15 minutes (`MAX_PASS_ADVANCE`), counted from where
it stopped, so every pass makes progress whatever the recompute window. After an outage the
passes, every 30 s, catch up 15 minutes each, 30 times real time. Both raw tables carry a BRIN
index on the observation time (`autosummarize` on, so each block range is usable once it
fills): rows arrive close to time order, the index takes kilobytes a day, and a pass reads only
its minutes' pages instead of the whole day's partition. Measured at the plan's scale (2,000
endpoints, 1.2 million polls and 0.72 million samples an hour, rows shaped like ingestion's,
three hours in the day's partition, the `rollup_load` benchmark in a release build against
PostgreSQL 18 in Docker on a laptop): before, an hour of minutes in one pass took 5 to 9 s and
read both partitions whole (537,000 pages of polls for 1.2 million of their 3.8 million rows),
growing with the partition through the day until a catch-up pass would hit the timeout, roll
back and never move on; after, a 20-minute pass reads its 57,000 pages through the BRIN index and
takes 1.7 to 1.9 s cold and 0.9 s warm, and a steady pass of 5 minutes 0.2 to 0.3 s.

**Ingestion's throughput.** Each endpoint report is one transaction on one connection with
the state row locked and the fence checked, so a report's cost is mostly fixed: reading,
judging and writing back the endpoint's memory. A report takes five round trips: `BEGIN` with
the transaction's time bound (one simple query), the fence, the state row locked (created and
locked again only on the endpoint's first report), one statement of data-modifying CTEs that
writes the polls, the samples and the state together, and `COMMIT`; a status change adds its
statements. The pool checks a connection it hands out only when it sat idle for a second or
more, instead of on every acquire. The memory is a `json` column (stored as the text it
arrives as: nothing queries into it, and `jsonb` would parse it on every write and print it on
every read) compressed with lz4, read and written as text straight to and from the state, and
its live-edge history (progress points and lag samples, most of its bytes) is stored as arrays
of nanoseconds. A busy eight-rendition ladder with `EXT-X-PROGRAM-DATE-TIME` keeps 74 KB of
text (8.7 KB stored), from 150 KB of `jsonb`, measured in format 2; format 3's arrival bounds
add two numbers of about ten digits to each of its 488 progress points, roughly 11 KB more
text (estimated, not re-measured).

A batch's reports run side by side, each in its own transaction on its own endpoint, so no
endpoint's observations change order: up to `STONEFLY_INGEST_BATCH_CONCURRENCY` at once, started
in the batch's order, each on a task of its own (judging and the memory's coding spread over
the runtime's threads, and a report runs to its end even if the request is dropped). Every
report runs to its end when another fails; outcomes come back in the batch's order, and a
failure answers the batch after all have run, so the agent's retry finds the others stored.
Across all batches ingestion holds at most `STONEFLY_INGEST_CONNECTIONS` connections; a report
that waits longer than `STONEFLY_DB_ACQUIRE_TIMEOUT` for one answers 503 for a retry. The
server refuses to start unless ingestion leaves at least two of `STONEFLY_DB_MAX_CONNECTIONS`
to everything else (the public API, the agents' polls and heartbeats) and a batch's
concurrency is within ingestion's. Defaults: 6 and 6 of a pool of 10. Size the pool to the
database's `max_connections` divided among the replicas, less the engine's connections and
some for administration; ingestion's share then follows.

Measured with the `ingestion_load` benchmark (release build, 300 endpoints at a 2 s target
duration, 1,250 observations a second, warm state through ingestion itself; PostgreSQL 18 in
Docker Desktop on an Apple laptop, a prepared `select 1` round trip 0.27 ms mean): one report
after another with ten round trips and the memory as `jsonb` managed 73 to 76 reports a second
(13 ms each, 0.2 to 0.4 times the load), and 127 to 138 with five round trips; then, at 6
connections, 763 to 777 reports a second with audio half a target duration apart from video (the
worst case, about 310 reports a second as the agent then cut its batches: 2.3 to 2.5 times the
load) and 718 to 776 in step (3.9 to 4.2 times), with 5.3 ms of client time per report. More
connections do not help on this machine: Docker's virtual machine is then the limit, moving the
memory both ways. A report then carried 4 observations and cost the same as one of 20, so the
agent's cadence was the remaining lever, and the agent now gathers each endpoint's observations
into one report (its 2 s window, about 8 observations; in a backlog up to 20, the endpoints
taking turns oldest first; ADR 0013's batches of up to 500 are unchanged). Its batches, replayed
by the benchmark as the agent's uploader cuts them (8.3 observations a report and 60 reports a
batch live, 16.4 and 30 in a backlog, the shapes the agent's own tests measure from the same
load), into ingestion built as the server builds it, its scrub included (every endpoint on an
auth profile whose static credential has a query value, a header, a cookie and a bearer token,
so every record is looked through for each), at 6 connections over two runs: live, 5,451 to
5,629 observations a second with audio apart (4.4 to 4.5 times the load, about 150 reports a
second against 653 to 675 the server took) and 5,217 to 5,634 in step (4.2 to 4.5 times); in a
backlog, 10,041 to 10,314 (8.0 to 8.3 times). A real 5-minute backlog (374,700 observations)
drained in 38.9 and 39.5 s of ingestion, so with 1,250 a second still arriving the queue empties
45 to 46 s after the agent starts sending. Before the scrub the same cut measured 4.0 to 4.6
times live, 7.3 to 8.1 in a backlog and a 39.0 to 41.6 s drain: the scrub (about 11
microseconds a report, and one statement a batch for the endpoints' credential generations, 0.4
to 0.5 ms) is inside the run-to-run noise. The machine's other load moves these figures more
than the scrub does: runs while other builds loaded it fell, with and without a credential alike,
as low as 3.0 times live and to drains of 70 and 96 s. Without the scrub, the cut before (200 in
arrival order live, 500 in a backlog) managed 1.7 and 2.1 times and a 280 s drain; backlog
reports of 8 or 40 instead of 20 managed 6.2 and 13.5 times. In production the round trip to a
managed PostgreSQL in the same region is similar or longer and there is no virtual machine in
between; budget by the per-report figure (about 1.3 to 1.8 ms of a connection for each report,
whatever it carries).

**The agent's upload buffer.** While the control plane cannot take observations the agent
holds them, up to `STONEFLY_AGENT_UPLOAD_BUFFER` observations and
`STONEFLY_AGENT_UPLOAD_BUFFER_BYTES` bytes as they are held, and never past the 5 minutes
ingestion accepts; past a cap the oldest are dropped and counted. Held as they arrive, 5
minutes of the worst case above did not fit an agent: 375,000 observations, measured with the
agent's `buffer_memory` test (release build, the worst-case load as a session reports it, a
request record with every read and sample) at 986 B of JSON and 1,186 B of heap each, 424 MiB
of heap and, on macOS, 555 to 565 MiB more resident memory once the oldest age out: over the
chart's 512Mi limit before the 150 MiB that E5's 300 streams (three renditions at 4 s) take.
So an observation that has waited 10 s, and so missed the batch it was made for, is
compressed with others of its age in a block of about 1,000; what batching, fencing, ageing
and the caps read of it (when it arrived, its endpoint, generation, clock offset, count and
size) stays beside the block, so only taking a batch opens one, once for the batch. A block is
freed with the last observation it holds; the caps and the age limit drop the oldest
observation first, between sends, so the oldest block empties first. A healthy agent sends
everything within a few seconds and compresses nothing. The batch id, the fences, the batch
caps and the halving of refused batches are as before, and what a halving puts back stays
plain until it goes again (it is never more than a batch); a batch taken from blocks is sent
again as it was.

The codec was measured on 300 s of the worst case (374,700 observations, 367 MiB of JSON,
blocks of about 1,000, numbers jittered as reads vary): LZ4 (`lz4_flex` 0.14, pure Rust, built
with its safe code only) compresses it 6.0 times at 1.3 GB/s and opens a block in 0.17 ms;
Snappy 5.4 times; Deflate (`zlib-rs`, pure Rust) 6.6 times at level 1 and 11.0 at level 6, at
a quarter of the speed and opening blocks 2.5 times slower; Brotli (pure Rust) 9.6 to 11.8
times at 0.1 to 0.6 GB/s; `ruzstd` (pure Rust zstd) 7.0 times at 0.29 GB/s, at its fastest level;
zstd (C) 10.3 to 10.8 times at 1.2 to 1.4 GB/s. At 1,250 observations a second each costs
about 1% of a core or less. LZ4 reaches the target without a C toolchain (ADR 0014), with the cheapest
reads on the send path, so the agent uses it; zstd's better ratio is not needed.

The defaults, 400,000 observations and 128 MiB, hold the whole 5 minutes of the worst case,
the age limit binding first. Measured with the `buffer_memory` test (its observations
jittered, 1,022 B of JSON each, made on session threads and freed on the uploader's): the
buffer holds 375,000 observations in 13 MiB of plain JSON (the newest 10 s) and 37 MiB of
blocks, about 107 B an observation compressed (9.6 times), and 73 MiB of heap with the
observations' metadata (a counting allocator). The resident memory that adds, over four runs
each, on Linux with glibc 2.41 as the agent image runs (`rust:1.100.0-trixie`, arm64, 11
CPUs), as it fills and then once the oldest age out while new ones arrive:

| Session threads | 5 minutes | 10 minute outage |
|---|---|---|
| 1 (every observation made on the uploader's thread) | 77 to 78 MiB | 83 to 84 MiB |
| 4 | 83 to 84 MiB | 89 to 91 MiB |
| 8 | 85 MiB | 91 MiB |
| 16 | 87 to 88 MiB | 92 to 94 MiB |
| 32 | 90 to 91 MiB | 96 to 99 MiB |

The agent's runtime has a worker per CPU it sees and the chart sets no CPU limit, so the
sessions of an agent on a larger node run on more threads, and glibc gives threads arenas of
their own (up to eight per CPU): resident memory grew by about 0.3 MiB a thread in these runs.
On macOS's allocator, 99 to 102 and 139 to 144 MiB on four threads (100 to 124 and 124 to 162
MiB on the uploader's thread). The sessions are not measured with it: E5's 150 MiB is the
working set of an agent of 300 streams of three renditions at 4 s, and the worst case's are
eight renditions at 2 s, which likely take more. With E5's figure an agent holding a full
buffer is at about 244 MiB on glibc with its sessions on 16 threads: within its 512Mi limit and
its 256Mi request (raised from 192Mi for this, by the owner's choice), so an outage does not
make it a Burstable pod over its request, which the kubelet evicts first on a node under memory
pressure, losing what it holds.
An agent of 300 worst-case streams needs that plus whatever its heavier sessions take beyond
E5's, which only an outage of that load on kind would measure (the container working set
`deploy/kind/load.sh` reads). The bytes cap binds only when observations are several
times larger than these: 5 minutes of the worst case take 50 MiB of it at the test's ratio
and about 75 MiB at the codec measurement's. An agent run with larger caps needs a memory
limit above them.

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
- Each report costs a row lock and a read and write of the memory (tens of kilobytes for a
  busy ladder), about 1.3 ms of a connection whatever the report carries ("Ingestion's
  throughput"). At 2,000 endpoints reporting every few seconds that is hundreds of transactions
  per second across the replicas; the agent's batching decides how many observations each one
  carries. The agent gathers each endpoint's observations into one report: a batch goes once
  its oldest observation has waited 2 s and reports each endpoint with everything it has
  waiting (its 2 s window), up to the protocol's limit of observations a batch; in a backlog
  each report runs on past the window up to 20 observations, the endpoints taking turns oldest
  first.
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
- Storage is sized by rows per endpoint and hour. Each playlist is reread on its own target
  duration (RFC 8216 6.3.4), and the playlists due together are read as one round, one row. A
  simulated hour of a typical ladder (five video variants, two audio renditions and one
  subtitle rendition; `rows_an_endpoint_stores_an_hour_for_typical_ladders` in the agent's
  plan tests pins it) gives:

  | target duration | before (one round for all) | in step | audio half a target apart | subtitles at 30 s |
  |---|---|---|---|---|
  | 2 s | 1,800 | 1,920 | 3,720 | 2,040 |
  | 4 s | 900 | 1,020 | 1,920 | 1,140 |
  | 6 s | 600 | 720 | 1,320 | 840 |

  Before, a round followed its longest target duration, so subtitles stating 30 s slowed every
  playlist to a read every 30 s (120 rows an hour, and stalls seen minutes late), the fault the
  playlist's own schedule fixed; the before column is the other ladders. In step, the
  ladder's read every 30 s is a row of its own (120 an hour). Playlists whose
  segments appear at different moments are read in rounds of their own: two phases double the
  rows. Subtitles stating 30 s are read every 30 s instead of every round, so they cost fewer
  reads (12,840 an hour instead of 14,520 at 2 s) but a row of their own. Timer lateness and
  network jitter split none of these in the simulation; the bound is one row per playlist read
  (4,920 an hour at 6 s, 14,520 at 2 s), reached only if every playlist settled on a phase of
  its own. At 6 s and 2,000 endpoints that is 35 million polls a day in step and 63 million
  with audio apart, against the 29 million one round for all gave; samples are unchanged, as
  sampling does not follow the reload schedule. The reads' JSON, most of a row, follows the
  reads, which barely change; what grows with the rows is each row's fixed part (its keys,
  times, status and counts) and its index entries.
- Revisit the raw retention or the partition size if a day's partition grows past what a
  vacuum handles comfortably, or move raw observations out of PostgreSQL (ADR 0002) if a
  measurement says so.

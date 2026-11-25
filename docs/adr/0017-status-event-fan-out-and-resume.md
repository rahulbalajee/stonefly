# 0017. Fan status changes out from one listener per process; resume from change ids

- Status: accepted
- Date: 2026-11-24

## Context

The console shows every stream's status live (master plan 4.9): an operator must see a stream
go down within seconds, and a console that missed a change shows a stream as up when it is not.
Ingestion records each status change in `status_changes` and announces it with `pg_notify` on
the channel `stonefly_status` (payload `{id, tenant_id}`) in the same transaction (ADR 0015),
so an announcement arrives only for a change that is stored, and only once it is visible.

Consoles hold their event streams for hours, through API restarts, Gateway reconnects, laptops
sleeping and database failovers. A NOC wall can hold a stream for days. Each replica may serve
hundreds of them. PostgreSQL announcements are lost while nobody listens: a change committed
while a listening connection is down is announced to nobody.

Change ids are UUIDv7, taken when ingestion records the change, before its transaction
commits. Two replicas take ids from their own clocks, so a change can commit, and be sent,
after another one with a later id.

## Decision

**One listening connection per process.** The API's `EventHub` holds the only `LISTEN` of its
process, on a connection of its own (never one of the shared pool's), and fans each
announced change out to the event streams of the change's tenant. A
stream never holds a database connection. The hub reads the announced changes back by id, with
their endpoint's and channel's status as it is when read, and skips changes of tenants nobody
follows.

**A bounded, coalescing buffer per follower.** The hub hands each stream's changes to a
queue that holds at most one change per endpoint and per channel, the newest: every event
carries the status now, so an older pending change of the same endpoint adds nothing, and a
follower behind during an incident holds one change per endpoint however often each flips. A
replaced change moves to the back, so the stream keeps the order the hub delivered in and a
client's cursor never runs ahead of a change it has not been sent. A follower with changes of
more than 4,096 endpoints and channels pending (above a tenant's at the planned scale) is
dropped at once: its stream ends with a `closed` event (`slow_consumer`), sent ahead of what
was still pending, and the client reconnects with `Last-Event-ID`. One slow client never
delays another, and a client that never reads holds at most 4,096 changes, most of them
shared with the other followers. A process serves at most 2,000
streams; more are refused with 503. One user may hold at most 64 of them and one tenant at
most 1,000, so neither can take every stream of a replica; beyond, 429
(`too_many_streams`). A resume reads the database, so each user may start 64 at once and
one more every 2 seconds after that (enough for a deploy that reconnects all of a user's
streams); beyond, 429 (`too_many_resumes`). The caps are per process, the user is the
session's subject.

**A channel's own changes are events too.** A channel's status is the worst of its live
endpoints', so deleting the endpoint that held it down moves it with no endpoint status
change. Such a move is recorded in `channel_changes` and announced on the same notification
channel, in the deleting transaction, and reaches followers as a `channel` event carrying
the cause (`endpoint_deleted`, with the endpoint) and the channel's versioned view. Its id
comes from the same kind of UUIDv7 as a status change's, so resumes, catch-ups and cursors
treat both alike; without it a channel shown down because of a deleted endpoint stays down on
every console until a reload.

**Resume from a change id, from a minute before it.** Every `status` event's id is its change's
id. A client that reconnects with `Last-Event-ID` is replayed the newest change of each of the
tenant's endpoints and channels recorded from one minute (the lookback) before that id's
time, minus the change it names. Only the newest, so an incident that flips 2,000
endpoints many times replays as 2,000 events, bounded by the endpoint count and not the
change count. The lookback covers the time between taking an id and committing, and the
clock difference between replicas. Every transaction that writes `status_changes` or
`channel_changes` (ingestion, the engine's staleness pass, an endpoint's update and its
delete) starts with `set local transaction_timeout` at `STATUS_TRANSACTION_TIMEOUT`, 15
seconds (`crates/infra-postgres/src/state.rs`), so PostgreSQL ends one that would commit
later; migration 0009 refuses a change written by a transaction without that bound or with a
longer one. So a resume may repeat a few changes the client has, and never skips one. Every
event carries the current status of its endpoint and channel, so applying one twice is
harmless. The stream subscribes before it reads the replay, so nothing falls between them.

**Views carry versions.** An event's view of its endpoint and channel (status, since, and
the endpoint's reason) is read when the event is read, and events read at different moments
reach a follower in another order: a replay read now goes out before deliveries read a
moment earlier, and a console's own overview read can land between any two events. So each
view carries the row's version, a number that moves whenever what the view shows moves and
only then (`endpoint_state.version`, `channel_state.version`, kept by triggers so no writer
can forget it, and exact because row locks serialise the writes of a row). The status reads
carry the same numbers. A console applies a view only when its version is higher than the
one it shows; a change's own fields (from, to, at, reason) are history and always apply.

**A read is one snapshot.** The overview reads its page of channels, the counts over all pages
and the page's endpoints, and a channel's detail reads the channel and its endpoints, in one
read-only `REPEATABLE READ` transaction (`PgStatusStore`), so a change that commits while they
are read is in all of them or in none. Read by separate statements, a change committed between
them was in the counts and not in the rows ("Down 2" beside one down channel), and a console
that then applied the change's event moved the counts once more. The snapshot is bounded as a
whole by `STATUS_SNAPSHOT_TIMEOUT`, 10 seconds of `transaction_timeout`
(`crates/infra-postgres/src/status.rs`; each statement keeps the pool's statement timeout), so
a read held up behind a lock queue is ended and answered 503 instead of holding vacuum's
horizon back. Tests hold the endpoints' read behind a lock while a change commits and find the
change in none of the parts, and hold one past a short bound and see it ended. The newest
measurements and strips are read after the snapshot: they are measurements, not the status the
counts add up.

**Never a silent gap.** A resume that cannot be complete is refused in favour of a `resync`
event, which tells the client to reload what it shows: an id this API did not issue, an id
older than 15 minutes, or more than 2,500 endpoints and channels changed after the last
event (those of the lookback before it do not count: they are mostly repeats). The stream
goes on after it. A `resync` carries a resume cursor as its id, so a stream resumed after it
is not told again: the client keeps the resync pending until its reload has succeeded,
reloading again when the reload fails or the stream drops first, and never takes a later
event id as proof that the reload happened.

**The hub knows when it was last up to date.** It records the moment it last knew it had
heard every change committed before it: on each announcement and on each heartbeat. A quiet
listening connection is checked every 10 seconds with a query, which answers only on a live
connection and arrives after every announcement committed before it. A listening connection
is never allowed to reconnect by itself (sqlx's eager reconnect is off): a reconnection inside
the listener, for instance one finished by the heartbeat's query after a timeout cancelled
the first attempt, would hide the gap. A read of the hub's (the announced changes, or a
catch-up) that fails is tried twice more after a short wait first: a single failed read
would otherwise send every follower of every tenant a `resync`, and their reloads all at
once weigh far more than the read. When the connection fails, or an announced change
cannot be read, the hub listens again on a new connection first and then replays, from a
lookback before that moment, the changes of every tenant it has followers of, so the changes
of the outage reach their followers. Only those tenants' changes are read and counted: a busy
tenant nobody follows on this process neither weighs on the read nor sends the others into a
reload. The first listening connection is no exception: streams open as soon as the server
serves, while that connection may still be refused and backing off, so the hub replays from
a lookback before the moment it was made, again the newest change of each endpoint and
channel. More than 5,000 of them for the followed tenants together, or none readable, and
every follower gets `resync` (`server_gap`) instead.

**Cursors that stay fresh.** Every stream starts with a `ready` event. On a fresh stream (no
`Last-Event-ID`) its id is a cursor for the hub's up-to-date moment (the smallest UUIDv7 of
that millisecond). On a resumed stream `ready` carries no id, so the client keeps its own
until the replay, or the `resync`, reaches it: a cursor for now on `ready` would let a client
that drops before the next event resume from now and skip everything since its last event,
with no `resync` to tell it. A `heartbeat` event comes after every 15 seconds without another
event. It is dispatched (a comment would not be), its id is a fresh cursor and its data says
up to when the hub's view is complete (`live_as_of`): a client that reconnects after a quiet
hour resumes instead of reloading, a console can tell a quiet feed from a dead one and show
that what it shows may be stale, and a console that must open a new stream itself (after an
error status, which ends an `EventSource` for good) passes the cursor as `last_event_id`. A
client should load what it shows after `ready`, not before it.

**A stale hub lets its streams go.** A hub that has not known itself up to date for 30
seconds (its listening connection is down; a quiet but healthy one hears its own heartbeat
every 10 seconds) ends each stream at its next heartbeat with `closed` (`server_stale`) and
answers new streams 503, so clients move to a replica that hears the changes and resume
there from their last id. It takes streams again once it listens and has caught up. Its
readiness does not depend on it: a broken listener must not take the rest of the API down.

**Shutdown ends the streams.** At shutdown the hub ends every stream with `closed`
(`shutting_down`) and refuses new ones, so the graceful shutdown does not wait out its grace
period on streams that never end; clients reconnect to another replica.

## Consequences

- Each API process opens up to three PostgreSQL connections besides its shared pool: the
  listener's, held for its lifetime, and two for the hub's own reads (the changes it hears
  of, its catch-ups). They are outside the pool so a flood of requests cannot starve them
  and turn one busy moment into a `resync` for every follower; the database's connection
  limit must allow for them. Followers' resumes are requests and use the shared pool.
- A process's event streams depend on one connection: losing it costs the followers a replay
  (or a reload), never a lost change.
- The newest change of each endpoint changed in the minute before a resume point is sent
  again on every resume, and a follower behind is sent only the newest change of each
  endpoint. Clients apply events by their contents and versions, not by counting them; the
  full history is the history endpoints'.
- The lookback is only safe while every transaction that writes `status_changes` or
  `channel_changes` commits within `STATUS_TRANSACTION_TIMEOUT` (15 seconds) of taking its
  change's id, plus the clock skew between replicas, well under the minute. The bound is
  enforced twice: each such transaction sets it, and the database refuses a change written
  without it (migration 0009, so a new writer that forgets it fails its first test). How long
  commits really take after their ids is `stonefly_status_change_commit_lag_seconds`; a
  bound raised toward the minute needs a longer lookback, or a commit watermark.
- The Gateway must not time out the event stream: Envoy's default 15 second route timeout would
  cut every stream, so the HTTPRoute rule for `/api/v1/events` sets its request timeout to none
  (master plan 4.10, in the chart PR).
- Permissions are checked when a stream opens. A permission revoked later takes effect when
  the stream next reconnects, at the latest at the next deployment; revoking sessions will
  have to end their streams too.
- Revisit when one process must serve far more followers than 2,000, or when a tenant has
  more than 2,500 endpoints and channels: then a per-tenant sequence number (or a commit
  watermark) would make replays exact instead of windowed.

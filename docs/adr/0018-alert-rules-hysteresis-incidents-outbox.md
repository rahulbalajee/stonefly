# 0018. Alert on rules with hysteresis; open incidents per episode; send through an outbox

- Status: accepted
- Date: 2026-11-28

## Context

Phase 2 turns the monitor from one people watch into one that tells them (master plan 4.6,
Phase 2 plan 4.2 to 4.7). A NOC pages on a stream that is down, so a false page costs a night
and a missed one costs a broadcast. The status a stream is judged at (ADR 0012) moves for
reasons that are not faults: a CDN edge out of step can take it down for one reload interval
(ADR 0012 option A, pinned in `crates/domain/tests/properties.rs`), and it turns unknown
whenever the monitor cannot see it (ADR 0004). PagerDuty keeps one incident per dedup key, so
two triggers for one episode page twice and a resolve with the wrong key leaves a page open.

Status changes are recorded in a bounded transaction at ingestion (ADR 0015) and by the
engine's staleness pass. Notifications leave over the internet to receivers that fail, answer
slowly and rate limit, and a process can die between deciding to page and paging.

## Decision

**Rules judge channels.** A rule has a name, a selector over channel labels (the existing
`LabelSelector`; empty matches every channel), a condition, a severity (`critical` or
`warning`), a hold (`open_after_seconds` and `resolve_after_seconds`, whole seconds from 0 to a
day) and `enabled`. An incident is one rule on one channel for one episode. Conditions are a
registry of kinds (`ConditionKind`), as sources and credentials are: Phase 2 has `status`, true
when the channel is at one of the named statuses. A status condition names down and/or
degraded. Up is refused (a rule pages on trouble), and so is unknown: while the channel is
unknown, a status condition is itself unknown, neither true nor false. A new
kind is a variant that carries and validates its own configuration (`crates/domain/src/
alerting/condition.rs`).

**The defaults are rows** (D3, plan 4.10), seeded per tenant and editable: "Stream down"
(`status` in {down}, open after 10 s, resolve after 60 s, critical) and "Stream degraded"
(`status` in {degraded}, 120 s and 120 s, warning); routes "Pages" (critical) and "Chat"
(critical and warning), with no notification channel until an operator adds one. Advisories
are not a status, so no Phase 2 condition can select them and they never notify. One SQL
function in migration 0011 writes them: the migration runs it for each tenant that exists, and
a trigger on `tenants` runs it in the transaction that creates a tenant, whatever code path
does, so no tenant is ever without its default policy. The rows must equal `default_rules` and
`default_routes`; a repository test compares them.

**Hysteresis is one pure state machine** (`crates/domain/src/alerting/hysteresis.rs`) per rule
and channel, with four phases: idle; pending since the condition turned true; firing, with an
open incident; recovering since it turned false. Every reading carries the instant it was made,
and `advance(to)` moves the state through time with no reading, so transitions are a function
of the readings and their timestamps, never of when anyone looked:

- An incident opens when the condition has been seen true for `open_after` without a break,
  and it is stamped at the end of that hold, not at the moment the loop noticed.
- It resolves (`recovered`) when the condition has been seen false for `resolve_after` without
  a break. True again while recovering returns to firing on the same incident, so a flapping
  stream holds one incident per episode, however it flaps.
- Unknown never opens or resolves an incident. A hold counts seen time, so unknown ends a
  pending hold (the next true reading starts it again) and voids a resolve in progress (nobody
  saw the stream stay healthy through the spell). While an incident is open, the first unknown
  says so once (a `blind` event); the incident stays open. This sharpens the plan's "unknown
  holds whatever state there is": holding a pending timer through a blind spell would open on
  time nobody saw.
- A reading that withdraws the rule from the channel (off schedule, the stream deleted or
  paused, the rule disabled or no longer selecting it) ends any hold and resolves an open
  incident at once, as `schedule_ended`, `stream_deleted`, `stream_paused` or `rule_changed`.
- The state remembers the newest instant it has judged. A reading older than that is applied
  at that instant: it can delay what comes next but never rewrites what already happened.

Proven by proptests (`crates/domain/tests/alerting_hysteresis.rs`): never opens before
`open_after` of continuous truth; never resolves as recovered before `resolve_after` of
continuous falsity; unknown never opens or resolves; one incident per episode however the
condition flaps, opens and resolves alternating; and judging the same readings in batches of
any size, with the clock advanced between them or not, gives the same transitions.

**Where it runs.** The evaluation hook judges a channel's rules inside the transaction that
records its status change (ADR 0015), under the channel's state lock, and writes the alert
states there (PR 2.3). Moves without a status change (a hold ending, a schedule boundary, a mute
starting or ending, a rule edit) belong to the engine's `alerts` loop, which keeps each state's
due time: the earliest of its hold's end, the channel's next schedule boundary and its next mute
change. The loop advances a state no further than the newest observation ingested for its
channel, so a reading still on its way from an agent can break a hold before it ends. Advancing
to the wall clock instead would open on a brief down that a report in flight had already ended,
and would push the instants of late readings forward. The E9 replay runs both models; only this
one is the rule. Lock order everywhere: endpoint state, then channel state, then alert states.

**Incidents** carry their rule, channel, severity (the rule's when it opened, so a later edit
does not rewrite what was paged), summary, open and resolve instants, resolution and whether a
mute covers them. A partial unique index allows one open incident per rule and channel. The
timeline's events are `opened` (with evidence), `status_changed`, `muted`, `unmuted`, `blind`
and `resolved`. Evidence is gathered from what is already stored and already scrubbed at
ingestion, as JSON of at most 64 KiB (`EVIDENCE_MAX_BYTES`): the gatherer trims what it takes
rather than cut JSON apart. Nothing sent anywhere holds more than the redacted records.

**One dedup key per incident**: `stonefly:<incident id>`, the id hyphenated. It ties the
PagerDuty trigger and resolve together and lets a webhook receiver deduplicate.

**Notifications are decided with the incident and sent from an outbox.** The transaction that
opens or resolves an incident writes its notifications as outbox rows, one per notification
channel (`AlertStore::decide`, all or nothing): a rollback leaves no row, a commit leaves
exactly the rows decided, and a decision is refused if the state moved since it was read, so
two engines deciding the same state write one decision. A row holds the notification as
decided (the incident as it stood, the action, the evidence subset), rendered per kind only at
delivery, so a retry sends the same content. Whoever delivers (D6: a process of its own) claims
only the oldest undelivered row of each incident and channel pair, with a lease, so a resolve
never overtakes its trigger; records the attempt fenced by that lease; and retries on its
backoff. Delivery is at least once: a deliverer that dies mid-call loses its lease and another
sends again, which PagerDuty's dedup key and the webhook's `Idempotency-Key` (the row's id)
absorb, and Slack, which has none, may show twice. A failed trigger does not hold its resolve
back.

**A notification whose moment passed is not sent.** "Retry now" refuses a failed trigger or
update once its incident has resolved, or once a later notification of its incident and
channel pair has been delivered or is being delivered (`Outbox::retry_now`, `Outdated`): a
trigger sent then would open a PagerDuty incident that no resolve follows, and an update would
land after newer news. A failed resolve can always go again. And a resolve that finds its
PagerDuty trigger never delivered supersedes it: when the deliverer claims the pair, the
trigger, the resolve and anything between end `superseded` and neither is sent, because
paging on-call after the stream has recovered is a false page and PagerDuty has nothing to
close. "Never delivered" means pending, or retrying with no attempt that may have arrived: the
adapter says whether a failed attempt may have reached the receiver (a 429 or 503 answer, or a
request that never left, has not; a timeout or any other 5xx may have, since a proxy can answer
502 or 504 after PagerDuty took the event), an attempt whose deliverer died holding the lease
may have, and a trigger that may have arrived is sent so its resolve can close it. Slack and
webhook channels still get both, late but informative. The rule belongs to the
kind (`NotificationChannelKind::supersedes_unsent_trigger`) and the outbox applies it in the
claim's transaction, the one place that knows what was sent.

**Routes and mutes.** Every route matching an incident's severity and channel labels applies,
and the union of their notification channels receives it, fixed when it opens: a route edited
later applies to the next incident, so a resolve goes where its trigger went. A mute (a
selector, a span of at most 31 days, a reason) leaves incidents to open and resolve, shown as
muted, and holds their notifications back: the trigger is written `suppressed`, updates are
held, and a resolve is held only where its trigger was. When the mute ends, the triggers it
held go out for incidents still open. Updates go only to kinds that take them (Slack and
webhooks; PagerDuty keeps one incident and no detail).

**Notification channels** are a registry of kinds too (`pagerduty`, `slack`, `webhook`), each
with its non-secret configuration; the kind never changes. The secret (routing key, bot token,
webhook URL and signing secret) is sealed as auth profile credentials are (ADR 0014, purpose
`notification_channel`); a replaced secret moves the channel's secret generation. A channel
cannot be deleted while a route sends to it, an open incident's recipients name it, or a
notification of an incident to it is still to be sent, so a page it opened can always be
resolved with its secret. ADR 0019 (PR 2.5) records the delivery side.

## Consequences

- Each property of the machine is a test, and the E9 replay (`crates/domain/tests/
  alerting_replay.rs`) drives the probe's state machine and the default rules over simulated
  sessions: 370 healthy sessions and the pinned out-of-step alias open no incident (2 of the
  healthy sessions go degraded for less than its hold; 42 did before the severity model made
  cadence and timestamp findings advisories), and 180 broken ones (a stall, an
  unreachable origin, a 0.85x starve ended by an encoder restart) open exactly one "Stream
  down" incident each and resolve it, and no "Stream degraded" one; 12 degraded spells of five
  minutes open exactly one "Stream degraded" incident each, at least 120 s in, and resolve it
  at least 120 s after.
- "Stream down" pages 10 s after the probe calls a stream down, on top of the probe's own
  timing; a stream down for less than 10 s never pages. An operator who wants faster pages
  shortens the hold and accepts the alias.
- Unknown breaking a pending hold delays a page across a blind spell; the blindness alert
  (plan 4.9) pages for the spell itself.
- The alerts loop's rule ties opening to ingestion: a channel whose reports stop opens nothing
  until staleness makes it unknown. With several endpoints per channel, PR 2.3 settles which
  endpoint's newest observation bounds the advance; the replay models one.
- Adding a condition, notification channel or expectation kind is a variant plus an adapter,
  not a schema rewrite, and every exhaustive match names what must change.
- Revisit if receivers need exactly-once delivery, or a fleet needs incidents grouped across
  channels (one incident per fault group, master plan 4.6).

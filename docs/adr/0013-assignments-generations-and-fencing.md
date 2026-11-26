# 0013. Assign endpoints by rendezvous hashing, fence reports by generation

- Status: accepted
- Date: 2026-11-24

## Context

A probe session holds the state of one stream in memory (ADR 0004), so each endpoint must have
exactly one agent probing it at a time, and that agent must be replaceable within seconds when
it dies. Agents reach the control plane only through the agent protocol on its own listener
(ADR 0003; `/agent/v1`, port 8081, never routed by the gateway), and the control plane is
stateless: any API replica may receive any report, and two engine replicas run side by side
without leader election (master plan 4.2).

The hard cases:

- **Handover.** An agent stalls (a long GC pause, a network partition) past the liveness
  timeout, its endpoints move, and then it wakes and posts what it saw. Two writers must never
  feed one endpoint's state machine.
- **Retries.** An agent posts a batch, the answer is lost, and it posts the batch again.
- **Clocks.** Observations carry the agent's timestamps; a skewed agent clock would make a
  healthy stream look late, or a stale one look fresh.
- **Mixed fleets.** Agents of different builds, or regions with different abilities, run at
  once: an agent must only get endpoints it can probe (a source kind, a credential kind, a
  format it supports).

## Decision

**Agents and tokens.** An agent token belongs to a tenant and a region. It is `sfa_` followed
by 256 random bits written as 64 lowercase hexadecimal characters (owner decision,
2026-11-24), shown once by `stonefly-server agent-token create`, and stored as the SHA-256 of
the whole string, prefix included: there is nothing to guess, so a plain hash suffices and a
lookup needs no salt. The prefix is there for secret scanners: a leaked token matches
`sfa_[0-9a-f]{64}`, specific enough for a GitHub custom secret scanning pattern (or gitleaks,
trufflehog) to flag it in a commit, a log or a paste without false alarms, where 64 bare hex
characters look like any checksum. The agent listener checks the form before the lookup: a
token without the prefix, of the wrong length or not lowercase hexadecimal gets the same 401
`unauthenticated` as an unknown one, costs no query, and is never echoed. Revoking a token
refuses it from the next request on. The server mints an agent's id when it registers, and
the agent sends it with every request for the rest of its process; on `unknown_agent` it
registers again and gets a new one. An agent never picks its id: rendezvous weights are
public, so a chosen id could be ground to win chosen endpoints and collect their credentials.
The id stays bound to the token that registered it, so another token's agents cannot take its
assignments over. A restarted process is a new agent: its old id dies and its endpoints move.
A token may have at most 16 live agents (`STONEFLY_AGENT_MAX_PER_TOKEN`); a registration
beyond it is refused with 429 `too_many_agents`, which the agent retries with backoff, since
agents that stopped stop counting after the liveness timeout. Registrations of one token are
serialised on the token's row, so two at once cannot both take the last place. The engine
forgets an agent unseen for a day that holds no assignment and runs no probe test (the
console lists dead agents until then); a probe test it finished keeps its result without it.
Nothing indexes `last_seen_at`, so a heartbeat can update the row in place (HOT).

**Capabilities.** An agent registers the source kinds, credential kinds and formats it
supports, by their stable names (`static`, `hls`). Names a server does not know are logged and
ignored, so a newer agent still registers. An endpoint is placed only on an agent whose
capabilities cover its requirements; when none does, it is assigned to nobody and the reason
names the first kind missing ("no agent supports credential kind static").

**Liveness.** Only a request's arrival is a heartbeat: an assignments poll, an observation
batch, a probe-test result. A held poll looks for changes every second, but those looks are not
heartbeats, so a frozen or partitioned agent cannot stay alive on a poll it opened before it
stopped. An agent unseen for 15 s (`STONEFLY_AGENT_LIVENESS_TIMEOUT`) is dead, and the token it
registered under must not be revoked: a revoked token's agent is refused at its next request
(a held poll ends with 401) and is not live for the engine, however recently it was seen. A
poll is held at most `STONEFLY_AGENT_LONG_POLL`, which defaults to the liveness timeout less
5 s (10 s) and is refused at any value closer to it, so a healthy agent's next poll always
arrives in time. At shutdown a held poll answers at once with the version it was given.

The failover bound follows: an agent that stops is dead 15 s after its last request, the
engine moves its endpoints at its next pass (every 2 s), and the new owner's held poll sees
them within a second, so a dead agent's endpoints are probed again within about 18 s of its
last request (it was about 40 s while held polls counted as heartbeats). Its endpoints read
`unknown` meanwhile once their staleness window passes (ADR 0015), never `down`.

**Deregistration.** An agent that stops on purpose (a rolling restart, a scale-down) says so:
after its last batch is delivered it sends `POST /agent/v1/deregister` with its id, under its
token and bound to it as every call is (owner decision, 2026-11-25). It keeps the last 3 s of
its shutdown grace (10 s by default) for this call: stopping its sessions and sending its last
batches are cut short to leave them, because the endpoints of an agent that does not
deregister wait out the liveness timeout. The binary bounds the whole stop at the grace plus
2 s, not the grace itself: the agent's grace starts when its stop begins, a moment after the
binary's bound, so an equal bound would end first and drop a deregistration still retrying
with no log or count of it. A stop past that bound is logged, counted
(`stonefly_agent_deregistrations_total{outcome="cut_short"}`) and fails the process. The pod's
termination grace (20 s in the chart) must exceed the shutdown grace plus those 2 s (12 s with
the defaults). The server only marks the
agent gone (`agents.deregistered_at`, set once: a repeat is answered 204 and changes nothing,
so a lost answer may be retried). From then on the agent is not live for the engine, its own
requests are answered `unknown_agent`, and it no longer counts against its token's cap, so the
replica that replaces it always fits. The agent registers no more once it has begun to
deregister: a batch or a probe-test result still on its way, answered `unknown_agent`, is lost
rather than followed by a registration, which would be a live agent for the engine to hand
endpoints to while the process exits. The engine's next pass moves its endpoints through the
same rendezvous code as for a dead agent, each with a new generation, so anything the old agent
still sends is fenced. Their stored state is untouched: the new owner's reports resume judging
from it, and a handover of about 3 s (at most one 2 s pass, then the new owner's held poll sees
the change within a second) stays well inside the staleness window, so no endpoint reads
`unknown` for a graceful restart. An id of another token or tenant, or of nobody, is answered
404 `unknown_agent`, a revoked token 401, as on every other call.

The move waits for the engine's next pass rather than happening in the request: assignments
keep one writer, the engine's pass under its advisory lock, which reads agents and endpoints
and writes generations in one transaction; doing it in the request would run a whole rebalance
inside an agent's shutdown and contend with the engine for its lock, to gain at most one pass
interval. An agent that stops without a word is still caught by its liveness timeout.

**Rendezvous hashing.** Every 2 s one engine replica (a transaction advisory lock; the other
skips its turn) places every endpoint on the live, capable agent of its tenant with the highest
weight for (agent, endpoint). The weight is a fixed mix of murmur3's 64-bit finaliser over the
two UUIDs, pinned by tests, because every replica and every release must agree on an endpoint's
owner. Only the dead agent's endpoints move when it dies, and a new agent takes about its share
from each of the others. Phase 1 endpoints have no regions, so every live agent of the tenant is
a candidate; Phase 7 narrows this to the endpoint's regions.

**Generations and fencing.** `assignments` keeps one row per endpoint for good. Its
`generation` grows by one on every change of agent, "nobody" included, and on every change of
the endpoint's probe configuration while it is assigned (its source, format or probe profile:
ADR 0015, so a session still reading the old stream cannot feed the fresh memory), and never
goes back. An
assignment payload carries it; every report of a session carries it back. Ingestion share-locks
the assignment row and refuses (409 `stale_generation`) a report whose agent or generation is not
the current one. The engine's move takes the row exclusively, so it waits for reports being
written under the old generation, and once it commits, every later report of the old session
is fenced. The agent stops a fenced session. The rest of a batch is still stored, and the 409
carries its receipt.

**Idempotent batches.** A batch carries an id the agent keeps when it retries. Each endpoint's
state row remembers the last 32 batch ids stored for it; a batch seen before is acknowledged as
a duplicate and nothing is written twice. So a batch may report each endpoint once: a second
report of the same endpoint would share the batch id and be taken for a retry, so the batch is
refused (422 `invalid_report`, naming both reports).

**Bounds at the boundary.** Every number of a report the server does arithmetic with is
bounded before any arithmetic, and a report outside a bound is refused with 422
`invalid_report` naming its place: clock offsets within a day either way (the poll's
`clock_offset_ms` too), durations from 0 to a day, byte counts up to 1 GiB per request. Sums
of byte counts saturate. Timeline jumps are not bounded: two program date-times may be any
distance apart, and the checks compare magnitudes only.

**Clock offset.** The agent measures its offset from `server_time` in each poll answer (its clock
at the request midpoint minus the server's) and reports it with each report and poll. The
server stores it on the agent and judges live-edge lag only while the offset is within the
profile's `clock_offset_max`. Wherever an observation's time meets the server's clock it is
first corrected by the offset its report carries: observations more than 5 minutes old or
more than 30 s in the future on the server's clock are dropped and counted in the receipt (a
rendition read by its start and by its completion, when the state machine judges it, so a
long elapsed time cannot carry an endpoint's clock and status changes into the future), and
staleness counts from the newest observation so corrected (ADR 0015). The checks themselves
compare an agent's times only with each other.

**Credentials.** An assignment carries its endpoint's opened credential and the auth profile's
`allowed_hosts`, for the agent to re-check every request, redirects included. They are opened
only by the agent listener's services (`ProbeSecrets`), never logged or audited. A credential
that cannot be read just now (the database or the key source down) fails the poll with 503
`unavailable`, which the agent retries; the set is never served short of it. One this server
cannot open (no key for it, another key, a stored form it does not read) is withheld rather
than sent without it: logged with the reason, never the value, and counted in
`stonefly_assignment_credentials_withheld_total{kind="assignment"}` (no server metric takes
the `stonefly_agent_` prefix: it is the agent binary's, scraped by the same Prometheus, and a
test of the server's sources keeps it so). The set's version then carries
a digest of what was withheld, so the agent never holds a version that claims the whole set and
the next poll opens the withheld ones again; a held poll does not reopen them on each recheck,
and a set still lacking the same ones is not news. Every look of a held poll is logged and
counted before a recheck replaces it, since a look that withholds or fails something can have no
news: each poll's attempt at a withheld credential, and each failed probe test, counts once. A
probe test whose credential cannot be opened is never handed out without it: the server
completes it as failed (`blocked`, "not run: ...") and counts it (`kind="probe_test"`). The same
holds when the profile a test or an endpoint names is gone by the time an agent's poll reads it
(a profile deleted after a test was queued: a deletion checks the endpoints that use it, not the
tests waiting for it): the read yields `RequestedProfile::Gone`, never "no profile", so the test
is failed and the endpoint withheld, as "the auth profile no longer exists". In kind the
listener is plain HTTP inside the cluster behind a NetworkPolicy; TLS on this path arrives with
remote regions in Phase 7.

**Versioning.** `/agent/v1` speaks protocol version 1. Messages may gain fields with defaults
but never rename or drop one within a version; receivers ignore unknown fields; frozen v1
payloads are decoded by `stonefly-protocol`'s tests. (The register request lost its
`agent_id` before any v1 agent shipped; an `agent_id` an agent sends anyway is ignored. The
deregister call joined v1 before any agent shipped too.)

## Consequences

- A stalled agent cannot corrupt an endpoint it lost, whatever its timing: fencing is decided
  by row locks in the database, not by clocks.
- Moving an endpoint loses its session's memory of measurements (the new agent starts fresh),
  and the endpoint may read `unknown` for up to the staleness window during a handover after
  an agent died. The stored state row is not lost: judging continues from it. A graceful stop
  (deregistration) hands over in about 3 s, inside the window.
- The engine reads every endpoint every 2 s. At 2,000 endpoints this is one small query; at
  much larger fleets it moves to incremental placement (only endpoints whose candidates changed).
- Assignment is per tenant: an agent token never sees another tenant's endpoints.
- Revisit when endpoints gain regions (Phase 7), or if per-agent load (bytes, renditions)
  needs weighting beyond an even spread.

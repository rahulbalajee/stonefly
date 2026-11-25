# Architecture

Stonefly probes live HLS and DASH streams from outside, like a viewer, and pages when one
breaks. It replaces a paid monitoring service and is designed to become the central place for
live-stream health: platform signals, content checks and schedules in one view.

Decisions with lasting effect are recorded in [adr/](adr/).

## Components

```
                 operators (browser)                     PagerDuty   Slack   webhooks
                        |                                     ^         ^        ^
                 Gateway API (HTTPS)                          |         |        |
                 /                \                           +---------+--------+
        web (static SPA)        api  <---- /agent/v1, agent token ---- agents    |
                                 |  ^                                   |        |
                    SQL          |  | LISTEN/NOTIFY                     |        |
                                 v  |                                   |        |
                            PostgreSQL 18  <------ SQL ------ engine ---+--------+
                                                              (timers, outbox,
                                                               rollups, schedules)
```

| Component | Binary and role | Scales by | State |
|---|---|---|---|
| api | `stonefly-server api`: public API, and the agent listener (port 8081, a Service of its own that no route names) | replicas behind the Gateway | none (PostgreSQL) |
| engine | `stonefly-server engine`: agent liveness and assignment, staleness, rollups, partitions, probe-test expiry | 2 replicas; loops claim work with row or advisory locks | none (PostgreSQL) |
| probe agent | `stonefly-agent probe` | replicas per region | in-memory session state |
| analyze agent | `stonefly-agent analyze` | replicas, CPU bound | in-memory |
| web | static files on unprivileged nginx | replicas | none |
| PostgreSQL | RDS in AWS, a container on kind | vertical first | all durable state |

Phase 0 ships `api`, `migrate`, the web console and the chart. Phase 1 adds the agent
listener, the engine and `agent-token` (create, list and revoke the tokens agents use), then the
probe agent; the analyze agent arrives with Phase 5.

## Why this shape

- **Two binaries, four roles, one workspace** (ADR 0001). Roles separate where scaling and
  failure differ; one domain model and one release avoid version skew.
- **Long-lived probe sessions** (ADR 0004). A stream's health depends on continuity between
  reads, so one agent owns a stream and keeps that state in memory.
- **Agents use the API, never the database** (ADR 0003). One write path, credentials in one
  place, and the same agent can run in another region or network.
- **Health is judged at ingestion, in one transaction** (ADR 0015). The API locks the
  endpoint's state row, restores the state machine's memory from it, runs the pure state
  machine on new observations, and writes observations, state and status changes atomically.
  The memory is versioned (`MEMORY_FORMAT`); a row of another format is never decoded: the
  endpoint measures afresh and reads `unknown`. Statuses, checks and where each threshold
  comes from: ADR 0012. A blind monitor reports `unknown`, never `down`.
- **One agent per endpoint, fenced by generation** (ADR 0013). The engine places endpoints on
  live, capable agents by rendezvous hashing; every move bumps the assignment's generation, and
  ingestion refuses reports of an older one, so a stalled agent cannot write to an endpoint it
  lost.
- **Formats behind a reader port** (ADR 0011). An agent turns each manifest into
  format-neutral snapshots through a `ManifestReader`; HLS is the first reader, DASH the next,
  and the checks never see the format. A snapshot says what the checks need in their own terms,
  such as where the timeline breaks (an HLS discontinuity, later a DASH period).
- **Live status from one listener per process** (ADR 0017). Each API process holds one
  `LISTEN` and fans status changes out to its consoles' event streams through bounded
  buffers that keep the newest change of each endpoint. Event ids are change ids: a console
  that reconnects is replayed what it missed, or told to reload, never left with a silent
  gap, also when the listening connection was lost.
- **The engine owns time.** Assignment, staleness, "held for N seconds", notification
  retries, schedules, rollups and partition upkeep, each loop claiming its work with
  `SKIP LOCKED` or an advisory lock, so two replicas need no leader election.
- **PostgreSQL only** (ADR 0002), until a measurement says otherwise.

## Code layers

```
api, infra-postgres, infra-media, infra-crypto, infra-http, (later infra-aws, agent)
        |  implement ports, call use cases
        v
application   use cases, port traits (repositories, clock, ids, notifier, ...)
        |
        v
domain        types and rules; no I/O, no async
```

A request flows: router and extractors (`api`) authenticate the caller into an `Actor`, the
handler calls a service in `application`, the service checks permissions on the `Actor`,
applies domain rules and calls repository ports, and the PostgreSQL adapter writes the change
and its audit entry in one transaction. Errors travel back as typed values and become RFC 9457
problem documents in one place.

## How a stream is probed (Phase 1)

A probe session behaves like a careful player: it reloads media playlists at target-duration
cadence, records media sequence, newest segment and timing, samples segment downloads, and
reports observations to the API every few seconds. Thresholds come from rules already proven
in production NOC tooling:

- Playlist not advancing: amber at 2.5 x target duration, red at 4 x.
- "Stalled" is judged only between two successful reads; time with no read is unknown.
- One failed read is not an outage: amber after two in a row, red when failures span 15 s.
- A steady live-edge lag is latency, not a fault; growing lag is.
- Speed ratio (download time over segment duration) at or above 0.8 sustained is amber, at
  or above 1.0 is red.

ADR 0012 lists every threshold, its source, and where Stonefly deliberately differs.

Every outbound request goes through one hardened fetcher (`stonefly-infra-http`, ADR 0016).
After DNS resolution it refuses private, loopback, link-local and metadata addresses (in IPv6,
anything outside global unicast) and the networks on a deny list for internal addresses that
are globally routable, then connects only to the addresses it checked. It checks IP-literal
hosts and every redirect hop before sending, ignores proxy variables, never retries, and puts
a time limit on each phase and a cap on each body, counted after decompression. Each request
leaves a record with the server's address, its cache headers and the timings, also when it
fails; URLs in records are redacted, path parameters and path tokens included, and a refusal
never names the internal addresses a hostname resolved to. Credentials come from auth
profiles and stay on the endpoint's origin.

## Alerts and incidents (Phase 2)

Checks produce `ok`, `warn` or `fail` with evidence. Alert rules select streams by labels and
name a condition, a "for" duration and a "recover for" duration. Notifications leave through
an outbox with retries. PagerDuty receives `trigger` and later `resolve` with the same
`dedup_key`, so recovery closes the page. Schedules say when a stream should be live: outside
its window a stream is idle and silent, inside it "should be live and is not" pages. If
agents stop reporting, streams become "unknown" and one "monitor blind" alert fires instead
of a flood of false outages.

## Encrypted and DRM streams

Transport checks (reachability, advancing playlists, segment availability, speed, lag) need
no keys and cover every stream. Decoding the picture of a DRM stream needs its content key,
so DRM streams get signalling checks, a content-key port, a size-based hint, and (after a
spike) a license-flow check in a real browser. The console states which checks are active for
each stream.

## Security

- OIDC login handled by the API (Phase 3); the browser holds only an HttpOnly session cookie.
  Phase 0 uses a development authenticator that refuses to start unless the environment is
  `local`.
- Permission checks, never role-name checks. Roles: viewer, operator, admin.
- Audit entry for every mutation, written in the same transaction.
- Containers run as non-root with a read-only root filesystem, no capabilities and the
  default seccomp profile, under the restricted Pod Security level. NetworkPolicies close
  ingress by default and admit named peers per port; the server, the engine and the migration
  job reach only DNS and PostgreSQL, and the fake origin (kind and CI only) reaches nothing.
- The agent listener hands out opened credentials, so it is never on the Gateway: it has a
  ClusterIP Service of its own that no HTTPRoute names, and its port admits only pods labelled
  `app.kubernetes.io/component=agent` in the release's namespace. It is plain HTTP inside the
  cluster until agents in other regions bring TLS (Phase 7).
- The secrets key is mounted from a Kubernetes Secret the chart never creates, into the API
  only, the one process that seals and opens credentials; the chart refuses a production
  install without one.
- The console is served with a strict Content Security Policy (no inline scripts or styles).
- Pinned toolchain, pinned actions and base-image digests, `cargo deny`, Dependabot.

## Observing the monitor

Structured JSON logs with request ids, Prometheus metrics on a separate operations port, and
(Phase 4) a dead man's switch outside the cluster that pages when the monitor itself is down.

## Environments

- **Inner loop:** `just deps-up`, `cargo run`, Vite.
- **kind:** the full stack from the same chart (`just kind-up`), with Envoy Gateway and the
  fake live origin (`stonefly-testorigin`) as the stream to probe. `just kind-smoke` checks,
  among the rest, that both engine replicas are ready, that the engine created today's
  partitions, and that only agent-labelled pods reach the agent port.
- **AWS:** Terraform builds EKS in Auto Mode, RDS, S3, KMS and the rest (ADR 0007), applied
  and destroyed by the account owner. Argo CD deploys the chart (ADR 0008).

## Phases

| Phase | Outcome |
|---|---|
| 0. Foundations | Workspace, gates, CI, chart, kind, one vertical slice |
| 1. Probe core | HLS probing, agent protocol, state machine, fake origin, stream pages |
| 2. Alerting | Rules, incidents, PagerDuty, Slack, webhooks, schedules, blindness alert |
| 3. Identity and hardening | OIDC, API tokens, envelope encryption, SSRF suite |
| 4. AWS environment | Terraform, GitOps, image pipeline, watchdog, soak test |
| 5. Content analysis | Black, frozen, silent, thumbnails, slate recognition |
| 6. DASH and DRM | DASH probing, DRM signalling, content-key decode |
| 7. Regions | Remote probes, quorum, per-region status |
| 8. Brightcove platform | Platform signals, fault localisation, cutover |
| 9. Fleet | Onboarding by job id, auto-enrolment, reports |

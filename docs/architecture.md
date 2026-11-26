# Architecture

Stonefly probes live HLS and DASH streams from outside, like a viewer, and pages when one
breaks. It replaces a paid monitoring service and is designed to become the central place for
live-stream health: platform signals, content checks and schedules in one view.

Decisions with lasting effect are recorded in [adr/](adr/).

## Components

```
                         operators (browser)
                                 |
                 Gateway API: one HTTPRoute (Envoy Gateway on kind)
              /api/v1/* |                          | everything else
                        v                          v
  stonefly-agent ---> stonefly-server (api)     stonefly-web
  (probe agents) 8081   8080 public API          8080 static console
        |               8081 agent API
        |               9090 operations (never routed)
        |                        |  SQL, LISTEN/NOTIFY
        |                        v
        |                 PostgreSQL 18  <---- SQL ----  stonefly-server (engine)
        v
  stream origins and CDNs on the internet
  (on kind and in CI: stonefly-testorigin, the fake live origin)
```

| Component | Binary and role | Scales by | State |
|---|---|---|---|
| api | `stonefly-server api`: the public API and live events, and the agent API (port 8081, a Service of its own that no route names) where agents register, take assignments and send observations, which it judges as they arrive | replicas behind the Gateway | none (PostgreSQL) |
| engine | `stonefly-server engine`: agent liveness and assignment, staleness, rollups, partitions, probe-test expiry | 2 replicas; loops claim work with row or advisory locks | none (PostgreSQL) |
| probe agent | `stonefly-agent`: reads the streams it is assigned, like a careful player, and reports what it sees | replicas per region (one token each) | in-memory session state |
| analyze agent | content checks on decoded video (Phase 5) | replicas, CPU bound | in-memory |
| web | static files on unprivileged nginx | replicas | none |
| PostgreSQL | RDS in AWS, a container on kind | vertical first | all durable state |

Phase 0 shipped `api`, `migrate`, the web console and the chart. Phase 1 added the agent API,
the engine, `agent-token` (create, list and revoke the tokens agents present), the probe agent
and the fake origin; the analyze agent arrives with Phase 5.

## Deployed workloads

One Helm chart (`deploy/helm/stonefly`) deploys everything but PostgreSQL and the Gateway,
which belong to the environment. Every pod runs as non-root with a read-only root filesystem,
no capabilities and the default seccomp profile, under the restricted Pod Security level.

| Workload | Kubernetes objects | Replicas (defaults, kind) | Ports |
|---|---|---|---|
| server | Deployment `stonefly-server`; Services `stonefly-server` (8080), `stonefly-server-agent` (8081), `stonefly-server-ops` (9090) | 2, 1 | 8080 public API, 8081 agent API, 9090 operations |
| engine | Deployment `stonefly-engine`; Service `stonefly-engine-ops` (9090) | 2, 2 | 9090 operations |
| agent | Deployment `stonefly-agent`; Service `stonefly-agent-ops` (9090) | 2, 2 | 9090 operations |
| web | Deployment `stonefly-web`; Service `stonefly-web` (8080) | 2, 1 | 8080 |
| testorigin | Deployment `stonefly-testorigin` (kind and CI only, never with `server.environment` other than `local`); Services `stonefly-testorigin` (8080, at a pinned cluster IP) and `stonefly-testorigin-control` (8081) | always 1 | 8080 playlists and segments, 8081 fault injection |
| migrate | Job `stonefly-migrate`, a Helm hook before every install and upgrade | one run | none |

Port 9090 serves `/livez`, `/readyz` and `/metrics` and is never routed through the Gateway.

### How they talk

- **Browser to the API and console.** The Gateway's `HTTPRoute` sends `/api` to the server's
  port 8080 and everything else to the console. Live events (`GET /api/v1/events`, Server-Sent
  Events) have a rule of their own with no route timeout, since Envoy's default of 15 s would
  cut every stream.
- **Agents to the server.** Plain HTTP inside the cluster to `stonefly-server-agent:8081`, the
  agent token as a bearer token, read from a file mounted from the Secret `stonefly-agent-token`
  (TLS arrives with agents in other regions, Phase 7). An agent registers (the token decides
  its tenant and region), long-polls its assignments, sends observation batches of up to 500
  observations, and deregisters when it stops, so its endpoints move at once. The agent API
  hands out opened credentials, so no route reaches it and only agent pods may connect.
- **Server to PostgreSQL.** Each observation batch is judged where it arrives: per endpoint,
  one transaction locks the state row, runs the state machine and writes the observations, the
  new state and any status change (ADR 0015). A change is announced with `NOTIFY`; each API
  process holds one `LISTEN` and fans changes out to its consoles' event streams (ADR 0017).
- **Engine to PostgreSQL.** Its loops place endpoints on live agents by rendezvous hashing and
  move them when an agent stops (ADR 0013), turn endpoints that stopped reporting `unknown`,
  roll observations up by minute and hour, keep the daily partitions, and expire probe tests.
  It accepts no connections but its operations port.
- **Agents to streams.** Through one guarded fetcher (ADR 0016) that refuses private and
  special-purpose addresses after DNS and on every redirect. On kind it admits exactly one
  private address, the fake origin's Service (`testorigin.clusterIP`, `10.96.0.240/32`), through
  `STONEFLY_AGENT_FETCH_ALLOW_CIDR`. It also refuses what `STONEFLY_AGENT_FETCH_DENY_CIDR`
  lists: the chart's `agent.fetch.denyCIDRs`, and NAT64's well-known prefix `64:ff9b::/96`
  unless `agent.fetch.allowNat64`, as the agents' NetworkPolicy does.
- **Test runners to the fake origin.** Faults are injected through the fake origin's control
  API on port 8081, which only pods labelled `app.kubernetes.io/component=test-runner` may
  reach; `deploy/kind/smoke.sh` reaches it through a port-forward.

### Network policies

Ingress is closed and opened per port; egress is opened per destination. Every rule names its
peers: a NetworkPolicy rule without `from` or `to` admits every address, so the values schema
and the templates refuse an empty peer list. kindnet enforces them on kind, so the smoke's
negative checks mean something there.

| Policy | Ingress | Egress |
|---|---|---|
| `stonefly-server` | 8080 from `ingressFrom` (kind: the Gateway's namespace); 9090 from `metricsFrom`; 8081 from `agentFrom` (agent pods of the release's namespace) | DNS (`dnsTo`) and PostgreSQL (`databaseTo`, `databasePort`) |
| `stonefly-engine` | 9090 from `metricsFrom` | DNS and PostgreSQL |
| `stonefly-migrate` | none | DNS and PostgreSQL |
| `stonefly-web` | 8080 from `ingressFrom` | not limited (it connects nowhere) |
| `stonefly-agent` | 9090 from `metricsFrom` | DNS; the server pods' port 8081; the fake origin pods' port 8080 when it runs; the internet over TCP, on any port: `0.0.0.0/0` except the private and special-purpose ranges, and IPv6 global unicast (`2000::/3`) except its reserved blocks, both minus `agent.fetch.denyCIDRs`; NAT64 (`64:ff9b::/96`) only with `agent.fetch.allowNat64`. Never PostgreSQL, another pod or a node on an IPv4 cluster; on an IPv6 cluster only once `agent.fetch.denyCIDRs` names the cluster's own ranges (below). |
| `stonefly-testorigin` | 8080 from `networkPolicy.testorigin.mediaFrom`; 8081 from `controlFrom` (test-runner pods) | none |

The agents' fetch policy refuses the same addresses inside the process; the NetworkPolicy holds
should it ever fail. Neither layer knows the cluster's own addresses. On an IPv4 cluster the
pods, nodes, Services and the database are private, and both refuse them whatever a stream URL
resolves to. On an IPv6 cluster (EKS with IPv6) they have global unicast addresses from the
VPC, inside `2000::/3`, so that holds only once `agent.fetch.denyCIDRs` names the VPC's IPv6
range, the Service range and the cluster's public addresses (NAT gateways, load balancers).
The chart gives each entry to both layers: `STONEFLY_AGENT_FETCH_DENY_CIDR`, and the except
list of the entry's own family in the NetworkPolicy. NAT64's well-known prefix, which a VPC's
DNS64 and NAT64 give IPv4-only origins, is refused by both unless `agent.fetch.allowNat64`
admits it in both, judged by the IPv4 address each such address embeds. Kubelet probes come
from the node, which no policy lists: kindnet and the AWS VPC CNI let them through.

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
api, agent, infra-postgres, infra-media, infra-crypto, infra-http (later infra-aws)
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
  job reach only DNS and PostgreSQL, the agents DNS, the agent API and the internet over TCP
  minus private ranges (and, on an IPv6 cluster, minus the cluster's own ranges only once
  `agent.fetch.denyCIDRs` names them), and the fake origin (kind and CI only) nothing
  ("Network policies" above). The chart refuses a production release without them, and
  refuses agent settings in `agent.extraEnv` that it sets itself, that carry the agent token
  or that widen what the agents may fetch.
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
- **kind:** the full stack from the same chart (`just kind-up`), with Envoy Gateway, two probe
  agents and the fake live origin (`stonefly-testorigin`) as the stream to probe. `just
  kind-smoke` checks the stack, the NetworkPolicies from both sides, live events through the
  Gateway past 15 s, and the Phase 1 exit checks E1 to E4 against their budgets; CI runs it.
  `just kind-load` (`deploy/kind/load.sh`) is E5: one agent probing 300 fake origin streams for
  15 minutes, with its cost printed. The README says how to run each.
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

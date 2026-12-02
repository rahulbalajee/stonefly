# Architecture decision records

One file per decision that is hard to reverse, numbered in the order taken. Each says what
forced the choice, what was chosen and what it costs. A decision that changes later gets a new
record that supersedes the old one, which stays. Start a new one from
[0000-template.md](0000-template.md).

| ADR | Decision |
|---|---|
| [0001](0001-one-workspace-hexagonal-layers.md) | One Cargo workspace in hexagonal layers (domain, application, adapters), shipped as two binaries: `stonefly-server` and `stonefly-agent`. |
| [0002](0002-postgresql-only.md) | PostgreSQL is the only stateful dependency; a queue, cache or column store needs a measurement first. |
| [0003](0003-agents-use-the-api.md) | Agents reach the control plane only through its HTTP API, never the database: one write path, credentials in one place. |
| [0004](0004-long-lived-probe-sessions.md) | One agent owns each stream at a time and keeps its reading history in memory; missing data makes a stream unknown, never down. |
| [0005](0005-static-spa-console.md) | The console is a static React, TypeScript and Vite app served by nginx under a strict Content Security Policy, its API types generated from the OpenAPI document. |
| [0006](0006-gateway-api.md) | Routing is a Gateway API `HTTPRoute` in the chart; the Gateway belongs to the environment (Envoy Gateway on kind). |
| [0007](0007-eks-auto-mode.md) | The AWS environment is EKS in Auto Mode, built by Terraform and applied and destroyed only by the account owner. |
| [0008](0008-gitops-delivery.md) | Argo CD deploys the chart from this repository; images live in GHCR; Terraform never deploys application versions. |
| [0009](0009-jiff-for-time.md) | jiff for dates, times and durations, instead of chrono and humantime. |
| [0010](0010-typescript-7-with-isolated-codegen.md) | The console type-checks with TypeScript 7; client generation runs in a separate `web/codegen` package on TypeScript 5.9. |
| [0011](0011-own-tolerant-hls-parser.md) | Our own tolerant HLS parser behind a `ManifestReader` port; the checks see format-neutral snapshots, so DASH is another reader. |
| [0012](0012-status-model-and-threshold-sources.md) | Streams are judged by pure checks into four statuses (up, degraded, down, unknown), each threshold with its source and every deliberate difference from the NOC's tools. |
| [0013](0013-assignments-generations-and-fencing.md) | Endpoints go to live agents by rendezvous hashing; every move raises a generation that fences reports from an agent that lost the endpoint; agent tokens decide tenant and region. |
| [0014](0014-seal-secrets-with-aes-gcm.md) | Auth profile credentials are sealed with AES-256-GCM, bound to their owner, behind a `Cipher` port, with the key mounted from a Secret. |
| [0015](0015-state-at-ingestion-and-partitioned-observations.md) | Health is judged at ingestion from each endpoint's stored state in one transaction; observations are partitioned by day and rolled up by minute and hour. |
| [0016](0016-outbound-fetch-policy.md) | Every stream URL is fetched through one guarded client: address checks after DNS and on every redirect, no proxies, no retries, time and size limits, redacted records. |
| [0017](0017-status-event-fan-out-and-resume.md) | Each API process holds one `LISTEN` and fans status changes out to the consoles' event streams, which resume from change ids or are told to reload. |
| [0018](0018-alert-rules-hysteresis-incidents-outbox.md) | Rules judge channels through a pure hysteresis machine on the readings' own timestamps; one incident per rule, channel and episode; notifications are decided in the same transaction into an outbox and delivered at least once. |
| [0020](0020-schedules-and-expected-state.md) | When a stream is expected live is an expectation beside its status, from schedules of windows in an IANA zone; off schedule, rules do not judge it. |
| [0021](0021-console-design-system.md) | The console is built on one design system, the Operations console look: tokens in `styles.css` measured for contrast in both themes, Base UI primitives in `components/ui/`, a shell that folds from sidebar to top bar at 76rem, and no loosening of the Content Security Policy. |

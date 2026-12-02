# Stonefly

Stonefly watches live video streams from the outside, the way a viewer would, and tells you
within seconds when one stops working.

The stonefly is the insect biologists use to judge the health of a stream: it is the first
to disappear when the water goes bad.

## Status

Phase 1, the probe core, is built: Stonefly probes live HLS streams and shows their health.

- Streams are saved in the console (one form per stream, one endpoint per place it is watched
  at), tested first through an agent, and grouped by labels.
- Probe agents (`stonefly-agent`) read every rendition at target-duration cadence and sample
  segments, through a fetcher that refuses private addresses (ADR 0016), behind a
  NetworkPolicy that refuses them again. Neither knows the cluster's own addresses: on an IPv6
  cluster pods, nodes and the database have global unicast addresses, which the agents reach
  unless the chart's `agent.fetch.denyCIDRs` names the cluster's ranges ("Network policies" in
  [docs/architecture.md](docs/architecture.md)). Endpoints are shared among the live agents
  and move when one stops (ADR 0013).
- The server judges each report as it arrives against ten checks, into up, degraded, down or
  unknown with the reason (ADR 0012, ADR 0015). A monitor that cannot see a stream says
  unknown, never down.
- The console shows the overview, each stream's page with its checks and history, and changes
  live (ADR 0017). Auth profiles carry stream credentials, sealed at rest (ADR 0014).
- The fake origin (`stonefly-testorigin`) serves live streams with injectable faults, for the
  tests, kind and CI.
- The exit checks of the Phase 1 plan: E1 to E4 run in `just kind-smoke` and in CI; E5, the
  load measurement, is `just kind-load` (below).

Not yet: alerts. Phase 2 adds alert rules, incidents, PagerDuty (trigger and resolve with one
dedup key), Slack and webhooks, schedules for when a stream should be live, and one "monitor
blind" alert when agents stop reporting. Later phases are in
[docs/architecture.md](docs/architecture.md#phases).

## Quick start

You need Docker running and the tools that `just doctor` lists
([CONTRIBUTING.md](CONTRIBUTING.md#tooling) says how to install them).

```sh
just doctor          # every tool present, with its version
just deps-up         # PostgreSQL on localhost:55432, a dev secrets key in .secrets/
just migrate         # apply the schema
just run-api         # API on :8080, operations endpoints on :9090
just web-install     # once
just web-dev         # console on http://localhost:5173, proxying /api to :8080
```

Before you push: `just check` runs every gate of the rust, contracts, web and chart CI
jobs. The two Docker-based jobs take minutes and run separately: `just images`, then
`just kind-up && just kind-smoke`.

## Run it on kind

The whole stack on a local Kubernetes cluster, from the same Helm chart as a deployed
environment, with two probe agents and the fake origin as a stream to probe:

```sh
just kind-up         # images, cluster, Gateway, PostgreSQL, secrets key, chart, agent token
open http://localhost:8088
just kind-smoke      # the end-to-end checks, E1 to E4 included (about 2.5 minutes)
just kind-down       # remove the cluster
```

`just kind-up` builds the four images, creates the cluster `stonefly` (kubectl context
`kind-stonefly`, which it makes the current one), and is safe to re-run: every step converges.
`STONEFLY_KIND_CLUSTER` and `STONEFLY_KIND_HOST_PORT` run a second cluster beside the first,
for example to try a branch; `kind-smoke`, `kind-load` and `kind-down` read them too:

```sh
STONEFLY_KIND_CLUSTER=stonefly-try STONEFLY_KIND_HOST_PORT=8098 just kind-up
```

### Add a stream and test it

1. Open the console at http://localhost:8088 and choose **Add stream**.
2. Name the stream and give the URL of each endpoint, the place it is watched at. The fake
   origin's stream is
   `http://stonefly-testorigin.stonefly.svc.cluster.local:8080/live/demo/master.m3u8`; a public
   live HLS URL works too (the agents reach the internet; on kind the only private address
   they may fetch is the fake origin's).
3. Press **Test this URL** under an endpoint. An agent reads it and the form shows the ladder,
   whether it is live, its target duration, warnings and the timings of each request. Nothing
   is saved by a test.
4. Press **Add stream**. The stream's page opens; the first status arrives within seconds (E1's
   budget is 10 s) and changes live.

The API does the same: `POST /api/v1/probe-tests` with
`{"source":{"kind":"static","url":"..."}}`, then `GET /api/v1/probe-tests/<id>`; and
`POST /api/v1/channels` with the stream and its endpoints. The reference is at
http://localhost:8088/api/docs.

Real stream URLs go into the database only, never into the repository, fixtures or logs you
share: a stream URL is often a credential.

### Inject faults with the fake origin

The fake origin's control API listens on port 8081 of its own Service, and its NetworkPolicy
admits only pods labelled `app.kubernetes.io/component=test-runner`. From your machine, a
port-forward reaches it: the kubelet connects to the port from inside the pod, where the policy
does not apply.

```sh
kubectl --context kind-stonefly -n stonefly port-forward svc/stonefly-testorigin-control 19081:8081 &
curl -s localhost:19081/control/streams                       # every stream and its faults
curl -s -H 'content-type: application/json' -d '{"kind":"stall"}' \
  localhost:19081/control/streams/demo/faults                 # the playlists stop advancing
curl -s -X DELETE localhost:19081/control/streams/demo/faults # clear every fault
```

A stall turns every endpoint on the stream down within about 15 to 20 s ("playlist not
advancing"), and clearing it brings them up within 2 target durations. Other faults, as JSON
bodies (`rendition` narrows most of them to one rendition; `DELETE .../faults/<kind>` clears
one kind):

| Fault | Example body | What the probe should report |
|---|---|---|
| stall | `{"kind":"stall","rendition":"720p"}` | playlist not advancing |
| http_status | `{"kind":"http_status","target":"segment","status":503}` (`target`: `multivariant`, `media`, `segment`) | manifest unreachable, or segments missing |
| connection | `{"kind":"connection","target":"media","mode":"reset"}` (`mode`: `reset`, `hang`, `close_mid_body`) | manifest unreachable, segments missing or slow |
| slow_segments | `{"kind":"slow_segments","delay":"6s","mode":"throttle"}` | segments slow |
| drop_rendition | `{"kind":"drop_rendition","rendition":"540p"}` | rendition missing |
| end_list | `{"kind":"end_list"}` | stream ended |
| sequence_jump | `{"kind":"sequence_jump","by":100}` | production rate |
| pdt_skew | `{"kind":"pdt_skew","by":"30s","discontinuity":true}` | live edge |
| drift | `{"kind":"drift","rate":0.3}` | production rate and live edge |
| require_token | `{"kind":"require_token","token":"test-token-1"}` | manifest unreachable (403) until an auth profile sends it |
| stale_cache | `{"kind":"stale_cache","ttl":"12s"}` | playlist stalled (warning) |
| gap | `{"kind":"gap"}` | segments missing |
| irregular_cadence | `{"kind":"irregular_cadence","spread":"1200ms"}` | cadence irregular |
| malformed_playlist | `{"kind":"malformed_playlist","defect":"truncated"}` | manifest invalid |
| inflated_target | `{"kind":"inflated_target","target_duration":12}` | target duration inflated, window short (advisories) |

`crates/testkit/src/origin/faults.rs` documents each field; the origin answers 422 with the
reason for a fault it cannot apply. Faults live in the origin's memory, so a restart of its
pod clears them all.

### The exit checks: smoke (E1 to E4) and load (E5)

`just kind-smoke` checks the running stack end to end: the route, the API and PostgreSQL, the
console's headers, the engine and its partitions, the secrets key, every NetworkPolicy from
both sides (an agent pod must not reach PostgreSQL), live events through the Gateway past
Envoy's 15 s default, a browser flow, and the Phase 1 exit checks against their budgets:

| Check | What it does | Budget |
|---|---|---|
| E1 | tests the fake origin's stream, saves it with four endpoints, waits for their first status | first status within 10 s of sending the save |
| E2 | stalls the stream at the fake origin, then clears it | down within 25 s; up within 2 target durations (8 s) |
| E3 | scales the agents to zero, then back | unknown within 30 s; no change to down from the scale to zero until every endpoint is up again and has stayed on its agent for 17 s |
| E4 | freezes and kills the busier of the two agents; once both run again, deletes the busier one's pod gracefully, then replaces the killed one | its endpoints on the live agent within 20 s; no change to down from the freeze until the restarted agent has taken its share back and the endpoints have stayed put for 17 s, nor to down or unknown from there through both graceful replacements |

It prints each measured time beside its budget and, where the probe's rules give one, its worst
case (E2's stall: 1 + 4 + 0.5 target durations and the 2 s upload wait, 24 s), and exits
non-zero on any failure. CI runs it on every pull request that touches the code, the console,
the chart or the kind files, and on every push to main.

`just kind-load` is E5, a measurement run by hand (about 20 minutes): one agent probes 300 of
the fake origin's streams at the standard probe profile for 15 minutes, and a table reports
the agent's CPU and memory, the server's ingestion latency (p99), observations ingested a
second, the database's growth, and the CPU and memory of the server, the engines, the fake
origin and PostgreSQL. It fails if any observation was dropped or refused or any batch was
not stored, if any stream is not up at the end or turned down or unknown during the window, or
if the agent read late or skipped samples on more than 1 in 100. It changes the release for
the run (300 streams on the fake origin, one agent) and rolls it back after, however the run
ends. `STONEFLY_LOAD_STREAMS` and `STONEFLY_LOAD_SECONDS` change the size; the script's header
says where each number comes from.

Watch real streams on a cluster of their own, never the one `kind-smoke` or `kind-load` runs
against. The smoke turns every endpoint unknown for a while (E3 scales the agents to zero) and
freezes and kills an agent (E4); `kind-load` puts every stream on one agent for about 18
minutes, and its closing `helm rollback` undoes any upgrade made meanwhile; and the smoke's
live events check needs 15 quiet seconds across the whole tenant, which one flapping real
stream breaks. Keep `stonefly` on 8088 for real streams and run the checks on a second
cluster, naming both variables on every command (the scripts stop when the API on the port is
not the named cluster's own):

```sh
STONEFLY_KIND_CLUSTER=stonefly-checks STONEFLY_KIND_HOST_PORT=8098 just kind-up
STONEFLY_KIND_CLUSTER=stonefly-checks STONEFLY_KIND_HOST_PORT=8098 just kind-smoke
STONEFLY_KIND_CLUSTER=stonefly-checks STONEFLY_KIND_HOST_PORT=8098 just kind-load
STONEFLY_KIND_CLUSTER=stonefly-checks just kind-down
kubectl config use-context kind-stonefly   # kind-up made kind-stonefly-checks the current one
```

### Troubleshooting

- **Port 8088 is taken.** Run a cluster with another `STONEFLY_KIND_HOST_PORT`. An existing
  cluster keeps the port it was created with: `just kind-down` first.
- **A tool is missing.** `just doctor` lists every tool with its version; the smoke also needs
  `jq` and `pnpm` (for Playwright).
- **Pods in `ErrImageNeverPull`.** The chart never pulls on kind (`pullPolicy: Never`):
  re-run `just kind-up`, which builds and loads the images.
- **`/api/v1/me` answers 500 or 404 `user not found`, agents not ready, or `could not put a
  live agent token into Secret`.** PostgreSQL on kind keeps its data in the pod (an emptyDir),
  so a replaced PostgreSQL pod starts empty: the schema, the dev user, every channel and
  endpoint, their history and the agent token are gone. The running API keeps the dev user it
  signed in at its first request, so it answers 500 while the schema is missing and 404 once
  it is back, until it restarts; the engine creates no observation partitions until its hourly
  pass. Run `just kind-up` again: the chart's migration recreates the schema, kind-up restarts
  the server and the engine when they started before that schema, waits for them, and gives
  the agents a new token. Channels and endpoints are not restored; add them again. A re-run on
  a healthy cluster restarts nothing.
- **A stream stays unknown.** No live agent holds it: `kubectl --context kind-stonefly -n
  stonefly get pods -l app.kubernetes.io/component=agent` and the agents' logs
  (`kubectl ... logs deploy/stonefly-agent`). The console's Settings list the live agents.
- **A test says `blocked`.** The URL resolves to a private or special-purpose address, which
  the agents refuse (ADR 0016); on kind only the fake origin's address is allowed.
- **A smoke budget fails on a busy machine.** E2 to E4 time real behaviour; a machine loaded by
  other builds can push them over. Re-run on a quieter machine before suspecting the code;
  the printed times show how far over it was.
- **kubectl points at the wrong cluster.** `just kind-up` makes `kind-<cluster>` the current
  context. Every script names its kubectl context explicitly, and the ones that also call the
  API through the Gateway (up, smoke and load) check that the API on
  `STONEFLY_KIND_HOST_PORT` is that cluster's own (the user it signs in must be in that
  cluster's database) before they act through it, and stop if it is not: an existing cluster
  keeps the port it was created with, so naming a cluster without its port would otherwise
  point kubectl at one cluster and the API calls at another. Their port-forwards take local
  ports the system picks and are checked before each use, so runs on two clusters at once
  never reach each other's forwards.

## Layout

```
crates/
  domain/           pure types and rules: no I/O, no async
  application/      use cases and the ports (traits) they need
  protocol/         the agent protocol's messages (ADR 0013)
  agent/            the probe agent: sessions, uploader, assignments
  infra-postgres/   PostgreSQL adapters, migrations runner
  infra-media/      the HLS reader (ADR 0011)
  infra-http/       the guarded fetcher (ADR 0016)
  infra-crypto/     the cipher that seals auth profile credentials (ADR 0014)
  api/              HTTP transport: routes, problem documents, middleware, OpenAPI
  telemetry/        logging, metrics, shutdown signals
  testkit/          fakes for every port, and the fake origin (synthetic live HLS with faults)
bins/
  stonefly-server/  composition root: `api`, `engine`, `migrate`, `agent-token`, `openapi`
  stonefly-agent/   the probe agent as a process
  stonefly-testorigin/  the fake origin as a process, for kind, demos and the soak test
migrations/         SQL migrations, forward only
.sqlx/              offline query metadata (`just sqlx-prepare`)
api/openapi.json    the API contract, generated and committed (`just openapi`)
web/                the console: React, TypeScript, Vite
deploy/
  helm/stonefly/    the Helm chart, with a strict values schema
  kind/             local cluster: config, Gateway, PostgreSQL, up, smoke and load scripts
  local/            dependency containers for the inner loop
docs/               architecture and decision records (docs/adr/README.md lists them)
```

## Endpoints

| Path | Port | Purpose |
|---|---|---|
| `/api/v1/*` | 8080 | the public API |
| `/agent/v1/*` | 8081 | the agent API: probe agents only, never routed |
| `/api/openapi.json`, `/api/docs` | 8080 | the API contract and its reference page |
| `/livez` | 9090 | the process is up (never checks dependencies) |
| `/readyz` | 9090 | ready for traffic: database reachable, not shutting down |
| `/metrics` | 9090 | Prometheus metrics |

Ports 8081 and 9090 are never routed through the Gateway. The agent serves `/livez`, `/readyz`
and `/metrics` on its own port 9090.

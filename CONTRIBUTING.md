# Contributing

## Tooling

macOS with Homebrew:

```sh
brew install bash just pnpm kind kubernetes-cli helm kubeconform jq cargo-nextest cargo-deny \
  cargo-llvm-cov sqlx-cli cargo-binstall
cargo binstall cargo-machete
rustup component add llvm-tools-preview
```

Docker Desktop must be running. Rust comes from `rust-toolchain.toml` (rustup installs it on
first use); Node.js from `web/.node-version`. The kind scripts (`deploy/kind/smoke.sh` and
`load.sh`) need bash 5 and macOS's own `/bin/bash` is 3.2, so Homebrew's bin directory must
come before `/bin` on `PATH`, as Homebrew's shell setup puts it. `just doctor` checks all of it.

## Definition of done

A change is ready to merge when:

1. `just check` passes locally, and CI is green.
2. New behaviour has a test that failed before the change. A bug fix starts with the test
   that reproduces it.
3. Generated files are regenerated and committed: `.sqlx/` (`just sqlx-prepare`),
   `api/openapi.json` (`just openapi`), `web/src/api/schema.gen.ts` (`just web-client`),
   `web/src/routeTree.gen.ts` (any web build).
4. A decision with lasting effect has an ADR in `docs/adr/`.
5. The pull request says what to look at and how to run it.

A second, automated review is available on request: comment `@claude review` on the pull request
(`.github/workflows/claude-review.yml`). It posts inline findings ranked P0 to P2 and cannot push
or approve. It needs the repository secret `CLAUDE_CODE_OAUTH_TOKEN` (`claude setup-token`).

## Conventions

### Rust

- Layers point inward: `api` and `infra-*` depend on `application`, which depends on
  `domain`. `domain` has no I/O and no async. See ADR 0001.
- Types carry the invariants. Validated newtypes (`Email`, `TenantSlug`), enums for states,
  exhaustive matches on domain enums. Clippy denies wildcard arms on enums.
- Errors are typed with `thiserror` per crate. Application errors map to HTTP in one place
  (`crates/api/src/error.rs`) as RFC 9457 problem documents. `anyhow` only in `main`.
- No `unwrap`, `expect` or `panic!` outside tests. Clippy enforces it; an `#[allow]` needs a
  `reason`.
- Nondeterminism goes through ports: `Clock`, `IdGenerator`. Tests use `FixedClock` and
  `SequentialIds` from `stonefly-testkit`.
- Every external call has a timeout. Long-lived tasks take a cancellation token.
- Times are `jiff::Timestamp`; see ADR 0009.
- API response shapes are pinned by `insta` snapshots in `crates/api/tests/snapshots/`. A
  changed shape fails the test; when the change is intended, rerun with
  `INSTA_UPDATE=always`, read the diff of the `.snap` files and commit them with the change.

### Database

- SQL is written by hand and checked at compile time (`sqlx::query!`). The build is offline
  from `.sqlx/`; refresh it with `just sqlx-prepare` after changing a query or migration.
- Migrations only move forward. A breaking change ships as expand, migrate, then contract,
  so the running version always works with the new schema.
- Every table carries `tenant_id`. Every repository method takes the tenant.
- A mutation and its audit entry commit in the same transaction.
- Values are validated when they are written and trusted when they are read: repositories
  rebuild them with `restore` (structure only: the right jsonb shape, a known kind), never with
  `parse`. So tightening a validator never turns older rows into 500s, and it is not enough on
  its own either: ship it with a migration that fixes or flags the rows the new rule rejects,
  or keep a lenient path for them, and say which in the PR.
- Database tests use `#[sqlx::test]`, which creates a throwaway database per test.
- sqlx names that database after the test's module and function only, on the server
  `DATABASE_URL` points at, whichever database the URL names. Two checkouts holding the same
  tests (a branch, one stacked on it, a merge of both) that run them at the same time against
  one server drop each other's databases and fail at random: run them one at a time, or give
  each checkout its own server.
- A failure inside sqlx's setup (`failed to connect to setup test database`, a `Protocol`
  error such as `unknown message type`) is the connection, not the code under test. Through
  Docker Desktop's port forwarding on macOS it was seen about once in 3,000 test setups; run
  the test again before chasing it.

### Stored probe state

- `endpoint_state.memory` holds the probe state machine's memory between reports: the serde
  form of `EndpointState` and of every type it holds (`crates/domain/src/probe/`).
  `EndpointState::MEMORY_FORMAT` names that form, and a row is decoded only when its number is
  this build's; any other is set aside and the endpoint measures afresh (ADR 0015).
- Any change to the stored form raises `MEMORY_FORMAT` in the same change: a field added,
  removed, renamed or retyped, a variant added, a serde attribute changed, or a stored value
  that keeps its shape but changes its meaning. A rule that only reads the memory differently
  does not.
- The test `probe::state::memory_format` holds you to it. When it fails: raise
  `MEMORY_FORMAT`; give the new field or variant a value in the representative state
  (`history/representative.rs`, or `stored_enum_variants`); record the new snapshot with
  `INSTA_UPDATE=always` and delete the previous format's `.snap` (git keeps it); append the line
  the test asks for to `FORMATS`. Never edit a line of `FORMATS`, and never re-record a format's
  snapshot in place: rows of that format may exist.
- Say in the pull request that every endpoint reads `unknown` and measures afresh once after
  the deploy; it shows as a burst of `stonefly_state_memory_resets_total`.

### Web

- Strict TypeScript, Biome for lint and format (`pnpm run fix`).
- API types come from the generated client only; never hand-write a response type.
- Components use the semantic colour tokens in `src/styles.css`, never raw palette colours.
- Accessible by default: labelled controls, keyboard reachable, role-based test queries.
- Browser tests serve the build on port 4173. To run them in several checkouts at once (git
  worktrees), give each its own port: `STONEFLY_E2E_PORT=4183 just web-e2e`.

### Coverage

The crates that hold the monitor's judgement, `stonefly-domain` and `stonefly-infra-media`, and
the ones that guard its secrets and every outbound request, `stonefly-infra-crypto` and
`stonefly-infra-http`, each have a 90% line-coverage floor in CI (`just coverage-floor`). Each
crate is measured on its own, so one crate's coverage cannot make up for another's. Coverage is
a floor, not a goal: test behaviour, not getters.

Run `cargo llvm-cov clean --workspace` before a coverage run and again after it. Before:
instrumented artifacts left from an earlier run make a crate read far below its real coverage
(the tell is `warning: N functions have mismatched data`; one run read 79% where a clean one
read 95.7%). After: the instrumented build and its profiles sit under `target/` beside the
normal build and take several gigabytes.

## Customer data

Real stream URLs and customer names live in the database of an environment, never in this
repository: not in fixtures, tests, logs pasted into issues, or screenshots in pull requests.
Tests use synthetic streams from the fake origin.

## Infrastructure

Terraform changes come as pull requests that state the plan summary, what is created, the
hourly and monthly cost, the commands to run, the checks afterwards and the destroy command.
Only the account owner runs `terraform apply` and `terraform destroy`.

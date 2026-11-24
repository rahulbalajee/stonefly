# Contributing

## Tooling

macOS with Homebrew:

```sh
brew install just pnpm kind kubernetes-cli helm kubeconform cargo-nextest cargo-deny \
  cargo-llvm-cov sqlx-cli cargo-binstall
cargo binstall cargo-machete
rustup component add llvm-tools-preview
```

Docker Desktop must be running. Rust comes from `rust-toolchain.toml` (rustup installs it on
first use); Node.js from `web/.node-version`. `just doctor` checks all of it.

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

## Customer data

Real stream URLs and customer names live in the database of an environment, never in this
repository: not in fixtures, tests, logs pasted into issues, or screenshots in pull requests.
Tests use synthetic streams from the fake origin.

## Infrastructure

Terraform changes come as pull requests that state the plan summary, what is created, the
hourly and monthly cost, the commands to run, the checks afterwards and the destroy command.
Only the account owner runs `terraform apply` and `terraform destroy`.

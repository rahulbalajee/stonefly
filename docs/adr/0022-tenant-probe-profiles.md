# 0022. Tenants own probe profiles that change judgement only

- Status: accepted
- Date: 2026-12-02

## Context

Every check kind has a default severity, the worst status its findings may cause (ADR 0012,
"Severity"), and a probe profile may override it per kind. Until Phase 2 the only profiles were
the three built-ins (light, standard, full), shared by every tenant. A tenant that relies on
wall-clock time wants `timestamps_ahead` to degrade its streams; another wants a check that
misfires on its encoders demoted. So tenants now own profiles (PR 2.0c).

Three forces shape how. First, ADR 0015 sets an endpoint's stored measurements aside and moves
its assignment's generation whenever its probing changes, because measurements of the old
probing say nothing of the new; doing that on every edit of a profile would blind each of its
endpoints for a while. Second, profiles are edited, deleted and referenced by endpoint writes
at the same time, by different people, and none of them may block ingestion. Third, a demotion
is a sharp tool: with the availability checks demoted to advisories, a stream whose every read
fails would read up, "all checks pass".

## Decision

### What a tenant's profile is

- A name, a description, a `kind` (the built-in whose probing it uses: which renditions and
  segments agents fetch, and every threshold) and `check_severities`, a map from check kind to
  severity that holds overrides only. An entry equal to the kind's default is dropped, not
  refused. Thresholds are not overridable.
- Names are unique by `lower()` among the tenant's live profiles and the built-ins. Writes are
  optimistic by `version`. Deletes are soft and refused (409 `conflict`) while a live endpoint
  uses the profile. The built-ins stay shared and immutable.
- `probe_profiles:write` (operator, admin) creates, changes and deletes; reads need
  `channels:read`. Every write is audited (`probe_profile.created`, `.updated`, `.deleted`); an
  update's details list `severities_changed` with each kind's severity before and after, so a
  demoted `down` check stands out.
- An endpoint may use a built-in or a live profile of its own tenant: the repository checks it
  under the lock below, and a constraint trigger (migration 0010) is the backstop.

### The kind is fixed once created

An update changes the name, the description and the severities, never the kind: an update body
naming `kind` is refused as an unknown field, the repository never writes it, and a trigger
refuses any change of a profile's id, tenant, kind or built-in flag. To probe another way,
create a profile of the other kind and move the endpoints to it; each move to another kind is a
change of probing and resets as ADR 0015 says.

### Judgement-only changes skip ADR 0015's reset

A change of a profile's severities, and a move of an endpoint between two profiles of one kind,
change how findings are judged and nothing that is fetched or measured: both profiles read the
same renditions, sample the same segments and use the same thresholds. The stored results keep
the severity they were judged with (state format 5), and the next report judges every check
again with the profile's severities as ingestion reads them through the endpoint's row. So the
memory stays, the assignment's generation stays, and no status change is recorded at the edit.
The agent is sent the same probe settings, which carry the kind alone. A same-kind move moves
the endpoint's version and with it the assignment's `config_version`, so the agent restarts its
session as on a rename; a change of a profile moves nothing the agent is handed.

### Locks, and why they cannot form a cycle

A profile's row is locked three ways, each taken by the statement that reads the row:

| Who | Lock | Waits for | Never waits for |
|---|---|---|---|
| A delete | `FOR UPDATE`, then counts live endpoints | endpoint writes naming it, edits | |
| An endpoint write naming it (insert, update, move) | `FOR KEY SHARE`, re-checking `deleted_at is null` | a delete | an edit |
| An edit of name, description or severities | `FOR NO KEY UPDATE` | a delete, another edit | endpoint writes |

A delete and an endpoint write therefore never pass each other: whichever commits second sees
the other (the delete counts the endpoint and refuses, or the write finds the profile deleted
and refuses with a 422 on `probe_profile_id`). An edit and an endpoint write never wait for
each other. There is no cycle: a delete and an edit lock the profile row first and then wait
for no other lock (they check names, update their own row and append an audit row), and
ingestion and the engine never lock a profile (ingestion reads it through a join from the state
row it locks). The only other holder of a profile lock is an endpoint write, so no transaction
waits for a profile lock while holding one that a holder of the profile lock waits for. Each
order has a test that fails when its lock is weakened or strengthened.

### Demotion, and a stream with no successful read

Demoting any check to an advisory, `manifest_unreachable` included, is allowed and audited; the
console's profile form is to ask before it demotes a `down` check (PR 2.0c.5). But a stream with
no successful read is never shown up. Where the status is derived, after the results, the
endpoint reads `unknown` instead of `up` when every playlist it reads has failed since a good
read, each for a run the availability checks themselves rate a warning (their rule: as many
reads in a row as `unreachable_warn_after`, or a run longer than `unreachable_fail_span`; no
threshold of its own). The reason says so ("no successful read: ..."), and the demoted findings
stay listed as advisories.

- Down and degraded stand as derived: a demotion to `degraded` still degrades and still alerts
  as degraded. Only a status that would be up changes.
- One failed read is no warning, so it never flips the status: no new flapping. The first good
  read brings the stream back up.
- While renditions are read, their reads decide: a multivariant playlist that still reads lists
  the renditions and says nothing of whether they play. Its failures count only while no
  rendition is held. A rendition the ladder no longer lists does not count, as for the
  availability checks.
- Unknown never pages (ADR 0018), so the rule hides nothing a page would have said: with these
  checks demoted, up would not have paged either.
- With the default severities the rule never changes a status, because the availability checks
  already degrade the same stream; the E9 replay reads as before (370 healthy sessions, 0 down,
  2 degraded). It changes judgement only, so the stored state's format is unchanged.

### Stored severities are read by structure

`check_severities` is a JSON object (the table checks it). On every read, the console's and
ingestion's alike, an entry this build cannot read is skipped and its kind keeps its default:
a kind or a severity it does not know (a newer build may write them during a rollout) or a
value that is not a string. One such entry never fails a list, a read or a report. On write,
the column is written only when an update changes the severities as read, so a rename or a new
description leaves it as stored; when they change, every stored entry of a kind this build does
not know is kept as written beside the new overrides, so a newer build's overrides survive an
edit by an older one, and the reverse after a rollback.

### Listed a page at a time, built-ins first

`listProbeProfiles` pages like every other tenant-owned list (`limit` 1 to 200, default 50, and
`cursor`), with no cap on how many a tenant may create, also like the others. The order is the
built-ins, lightest first, then the tenant's own by id. Nothing makes a tenant's id sort after
the built-ins' fixed ones (ids come from the id port; the tests' sequential ids sort below), so
the keyset is the pair (not a built-in, id); the cursor stays an id, and the store reads which
side of the pair it is on. The console reads
every page and refetches the list as often as the auth profiles, since tenants now write it.

## Consequences

- Tenants tune what pages them without blinding their streams: an edit takes effect at the
  next report, with no measuring afresh and no status change of its own.
- A demotion can still silence a real fault's status, which the audit entry and the console's
  confirmation make visible; a stream that cannot be read at all shows unknown, not up.
- An entry of a kind this build does not know can be removed only by a build that knows it.
- Threshold overrides would change what is measured, not only how it is judged: they would need
  ADR 0015's reset and a decision of their own.
- Revisit the "no successful read" rule if a check ever judges a stream from something other
  than its playlist reads (a platform signal), since such a stream may be seen without a read.

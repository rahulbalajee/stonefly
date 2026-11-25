# 0014. Seal secrets with AES-256-GCM, bound to their owner, behind a Cipher port

- Status: accepted
- Date: 2026-11-24

## Context

Auth profiles hold what a protected stream needs on every request: headers, query parameters,
cookies or a bearer token. The master plan (4.5, 4.10) requires those values to be encrypted at
rest, sent to agents only over the agent protocol, and held in memory only. Standard Brightcove
live URLs need none of this (their pathmap tokens are in the URL and carry no expiry, Phase 1
plan D4), but a customer's own CDN can add a viewer token scheme, and later credential kinds
(CDN signed-URL generators) keep signing keys here too.

What we defend against:

- a database dump or backup that leaks: the values must be useless without the key;
- a row copied onto another: someone with write access to the database, or a bug, moving one
  stream's credential to another profile or tenant must not yield a working credential;
- a revoked credential put back: an older ciphertext of the same profile (from a backup or a
  dump) copied over the current one must not open;
- leaks through side channels we control: API responses, audit rows, logs, error messages;
- key mix-ups during a rotation or a change of key source;
- a credential sent somewhere it is not meant for: an endpoint pointed at another host while
  keeping its profile (see "Where a credential may be sent").

The local key now has to become a KMS-wrapped data key in AWS (Phase 3) without rewriting
stored values or the services that use them.

What this does not defend, and is accepted for now: **stream URLs are credentials too, and they
are stored in clear.** A standard BLIVE playback URL carries a pathmap JWT with no `exp` (Phase
1 plan D4), so whoever holds the URL can play the stream for as long as the job exists; a
forensic-watermark (NAGRA) URL carries a `/wmt:<jwt>/` token that grants playback until it
expires. Endpoints keep their URL in clear in `endpoints.source_config`, and every endpoint
response returns it in full to anyone with `channels:read`, viewers included. Audit rows keep
only the host and which parts changed. The owner accepted this on 2026-11-24 only while
Stonefly is internal-only. It must be revisited before any customer-facing tenant exists:
sealing URLs at rest with this cipher (purpose `endpoint_url`, bound to the tenant, the
endpoint and a generation), keeping in clear only what listing and audit need (scheme, host, a
display form without the query), and returning the full URL only through a reveal route behind
its own permission, with an audit row per reveal. The Phase 1 plan carries it as a follow-up.

## Decision

### The port

`stonefly_application::ports::Cipher` seals and opens bytes against a `SecretContext` (purpose,
tenant id, owner id). It is async because a KMS key source answers over the network. A sealed
value is a `SealedSecret`: the id of the key that sealed it and the adapter's ciphertext. The
auth profile service is the only caller today; it seals the whole credential (names and values,
as JSON) and stores a non-secret summary (which names are set, whether a bearer token is) next
to it for the API and the console.

### The adapter: `stonefly-infra-crypto`

- **Algorithm.** AES-256-GCM from RustCrypto's `aes-gcm` 0.11.1, with its `zeroize` feature so
  key schedules are wiped when dropped.
- **Layout.** One format byte (1), a 96-bit nonce, then the ciphertext and its 16-byte tag. The
  key id is stored in its own column. A later layout takes a new format byte and both stay
  readable.
- **Nonces.** Random, from the operating system, for every seal. With random 96-bit nonces
  AES-GCM stays within its bounds for about 2^32 messages per key; auth profiles are written a
  few times a day, so a key is rotated for other reasons long before that.
- **Associated data.** `stonefly/v1/`, the purpose name, a zero byte, the tenant id and the
  owner (auth profile) id as 16 bytes each, then the generation as 8 bytes, big-endian. A
  ciphertext moved to another profile or tenant fails authentication instead of opening. A test
  proves it.
- **Generation.** The profile's version when the credential was sealed, kept in
  `auth_profiles.secret_generation`: a rename keeps it, a replacement takes the new version.
  An older ciphertext of the same profile copied over the current one is bound to an older
  generation and does not open (a test copies one back after a replacement). The limit: the
  generation lives in the same row, so someone who can write the database and rolls back the
  ciphertext and its generation together restores the old credential. Closing that needs a
  monotonic counter outside the database (a KMS encryption context cannot hold one either);
  the audit log records every replacement, and the generation stops the cheaper attack of
  splicing in an old ciphertext alone.
- **Key.** 32 random bytes written as 64 hexadecimal characters in a file
  (`--secrets-key-file`, `STONEFLY_SECRETS_KEY_FILE`; create one with `openssl rand -hex 32`).
  Surrounding whitespace is ignored; any other size or encoding refuses to start, without
  echoing the file, and a file over 4 KiB is refused unread. A key file that others can access,
  or that its group can write, loads with a warning in the log. Group read alone is accepted:
  Kubernetes adds it for the pod's fsGroup on every Secret volume (defaultMode 0400 arrives as
  0440), and the non-root server reads the root-owned file through that group. The mode bits
  cannot say who else is in a file's group, and comparing it with the server's own group needs
  a syscall std does not offer (and would pass the `staff` group all macOS users share), so
  keep a workstation's key at `chmod 600`. The server refuses to start in production without
  a key. A local server without one runs with `UnconfiguredCipher`: creating an auth profile
  and replacing a profile's credential answer 503 `secrets_unavailable`, because both seal;
  listing, reading, renaming and deleting profiles work, because none of them opens or seals a
  secret, and so does everything else. `just deps-up` creates a git-ignored development key in
  `.secrets/`.
- **Key id.** `local:` plus the first 8 bytes, in hex, of SHA-256 over a domain prefix and the
  key. It is derived, so no setting can pair a key with the wrong id; every replica computes the
  same one; and it reveals nothing useful about the key. The prefix names the key source, so a
  KMS source (`kms:...`) cannot collide with it.
- **Rotation.** `AesGcmCipher` seals with one active key and opens with it or any retired key,
  chosen by the stored key id. Rotating means adding the new key as active, keeping the old one
  as retired (`--secrets-retired-key-files`, `STONEFLY_SECRETS_RETIRED_KEY_FILES`), re-sealing
  every value (a job not built yet), then dropping the old key.

### Handling around it

- Secret values live in `secrecy::SecretString` and `SecretSlice<u8>` in memory, which never
  print. The serialised credential is zeroed after sealing; copies that serde makes while
  writing it are best effort, which is the honest limit of a managed-memory serialiser.
- The API accepts secrets on create and update and never returns them; responses say which
  names are set. Audit rows record names and that a credential was replaced, never values.
  Validation errors name the rule and the entry by its position (`header 2`), never its name
  or value: a rejected name is often a pasted `name: value`. A body of the wrong shape is
  reported by its JSON path and the kind of problem only, because serde's own message quotes
  the offending value.
- Only `ProbeSecrets`, a service for the agent assignment path, opens a credential. It takes no
  actor, so the public API's state never holds one and no public handler can reach it.

### Where a credential may be sent

Encryption at rest does not stop a credential from being redirected. Without a limit, anyone
with `channels:write` could attach any auth profile to an endpoint whose URL host they control,
or move an endpoint's URL to such a host and keep its profile; once agents receive opened
credentials (PR 1.4) the secrets would go there. So every auth profile carries `allowed_hosts`,
1 to 50 entries, shown by the API (they are not secret):

- an entry is an exact host name (`cdn.example.com`, lowercase, an IPv4 address matches as
  written) or `*.` and a domain of at least two labels (`*.example.com`), which covers every
  host below that domain but not the domain itself; IPv6 addresses, ports, schemes and paths
  are refused;
- creating or updating an endpoint with a profile (attaching it, changing the URL, or both)
  requires the URL's host to match an entry, otherwise 422 on `source.url`
  (`endpoints.source.url` with the endpoint's position inside a new channel);
- changing a profile's hosts is refused with 409 while a live endpoint using it has a host the
  new list leaves out (`GET /api/v1/endpoints?auth_profile_id=...` lists them);
- the check runs in the repository, inside the write's transaction, against the hosts read by
  the statement that locks the profile (`FOR SHARE` for endpoint writes, `FOR UPDATE` for the
  profile change), so a concurrent change of either side cannot slip between check and write.
  Tests hold one side's transaction open and show the other waits and then refuses;
- changes to `allowed_hosts` are audited with the list before and after.

The agent checks the host it is about to send to against the profile again (PR 1.5): the
server's check covers the stored URL, the agent's covers redirects and, later, source kinds
whose host is only known once a resolver has answered.
- Deleting an auth profile clears its ciphertext, so a deleted profile's secret is gone, not
  hidden behind a flag.

### Why this crate

- **RustCrypto `aes-gcm`**: pure Rust, so no C toolchain in the image build; MIT or Apache-2.0;
  maintained (0.11.1 released 2026-08); audited by NCC Group with no significant findings (its
  README). It picks hardware AES and carry-less multiplication at run time on x86-64 (AES-NI,
  CLMUL) and 64-bit ARM, which is where it is constant time; both of our targets have them.
- **ring**: equally sound, but builds C and assembly, and offers no zeroizing of key material.
- **aws-lc-rs**: the choice if FIPS-validated cryptography is ever required, at the cost of a
  CMake and C build in every image. Revisit then; the port keeps the swap local.
- **AES-GCM-SIV** (nonce-misuse resistant) was considered. At our write rate random nonces are
  safe, and AES-GCM is what KMS envelope encryption pairs with, so one algorithm serves both
  key sources.

### Scope notes (recorded in the PR 1.3 review)

- **`credential_kind` lives on `auth_profiles`, behind a reference.** The Phase 1 plan (4.0
  and task 1.3.1) has endpoints store `credential_kind` and an encrypted secret. They store an
  `auth_profile_id` instead, and the kind, the summary and the sealed secret live on the
  profile. A deliberate deviation: one credential is shared by many endpoints (a CDN token for
  every stream of a customer), so it is rotated in one place; every secret lives in one table
  under one sealing context and one write-only API resource with its own permission
  (`auth_profiles:write`); and endpoints, which viewers read, hold nothing secret. The registry
  of kinds is unchanged: a new credential kind is a new variant and a widened check constraint.
- **`probe_tests:run` and `agents:read`** (plan 4.8) arrive with the routes that need them in
  PR 1.4; no route in PR 1.3 would check them.
- **Endpoint role (origin or CDN) and regions** are deferred to Phase 7, with remote probe
  regions. Labels (`cdn=...`) carry the distinction until then.
- **`endpoints.probe_profile_id`** references `probe_profiles (id)` without a tenant: the
  built-ins belong to no tenant, and the repository checks that a profile is a built-in or the
  endpoint's tenant's own. When tenants can own probe profiles, that rule needs to be in the
  schema too (a tenant-scoped reference or a trigger), as channels and auth profiles have.

## Consequences

- A KMS envelope adapter is a second implementation of the port with its own key-id prefix;
  the schema, the services and the stored values do not change.
- Losing the key file loses every stored credential: they must be entered again. Keep the key
  apart from database backups (a key next to the dump defeats the encryption) and back it up
  on its own. In kind the key is created into a Kubernetes Secret (Phase 1 PR 1.7).
- The chart does not mount a key yet; a production deployment needs one before it can start
  (PR 1.7 for kind, Phase 4 for AWS).
- Agents receive opened credentials over the agent protocol (PR 1.4). In kind that path is
  plain HTTP inside the cluster behind a NetworkPolicy until remote regions bring TLS (Phase 7).
- Revisit if FIPS validation is required, if secret writes grow by orders of magnitude, or when
  KMS arrives.

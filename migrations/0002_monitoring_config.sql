-- Monitoring configuration: probe profiles, auth profiles, channels and endpoints.
--
-- The conventions of 0001 apply. In addition:
--   * channels, endpoints and auth profiles are deleted softly (deleted_at), so history that
--     names them (status changes, incidents) keeps its target. Names are unique among live rows
--     only, ignoring case, through partial unique indexes; the repositories turn a violation of
--     one into a "name taken" answer by the index name.
--   * every write carries the version the writer read; the row's version moves on every change.
--   * kinds are registries: source_kind and credential_kind are text with a check constraint,
--     and each kind keeps its own configuration in a jsonb document that the application
--     validates. A new kind widens the check in a one-line migration; no column changes.
--   * secrets never appear in clear. auth_profiles keeps the sealed credential (the key id and
--     the ciphertext, ADR 0014) and, separately, a summary of the names it sets.

create table probe_profiles (
    id          uuid        primary key,
    -- Null for a built-in, which every tenant shares and nobody edits. A tenant's own
    -- profiles (later) carry their tenant.
    tenant_id   uuid        references tenants (id),
    name        text        not null check (char_length(name) between 1 and 100),
    description text        not null,
    kind        text        not null check (kind in ('light', 'standard', 'full')),
    builtin     boolean     not null,
    created_at  timestamptz not null,
    check (builtin = (tenant_id is null))
);

-- The built-ins, with the fixed ids of stonefly_domain::monitoring::ProbeProfileId. Their rules
-- live in code (ProbeProfile::builtin); these rows give endpoints something to refer to. A
-- repository test checks that they match NamedProbeProfile::builtins().
insert into probe_profiles (id, tenant_id, name, description, kind, builtin, created_at) values
    ('00000000-0000-0000-0000-000000000b01', null, 'light',
     'Top and bottom rendition, one segment a minute from the lowest. For fleet-wide coverage at the least CDN egress.',
     'light', true, '2026-11-24T00:00:00Z'),
    ('00000000-0000-0000-0000-000000000b02', null, 'standard',
     'Every rendition, one segment per rendition a minute, staggered. The default.',
     'standard', true, '2026-11-24T00:00:00Z'),
    ('00000000-0000-0000-0000-000000000b03', null, 'full',
     'Every rendition, every new segment. For premium events.',
     'full', true, '2026-11-24T00:00:00Z');

create table auth_profiles (
    id                 uuid        primary key,
    tenant_id          uuid        not null references tenants (id),
    name               text        not null check (char_length(name) between 1 and 100),
    -- The hosts the credential may be sent to: exact names, or '*.' and a domain for its
    -- subdomains. An endpoint uses the profile only with a URL on one of them, checked by the
    -- repositories under the row lock, since the rule (wildcards) lives in the domain code.
    allowed_hosts      text[]      not null
                                   check (cardinality(allowed_hosts) between 1 and 50),
    credential_kind    text        not null check (credential_kind in ('static')),
    -- What the credential sets, without values: header, parameter and cookie names, and
    -- whether a bearer token is present. Shown by the API; never secret.
    credential_summary jsonb       not null check (jsonb_typeof(credential_summary) = 'object'),
    -- The credential, sealed with the tenant, this row's id and secret_generation as
    -- associated data, so it cannot be opened as another profile's, nor put back once
    -- replaced. Erased when the profile is deleted.
    secret_key_id      text,
    secret_ciphertext  bytea,
    -- The version at which the credential was sealed: a rename keeps it, a replacement takes
    -- the new version.
    secret_generation  bigint,
    created_at         timestamptz not null,
    updated_at         timestamptz not null,
    version            bigint      not null check (version >= 1),
    deleted_at         timestamptz,
    unique (tenant_id, id),
    check (
        (deleted_at is null and secret_key_id is not null and secret_ciphertext is not null
            and secret_generation between 1 and version)
        or (deleted_at is not null and secret_key_id is null and secret_ciphertext is null
            and secret_generation is null)
    )
);

create unique index auth_profiles_live_name on auth_profiles (tenant_id, lower(name))
    where deleted_at is null;
create index auth_profiles_live on auth_profiles (tenant_id, id) where deleted_at is null;

create table channels (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    name        text        not null check (char_length(name) between 1 and 200),
    labels      jsonb       not null default '{}'::jsonb check (jsonb_typeof(labels) = 'object'),
    created_at  timestamptz not null,
    updated_at  timestamptz not null,
    version     bigint      not null check (version >= 1),
    deleted_at  timestamptz,
    unique (tenant_id, id)
);

create unique index channels_live_name on channels (tenant_id, lower(name))
    where deleted_at is null;
create index channels_live on channels (tenant_id, id) where deleted_at is null;
-- Label selectors are containment queries (labels @> '{"tier": "premium"}').
create index channels_labels on channels using gin (labels jsonb_path_ops)
    where deleted_at is null;

create table endpoints (
    id               uuid        primary key,
    tenant_id        uuid        not null references tenants (id),
    channel_id       uuid        not null,
    name             text        not null check (char_length(name) between 1 and 100),
    labels           jsonb       not null default '{}'::jsonb check (jsonb_typeof(labels) = 'object'),
    format           text        not null check (format in ('hls')),
    -- Where the playback URL comes from. 'static': source_config is {"url": "..."}.
    source_kind      text        not null check (source_kind in ('static')),
    source_config    jsonb       not null check (jsonb_typeof(source_config) = 'object'),
    auth_profile_id  uuid,
    probe_profile_id uuid        not null references probe_profiles (id),
    -- A disabled endpoint keeps its configuration and history but is not probed.
    enabled          boolean     not null,
    created_at       timestamptz not null,
    updated_at       timestamptz not null,
    version          bigint      not null check (version >= 1),
    deleted_at       timestamptz,
    -- Composite keys keep an endpoint, its channel and its auth profile in one tenant.
    foreign key (tenant_id, channel_id) references channels (tenant_id, id),
    foreign key (tenant_id, auth_profile_id) references auth_profiles (tenant_id, id)
);

create unique index endpoints_live_name on endpoints (channel_id, lower(name))
    where deleted_at is null;
create index endpoints_live on endpoints (tenant_id, id) where deleted_at is null;
create index endpoints_live_channel on endpoints (tenant_id, channel_id, id)
    where deleted_at is null;
create index endpoints_live_auth_profile on endpoints (tenant_id, auth_profile_id)
    where deleted_at is null and auth_profile_id is not null;
create index endpoints_labels on endpoints using gin (labels jsonb_path_ops)
    where deleted_at is null;

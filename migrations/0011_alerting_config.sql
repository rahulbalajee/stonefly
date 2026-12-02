-- Alerting configuration (Phase 2, PR 2.2; ADR 0018, ADR 0020): alert rules, notification
-- channels, notification routes, mutes, schedules, and the schedule a stream channel follows.
--
-- The conventions of 0001 and 0002 apply: soft deletes (deleted_at), a version that moves on
-- every change, names unique among a tenant's live rows ignoring case (partial unique indexes
-- the repositories recognise by name), kinds as text with a check constraint and their own
-- configuration in jsonb. In addition:
--   * every reference between these tables, and from a stream channel to its schedule, is a
--     composite foreign key on (tenant_id, id), so no row can name another tenant's. Whether
--     the row named is still live is the repositories' check, under the row lock that also
--     makes a delete wait for a write in flight that names it.
--   * notification channels keep their secret exactly as auth profiles keep a credential (ADR
--     0014): the key id, the ciphertext and the generation it was sealed for, erased on delete;
--     beside them a summary that is shown and is never secret.
--   * every tenant starts with the default policy (plan 4.10): the rules "Stream down" and
--     "Stream degraded" and the routes "Pages" and "Chat", stored rows it may edit or delete.
--     The migration seeds the tenants that exist; a trigger seeds each tenant created later,
--     in the transaction that creates it, whatever code path does. A repository test checks
--     the seeded rows against stonefly_domain::alerting::{default_rules, default_routes}.

create table alert_rules (
    id                    uuid        primary key,
    tenant_id             uuid        not null references tenants (id),
    name                  text        not null check (char_length(name) between 1 and 100),
    -- The channel labels a rule judges: key to value, all must match; {} matches every channel.
    selector              jsonb       not null default '{}'::jsonb
                                      check (jsonb_typeof(selector) = 'object'),
    -- 'status': condition_config is {"statuses": ["down", ...]}.
    condition_kind        text        not null check (condition_kind in ('status')),
    condition_config      jsonb       not null check (jsonb_typeof(condition_config) = 'object'),
    severity              text        not null check (severity in ('critical', 'warning')),
    open_after_seconds    integer     not null check (open_after_seconds >= 0),
    resolve_after_seconds integer     not null check (resolve_after_seconds >= 0),
    enabled               boolean     not null,
    created_at            timestamptz not null,
    updated_at            timestamptz not null,
    version               bigint      not null check (version >= 1),
    deleted_at            timestamptz,
    unique (tenant_id, id)
);

create unique index alert_rules_live_name on alert_rules (tenant_id, lower(name))
    where deleted_at is null;
create index alert_rules_live on alert_rules (tenant_id, id) where deleted_at is null;

create table notification_channels (
    id                uuid        primary key,
    tenant_id         uuid        not null references tenants (id),
    name              text        not null check (char_length(name) between 1 and 100),
    kind              text        not null check (kind in ('pagerduty', 'slack', 'webhook')),
    -- What is not secret: {} for pagerduty and webhook, {"slack_channel": "..."} for slack.
    config            jsonb       not null check (jsonb_typeof(config) = 'object'),
    -- What the console shows of the secret (a webhook's scheme and host). Never secret.
    secret_summary    text        not null,
    -- The secret (routing key, bot token, or webhook URL and signing secret), sealed with the
    -- tenant, this row's id and secret_generation as associated data, purpose
    -- notification_channel. Erased when the channel is deleted.
    secret_key_id     text,
    secret_ciphertext bytea,
    secret_generation bigint,
    created_at        timestamptz not null,
    updated_at        timestamptz not null,
    version           bigint      not null check (version >= 1),
    deleted_at        timestamptz,
    unique (tenant_id, id),
    check (
        (deleted_at is null and secret_key_id is not null and secret_ciphertext is not null
            and secret_generation between 1 and version)
        or (deleted_at is not null and secret_key_id is null and secret_ciphertext is null
            and secret_generation is null)
    )
);

create unique index notification_channels_live_name
    on notification_channels (tenant_id, lower(name))
    where deleted_at is null;
create index notification_channels_live on notification_channels (tenant_id, id)
    where deleted_at is null;

create table notification_routes (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    name        text        not null check (char_length(name) between 1 and 100),
    -- The incident severities the route takes, at least one.
    severities  text[]      not null
                            check (cardinality(severities) >= 1
                                   and severities <@ array['critical', 'warning']::text[]),
    -- The channel labels it takes incidents of, as alert_rules.selector.
    selector    jsonb       not null default '{}'::jsonb
                            check (jsonb_typeof(selector) = 'object'),
    created_at  timestamptz not null,
    updated_at  timestamptz not null,
    version     bigint      not null check (version >= 1),
    deleted_at  timestamptz,
    unique (tenant_id, id)
);

create unique index notification_routes_live_name on notification_routes (tenant_id, lower(name))
    where deleted_at is null;
create index notification_routes_live on notification_routes (tenant_id, id)
    where deleted_at is null;

-- The notification channels a route sends to. A row of its own per channel, so the database
-- keeps both ends in one tenant; an array of ids could not.
create table notification_route_channels (
    tenant_id   uuid not null,
    route_id    uuid not null,
    channel_id  uuid not null,
    primary key (route_id, channel_id),
    foreign key (tenant_id, route_id) references notification_routes (tenant_id, id),
    foreign key (tenant_id, channel_id) references notification_channels (tenant_id, id)
);

-- The routes that send to a channel: counted before a channel is deleted.
create index notification_route_channels_channel
    on notification_route_channels (tenant_id, channel_id);

-- The composite key mutes refer to their author by, as endpoints have since 0003.
alter table users add constraint users_tenant_id_id_key unique (tenant_id, id);

create table mutes (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    -- The channel labels it mutes, as alert_rules.selector.
    selector    jsonb       not null default '{}'::jsonb
                            check (jsonb_typeof(selector) = 'object'),
    starts_at   timestamptz not null,
    ends_at     timestamptz not null,
    reason      text        not null check (char_length(reason) between 1 and 500),
    -- Who made it; null when no user did.
    created_by  uuid,
    created_at  timestamptz not null,
    updated_at  timestamptz not null,
    version     bigint      not null check (version >= 1),
    deleted_at  timestamptz,
    unique (tenant_id, id),
    foreign key (tenant_id, created_by) references users (tenant_id, id),
    check (ends_at > starts_at)
);

-- The mutes not yet ended, which the alerts loop reads.
create index mutes_live_ends on mutes (tenant_id, ends_at) where deleted_at is null;

create table schedules (
    id                  uuid        primary key,
    tenant_id           uuid        not null references tenants (id),
    name                text        not null check (char_length(name) between 1 and 100),
    -- An IANA zone name, looked up in the zone database at each read.
    time_zone           text        not null check (char_length(time_zone) between 1 and 64),
    -- The windows, each {"kind": "once", "start", "end"} or
    -- {"kind": "weekly", "days", "start", "duration"}.
    windows             jsonb       not null check (jsonb_typeof(windows) = 'array'),
    start_grace_seconds integer     not null check (start_grace_seconds >= 0),
    end_grace_seconds   integer     not null check (end_grace_seconds >= 0),
    created_at          timestamptz not null,
    updated_at          timestamptz not null,
    version             bigint      not null check (version >= 1),
    deleted_at          timestamptz,
    unique (tenant_id, id)
);

create unique index schedules_live_name on schedules (tenant_id, lower(name))
    where deleted_at is null;
create index schedules_live on schedules (tenant_id, id) where deleted_at is null;

-- The schedule a stream channel follows; null means always expected live.
alter table channels
    add column schedule_id uuid,
    add constraint channels_schedule foreign key (tenant_id, schedule_id)
        references schedules (tenant_id, id);

-- The channels that follow a schedule: counted before a schedule is deleted.
create index channels_live_schedule on channels (tenant_id, schedule_id)
    where deleted_at is null and schedule_id is not null;

-- The default policy of one tenant, as of `at`.
create function stonefly_seed_alerting_defaults(tenant uuid, at timestamptz) returns void
    language sql
as $$
    insert into alert_rules
        (id, tenant_id, name, selector, condition_kind, condition_config, severity,
         open_after_seconds, resolve_after_seconds, enabled, created_at, updated_at, version)
    values
        (uuidv7(), tenant, 'Stream down', '{}'::jsonb, 'status',
         '{"statuses": ["down"]}'::jsonb, 'critical', 10, 60, true, at, at, 1),
        (uuidv7(), tenant, 'Stream degraded', '{}'::jsonb, 'status',
         '{"statuses": ["degraded"]}'::jsonb, 'warning', 120, 120, true, at, at, 1);
    insert into notification_routes
        (id, tenant_id, name, severities, selector, created_at, updated_at, version)
    values
        (uuidv7(), tenant, 'Pages', array['critical'], '{}'::jsonb, at, at, 1),
        (uuidv7(), tenant, 'Chat', array['critical', 'warning'], '{}'::jsonb, at, at, 1);
$$;

select stonefly_seed_alerting_defaults(id, now()) from tenants;

create function stonefly_tenant_alerting_defaults() returns trigger
    language plpgsql
as $$
begin
    perform stonefly_seed_alerting_defaults(new.id, new.created_at);
    return null;
end
$$;

create trigger tenants_alerting_defaults
    after insert on tenants
    for each row
    execute function stonefly_tenant_alerting_defaults();

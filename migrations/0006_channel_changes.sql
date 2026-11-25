-- A change of a channel's status that no change of an endpoint's status caused: the channel's
-- set of endpoints changed instead (one was deleted), and its status, the worst of its live
-- endpoints', moved with it. Recorded and announced (pg_notify on the status channel, payload
-- {id, tenant_id}) in the transaction that moved it, as status changes are, so the live
-- events (ADR 0017) carry it and a resume replays it; without it a channel shown down because
-- of a deleted endpoint would stay down on every console until a reload. The id is a UUIDv7
-- taken before the transaction commits, like a status change's, and shares their cursor.
create table channel_changes (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    channel_id  uuid        not null,
    from_status text        not null check (from_status in ('up', 'degraded', 'down', 'unknown')),
    to_status   text        not null check (to_status in ('up', 'degraded', 'down', 'unknown')),
    at          timestamptz not null,
    -- What moved it; the endpoint concerned, when one is.
    cause       text        not null check (cause in ('endpoint_deleted')),
    endpoint_id uuid,
    recorded_at timestamptz not null,
    check (from_status <> to_status),
    check ((cause = 'endpoint_deleted') = (endpoint_id is not null)),
    foreign key (tenant_id, channel_id) references channels (tenant_id, id),
    foreign key (tenant_id, endpoint_id) references endpoints (tenant_id, id)
);

create index channel_changes_tenant on channel_changes (tenant_id, id);

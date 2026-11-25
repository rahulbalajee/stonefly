-- Agents, their assignments, and the judged state of every endpoint and channel (ADR 0013).
--
-- The conventions of 0001 and 0002 apply. In addition:
--   * agent tokens are stored as their SHA-256 only. `stonefly-server agent-token create`
--     shows a token once; nothing can show it again.
--   * an agent row is one agent process. The server mints its id when the process registers,
--     so a restart is a new agent and its endpoints move with a new generation.
--   * assignments keep one row per endpoint for good, and its generation only grows: a report
--     from an earlier owner, or from a session started under an earlier probe configuration,
--     is told apart by its generation however often the endpoint moved, was reconfigured, was
--     disabled or came back.
--   * endpoint_state holds the state machine's memory between reports. Ingestion locks the
--     row, judges a report and writes the row, the observations and any status change in one
--     transaction (ADR 0015).

-- The composite key the tables below refer to, as channels and auth profiles already have.
alter table endpoints add constraint endpoints_tenant_id_id_key unique (tenant_id, id);

create table agent_tokens (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    name        text        not null check (char_length(name) between 1 and 100),
    -- Every agent using the token probes from this region.
    region      text        not null check (region ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    -- SHA-256 of the token. A token is 256 random bits, so a plain hash is enough: there is
    -- nothing to guess, and the lookup by hash needs no per-token salt.
    token_hash  bytea       not null unique check (octet_length(token_hash) = 32),
    created_at  timestamptz not null,
    revoked_at  timestamptz,
    unique (tenant_id, id)
);

create unique index agent_tokens_live_name on agent_tokens (tenant_id, lower(name))
    where revoked_at is null;

create table agents (
    id               uuid        primary key,
    tenant_id        uuid        not null references tenants (id),
    token_id         uuid        not null,
    region           text        not null,
    name             text        not null check (char_length(name) between 1 and 100),
    agent_version    text        not null check (char_length(agent_version) between 1 and 64),
    protocol_version integer     not null,
    -- The kinds the agent can probe with, by their stable names.
    source_kinds     text[]      not null,
    credential_kinds text[]      not null,
    formats          text[]      not null,
    registered_at    timestamptz not null,
    -- Moved by each request's arrival (a poll, a batch, a probe-test result), never by a
    -- held poll's rechecks; dead after 15 s without one.
    last_seen_at     timestamptz not null,
    -- The agent's clock minus the server's, as the agent last measured it.
    clock_offset_ms  bigint,
    -- Set once, when the agent deregisters as it stops (ADR 0013): from then on it is not live,
    -- does not count against its token's cap, and its requests are answered as an unknown
    -- agent's; the engine's next pass moves its endpoints. Null while it runs, and after a stop
    -- without a word, which only last_seen_at tells.
    deregistered_at  timestamptz,
    unique (tenant_id, id),
    foreign key (tenant_id, token_id) references agent_tokens (tenant_id, id)
-- Every request of an agent updates its row: room on each page lets those updates stay on the
-- page (HOT), which needs, too, that no index covers last_seen_at or clock_offset_ms.
) with (fillfactor = 70);

-- The registration cap counts a token's live agents. Nothing indexes last_seen_at: the live
-- agents query reads every row anyway (a few dozen, since the engine forgets dead agents after
-- a day), and such an index would make every heartbeat a non-HOT update.
create index agents_token on agents (token_id);

create table assignments (
    endpoint_id       uuid        primary key,
    tenant_id         uuid        not null,
    -- Null while nobody probes the endpoint: no live agent, none supporting its kinds, or the
    -- endpoint is disabled or deleted. `unassigned_reason` says which.
    agent_id          uuid,
    -- The fencing token: moves on every change of agent_id, null included, and on every change
    -- of the endpoint's probe configuration while it is assigned (ADR 0015). 0 until the
    -- endpoint is first assigned.
    generation        bigint      not null check (generation >= 0),
    changed_at        timestamptz not null,
    unassigned_reason text,
    foreign key (tenant_id, endpoint_id) references endpoints (tenant_id, id),
    foreign key (tenant_id, agent_id) references agents (tenant_id, id),
    check ((agent_id is null) = (unassigned_reason is not null))
);

create index assignments_agent on assignments (agent_id) where agent_id is not null;

create table endpoint_state (
    endpoint_id         uuid        primary key,
    tenant_id           uuid        not null,
    channel_id          uuid        not null,
    status              text        not null
                                    check (status in ('up', 'degraded', 'down', 'unknown')),
    status_since        timestamptz,
    reason              text        not null,
    -- Every check's current verdict, for the console: [{kind, level, summary, rendition,
    -- since}], in reason order.
    checks              jsonb       not null default '[]'::jsonb
                                    check (jsonb_typeof(checks) = 'array'),
    last_observation_at timestamptz,
    -- The newest observation on the server's clock: its time corrected by the clock offset its
    -- agent reported, never later than when it arrived. Staleness counts from here, so an
    -- agent clock running behind cannot expire an endpoint early, nor one running ahead keep it
    -- fresh (ADR 0015).
    last_heard_at       timestamptz,
    -- When the endpoint turns unknown unless a report arrives first: last_heard_at plus the
    -- staleness window, on the server's clock. The engine claims rows past it; null once it has
    -- turned them.
    stale_after         timestamptz,
    -- The state machine's memory (stonefly_domain::probe::EndpointState), in the format
    -- memory_format names. Every report reads it whole and writes it whole, and nothing
    -- queries into it, so it is json, stored as the text it arrives as, rather than jsonb,
    -- which would parse it on every write and print it on every read; and it is compressed with
    -- lz4, several times cheaper than the default pglz for this rewrite-every-report column
    -- (ADR 0015).
    memory              json        compression lz4 not null,
    memory_format       integer     not null,
    -- The latest batch ids stored for this endpoint, newest last, so a batch an agent sends
    -- again after a lost answer is recognised and not stored twice.
    recent_batches      uuid[]      not null default '{}',
    updated_at          timestamptz not null,
    foreign key (tenant_id, endpoint_id) references endpoints (tenant_id, id),
    foreign key (tenant_id, channel_id) references channels (tenant_id, id)
);

create index endpoint_state_stale on endpoint_state (stale_after) where stale_after is not null;
create index endpoint_state_channel on endpoint_state (tenant_id, channel_id);

-- A channel's status: the worst of its endpoints', unknown only when all of them are. Written
-- in the same transaction as the endpoint change that moves it.
create table channel_state (
    channel_id   uuid        primary key,
    tenant_id    uuid        not null,
    status       text        not null check (status in ('up', 'degraded', 'down', 'unknown')),
    status_since timestamptz,
    updated_at   timestamptz not null,
    foreign key (tenant_id, channel_id) references channels (tenant_id, id)
);

-- Every transition of an endpoint's status. The id is a UUIDv7 minted inside the transaction
-- that records the change, and doubles as the event id of the live event stream. Ids are not
-- committed in id order (two transactions commit in either order), so `id > X` misses a change
-- minted before X that committed after X was read, and is no cursor. A reader resuming after
-- event X reads from X's time less a lookback window and drops the changes it already has
-- (ADR 0015, ADR 0017). That is safe because every transaction that records a change ends
-- within STATUS_TRANSACTION_TIMEOUT (15 s, crates/infra-postgres/src/state.rs) of its first
-- statement, or rolls back: the 60 s lookback covers that bound and the clock skew between the
-- replicas that mint ids. stonefly_status_change_commit_lag_seconds measures the real lag.
create table status_changes (
    id          uuid        primary key,
    tenant_id   uuid        not null references tenants (id),
    endpoint_id uuid        not null,
    channel_id  uuid        not null,
    from_status text        not null check (from_status in ('up', 'degraded', 'down', 'unknown')),
    to_status   text        not null check (to_status in ('up', 'degraded', 'down', 'unknown')),
    -- When the observation that caused it was made (for staleness, when the window ended; for
    -- a configuration change, when the new configuration was stored).
    at          timestamptz not null,
    reason      text        not null,
    -- What judged it: ingestion of a report, the engine finding the reports had stopped, or an
    -- update of the endpoint's probe configuration that started its measurements afresh.
    source      text        not null check (source in ('ingest', 'staleness', 'config')),
    recorded_at timestamptz not null,
    check (from_status <> to_status),
    foreign key (tenant_id, endpoint_id) references endpoints (tenant_id, id)
);

create index status_changes_endpoint on status_changes (tenant_id, endpoint_id, at desc);
create index status_changes_tenant on status_changes (tenant_id, id);

-- The console's Test button: run by an agent, so the API never fetches a URL itself.
create table probe_tests (
    id              uuid        primary key,
    tenant_id       uuid        not null references tenants (id),
    requested_by    uuid        references users (id),
    format          text        not null check (format in ('hls')),
    source_kind     text        not null check (source_kind in ('static')),
    source_config   jsonb       not null check (jsonb_typeof(source_config) = 'object'),
    auth_profile_id uuid,
    status          text        not null
                                check (status in ('pending', 'running', 'completed', 'expired')),
    agent_id        uuid,
    -- What the agent reported (stonefly_protocol::ProbeTestResult).
    result          jsonb,
    created_at      timestamptz not null,
    claimed_at      timestamptz,
    completed_at    timestamptz,
    expires_at      timestamptz not null,
    foreign key (tenant_id, auth_profile_id) references auth_profiles (tenant_id, id),
    -- The engine forgets agents dead past a day; a test such an agent finished keeps its
    -- result and forgets who ran it. A running test keeps its agent.
    foreign key (tenant_id, agent_id) references agents (tenant_id, id)
        on delete set null (agent_id),
    check (status <> 'pending' or agent_id is null),
    check (status <> 'running' or agent_id is not null),
    check ((status = 'completed') = (result is not null))
);

-- For forgetting an agent: the running tests that keep it, and the finished ones to unlink.
create index probe_tests_agent on probe_tests (agent_id) where agent_id is not null;

create index probe_tests_waiting on probe_tests (tenant_id, created_at) where status = 'pending';
create index probe_tests_open on probe_tests (expires_at) where status in ('pending', 'running');

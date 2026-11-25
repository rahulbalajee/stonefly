-- Observations and their rollups, partitioned by time (ADR 0015).
--
-- Raw observations are the largest tables by far (about 29 million polls and 17 million
-- samples a day at 2,000 endpoints), kept 48 hours. Each table is partitioned by range on its
-- time column, one partition per day (per month for the hourly rollup), so retention drops a
-- whole partition instead of deleting rows. The engine creates partitions three days ahead and
-- drops those past retention; there is no default partition, so a row outside every partition
-- fails loudly instead of piling up somewhere retention never reaches.
--
-- Rollups are recomputed from the rows below them and written with upserts, so recomputing a
-- minute or an hour any number of times, from either engine replica, gives the same row.

-- One row per endpoint per reload round: the ladder read, when the round had one, and every
-- rendition read of the round in a compact array.
create table probe_polls (
    tenant_id    uuid        not null,
    endpoint_id  uuid        not null,
    -- The start of the round's earliest read, on the agent's clock.
    observed_at  timestamptz not null,
    agent_id     uuid        not null,
    generation   bigint      not null,
    -- The endpoint's status once the round was judged, for the minute rollups.
    status       text        not null check (status in ('up', 'degraded', 'down', 'unknown')),
    -- The largest live-edge lag among the round's reads, when one could be measured.
    max_lag_ms   bigint,
    failed_reads integer     not null check (failed_reads >= 0),
    -- Playlist bytes downloaded in the round.
    bytes        bigint      not null check (bytes >= 0),
    ladder       jsonb,
    renditions   jsonb       not null check (jsonb_typeof(renditions) = 'array'),
    received_at  timestamptz not null
) partition by range (observed_at);

create index probe_polls_endpoint on probe_polls (endpoint_id, observed_at);
-- The rollups read every endpoint's rows of a few minutes. Rows arrive close to time order, so a
-- BRIN index, a few kilobytes a day, lets that read only those minutes' pages instead of the
-- whole day's partition, which by the evening holds tens of gigabytes (ADR 0015). A block range
-- not yet summarised matches every query, so each is summarised as soon as it fills.
create index probe_polls_observed on probe_polls using brin (observed_at)
    with (autosummarize = on);

-- One row per sampled segment download.
create table segment_samples (
    tenant_id             uuid             not null,
    endpoint_id           uuid             not null,
    -- When the download started, on the agent's clock.
    observed_at           timestamptz      not null,
    agent_id              uuid             not null,
    generation            bigint           not null,
    rendition             text             not null,
    sequence              bigint           not null,
    segment_duration_ms   double precision not null,
    outcome               text             not null check (outcome in ('downloaded', 'failed')),
    -- {kind, status, detail} when the download failed.
    failure               jsonb,
    time_to_first_byte_ms double precision,
    total_ms              double precision,
    bytes                 bigint           not null check (bytes >= 0),
    -- Download time over segment duration; null when nothing was timed.
    speed_ratio           double precision,
    -- The redacted request behind it, for the request log.
    request               jsonb,
    received_at           timestamptz      not null,
    check ((outcome = 'failed') = (failure is not null))
) partition by range (observed_at);

create index segment_samples_endpoint on segment_samples (endpoint_id, observed_at);
-- For the rollups, as on probe_polls.
create index segment_samples_observed on segment_samples using brin (observed_at)
    with (autosummarize = on);

-- Per endpoint and minute: the worst status judged, the polls at each status, the largest lag
-- and speed ratio, and the bytes downloaded (the probe's egress). Kept 90 days.
create table endpoint_minute (
    tenant_id        uuid             not null,
    endpoint_id      uuid             not null,
    minute           timestamptz      not null,
    worst_status     text             not null
                                      check (worst_status in ('up', 'degraded', 'down', 'unknown')),
    polls_up         integer          not null,
    polls_degraded   integer          not null,
    polls_down       integer          not null,
    polls_unknown    integer          not null,
    failed_reads     integer          not null,
    samples          integer          not null,
    failed_samples   integer          not null,
    max_lag_ms       bigint,
    max_speed_ratio  double precision,
    bytes            bigint           not null,
    computed_at      timestamptz      not null,
    primary key (endpoint_id, minute)
) partition by range (minute);

-- The same per hour, from the minutes. Kept 24 months.
create table endpoint_hour (
    tenant_id        uuid             not null,
    endpoint_id      uuid             not null,
    hour             timestamptz      not null,
    worst_status     text             not null
                                      check (worst_status in ('up', 'degraded', 'down', 'unknown')),
    polls_up         integer          not null,
    polls_degraded   integer          not null,
    polls_down       integer          not null,
    polls_unknown    integer          not null,
    failed_reads     integer          not null,
    samples          integer          not null,
    failed_samples   integer          not null,
    max_lag_ms       bigint,
    max_speed_ratio  double precision,
    bytes            bigint           not null,
    computed_at      timestamptz      not null,
    primary key (endpoint_id, hour)
) partition by range (hour);

-- How far each rollup has got: every bucket starting before `done_through` has been computed
-- at least once. The engine replica that locks a row does that rollup's turn.
create table rollup_progress (
    rollup       text        primary key check (rollup in ('minute', 'hour')),
    done_through timestamptz not null
);

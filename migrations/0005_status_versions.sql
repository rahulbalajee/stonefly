-- A version for what the status reads and the live events show of an endpoint and of a
-- channel (ADR 0017). It moves whenever the status, the time it started or (for an endpoint)
-- the reason moves, and never otherwise. A console holds the same endpoint from an overview
-- read and from events, read at different moments and delivered in any order: it applies a
-- view only when its version is higher than the one it shows, so an older view can never
-- overwrite a newer one.
--
-- Kept by triggers rather than by each writer, so every writer of the rows moves it
-- (ingestion, staleness, a deleted endpoint's channel, and any writer to come) and none can
-- forget. Row locks already serialise the writes of one row, so the version is exact.
alter table endpoint_state add column version bigint not null default 0;
alter table channel_state add column version bigint not null default 0;

create function stonefly_next_version() returns trigger
    language plpgsql
as $$
begin
    new.version := old.version + 1;
    return new;
end
$$;

create trigger endpoint_state_version
    before update on endpoint_state
    for each row
    when ((old.status, old.status_since, old.reason)
          is distinct from (new.status, new.status_since, new.reason))
    execute function stonefly_next_version();

create trigger channel_state_version
    before update on channel_state
    for each row
    when ((old.status, old.status_since) is distinct from (new.status, new.status_since))
    execute function stonefly_next_version();

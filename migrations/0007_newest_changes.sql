-- The live events replay only the newest change of each endpoint and of each channel since a
-- point (ADR 0017): a change is skipped when a later one of the same endpoint (or channel)
-- exists. These indexes answer that question with one probe, whatever the history's length.
create index status_changes_newest on status_changes (tenant_id, endpoint_id, id);
create index channel_changes_newest on channel_changes (tenant_id, channel_id, id);

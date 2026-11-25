-- The reasons behind a timeline's cells (PR 1.4b, review m2): for each status, the newest
-- change of an endpoint into it before a moment. Served by `status_changes_endpoint` alone,
-- a status the endpoint never entered walks its whole history, which no retention bounds;
-- with this index each status is one probe, found or not.
create index status_changes_reason
    on status_changes (tenant_id, endpoint_id, to_status, at desc);

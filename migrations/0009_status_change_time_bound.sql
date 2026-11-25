-- Every status change and channel move is written by a transaction with a time bound.
--
-- The live events resume from a change id by reading from a minute before that id's time
-- (ADR 0017), because ids are taken inside transactions and committed out of id order. That
-- is safe only while every change commits within a bound of taking its id, well inside the
-- minute: each transaction that may record one starts with
-- `set local transaction_timeout` = STATUS_TRANSACTION_TIMEOUT (15 s, crates/infra-postgres
-- src/state.rs). This refuses a row written by a transaction without a bound, or with a
-- longer one, so a new writer that forgets it fails at its first test, never by letting a
-- resume skip a change in production. A row-level trigger: changes are rare, so ingestion's
-- usual report, which records none, pays nothing.
create function stonefly_require_status_bound() returns trigger
    language plpgsql
as $$
declare
    -- PostgreSQL shows the setting in its own units ('15s', '2ms', '0'), each an interval.
    bound interval := current_setting('transaction_timeout')::interval;
begin
    if bound <= interval '0' or bound > interval '15 seconds' then
        raise exception 'a % row must be written by a transaction bounded to at most 15 s',
                        tg_table_name
            using detail = format('transaction_timeout is %s', current_setting('transaction_timeout')),
                  hint = 'begin it as state::begin_bounded does (ADR 0017)';
    end if;
    return new;
end
$$;

create trigger status_changes_bounded
    before insert on status_changes
    for each row
    execute function stonefly_require_status_bound();

create trigger channel_changes_bounded
    before insert on channel_changes
    for each row
    execute function stonefly_require_status_bound();

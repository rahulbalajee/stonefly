-- Tenant-owned probe profiles (Phase 2, PR 2.0c).
--
-- A tenant's own profile uses one built-in kind's probing (the renditions and segments an agent
-- fetches) and judges by its own check severities: `check_severities` maps a check kind to the
-- severity its findings carry, holding only the kinds that differ from their default (the
-- application drops an entry equal to the default before writing). The built-ins stay shared,
-- immutable and at the defaults.
--
-- The conventions of 0002 apply: soft deletes (deleted_at), a version that moves on every
-- change, names unique among a tenant's live rows ignoring case. In addition:
--   * a profile's id, tenant, kind and built-in flag never change. Its kind is what agents
--     fetch, and only an endpoint update moves an assignment's generation (ADR 0015), so a kind
--     that changed in place would change what agents fetch behind their assignments' backs. An
--     update changes judgement only: name, description and severities.
--   * an endpoint may use a built-in or a profile of its own tenant only. A plain foreign key
--     cannot say so (a built-in has no tenant), so a constraint trigger checks every endpoint
--     write; since a profile never changes tenant, nothing on the profile's side can break it.
--     Whether the profile is still live is the repositories' check, under the row lock that
--     also makes a delete wait for an endpoint write in flight.

alter table probe_profiles
    add column check_severities jsonb not null default '{}'::jsonb,
    add column version bigint not null default 1,
    add column deleted_at timestamptz,
    add constraint probe_profiles_check_severities
        check (jsonb_typeof(check_severities) = 'object'),
    add constraint probe_profiles_version check (version >= 1),
    add constraint probe_profiles_description check (char_length(description) <= 500),
    -- The built-ins judge by the defaults and are never edited or deleted.
    add constraint probe_profiles_builtin_fixed
        check (not builtin
               or (check_severities = '{}'::jsonb and version = 1 and deleted_at is null));

create unique index probe_profiles_live_name on probe_profiles (tenant_id, lower(name))
    where deleted_at is null;

-- The endpoints that use a profile: counted before a profile is deleted.
create index endpoints_live_probe_profile on endpoints (tenant_id, probe_profile_id)
    where deleted_at is null;

create function stonefly_probe_profile_fixed() returns trigger
    language plpgsql
as $$
begin
    if (new.id, new.tenant_id, new.kind, new.builtin)
       is distinct from (old.id, old.tenant_id, old.kind, old.builtin) then
        raise exception 'a probe profile''s id, tenant, kind and built-in flag never change'
            using errcode = 'check_violation',
                  constraint = 'probe_profiles_fixed',
                  hint = 'create a profile of the other kind and move the endpoints to it';
    end if;
    return new;
end
$$;

create trigger probe_profiles_fixed
    before update on probe_profiles
    for each row
    execute function stonefly_probe_profile_fixed();

create function stonefly_endpoint_probe_profile_in_tenant() returns trigger
    language plpgsql
as $$
begin
    if not exists (
        select 1 from probe_profiles
         where id = new.probe_profile_id
           and (tenant_id is null or tenant_id = new.tenant_id)
    ) then
        raise exception 'an endpoint may use a built-in probe profile or one of its own tenant''s'
            using errcode = 'foreign_key_violation',
                  constraint = 'endpoints_probe_profile_tenant';
    end if;
    return null;
end
$$;

create constraint trigger endpoints_probe_profile_tenant
    after insert or update of tenant_id, probe_profile_id on endpoints
    for each row
    execute function stonefly_endpoint_probe_profile_in_tenant();

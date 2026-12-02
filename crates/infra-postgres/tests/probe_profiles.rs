//! Tenant-owned probe profiles against a real PostgreSQL: what the database itself refuses
//! (migration 0010), the repository's versions, names, tenant scoping and in-use refusals, and
//! ingestion judging by a profile's check severities. Start the database first: `just deps-up`.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ports::{
    ChannelRepository, EndpointRepository, PageRequest, ProbeProfileRepository, Reference,
    TenantRepository, WriteOutcome,
};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use stonefly_domain::monitoring::{
    Channel, ChannelId, ChannelName, Endpoint, EndpointId, EndpointName, EndpointSource, Labels,
    NamedProbeProfile, NewChannel, NewEndpoint, NewProbeProfile, PlaybackUrl, ProbeProfileChanges,
    ProbeProfileDescription, ProbeProfileId, ProbeProfileName, StreamFormat,
};
use stonefly_domain::probe::{CheckKind, CheckSeverities, ProfileKind, Severity};
use stonefly_infra_postgres::{
    PgChannelRepository, PgEndpointRepository, PgProbeProfileRepository, PgTenantRepository,
};
use uuid::Uuid;

fn now() -> Timestamp {
    // Microsecond precision, as PostgreSQL stores it, so round trips compare equal.
    Timestamp::constant(1_800_000_000, 123_456_000)
}

const HOME: u128 = 1;
const OTHER: u128 = 2;
const HOME_CHANNEL: u128 = 10;
const OTHER_CHANNEL: u128 = 11;

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn audit(n: u128, tenant: TenantId, action: &'static str) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant,
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action,
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

/// Two tenants with a channel each.
async fn seed(pool: &PgPool) {
    let tenants = PgTenantRepository::new(pool.clone());
    let channels = PgChannelRepository::new(pool.clone());
    for (n, slug, channel) in [
        (HOME, "home", HOME_CHANNEL),
        (OTHER, "other", OTHER_CHANNEL),
    ] {
        let t = Tenant::new(
            tenant(n),
            TenantSlug::parse(slug).unwrap(),
            TenantName::parse(slug).unwrap(),
            now(),
        );
        tenants
            .insert(&t, &audit(9000 + n, tenant(n), "tenant.created"))
            .await
            .unwrap();
        let channel = Channel::new(NewChannel {
            id: ChannelId::from_uuid(Uuid::from_u128(channel)),
            tenant_id: tenant(n),
            name: ChannelName::parse("Sports 1").unwrap(),
            labels: Labels::default(),
            now: now(),
        });
        let outcome = channels
            .insert(
                &channel,
                &[],
                &[audit(9100 + n, tenant(n), "channel.created")],
            )
            .await
            .unwrap();
        assert_eq!(outcome, WriteOutcome::Written);
    }
}

/// A tenant's own profile, written straight into the table as any writer could.
async fn insert_profile_raw(
    pool: &PgPool,
    id: u128,
    tenant_n: u128,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into probe_profiles (id, tenant_id, name, description, kind, builtin, created_at)
         values ($1, $2, $3, '', 'standard', false, now())",
    )
    .bind(Uuid::from_u128(id))
    .bind(tenant(tenant_n).as_uuid())
    .bind(name)
    .execute(pool)
    .await
    .map(|_| ())
}

/// An endpoint of the tenant's channel, written straight into the table.
async fn insert_endpoint_raw(
    pool: &PgPool,
    id: u128,
    tenant_n: u128,
    probe_profile: Uuid,
) -> Result<(), sqlx::Error> {
    let channel = if tenant_n == HOME {
        HOME_CHANNEL
    } else {
        OTHER_CHANNEL
    };
    sqlx::query(
        "insert into endpoints (id, tenant_id, channel_id, name, format, source_kind,
            source_config, probe_profile_id, enabled, created_at, updated_at, version)
         values ($1, $2, $3, $4, 'hls', 'static',
            '{\"url\": \"https://cdn.example.com/live.m3u8\"}', $5, true, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(id))
    .bind(tenant(tenant_n).as_uuid())
    .bind(Uuid::from_u128(channel))
    .bind(format!("endpoint {id}"))
    .bind(probe_profile)
    .execute(pool)
    .await
    .map(|_| ())
}

fn constraint(result: Result<(), sqlx::Error>) -> String {
    match result {
        Ok(()) => "<written>".to_owned(),
        Err(err) => err
            .as_database_error()
            .and_then(|db| db.constraint().map(str::to_owned))
            .unwrap_or_else(|| format!("<no constraint: {err}>")),
    }
}

// --- what the database refuses (migration 0010) -----------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_may_use_a_built_in_or_its_own_tenants_profile_only(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();
    insert_profile_raw(&pool, 31, OTHER, "Theirs")
        .await
        .unwrap();

    insert_endpoint_raw(&pool, 20, HOME, ProbeProfileId::STANDARD.as_uuid())
        .await
        .unwrap();
    insert_endpoint_raw(&pool, 21, HOME, Uuid::from_u128(30))
        .await
        .unwrap();
    // Another tenant's profile, on insert and on update, whoever writes the row.
    assert_eq!(
        constraint(insert_endpoint_raw(&pool, 22, HOME, Uuid::from_u128(31)).await),
        "endpoints_probe_profile_tenant"
    );
    let moved = sqlx::query("update endpoints set probe_profile_id = $2 where id = $1")
        .bind(Uuid::from_u128(20))
        .bind(Uuid::from_u128(31))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(moved), "endpoints_probe_profile_tenant");
    // An endpoint moved to another tenant would take the profile with it.
    let rehomed = sqlx::query("update endpoints set tenant_id = $2, channel_id = $3 where id = $1")
        .bind(Uuid::from_u128(21))
        .bind(tenant(OTHER).as_uuid())
        .bind(Uuid::from_u128(OTHER_CHANNEL))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(rehomed), "endpoints_probe_profile_tenant");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_profiles_kind_owner_and_built_in_flag_never_change(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();

    for change in [
        "update probe_profiles set kind = 'full' where id = $1",
        "update probe_profiles set tenant_id = '00000000-0000-0000-0000-000000000002' where id = $1",
        "update probe_profiles set id = '00000000-0000-0000-0000-000000000099' where id = $1",
    ] {
        let changed = sqlx::query(change)
            .bind(Uuid::from_u128(30))
            .execute(&pool)
            .await
            .map(|_| ());
        assert_eq!(constraint(changed), "probe_profiles_fixed", "{change}");
    }
    // What a tenant's profile may change: its name, description and severities.
    sqlx::query(
        "update probe_profiles
            set name = 'Wall clock 2', description = 'promoted',
                check_severities = '{\"timestamps_ahead\": \"degraded\"}', version = 2
          where id = $1",
    )
    .bind(Uuid::from_u128(30))
    .execute(&pool)
    .await
    .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_built_ins_judge_by_the_defaults_and_are_never_deleted(pool: PgPool) {
    seed(&pool).await;

    for change in [
        "update probe_profiles set check_severities = '{\"timestamps_ahead\": \"degraded\"}'
          where id = $1",
        "update probe_profiles set deleted_at = now() where id = $1",
        "update probe_profiles set version = 2 where id = $1",
    ] {
        let changed = sqlx::query(change)
            .bind(ProbeProfileId::STANDARD.as_uuid())
            .execute(&pool)
            .await
            .map(|_| ());
        assert_eq!(
            constraint(changed),
            "probe_profiles_builtin_fixed",
            "{change}"
        );
    }
    // A tenant's overrides are an object of kinds to severities.
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();
    let overrides = sqlx::query("update probe_profiles set check_severities = '[]' where id = $1")
        .bind(Uuid::from_u128(30))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(overrides), "probe_profiles_check_severities");
}

#[sqlx::test(migrations = "../../migrations")]
async fn names_are_unique_among_a_tenants_live_profiles_ignoring_case(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();

    assert_eq!(
        constraint(insert_profile_raw(&pool, 31, HOME, "WALL CLOCK").await),
        "probe_profiles_live_name"
    );
    // Another tenant may use the name, and a deleted profile frees it.
    insert_profile_raw(&pool, 32, OTHER, "wall clock")
        .await
        .unwrap();
    sqlx::query("update probe_profiles set deleted_at = now(), version = 2 where id = $1")
        .bind(Uuid::from_u128(30))
        .execute(&pool)
        .await
        .unwrap();
    insert_profile_raw(&pool, 33, HOME, "Wall clock")
        .await
        .unwrap();
}

// --- the repository --------------------------------------------------------------------------

fn severities(entries: &[(CheckKind, Severity)]) -> CheckSeverities {
    CheckSeverities::new(entries.iter().copied().collect::<BTreeMap<_, _>>())
}

fn owned(
    n: u128,
    tenant_n: u128,
    name: &str,
    overrides: &[(CheckKind, Severity)],
) -> NamedProbeProfile {
    NamedProbeProfile::new(NewProbeProfile {
        id: ProbeProfileId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: ProbeProfileName::parse(name).unwrap(),
        description: ProbeProfileDescription::parse("Judged by the clock").unwrap(),
        kind: ProfileKind::Full,
        check_severities: severities(overrides),
    })
}

fn renamed(profile: &NamedProbeProfile, name: &str) -> NamedProbeProfile {
    profile
        .apply(ProbeProfileChanges {
            name: Some(ProbeProfileName::parse(name).unwrap()),
            ..ProbeProfileChanges::default()
        })
        .unwrap()
}

/// The whole list in one page: the API's largest.
fn every() -> PageRequest {
    PageRequest {
        after: None,
        limit: 200,
    }
}

async fn audit_actions(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "select action from audit_log
          where action not like 'tenant.%' and action not like 'channel.%' order by id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_tenants_profile_round_trips_after_the_built_ins_and_only_in_its_tenant(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(
        30,
        HOME,
        "Wall clock",
        &[
            (CheckKind::TimestampsAhead, Severity::Degraded),
            (CheckKind::ManifestUnreachable, Severity::Advisory),
        ],
    );

    let outcome = repo
        .insert(
            &profile,
            now(),
            &audit(100, tenant(HOME), "probe_profile.created"),
        )
        .await
        .unwrap();

    assert_eq!(outcome, WriteOutcome::Written);
    assert_eq!(
        repo.get(tenant(HOME), profile.id()).await.unwrap(),
        Some(profile.clone())
    );
    assert_eq!(repo.get(tenant(OTHER), profile.id()).await.unwrap(), None);
    let mut expected = NamedProbeProfile::builtins();
    expected.push(profile.clone());
    assert_eq!(
        repo.list(tenant(HOME), every()).await.unwrap().items,
        expected
    );
    assert_eq!(
        repo.list(tenant(OTHER), every()).await.unwrap().items,
        NamedProbeProfile::builtins()
    );
    // Stored as overrides only, by kind name.
    let stored: serde_json::Value =
        sqlx::query_scalar("select check_severities from probe_profiles where id = $1")
            .bind(profile.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        json!({ "manifest_unreachable": "advisory", "timestamps_ahead": "degraded" })
    );
    assert_eq!(audit_actions(&pool).await, ["probe_profile.created"]);
}

// --- the list, a page at a time ----------------------------------------------------------------

/// The tenant's whole list, walked `limit` at a time from `after`: each page's names.
async fn walk(
    repo: &PgProbeProfileRepository,
    tenant_n: u128,
    after: Option<Uuid>,
    limit: u32,
) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut request = PageRequest { after, limit };
    loop {
        let page = repo.list(tenant(tenant_n), request).await.unwrap();
        pages.push(
            page.items
                .iter()
                .map(|profile| profile.name().as_str().to_owned())
                .collect(),
        );
        let Some(next) = page.next_after else {
            return pages;
        };
        assert!(pages.len() < 10, "the walk repeats itself: {pages:?}");
        request.after = Some(next);
    }
}

/// The tenant's own profiles, inserted out of id order, with ids below the built-ins' fixed
/// ones (`...0b01` to `...0b03`) and above them: the order is the built-ins first, then the
/// tenant's own by id, which no order of the ids alone gives.
async fn three_of_home(repo: &PgProbeProfileRepository) {
    for (n, name) in [(0x0c00, "Late"), (30, "Early"), (31, "Night")] {
        let outcome = repo
            .insert(
                &owned(n, HOME, name, &[]),
                now(),
                &audit(100 + n, tenant(HOME), "a"),
            )
            .await
            .unwrap();
        assert_eq!(outcome, WriteOutcome::Written, "{name}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_list_pages_through_the_built_ins_first_then_the_tenants_own_in_id_order(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    three_of_home(&repo).await;

    // A page boundary inside the built-ins, at their end, and inside the tenant's own.
    assert_eq!(
        walk(&repo, HOME, None, 2).await,
        [
            vec!["light", "standard"],
            vec!["full", "Early"],
            vec!["Night", "Late"]
        ]
    );
    assert_eq!(
        walk(&repo, HOME, None, 3).await,
        [
            vec!["light", "standard", "full"],
            vec!["Early", "Night", "Late"]
        ]
    );
    assert_eq!(
        walk(&repo, HOME, None, 4).await,
        [
            vec!["light", "standard", "full", "Early"],
            vec!["Night", "Late"]
        ]
    );
    assert_eq!(walk(&repo, HOME, None, 1).await.concat().len(), 6);
    // A page that ends exactly with the list says no more follow.
    assert_eq!(
        walk(&repo, HOME, None, 6).await,
        [vec!["light", "standard", "full", "Early", "Night", "Late"]]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_deleted_profile_is_skipped_and_its_cursor_still_leads_on(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    three_of_home(&repo).await;
    let first = repo
        .list(
            tenant(HOME),
            PageRequest {
                after: None,
                limit: 4,
            },
        )
        .await
        .unwrap();
    let early = ProbeProfileId::from_uuid(Uuid::from_u128(30));
    assert_eq!(first.next_after, Some(early.as_uuid()));

    // The profile the cursor names is deleted before the next page is read.
    let deleted = repo
        .delete(
            tenant(HOME),
            early,
            1,
            now(),
            &audit(200, tenant(HOME), "d"),
        )
        .await
        .unwrap();
    assert_eq!(deleted, WriteOutcome::Written);

    assert_eq!(
        walk(&repo, HOME, first.next_after, 4).await,
        [vec!["Night", "Late"]]
    );
    assert_eq!(
        walk(&repo, HOME, None, 50).await,
        [vec!["light", "standard", "full", "Night", "Late"]]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_tenant_pages_through_its_own_profiles_and_never_anothers(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    three_of_home(&repo).await;
    repo.insert(
        &owned(0x0b80, OTHER, "Theirs", &[]),
        now(),
        &audit(300, tenant(OTHER), "a"),
    )
    .await
    .unwrap();

    assert_eq!(
        walk(&repo, OTHER, None, 2).await,
        [vec!["light", "standard"], vec!["full", "Theirs"]]
    );
    assert_eq!(walk(&repo, HOME, None, 2).await.concat().len(), 6);
    // Another tenant's id as a cursor reads the tenant's own list after that id, nothing of
    // the other tenant's.
    assert_eq!(
        walk(&repo, HOME, Some(Uuid::from_u128(0x0b80)), 50).await,
        [vec!["Late"]]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn names_are_judged_by_the_database_against_the_tenant_and_the_built_ins(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let clock = owned(30, HOME, "Wall clock", &[]);
    repo.insert(&clock, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();

    for (n, tenant_n, name, expected) in [
        (31, HOME, "WALL CLOCK", WriteOutcome::NameTaken),
        // A built-in's name, as the database folds it.
        (32, HOME, "Standard", WriteOutcome::NameTaken),
        (33, OTHER, "FULL", WriteOutcome::NameTaken),
        (34, OTHER, "wall clock", WriteOutcome::Written),
        (35, HOME, "Other", WriteOutcome::Written),
    ] {
        let outcome = repo
            .insert(
                &owned(n, tenant_n, name, &[]),
                now(),
                &audit(100 + n, tenant(tenant_n), "a"),
            )
            .await
            .unwrap();
        assert_eq!(outcome, expected, "{name}");
    }
    let other = repo
        .get(tenant(HOME), ProbeProfileId::from_uuid(Uuid::from_u128(35)))
        .await
        .unwrap()
        .unwrap();
    for name in ["wall CLOCK", "light"] {
        assert_eq!(
            repo.update(&renamed(&other, name), 1, &audit(200, tenant(HOME), "u"))
                .await
                .unwrap(),
            WriteOutcome::NameTaken,
            "{name}"
        );
    }
    // Refusals write nothing, audit included.
    assert_eq!(audit_actions(&pool).await.len(), 3);
}

#[sqlx::test(migrations = "../../migrations")]
async fn updates_follow_versions_and_never_reach_another_tenant_or_a_built_in(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    repo.insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let promoted = profile
        .apply(ProbeProfileChanges {
            check_severities: Some(severities(&[(
                CheckKind::TimestampsAhead,
                Severity::Degraded,
            )])),
            ..ProbeProfileChanges::default()
        })
        .unwrap();

    assert_eq!(
        repo.update(&promoted, 1, &audit(101, tenant(HOME), "u"))
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        repo.get(tenant(HOME), profile.id()).await.unwrap(),
        Some(promoted.clone())
    );
    // The version read is no longer current.
    assert_eq!(
        repo.update(
            &renamed(&promoted, "Again"),
            1,
            &audit(102, tenant(HOME), "u")
        )
        .await
        .unwrap(),
        WriteOutcome::VersionConflict { current: 2 }
    );
    assert_eq!(
        repo.delete(
            tenant(HOME),
            profile.id(),
            1,
            now(),
            &audit(103, tenant(HOME), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::VersionConflict { current: 2 }
    );
    // Another tenant, naming this profile's real id, finds nothing to change or delete.
    let hijacked = NamedProbeProfile::restore(stonefly_domain::monitoring::StoredProbeProfile {
        id: profile.id(),
        tenant_id: Some(tenant(OTHER)),
        name: ProbeProfileName::parse("Mine now").unwrap(),
        description: ProbeProfileDescription::parse("").unwrap(),
        kind: ProfileKind::Full,
        builtin: false,
        check_severities: CheckSeverities::default(),
        version: 3,
    });
    assert_eq!(
        repo.update(&hijacked, 2, &audit(104, tenant(OTHER), "u"))
            .await
            .unwrap(),
        WriteOutcome::NotFound
    );
    assert_eq!(
        repo.delete(
            tenant(OTHER),
            profile.id(),
            2,
            now(),
            &audit(105, tenant(OTHER), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::NotFound
    );
    // A built-in is nobody's to change.
    let builtin = NamedProbeProfile::builtin(ProfileKind::Standard);
    assert_eq!(
        repo.update(
            &renamed(&builtin, "Mine"),
            1,
            &audit(106, tenant(HOME), "u")
        )
        .await
        .unwrap(),
        WriteOutcome::NotFound
    );
    assert_eq!(
        repo.delete(
            tenant(HOME),
            ProbeProfileId::STANDARD,
            1,
            now(),
            &audit(107, tenant(HOME), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::NotFound
    );
    assert_eq!(
        repo.get(tenant(HOME), profile.id()).await.unwrap(),
        Some(promoted)
    );
    assert_eq!(
        repo.list(tenant(OTHER), every()).await.unwrap().items,
        NamedProbeProfile::builtins()
    );
    assert_eq!(audit_actions(&pool).await, ["a", "u"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_profile_in_use_is_kept_and_a_deleted_one_is_gone(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    repo.insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    insert_endpoint_raw(&pool, 20, HOME, profile.id().as_uuid())
        .await
        .unwrap();
    insert_endpoint_raw(&pool, 21, HOME, profile.id().as_uuid())
        .await
        .unwrap();

    assert_eq!(
        repo.delete(
            tenant(HOME),
            profile.id(),
            1,
            now(),
            &audit(101, tenant(HOME), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::InUse { endpoints: 2 }
    );
    // Deleted endpoints do not count.
    sqlx::query("update endpoints set deleted_at = now() where tenant_id = $1")
        .bind(tenant(HOME).as_uuid())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        repo.delete(
            tenant(HOME),
            profile.id(),
            1,
            now(),
            &audit(102, tenant(HOME), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::Written
    );

    assert_eq!(repo.get(tenant(HOME), profile.id()).await.unwrap(), None);
    assert_eq!(
        repo.list(tenant(HOME), every()).await.unwrap().items,
        NamedProbeProfile::builtins()
    );
    assert_eq!(
        repo.delete(
            tenant(HOME),
            profile.id(),
            2,
            now(),
            &audit(103, tenant(HOME), "d")
        )
        .await
        .unwrap(),
        WriteOutcome::NotFound
    );
    let (version, deleted): (i64, bool) =
        sqlx::query_as("select version, deleted_at is not null from probe_profiles where id = $1")
            .bind(profile.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((version, deleted), (2, true));
    assert_eq!(audit_actions(&pool).await, ["a", "d"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_severities_read_by_structure_and_skip_names_this_build_does_not_know(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    insert_profile_raw(&pool, 30, HOME, "Written later")
        .await
        .unwrap();
    // A newer build's kind and severity, beside one this build knows.
    sqlx::query(
        "update probe_profiles
            set check_severities = '{\"timestamps_ahead\": \"degraded\",
                                     \"black_frame\": \"down\",
                                     \"latency_high\": \"critical\"}'
          where id = $1",
    )
    .bind(Uuid::from_u128(30))
    .execute(&pool)
    .await
    .unwrap();

    let read = repo
        .get(tenant(HOME), ProbeProfileId::from_uuid(Uuid::from_u128(30)))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        read.check_severities(),
        &severities(&[(CheckKind::TimestampsAhead, Severity::Degraded)])
    );
}

/// A stored value that is not a string, or names no severity this build knows, is skipped on
/// read like an unknown kind: that kind keeps its default, and neither a read nor the list of
/// the tenant's profiles fails on it.
#[sqlx::test(migrations = "../../migrations")]
async fn stored_values_of_another_shape_are_skipped_never_a_hard_error(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    insert_profile_raw(&pool, 30, HOME, "Damaged")
        .await
        .unwrap();
    sqlx::query(
        "update probe_profiles
            set check_severities = '{\"timestamps_ahead\": 3,
                                     \"latency_high\": null,
                                     \"window_short\": [\"degraded\"],
                                     \"spec_breach\": {\"severity\": \"down\"},
                                     \"cadence_irregular\": true,
                                     \"segment_slow\": \"advisory\"}'
          where id = $1",
    )
    .bind(Uuid::from_u128(30))
    .execute(&pool)
    .await
    .unwrap();

    let read = repo
        .get(tenant(HOME), ProbeProfileId::from_uuid(Uuid::from_u128(30)))
        .await
        .unwrap()
        .unwrap();
    let listed = repo.list(tenant(HOME), every()).await.unwrap().items;

    let expected = severities(&[(CheckKind::SegmentSlow, Severity::Advisory)]);
    assert_eq!(read.check_severities(), &expected);
    let mine: Vec<_> = listed.iter().filter(|p| !p.is_builtin()).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].check_severities(), &expected);
}

/// What a newer build (or a damaged entry) left in a profile's severities, beside one entry
/// this build reads: a kind it does not know, a severity it does not know and a value of
/// another shape.
async fn profile_with_entries_this_build_cannot_read(pool: &PgPool) -> NamedProbeProfile {
    insert_profile_raw(pool, 30, HOME, "Written later")
        .await
        .unwrap();
    sqlx::query("update probe_profiles set check_severities = $2 where id = $1")
        .bind(Uuid::from_u128(30))
        .bind(stored_later())
        .execute(pool)
        .await
        .unwrap();
    PgProbeProfileRepository::new(pool.clone())
        .get(tenant(HOME), ProbeProfileId::from_uuid(Uuid::from_u128(30)))
        .await
        .unwrap()
        .unwrap()
}

fn stored_later() -> serde_json::Value {
    json!({
        "timestamps_ahead": "degraded",
        "black_frame": "down",
        "latency_high": "critical",
        "segment_slow": 3,
    })
}

async fn stored_severities(pool: &PgPool, id: ProbeProfileId) -> serde_json::Value {
    sqlx::query_scalar("select check_severities from probe_profiles where id = $1")
        .bind(id.as_uuid())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A rename or a new description leaves the stored severities as written: an update that does
/// not change them never writes the column, so nothing this build cannot read is lost.
#[sqlx::test(migrations = "../../migrations")]
async fn an_update_that_keeps_the_severities_leaves_them_as_stored(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let profile = profile_with_entries_this_build_cannot_read(&pool).await;
    let next = profile
        .apply(ProbeProfileChanges {
            name: Some(ProbeProfileName::parse("Renamed").unwrap()),
            description: Some(ProbeProfileDescription::parse("Now described").unwrap()),
            // Restated as read: no change of severities.
            check_severities: Some(profile.check_severities().clone()),
        })
        .unwrap();

    let outcome = repo
        .update(&next, 1, &audit(100, tenant(HOME), "probe_profile.updated"))
        .await
        .unwrap();

    assert_eq!(outcome, WriteOutcome::Written);
    assert_eq!(stored_severities(&pool, profile.id()).await, stored_later());
    let read = repo.get(tenant(HOME), profile.id()).await.unwrap().unwrap();
    assert_eq!(read.name().as_str(), "Renamed");
    assert_eq!(read.version(), 2);
}

/// New severities replace every override of a kind this build knows and keep, as written, the
/// stored entries of kinds it does not know: a newer build's overrides survive an edit by this
/// one, as this build's survive a rollback's.
#[sqlx::test(migrations = "../../migrations")]
async fn new_severities_keep_the_stored_entries_of_kinds_this_build_does_not_know(pool: PgPool) {
    seed(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());
    let profile = profile_with_entries_this_build_cannot_read(&pool).await;
    let next = profile
        .apply(ProbeProfileChanges {
            check_severities: Some(severities(&[(CheckKind::SegmentSlow, Severity::Advisory)])),
            ..ProbeProfileChanges::default()
        })
        .unwrap();

    let outcome = repo
        .update(&next, 1, &audit(100, tenant(HOME), "probe_profile.updated"))
        .await
        .unwrap();

    assert_eq!(outcome, WriteOutcome::Written);
    assert_eq!(
        stored_severities(&pool, profile.id()).await,
        json!({ "black_frame": "down", "segment_slow": "advisory" })
    );
    let read = repo.get(tenant(HOME), profile.id()).await.unwrap().unwrap();
    assert_eq!(read.check_severities(), next.check_severities());
}

// --- endpoints that use a tenant's profile -----------------------------------------------------

/// An endpoint of the tenant's channel on `probe_profile`, as the services build one.
fn endpoint(n: u128, tenant_n: u128, probe_profile: ProbeProfileId) -> Endpoint {
    let channel = if tenant_n == HOME {
        HOME_CHANNEL
    } else {
        OTHER_CHANNEL
    };
    Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(channel)),
        name: EndpointName::parse(&format!("endpoint {n}")).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: probe_profile,
        enabled: true,
        now: now(),
    })
}

/// How long a contender is given to finish when it should be waiting on a lock instead.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_uses_its_tenants_live_profiles_and_built_ins_only(pool: PgPool) {
    seed(&pool).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let mine = owned(30, HOME, "Wall clock", &[]);
    let theirs = owned(31, OTHER, "Theirs", &[]);
    let gone = owned(32, HOME, "Gone", &[]);
    for (profile, n) in [(&mine, 100), (&theirs, 101), (&gone, 102)] {
        profiles
            .insert(profile, now(), &audit(n, profile.tenant_id().unwrap(), "a"))
            .await
            .unwrap();
    }
    profiles
        .delete(
            tenant(HOME),
            gone.id(),
            1,
            now(),
            &audit(103, tenant(HOME), "d"),
        )
        .await
        .unwrap();

    for (n, profile, expected) in [
        (20, mine.id(), WriteOutcome::Written),
        (21, ProbeProfileId::LIGHT, WriteOutcome::Written),
        (
            22,
            theirs.id(),
            WriteOutcome::MissingReference(Reference::ProbeProfile),
        ),
        (
            23,
            gone.id(),
            WriteOutcome::MissingReference(Reference::ProbeProfile),
        ),
    ] {
        let outcome = endpoints
            .insert(
                &endpoint(n, HOME, profile),
                &audit(200 + n, tenant(HOME), "e"),
            )
            .await
            .unwrap();
        assert_eq!(outcome, expected, "endpoint {n}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_write_waits_for_a_profile_delete_in_flight_and_then_sees_it(pool: PgPool) {
    seed(&pool).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    profiles
        .insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();

    // A delete in flight, as the repository makes it: the row locked FOR UPDATE and marked,
    // not yet committed.
    let mut deleting = pool.begin().await.unwrap();
    sqlx::query("select id from probe_profiles where id = $1 for update")
        .bind(profile.id().as_uuid())
        .execute(&mut *deleting)
        .await
        .unwrap();
    sqlx::query("update probe_profiles set deleted_at = now(), version = 2 where id = $1")
        .bind(profile.id().as_uuid())
        .execute(&mut *deleting)
        .await
        .unwrap();
    let endpoints = PgEndpointRepository::new(pool.clone());
    let candidate = endpoint(20, HOME, profile.id());
    let insert = tokio::spawn(async move {
        endpoints
            .insert(&candidate, &audit(101, tenant(HOME), "e"))
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !insert.is_finished(),
        "the endpoint write did not wait for the profile's lock"
    );
    deleting.commit().await.unwrap();

    assert_eq!(
        insert.await.unwrap().unwrap(),
        WriteOutcome::MissingReference(Reference::ProbeProfile)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_profile_delete_waits_for_an_endpoint_write_in_flight_and_then_refuses(pool: PgPool) {
    seed(&pool).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    profiles
        .insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();

    let writing = endpoint_write_in_flight(&pool, profile.id()).await;
    let deleting = PgProbeProfileRepository::new(pool.clone());
    let id = profile.id();
    let delete = tokio::spawn(async move {
        deleting
            .delete(tenant(HOME), id, 1, now(), &audit(101, tenant(HOME), "d"))
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !delete.is_finished(),
        "the delete did not wait for the endpoint write"
    );
    writing.commit().await.unwrap();

    assert_eq!(
        delete.await.unwrap().unwrap(),
        WriteOutcome::InUse { endpoints: 1 }
    );
}

/// Long enough for a write that is not waiting on a lock, even on a loaded machine; a write
/// that is waiting stays blocked until the other transaction ends, so it never finishes in it.
const UNBLOCKED: std::time::Duration = std::time::Duration::from_secs(10);

/// An endpoint write in flight on `profile`, as the repository makes it: the profile held FOR
/// KEY SHARE and the endpoint inserted, not yet committed.
async fn endpoint_write_in_flight(
    pool: &PgPool,
    profile: ProbeProfileId,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut writing = pool.begin().await.unwrap();
    sqlx::query("select id from probe_profiles where id = $1 for key share")
        .bind(profile.as_uuid())
        .execute(&mut *writing)
        .await
        .unwrap();
    sqlx::query(
        "insert into endpoints (id, tenant_id, channel_id, name, format, source_kind,
            source_config, probe_profile_id, enabled, created_at, updated_at, version)
         values ($1, $2, $3, 'primary', 'hls', 'static',
            '{\"url\": \"https://cdn.example.com/live.m3u8\"}', $4, true, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(20))
    .bind(tenant(HOME).as_uuid())
    .bind(Uuid::from_u128(HOME_CHANNEL))
    .bind(profile.as_uuid())
    .execute(&mut *writing)
    .await
    .unwrap();
    writing
}

/// A change of judgement never waits for an endpoint write: the write holds the profile FOR
/// KEY SHARE, which the update's FOR NO KEY UPDATE does not conflict with. Locked FOR UPDATE,
/// as a delete is, the update would wait for the write to commit.
#[sqlx::test(migrations = "../../migrations")]
async fn a_severity_update_does_not_wait_for_an_endpoint_write_in_flight(pool: PgPool) {
    seed(&pool).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    profiles
        .insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let writing = endpoint_write_in_flight(&pool, profile.id()).await;
    let demoted = profile
        .apply(ProbeProfileChanges {
            check_severities: Some(severities(&[(
                CheckKind::ManifestUnreachable,
                Severity::Advisory,
            )])),
            ..ProbeProfileChanges::default()
        })
        .unwrap();

    let updated = tokio::time::timeout(
        UNBLOCKED,
        profiles.update(&demoted, 1, &audit(101, tenant(HOME), "u")),
    )
    .await
    .expect("the severity update waited for the endpoint write");

    assert_eq!(updated.unwrap(), WriteOutcome::Written);
    writing.commit().await.unwrap();
    let read = profiles
        .get(tenant(HOME), profile.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.check_severities(), demoted.check_severities());
}

/// The other order: an endpoint write naming the profile never waits for a change of its
/// judgement in flight (FOR NO KEY UPDATE, as the repository takes it). A write that locked
/// the profile FOR SHARE or stronger would wait for it to commit.
#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_write_does_not_wait_for_a_severity_update_in_flight(pool: PgPool) {
    seed(&pool).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let profile = owned(30, HOME, "Wall clock", &[]);
    profiles
        .insert(&profile, now(), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let mut updating = pool.begin().await.unwrap();
    sqlx::query("select version from probe_profiles where id = $1 for no key update")
        .bind(profile.id().as_uuid())
        .execute(&mut *updating)
        .await
        .unwrap();
    sqlx::query(
        "update probe_profiles
            set check_severities = '{\"manifest_unreachable\": \"advisory\"}', version = 2
          where id = $1",
    )
    .bind(profile.id().as_uuid())
    .execute(&mut *updating)
    .await
    .unwrap();
    let endpoints = PgEndpointRepository::new(pool.clone());

    let written = tokio::time::timeout(
        UNBLOCKED,
        endpoints.insert(
            &endpoint(20, HOME, profile.id()),
            &audit(101, tenant(HOME), "e"),
        ),
    )
    .await
    .expect("the endpoint write waited for the severity update");

    assert_eq!(written.unwrap(), WriteOutcome::Written);
    updating.commit().await.unwrap();
}

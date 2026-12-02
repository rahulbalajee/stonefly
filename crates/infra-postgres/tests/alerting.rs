//! Alerting configuration repositories against a real PostgreSQL (PR 2.2): the seeded default
//! policy, round trips, versions, names, tenant scoping at every write, audit rows written with
//! each change, the schedule a stream channel follows, and the lock order between a schedule's
//! delete, its edits and the channel writes that name it.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::time::Duration;

use jiff::civil::{Weekday, time};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ports::{
    AlertRuleRepository, AlertingReference, AlertingWriteOutcome, ChannelRepository,
    MuteRepository, PageRequest, Reference, ScheduleRepository, TenantRepository, WriteOutcome,
};
use stonefly_domain::alerting::{
    AlertRule, AlertRuleChanges, AlertRuleId, Condition, Hold, IncidentSeverity, Mute, MuteChanges,
    MuteId, MuteReason, MuteSpan, NewAlertRule, NewMute, NewSchedule, RuleName, Schedule,
    ScheduleChanges, ScheduleId, ScheduleName, ScheduleSpec, ScheduleZone, Weekdays, Window,
    default_routes, default_rules,
};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use stonefly_domain::monitoring::{
    Channel, ChannelChanges, ChannelId, ChannelName, LabelSelector, Labels, NewChannel,
};
use stonefly_domain::probe::Status;
use stonefly_infra_postgres::{
    MIGRATOR, PgAlertRuleRepository, PgChannelRepository, PgMuteRepository, PgScheduleRepository,
    PgTenantRepository,
};
use uuid::Uuid;

fn now() -> Timestamp {
    // Microsecond precision, as PostgreSQL stores it, so round trips compare equal.
    Timestamp::constant(1_800_000_000, 123_456_000)
}

const HOME: u128 = 1;
const OTHER: u128 = 2;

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
        details: json!({ "n": n.to_string() }),
    }
}

async fn seed_tenants(pool: &PgPool) {
    let repo = PgTenantRepository::new(pool.clone());
    for (n, slug) in [(HOME, "home"), (OTHER, "other")] {
        let t = Tenant::new(
            tenant(n),
            TenantSlug::parse(slug).unwrap(),
            TenantName::parse(slug).unwrap(),
            now(),
        );
        repo.insert(&t, &audit(9000 + n, tenant(n), "tenant.created"))
            .await
            .unwrap();
    }
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("select count(*) from audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

fn selector(raw: &str) -> LabelSelector {
    LabelSelector::parse(raw).unwrap()
}

fn rule(n: u128, tenant_n: u128, name: &str) -> AlertRule {
    AlertRule::new(NewAlertRule {
        id: AlertRuleId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: RuleName::parse(name).unwrap(),
        selector: selector("tier=premium"),
        condition: Condition::status([Status::Down, Status::Degraded]).unwrap(),
        severity: IncidentSeverity::Critical,
        hold: Hold::from_seconds(30, 90).unwrap(),
        enabled: true,
        now: now(),
    })
}

fn zone(name: &str) -> ScheduleZone {
    ScheduleZone::parse(name, jiff::tz::db()).unwrap()
}

fn spec(zone_name: &str) -> ScheduleSpec {
    ScheduleSpec::new(
        zone(zone_name),
        vec![
            Window::once(
                "2026-12-24T18:00:00Z".parse().unwrap(),
                "2026-12-24T21:30:00Z".parse().unwrap(),
            )
            .unwrap(),
            Window::weekly(
                Weekdays::new([Weekday::Saturday, Weekday::Sunday]),
                time(20, 0, 0, 0),
                SignedDuration::from_mins(150),
            )
            .unwrap(),
        ],
        SignedDuration::from_secs(60),
        SignedDuration::ZERO,
    )
    .unwrap()
}

fn schedule(n: u128, tenant_n: u128, name: &str) -> Schedule {
    Schedule::new(NewSchedule {
        id: ScheduleId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: ScheduleName::parse(name).unwrap(),
        spec: spec("Europe/London"),
        now: now(),
    })
}

fn mute(n: u128, tenant_n: u128) -> Mute {
    Mute::new(NewMute {
        id: MuteId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        selector: selector("customer=Example Sports"),
        span: MuteSpan::new(
            now(),
            now().checked_add(SignedDuration::from_hours(2)).unwrap(),
            now(),
        )
        .unwrap(),
        reason: MuteReason::parse("Encoder maintenance").unwrap(),
        created_by: None,
        now: now(),
    })
}

fn channel(n: u128, tenant_n: u128, schedule_id: Option<ScheduleId>) -> Channel {
    Channel::new(NewChannel {
        id: ChannelId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: ChannelName::parse(&format!("Sports {n}")).unwrap(),
        labels: Labels::default(),
        schedule_id,
        now: now(),
    })
}

// --- the seeded default policy -------------------------------------------------------------

/// The seeded rules as values to compare, ids and times aside.
fn rule_shape(
    rule: &AlertRule,
) -> (
    String,
    Vec<(String, String)>,
    Condition,
    IncidentSeverity,
    Hold,
    bool,
) {
    (
        rule.name().as_str().to_owned(),
        rule.selector()
            .terms()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        rule.condition().clone(),
        rule.severity(),
        rule.hold(),
        rule.enabled(),
    )
}

async fn seeded_routes(
    pool: &PgPool,
    tenant: TenantId,
) -> Vec<(String, Vec<String>, serde_json::Value)> {
    sqlx::query_as::<_, (String, Vec<String>, serde_json::Value)>(
        "select name, severities, selector from notification_routes
          where tenant_id = $1 and deleted_at is null order by name desc",
    )
    .bind(tenant.as_uuid())
    .fetch_all(pool)
    .await
    .unwrap()
}

fn expected_routes() -> Vec<(String, Vec<String>, serde_json::Value)> {
    default_routes()
        .iter()
        .map(|route| {
            (
                route.name.to_owned(),
                route
                    .severities
                    .iter()
                    .map(|s| s.as_str().to_owned())
                    .collect(),
                json!({}),
            )
        })
        .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_tenant_starts_with_the_default_policy(pool: PgPool) {
    seed_tenants(&pool).await;
    let rules = PgAlertRuleRepository::new(pool.clone());
    for n in [HOME, OTHER] {
        let stored = rules.list(tenant(n), page()).await.unwrap().items;
        let expected: Vec<_> = default_rules()
            .iter()
            .map(|default| {
                rule_shape(&default.for_tenant(
                    AlertRuleId::from_uuid(Uuid::nil()),
                    tenant(n),
                    now(),
                ))
            })
            .collect();
        let mut got: Vec<_> = stored.iter().map(rule_shape).collect();
        got.sort_by(|a, b| b.0.cmp(&a.0));
        assert_eq!(got, expected, "tenant {n}");
        assert!(
            stored
                .iter()
                .all(|rule| rule.version() == 1 && rule.created_at() == now())
        );
        assert_eq!(rules.enabled(tenant(n)).await.unwrap().len(), 2);
        assert_eq!(seeded_routes(&pool, tenant(n)).await, expected_routes());
    }
    // Every seeded route starts with no notification channel.
    let links: i64 = sqlx::query_scalar("select count(*) from notification_route_channels")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(links, 0);
}

#[sqlx::test(migrations = false)]
async fn the_migration_seeds_the_tenants_that_already_exist(pool: PgPool) {
    // Every migration before this one, a tenant, then this one, as an existing database
    // meets it.
    let (before, this): (Vec<_>, Vec<_>) = MIGRATOR.iter().partition(|m| m.version < 11);
    for migration in before {
        sqlx::raw_sql(migration.sql.as_ref())
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "insert into tenants (id, slug, name, created_at) values ($1, 'old', 'Old', now())",
    )
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let this = this.into_iter().find(|m| m.version == 11).unwrap();
    sqlx::raw_sql(this.sql.as_ref())
        .execute(&pool)
        .await
        .unwrap();
    let stored = PgAlertRuleRepository::new(pool.clone())
        .list(tenant(HOME), page())
        .await
        .unwrap()
        .items;
    let mut got: Vec<_> = stored.iter().map(rule_shape).collect();
    got.sort_by(|a, b| b.0.cmp(&a.0));
    let expected: Vec<_> = default_rules()
        .iter()
        .map(|default| {
            rule_shape(&default.for_tenant(
                AlertRuleId::from_uuid(Uuid::nil()),
                tenant(HOME),
                now(),
            ))
        })
        .collect();
    assert_eq!(got, expected);
    assert_eq!(seeded_routes(&pool, tenant(HOME)).await, expected_routes());
}

// --- alert rules ---------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn an_alert_rule_round_trips_with_versions_names_and_audit(pool: PgPool) {
    seed_tenants(&pool).await;
    let rules = PgAlertRuleRepository::new(pool.clone());
    let premium = rule(100, HOME, "Premium down");
    let before = audit_count(&pool).await;
    assert_eq!(
        rules
            .insert(&premium, &audit(1, tenant(HOME), "alert_rule.created"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(audit_count(&pool).await, before + 1);
    assert_eq!(
        rules.get(tenant(HOME), premium.id()).await.unwrap(),
        Some(premium.clone())
    );
    assert_eq!(rules.get(tenant(OTHER), premium.id()).await.unwrap(), None);

    // Names are unique among the tenant's live rules as the database folds them, the seeded
    // ones included; another tenant may reuse one.
    for (n, name) in [(101, "PREMIUM DOWN"), (102, "stream down")] {
        assert_eq!(
            rules
                .insert(&rule(n, HOME, name), &audit(n, tenant(HOME), "x"))
                .await
                .unwrap(),
            AlertingWriteOutcome::NameTaken,
            "{name}"
        );
    }
    assert_eq!(
        rules
            .insert(
                &rule(103, OTHER, "Premium down"),
                &audit(103, tenant(OTHER), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        audit_count(&pool).await,
        before + 2,
        "a refused write leaves no audit row"
    );

    let disabled = premium
        .apply(
            AlertRuleChanges {
                enabled: Some(false),
                hold: Some(Hold::from_seconds(0, 600).unwrap()),
                ..AlertRuleChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        rules
            .update(&disabled, 2, &audit(2, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 1 }
    );
    assert_eq!(
        rules
            .update(&disabled, 1, &audit(3, tenant(HOME), "alert_rule.updated"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        rules.get(tenant(HOME), premium.id()).await.unwrap(),
        Some(disabled.clone())
    );
    let enabled: Vec<_> = rules.enabled(tenant(HOME)).await.unwrap();
    assert!(
        enabled.iter().all(|rule| rule.id() != premium.id()),
        "a disabled rule judges nothing"
    );

    assert_eq!(
        rules
            .delete(
                tenant(HOME),
                premium.id(),
                1,
                now(),
                &audit(4, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 2 }
    );
    assert_eq!(
        rules
            .delete(
                tenant(HOME),
                premium.id(),
                2,
                now(),
                &audit(5, tenant(HOME), "alert_rule.deleted")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(rules.get(tenant(HOME), premium.id()).await.unwrap(), None);
    // The name is free again once the rule is deleted.
    assert_eq!(
        rules
            .insert(
                &rule(104, HOME, "Premium down"),
                &audit(104, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(audit_count(&pool).await, before + 5);
}

#[sqlx::test(migrations = "../../migrations")]
async fn another_tenants_rule_mute_or_schedule_is_never_written(pool: PgPool) {
    seed_tenants(&pool).await;
    let rules = PgAlertRuleRepository::new(pool.clone());
    let mutes = PgMuteRepository::new(pool.clone());
    let schedules = PgScheduleRepository::new(pool.clone());
    let home_rule = rule(100, HOME, "Premium down");
    let home_mute = mute(200, HOME);
    let home_schedule = schedule(300, HOME, "Weekend shows");
    rules
        .insert(&home_rule, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    mutes
        .insert(&home_mute, &audit(2, tenant(HOME), "x"))
        .await
        .unwrap();
    schedules
        .insert(&home_schedule, &audit(3, tenant(HOME), "x"))
        .await
        .unwrap();
    let before = audit_count(&pool).await;

    // The same ids presented as the other tenant's rows, at the right version.
    let foreign_rule = AlertRule::restore(stonefly_domain::alerting::StoredAlertRule {
        id: home_rule.id(),
        tenant_id: tenant(OTHER),
        name: RuleName::parse("Taken over").unwrap(),
        selector: LabelSelector::default(),
        condition: home_rule.condition().clone(),
        severity: IncidentSeverity::Warning,
        hold: home_rule.hold(),
        enabled: false,
        created_at: now(),
        updated_at: now(),
        version: 2,
    });
    let foreign_mute = Mute::restore(stonefly_domain::alerting::StoredMute {
        id: home_mute.id(),
        tenant_id: tenant(OTHER),
        selector: LabelSelector::default(),
        span: home_mute.span(),
        reason: MuteReason::parse("Taken over").unwrap(),
        created_by: None,
        created_at: now(),
        updated_at: now(),
        version: 2,
    });
    let foreign_schedule = Schedule::restore(stonefly_domain::alerting::StoredSchedule {
        id: home_schedule.id(),
        tenant_id: tenant(OTHER),
        name: ScheduleName::parse("Taken over").unwrap(),
        spec: spec("America/New_York"),
        created_at: now(),
        updated_at: now(),
        version: 2,
    });
    let x = audit(10, tenant(OTHER), "x");
    assert_eq!(
        rules.update(&foreign_rule, 1, &x).await.unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        mutes.update(&foreign_mute, 1, &x).await.unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        schedules.update(&foreign_schedule, 1, &x).await.unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        rules
            .delete(tenant(OTHER), home_rule.id(), 1, now(), &x)
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        mutes
            .delete(tenant(OTHER), home_mute.id(), 1, now(), &x)
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        schedules
            .delete(tenant(OTHER), home_schedule.id(), 1, now(), &x)
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );

    assert_eq!(
        rules.get(tenant(HOME), home_rule.id()).await.unwrap(),
        Some(home_rule)
    );
    assert_eq!(
        mutes.get(tenant(HOME), home_mute.id()).await.unwrap(),
        Some(home_mute)
    );
    assert_eq!(
        schedules
            .get(tenant(HOME), home_schedule.id())
            .await
            .unwrap(),
        Some(home_schedule)
    );
    assert_eq!(audit_count(&pool).await, before);
}

// --- mutes ---------------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_mute_round_trips_and_current_leaves_out_the_ended(pool: PgPool) {
    seed_tenants(&pool).await;
    let mutes = PgMuteRepository::new(pool.clone());
    let short = mute(200, HOME);
    mutes
        .insert(&short, &audit(1, tenant(HOME), "mute.created"))
        .await
        .unwrap();
    assert_eq!(
        mutes.get(tenant(HOME), short.id()).await.unwrap(),
        Some(short.clone())
    );
    assert_eq!(
        mutes.list(tenant(HOME), page()).await.unwrap().items,
        vec![short.clone()]
    );
    let in_an_hour = now().checked_add(SignedDuration::from_hours(1)).unwrap();
    let in_three = now().checked_add(SignedDuration::from_hours(3)).unwrap();
    assert_eq!(
        mutes.current(tenant(HOME), in_an_hour).await.unwrap(),
        vec![short.clone()]
    );
    assert!(
        mutes
            .current(tenant(HOME), in_three)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        mutes
            .current(tenant(OTHER), in_an_hour)
            .await
            .unwrap()
            .is_empty()
    );

    let longer = short
        .apply(
            MuteChanges {
                span: Some(
                    MuteSpan::new(
                        now(),
                        in_three.checked_add(SignedDuration::from_hours(1)).unwrap(),
                        now(),
                    )
                    .unwrap(),
                ),
                ..MuteChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        mutes
            .update(&longer, 2, &audit(2, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 1 }
    );
    assert_eq!(
        mutes
            .update(&longer, 1, &audit(3, tenant(HOME), "mute.updated"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        mutes.current(tenant(HOME), in_three).await.unwrap(),
        vec![longer.clone()]
    );
    assert_eq!(
        mutes
            .delete(
                tenant(HOME),
                short.id(),
                2,
                now(),
                &audit(4, tenant(HOME), "mute.deleted")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert!(mutes.current(tenant(HOME), now()).await.unwrap().is_empty());
}

// --- schedules and the channels that follow them -------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_schedule_round_trips_and_is_refused_deletion_while_a_channel_follows_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let schedules = PgScheduleRepository::new(pool.clone());
    let channels = PgChannelRepository::new(pool.clone());
    let weekend = schedule(300, HOME, "Weekend shows");
    schedules
        .insert(&weekend, &audit(1, tenant(HOME), "schedule.created"))
        .await
        .unwrap();
    assert_eq!(
        schedules.get(tenant(HOME), weekend.id()).await.unwrap(),
        Some(weekend.clone())
    );
    assert_eq!(
        schedules
            .insert(
                &schedule(301, HOME, "WEEKEND SHOWS"),
                &audit(2, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::NameTaken
    );

    // A channel follows it, and the channel reads back with it.
    let followed = channel(400, HOME, Some(weekend.id()));
    assert_eq!(
        channels
            .insert(&followed, &[], &[audit(3, tenant(HOME), "channel.created")])
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        channels.get(tenant(HOME), followed.id()).await.unwrap(),
        Some(followed.clone())
    );
    assert_eq!(
        schedules
            .delete(
                tenant(HOME),
                weekend.id(),
                1,
                now(),
                &audit(4, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::InUse {
            by: AlertingReference::Channel,
            count: 1
        }
    );

    // Another tenant's channel cannot follow it, nor one of this tenant a deleted schedule.
    assert_eq!(
        channels
            .insert(
                &channel(401, OTHER, Some(weekend.id())),
                &[],
                &[audit(5, tenant(OTHER), "x")]
            )
            .await
            .unwrap(),
        WriteOutcome::MissingReference(Reference::Schedule)
    );

    // An edit of the windows moves the version; the channel is untouched.
    let moved = weekend
        .apply(
            ScheduleChanges {
                spec: Some(spec("America/New_York")),
                ..ScheduleChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        schedules
            .update(&moved, 1, &audit(6, tenant(HOME), "schedule.updated"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        schedules.get(tenant(HOME), weekend.id()).await.unwrap(),
        Some(moved.clone())
    );

    // Taken off the channel, the schedule can go; a channel cannot then name it.
    let unscheduled = followed
        .apply(
            ChannelChanges {
                schedule_id: Some(None),
                ..ChannelChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        channels
            .update(&unscheduled, 1, &audit(7, tenant(HOME), "channel.updated"))
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        schedules
            .delete(
                tenant(HOME),
                weekend.id(),
                2,
                now(),
                &audit(8, tenant(HOME), "schedule.deleted")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    let rescheduled = unscheduled
        .apply(
            ChannelChanges {
                schedule_id: Some(Some(weekend.id())),
                ..ChannelChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        channels
            .update(&rescheduled, 2, &audit(9, tenant(HOME), "x"))
            .await
            .unwrap(),
        WriteOutcome::MissingReference(Reference::Schedule)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_zone_the_checks_of_today_refuse_still_reads(pool: PgPool) {
    // A zone database that holds a zone under a name `parse` refuses, as a later release may
    // refuse a name an earlier one stored.
    seed_tenants(&pool).await;
    let dir = std::env::temp_dir().join(format!("stonefly-pg-zones-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("Europe")).unwrap();
    for name in ["Europe/London", "Old.Zone"] {
        std::fs::copy("/usr/share/zoneinfo/Europe/London", dir.join(name)).unwrap();
    }
    let zones = jiff::tz::TimeZoneDatabase::from_dir(&dir).unwrap();
    assert!(ScheduleZone::parse("Old.Zone", &zones).is_err());
    let schedules = PgScheduleRepository::with_zones(pool.clone(), zones);
    let weekend = schedule(300, HOME, "Weekend shows");
    schedules
        .insert(&weekend, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    sqlx::query("update schedules set time_zone = 'Old.Zone' where id = $1")
        .bind(weekend.id().as_uuid())
        .execute(&pool)
        .await
        .unwrap();
    let read = schedules
        .get(tenant(HOME), weekend.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.spec().zone().name(), "Old.Zone");
    assert_eq!(read.spec().windows(), weekend.spec().windows());
    assert_eq!(
        schedules
            .list(tenant(HOME), page())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    // The database reads a zone's file when it is looked up, so the files stay until here.
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Whether `task` is still waiting after a moment.
async fn still_waiting<T>(task: &tokio::task::JoinHandle<T>) -> bool {
    tokio::time::sleep(Duration::from_millis(300)).await;
    !task.is_finished()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_schedule_delete_waits_for_a_channel_write_naming_it_and_then_counts_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let schedules = PgScheduleRepository::new(pool.clone());
    let weekend = schedule(300, HOME, "Weekend shows");
    schedules
        .insert(&weekend, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    // A channel write in flight: it holds the schedule as the channel repository does.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from schedules where id = $1 for key share")
        .bind(weekend.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into channels (id, tenant_id, name, labels, schedule_id, created_at, updated_at, version)
         values ($1, $2, 'Sports 1', '{}', $3, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(400))
    .bind(tenant(HOME).as_uuid())
    .bind(weekend.id().as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    let delete = {
        let schedules = schedules.clone();
        let id = weekend.id();
        tokio::spawn(async move {
            schedules
                .delete(tenant(HOME), id, 1, now(), &audit(2, tenant(HOME), "x"))
                .await
        })
    };
    assert!(
        still_waiting(&delete).await,
        "the delete waits for the channel write"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        delete.await.unwrap().unwrap(),
        AlertingWriteOutcome::InUse {
            by: AlertingReference::Channel,
            count: 1
        }
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_schedule_edit_never_waits_for_a_channel_write_naming_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let schedules = PgScheduleRepository::new(pool.clone());
    let weekend = schedule(300, HOME, "Weekend shows");
    schedules
        .insert(&weekend, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from schedules where id = $1 for key share")
        .bind(weekend.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    let edited = weekend
        .apply(
            ScheduleChanges {
                spec: Some(spec("America/New_York")),
                ..ScheduleChanges::default()
            },
            now(),
        )
        .unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        schedules.update(&edited, 1, &audit(2, tenant(HOME), "x")),
    )
    .await
    .expect("an edit does not wait for a channel write")
    .unwrap();
    assert_eq!(outcome, AlertingWriteOutcome::Written);
    tx.commit().await.unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_write_naming_a_schedule_being_deleted_waits_and_is_refused(pool: PgPool) {
    seed_tenants(&pool).await;
    let schedules = PgScheduleRepository::new(pool.clone());
    let weekend = schedule(300, HOME, "Weekend shows");
    schedules
        .insert(&weekend, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    // A delete in flight, holding the row as the schedule repository does.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from schedules where id = $1 for update")
        .bind(weekend.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update schedules set deleted_at = now(), version = version + 1 where id = $1")
        .bind(weekend.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    let insert = {
        let channels = PgChannelRepository::new(pool.clone());
        let followed = channel(400, HOME, Some(weekend.id()));
        tokio::spawn(async move {
            channels
                .insert(&followed, &[], &[audit(2, tenant(HOME), "x")])
                .await
        })
    };
    assert!(
        still_waiting(&insert).await,
        "the channel write waits for the delete"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        insert.await.unwrap().unwrap(),
        WriteOutcome::MissingReference(Reference::Schedule)
    );
}

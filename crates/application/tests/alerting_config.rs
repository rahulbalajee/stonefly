//! The alerting configuration services (PR 2.2): permissions checked before anything is read
//! or written, versions, no-op edits that write nothing, holds, spans and specs checked with
//! the stored parts an update leaves out, and audit entries written with each change.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;

use jiff::civil::{Weekday, time};
use jiff::{SignedDuration, Timestamp};
use stonefly_application::AppError;
use stonefly_application::alerting::{
    AlertRuleService, CreateAlertRule, CreateMute, CreateSchedule, MuteService, ScheduleService,
    UpdateAlertRule, UpdateMute, UpdateSchedule,
};
use stonefly_application::ports::{Clock, PageRequest};
use stonefly_domain::alerting::{
    Condition, Hold, IncidentSeverity, MuteReason, RuleName, ScheduleName, ScheduleSpec,
    ScheduleZone, Weekdays, Window,
};
use stonefly_domain::identity::{Actor, Forbidden, Permission, Role, TenantId, UserId};
use stonefly_domain::monitoring::LabelSelector;
use stonefly_domain::probe::Status;
use stonefly_testkit::{FixedClock, InMemoryAlertingStore, SequentialIds};
use uuid::Uuid;

fn actor(role: Role) -> Actor {
    Actor::new(
        TenantId::from_uuid(Uuid::from_u128(1)),
        UserId::from_uuid(Uuid::from_u128(2)),
        role,
    )
}

struct Services {
    store: Arc<InMemoryAlertingStore>,
    clock: Arc<FixedClock>,
    rules: AlertRuleService,
    mutes: MuteService,
    schedules: ScheduleService,
}

fn services() -> Services {
    let store = Arc::new(InMemoryAlertingStore::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    Services {
        rules: AlertRuleService::new(store.clone(), clock.clone(), ids.clone()),
        mutes: MuteService::new(store.clone(), clock.clone(), ids.clone()),
        schedules: ScheduleService::new(store.clone(), clock.clone(), ids),
        store,
        clock,
    }
}

fn create_rule(name: &str) -> CreateAlertRule {
    CreateAlertRule {
        name: RuleName::parse(name).unwrap(),
        selector: LabelSelector::default(),
        condition: Condition::status([Status::Down]).unwrap(),
        severity: IncidentSeverity::Critical,
        hold: Hold::from_seconds(10, 60).unwrap(),
        enabled: true,
    }
}

fn no_rule_changes(version: i64) -> UpdateAlertRule {
    UpdateAlertRule {
        version,
        name: None,
        selector: None,
        condition: None,
        severity: None,
        open_after_seconds: None,
        resolve_after_seconds: None,
        enabled: None,
    }
}

fn spec() -> ScheduleSpec {
    ScheduleSpec::new(
        ScheduleZone::parse("Europe/London", jiff::tz::db()).unwrap(),
        vec![
            Window::weekly(
                Weekdays::new([Weekday::Saturday]),
                time(20, 0, 0, 0),
                SignedDuration::from_hours(2),
            )
            .unwrap(),
        ],
        SignedDuration::from_secs(60),
        SignedDuration::ZERO,
    )
    .unwrap()
}

fn no_schedule_changes(version: i64) -> UpdateSchedule {
    UpdateSchedule {
        version,
        name: None,
        zone: None,
        windows: None,
        start_grace: None,
        end_grace: None,
    }
}

fn later(s: &Services, hours: i64) -> Timestamp {
    s.clock
        .now()
        .checked_add(SignedDuration::from_hours(hours))
        .unwrap()
}

fn create_mute(s: &Services) -> CreateMute {
    CreateMute {
        selector: LabelSelector::parse("tier=premium").unwrap(),
        starts_at: later(s, 0),
        ends_at: later(s, 2),
        reason: MuteReason::parse("Encoder maintenance").unwrap(),
    }
}

fn forbidden(result: Result<impl std::fmt::Debug, AppError>, permission: Permission) {
    match result {
        Err(AppError::Forbidden(Forbidden(missing))) => assert_eq!(missing, permission),
        other => panic!("expected forbidden {permission}, got {other:?}"),
    }
}

#[tokio::test]
async fn a_viewer_reads_but_every_write_is_refused_before_it_is_read() {
    let s = services();
    let operator = actor(Role::Operator);
    let viewer = actor(Role::Viewer);
    let rule = s
        .rules
        .create(&operator, create_rule("Down"))
        .await
        .unwrap();
    let schedule = s
        .schedules
        .create(
            &operator,
            CreateSchedule {
                name: ScheduleName::parse("Weekends").unwrap(),
                spec: spec(),
            },
        )
        .await
        .unwrap();
    let mute = s.mutes.create(&operator, create_mute(&s)).await.unwrap();
    let audit = s.store.audit_entries().len();

    let page = PageRequest {
        after: None,
        limit: 10,
    };
    assert_eq!(s.rules.list(&viewer, page).await.unwrap().items.len(), 1);
    assert_eq!(
        s.schedules.get(&viewer, schedule.id()).await.unwrap(),
        schedule
    );
    assert_eq!(s.mutes.get(&viewer, mute.id()).await.unwrap(), mute);

    forbidden(
        s.rules.create(&viewer, create_rule("Other")).await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.rules.update(&viewer, rule.id(), no_rule_changes(1)).await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.rules.delete(&viewer, rule.id(), 1).await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.mutes.create(&viewer, create_mute(&s)).await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.mutes
            .update(
                &viewer,
                mute.id(),
                UpdateMute {
                    version: 1,
                    selector: None,
                    starts_at: None,
                    ends_at: None,
                    reason: None,
                },
            )
            .await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.mutes.delete(&viewer, mute.id(), 1).await,
        Permission::AlertingWrite,
    );
    forbidden(
        s.schedules
            .create(
                &viewer,
                CreateSchedule {
                    name: ScheduleName::parse("Other").unwrap(),
                    spec: spec(),
                },
            )
            .await,
        Permission::SchedulesWrite,
    );
    forbidden(
        s.schedules
            .update(&viewer, schedule.id(), no_schedule_changes(1))
            .await,
        Permission::SchedulesWrite,
    );
    forbidden(
        s.schedules.delete(&viewer, schedule.id(), 1).await,
        Permission::SchedulesWrite,
    );
    assert_eq!(s.store.audit_entries().len(), audit);
}

#[tokio::test]
async fn an_unchanged_save_writes_nothing_and_a_stale_one_is_a_conflict() {
    let s = services();
    let operator = actor(Role::Operator);
    let rule = s
        .rules
        .create(&operator, create_rule("Down"))
        .await
        .unwrap();
    let same = s
        .rules
        .update(&operator, rule.id(), no_rule_changes(1))
        .await
        .unwrap();
    assert_eq!(same, rule);
    assert_eq!(
        s.store.audit_entries().len(),
        1,
        "no audit entry for no change"
    );
    match s
        .rules
        .update(&operator, rule.id(), no_rule_changes(7))
        .await
    {
        Err(AppError::VersionConflict {
            entity: "alert rule",
            current: 1,
        }) => {}
        other => panic!("{other:?}"),
    }
    match s.rules.delete(&operator, rule.id(), 7).await {
        Err(AppError::VersionConflict { current: 1, .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_hold_sent_alone_is_checked_with_the_stored_other() {
    let s = services();
    let operator = actor(Role::Operator);
    let rule = s
        .rules
        .create(&operator, create_rule("Down"))
        .await
        .unwrap();
    let changed = s
        .rules
        .update(
            &operator,
            rule.id(),
            UpdateAlertRule {
                open_after_seconds: Some(0),
                ..no_rule_changes(1)
            },
        )
        .await
        .unwrap();
    assert_eq!(changed.hold(), Hold::from_seconds(0, 60).unwrap());
    match s
        .rules
        .update(
            &operator,
            rule.id(),
            UpdateAlertRule {
                resolve_after_seconds: Some(-1),
                ..no_rule_changes(2)
            },
        )
        .await
    {
        Err(AppError::Validation(errors)) => {
            assert_eq!(errors.as_slice()[0].field, "resolve_after_seconds");
        }
        other => panic!("{other:?}"),
    }
    let actions: Vec<_> = s.store.audit_entries().iter().map(|e| e.action).collect();
    assert_eq!(actions, ["alert_rule.created", "alert_rule.updated"]);
}

#[tokio::test]
async fn a_schedule_part_sent_alone_is_checked_with_the_stored_spec() {
    let s = services();
    let operator = actor(Role::Operator);
    let schedule = s
        .schedules
        .create(
            &operator,
            CreateSchedule {
                name: ScheduleName::parse("Weekends").unwrap(),
                spec: spec(),
            },
        )
        .await
        .unwrap();
    // Two hours of graces do not fit in a two-hour window.
    match s
        .schedules
        .update(
            &operator,
            schedule.id(),
            UpdateSchedule {
                end_grace: Some(SignedDuration::from_hours(1)),
                start_grace: Some(SignedDuration::from_hours(1)),
                ..no_schedule_changes(1)
            },
        )
        .await
    {
        Err(AppError::Validation(errors)) => assert_eq!(errors.as_slice()[0].field, "windows[0]"),
        other => panic!("{other:?}"),
    }
    let moved = s
        .schedules
        .update(
            &operator,
            schedule.id(),
            UpdateSchedule {
                zone: Some(ScheduleZone::parse("America/New_York", jiff::tz::db()).unwrap()),
                ..no_schedule_changes(1)
            },
        )
        .await
        .unwrap();
    assert_eq!(moved.spec().zone().name(), "America/New_York");
    assert_eq!(moved.spec().windows(), schedule.spec().windows());
    assert_eq!(moved.version(), 2);
}

#[tokio::test]
async fn a_mute_is_made_by_its_author_and_its_span_is_checked_against_the_clock() {
    let s = services();
    let operator = actor(Role::Operator);
    let mute = s.mutes.create(&operator, create_mute(&s)).await.unwrap();
    assert_eq!(mute.created_by(), Some(operator.user()));
    // An end moved into the past is refused, checked with the stored start.
    let past = s
        .clock
        .now()
        .checked_sub(SignedDuration::from_hours(1))
        .unwrap();
    match s
        .mutes
        .update(
            &operator,
            mute.id(),
            UpdateMute {
                version: 1,
                selector: None,
                starts_at: None,
                ends_at: Some(past),
                reason: None,
            },
        )
        .await
    {
        Err(AppError::Validation(errors)) => assert_eq!(errors.as_slice()[0].field, "ends_at"),
        other => panic!("{other:?}"),
    }
    let mut ended = create_mute(&s);
    ended.ends_at = past;
    assert!(matches!(
        s.mutes.create(&operator, ended).await,
        Err(AppError::Validation(_))
    ));
}

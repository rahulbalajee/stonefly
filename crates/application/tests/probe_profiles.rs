//! Tenant-owned probe profiles through the service, against in-memory fakes: permissions
//! checked first, tenant scoping, names, versions, the built-ins left alone, deletes refused
//! while an endpoint uses the profile, and an audit entry for every write that says which
//! severities changed.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use stonefly_application::AppError;
use stonefly_application::monitoring::{
    ChannelService, CreateChannel, CreateProbeProfile, EndpointService, EndpointSpec,
    ProbeProfileService, UpdateEndpoint, UpdateProbeProfile,
};
use stonefly_application::ports::PageRequest;
use stonefly_domain::identity::{Actor, Forbidden, Permission, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    ChannelName, EndpointChanges, EndpointName, EndpointSource, Labels, NamedProbeProfile,
    PlaybackUrl, ProbeProfileDescription, ProbeProfileId, ProbeProfileName, StreamFormat,
};
use stonefly_domain::probe::{CheckKind, CheckSeverities, ProfileKind, Severity};
use stonefly_testkit::{FixedClock, InMemoryMonitoringStore, SequentialIds};
use uuid::Uuid;

struct Harness {
    store: Arc<InMemoryMonitoringStore>,
    profiles: ProbeProfileService,
    channels: ChannelService,
    endpoints: EndpointService,
}

fn harness() -> Harness {
    let store = Arc::new(InMemoryMonitoringStore::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    Harness {
        profiles: ProbeProfileService::new(store.clone(), clock.clone(), ids.clone()),
        channels: ChannelService::new(store.clone(), clock.clone(), ids.clone()),
        endpoints: EndpointService::new(store.clone(), clock, ids),
        store,
    }
}

fn actor_in(tenant: u128, role: Role) -> Actor {
    Actor::new(
        TenantId::from_uuid(Uuid::from_u128(tenant)),
        UserId::from_uuid(Uuid::from_u128(tenant + 1)),
        role,
    )
}

fn operator() -> Actor {
    actor_in(1000, Role::Operator)
}

fn viewer() -> Actor {
    actor_in(1000, Role::Viewer)
}

fn stranger() -> Actor {
    actor_in(2000, Role::Admin)
}

/// The whole list in one page: the API's largest.
fn every() -> PageRequest {
    PageRequest {
        after: None,
        limit: 200,
    }
}

fn severities(entries: &[(CheckKind, Severity)]) -> CheckSeverities {
    CheckSeverities::new(entries.iter().copied().collect::<BTreeMap<_, _>>())
}

fn create(name: &str, overrides: &[(CheckKind, Severity)]) -> CreateProbeProfile {
    CreateProbeProfile {
        name: ProbeProfileName::parse(name).unwrap(),
        description: ProbeProfileDescription::parse("Judged by the clock").unwrap(),
        kind: ProfileKind::Standard,
        check_severities: severities(overrides),
    }
}

fn update(version: i64) -> UpdateProbeProfile {
    UpdateProbeProfile {
        version,
        name: None,
        description: None,
        check_severities: None,
    }
}

fn assert_forbidden<T: std::fmt::Debug>(result: Result<T, AppError>) {
    match result {
        Err(AppError::Forbidden(Forbidden(p))) => assert_eq!(p, Permission::ProbeProfilesWrite),
        other => panic!("expected forbidden probe_profiles:write, got {other:?}"),
    }
}

fn assert_conflict<T: std::fmt::Debug>(result: Result<T, AppError>, says: &str) {
    match result {
        Err(AppError::Conflict(message)) => assert!(message.contains(says), "{message}"),
        other => panic!("expected a conflict saying {says:?}, got {other:?}"),
    }
}

fn assert_not_found<T: std::fmt::Debug>(result: Result<T, AppError>) {
    match result {
        Err(AppError::NotFound { entity }) => assert_eq!(entity, "probe profile"),
        other => panic!("expected not found, got {other:?}"),
    }
}

/// A channel with one endpoint on `probe_profile`, in the operator's tenant.
async fn endpoint_on(h: &Harness, probe_profile: ProbeProfileId) -> Result<(), AppError> {
    h.channels
        .create(
            &operator(),
            CreateChannel {
                name: ChannelName::parse(&format!("Sports {probe_profile}")).unwrap(),
                labels: Labels::default(),
                endpoints: vec![EndpointSpec {
                    name: EndpointName::parse("primary").unwrap(),
                    labels: Labels::default(),
                    format: StreamFormat::Hls,
                    source: EndpointSource::Static {
                        url: PlaybackUrl::parse("https://cdn.example.com/a.m3u8").unwrap(),
                    },
                    auth_profile_id: None,
                    probe_profile_id: Some(probe_profile),
                    enabled: true,
                }],
            },
        )
        .await
        .map(|_| ())
}

#[tokio::test]
async fn a_viewer_reads_profiles_but_cannot_write_one() {
    let h = harness();
    let mine = h
        .profiles
        .create(&operator(), create("Wall clock", &[]))
        .await
        .unwrap();

    assert_forbidden(h.profiles.create(&viewer(), create("Other", &[])).await);
    assert_forbidden(h.profiles.update(&viewer(), mine.id(), update(1)).await);
    assert_forbidden(h.profiles.delete(&viewer(), mine.id(), 1).await);
    // Refused before anything is looked up: a built-in or an id that exists nowhere alike.
    assert_forbidden(
        h.profiles
            .delete(&viewer(), ProbeProfileId::from_uuid(Uuid::from_u128(77)), 1)
            .await,
    );
    let listed = h.profiles.list(&viewer(), every()).await.unwrap();
    assert_eq!(listed.items.len(), 4);
    assert_eq!(h.profiles.get(&viewer(), mine.id()).await.unwrap(), mine);
    assert_eq!(h.store.audit_entries().len(), 1);
}

#[tokio::test]
async fn the_list_is_read_a_page_at_a_time_the_built_ins_first() {
    let h = harness();
    // Sequential ids (1, 2, 3) sort below the built-ins' fixed ones, yet come after them.
    for name in ["Early", "Night", "Late"] {
        h.profiles
            .create(&operator(), create(name, &[]))
            .await
            .unwrap();
    }

    let mut pages = Vec::new();
    let mut request = PageRequest {
        after: None,
        limit: 2,
    };
    loop {
        let page = h.profiles.list(&viewer(), request).await.unwrap();
        pages.push(
            page.items
                .iter()
                .map(|p| p.name().as_str().to_owned())
                .collect::<Vec<_>>(),
        );
        let Some(next) = page.next_after else { break };
        assert!(pages.len() < 10, "the walk repeats itself: {pages:?}");
        request.after = Some(next);
    }

    assert_eq!(
        pages,
        [
            vec!["light", "standard"],
            vec!["full", "Early"],
            vec!["Night", "Late"]
        ]
    );
    let theirs = h
        .profiles
        .list(
            &stranger(),
            PageRequest {
                after: None,
                limit: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(theirs.items, NamedProbeProfile::builtins());
    assert_eq!(theirs.next_after, None);
}

#[tokio::test]
async fn a_created_profile_keeps_overrides_only_and_is_audited() {
    let h = harness();

    let profile = h
        .profiles
        .create(
            &operator(),
            create(
                "Wall clock",
                &[
                    (CheckKind::TimestampsAhead, Severity::Degraded),
                    (CheckKind::StreamEnded, Severity::Down),
                ],
            ),
        )
        .await
        .unwrap();

    assert_eq!(
        profile.check_severities(),
        &severities(&[(CheckKind::TimestampsAhead, Severity::Degraded)])
    );
    assert_eq!(profile.tenant_id(), Some(operator().tenant()));
    assert_eq!(profile.version(), 1);
    // The built-ins first, then the tenant's own; another tenant sees the built-ins only.
    let listed: Vec<_> = h
        .profiles
        .list(&operator(), every())
        .await
        .unwrap()
        .items
        .iter()
        .map(|p| p.name().as_str().to_owned())
        .collect();
    assert_eq!(listed, ["light", "standard", "full", "Wall clock"]);
    assert_eq!(
        h.profiles.list(&stranger(), every()).await.unwrap().items,
        NamedProbeProfile::builtins()
    );
    let audit = h.store.audit_entries();
    let entry = audit.last().unwrap();
    assert_eq!(entry.action, "probe_profile.created");
    assert_eq!(entry.target_kind, "probe_profile");
    assert_eq!(entry.target_id, Some(profile.id().as_uuid()));
    assert_eq!(entry.tenant_id, operator().tenant());
    assert_eq!(
        entry.details,
        json!({
            "name": "Wall clock",
            "description": "Judged by the clock",
            "kind": "standard",
            "check_severities": { "timestamps_ahead": "degraded" },
        })
    );
}

#[tokio::test]
async fn names_are_unique_among_the_tenants_profiles_and_the_built_ins() {
    let h = harness();
    h.profiles
        .create(&operator(), create("Wall clock", &[]))
        .await
        .unwrap();

    assert_conflict(
        h.profiles
            .create(&operator(), create("WALL CLOCK", &[]))
            .await,
        "a probe profile named",
    );
    // A built-in's name would make two entries of one list alike.
    assert_conflict(
        h.profiles
            .create(&operator(), create("Standard", &[]))
            .await,
        "a probe profile named",
    );
    // Another tenant may use it.
    h.profiles
        .create(&stranger(), create("Wall clock", &[]))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_update_changes_judgement_and_audits_which_severities_changed() {
    let h = harness();
    let profile = h
        .profiles
        .create(
            &operator(),
            create(
                "Wall clock",
                &[(CheckKind::TimestampsAhead, Severity::Degraded)],
            ),
        )
        .await
        .unwrap();

    // Demoting a check that makes a stream down is allowed, and the audit says so.
    let demoted = h
        .profiles
        .update(
            &operator(),
            profile.id(),
            UpdateProbeProfile {
                check_severities: Some(severities(&[
                    (CheckKind::ManifestUnreachable, Severity::Advisory),
                    (CheckKind::TimestampsAhead, Severity::Degraded),
                ])),
                name: Some(ProbeProfileName::parse("Lenient").unwrap()),
                ..update(1)
            },
        )
        .await
        .unwrap();

    assert_eq!(demoted.version(), 2);
    assert_eq!(demoted.kind(), ProfileKind::Standard);
    assert_eq!(
        demoted
            .check_severities()
            .of(CheckKind::ManifestUnreachable),
        Severity::Advisory
    );
    assert_eq!(
        h.profiles.get(&operator(), profile.id()).await.unwrap(),
        demoted
    );
    let audit = h.store.audit_entries();
    let entry = audit.last().unwrap();
    assert_eq!(entry.action, "probe_profile.updated");
    assert_eq!(entry.target_id, Some(profile.id().as_uuid()));
    assert_eq!(
        entry.details["severities_changed"],
        json!([{ "kind": "manifest_unreachable", "before": "down", "after": "advisory" }])
    );
    assert_eq!(entry.details["before"]["name"], "Wall clock");
    assert_eq!(entry.details["after"]["name"], "Lenient");
    assert_eq!(
        entry.details["after"]["check_severities"],
        json!({ "manifest_unreachable": "advisory", "timestamps_ahead": "degraded" })
    );

    // A stale version is refused with the current one.
    match h
        .profiles
        .update(
            &operator(),
            profile.id(),
            UpdateProbeProfile {
                name: Some(ProbeProfileName::parse("Again").unwrap()),
                ..update(1)
            },
        )
        .await
    {
        Err(AppError::VersionConflict { entity, current }) => {
            assert_eq!((entity, current), ("probe profile", 2));
        }
        other => panic!("expected a version conflict, got {other:?}"),
    }
    // A stale version is refused even when the update would change nothing.
    match h
        .profiles
        .update(&operator(), profile.id(), update(1))
        .await
    {
        Err(AppError::VersionConflict { current, .. }) => assert_eq!(current, 2),
        other => panic!("expected a version conflict, got {other:?}"),
    }
    // Restating what is stored changes nothing and writes nothing.
    let entries = h.store.audit_entries().len();
    let same = h
        .profiles
        .update(
            &operator(),
            profile.id(),
            UpdateProbeProfile {
                check_severities: Some(severities(&[
                    (CheckKind::ManifestUnreachable, Severity::Advisory),
                    (CheckKind::TimestampsAhead, Severity::Degraded),
                    (CheckKind::StreamEnded, Severity::Down),
                ])),
                ..update(2)
            },
        )
        .await
        .unwrap();
    assert_eq!(same, demoted);
    assert_eq!(h.store.audit_entries().len(), entries);
    // A name another profile has is taken.
    h.profiles
        .create(&operator(), create("Other", &[]))
        .await
        .unwrap();
    assert_conflict(
        h.profiles
            .update(
                &operator(),
                profile.id(),
                UpdateProbeProfile {
                    name: Some(ProbeProfileName::parse("other").unwrap()),
                    ..update(2)
                },
            )
            .await,
        "a probe profile named",
    );
}

#[tokio::test]
async fn the_built_ins_are_never_changed_or_deleted() {
    let h = harness();

    for id in [
        ProbeProfileId::LIGHT,
        ProbeProfileId::STANDARD,
        ProbeProfileId::FULL,
    ] {
        assert_conflict(
            h.profiles
                .update(
                    &operator(),
                    id,
                    UpdateProbeProfile {
                        check_severities: Some(severities(&[(
                            CheckKind::TimestampsAhead,
                            Severity::Degraded,
                        )])),
                        ..update(1)
                    },
                )
                .await,
            "built-in",
        );
        assert_conflict(h.profiles.delete(&operator(), id, 1).await, "built-in");
    }
    assert!(h.store.audit_entries().is_empty());
    assert_eq!(
        h.profiles.list(&operator(), every()).await.unwrap().items,
        NamedProbeProfile::builtins()
    );
}

#[tokio::test]
async fn another_tenants_profile_can_be_neither_read_nor_written() {
    let h = harness();
    let theirs = h
        .profiles
        .create(&stranger(), create("Theirs", &[]))
        .await
        .unwrap();

    assert_not_found(h.profiles.get(&operator(), theirs.id()).await);
    assert_not_found(
        h.profiles
            .update(
                &operator(),
                theirs.id(),
                UpdateProbeProfile {
                    name: Some(ProbeProfileName::parse("Mine now").unwrap()),
                    ..update(1)
                },
            )
            .await,
    );
    assert_not_found(h.profiles.delete(&operator(), theirs.id(), 1).await);
    // Nor used by an endpoint of this tenant.
    match endpoint_on(&h, theirs.id()).await {
        Err(AppError::Validation(errors)) => {
            assert_eq!(errors.as_slice()[0].field, "endpoints.probe_profile_id");
        }
        other => panic!("expected the reference refused, got {other:?}"),
    }
    assert_eq!(
        h.profiles.get(&stranger(), theirs.id()).await.unwrap(),
        theirs
    );
}

#[tokio::test]
async fn a_profile_in_use_is_not_deleted_and_a_deleted_one_is_gone() {
    let h = harness();
    let profile = h
        .profiles
        .create(&operator(), create("Wall clock", &[]))
        .await
        .unwrap();
    endpoint_on(&h, profile.id()).await.unwrap();

    assert_conflict(
        h.profiles.delete(&operator(), profile.id(), 1).await,
        "used by 1 endpoint",
    );
    match h.profiles.delete(&operator(), profile.id(), 7).await {
        Err(AppError::VersionConflict { current, .. }) => assert_eq!(current, 1),
        other => panic!("expected a version conflict, got {other:?}"),
    }

    // Moved to a built-in, the profile can go.
    let endpoint = h
        .endpoints
        .list(
            &operator(),
            &Default::default(),
            PageRequest {
                after: None,
                limit: 10,
            },
        )
        .await
        .unwrap()
        .items
        .remove(0);
    h.endpoints
        .update(
            &operator(),
            endpoint.id(),
            UpdateEndpoint {
                version: endpoint.version(),
                changes: EndpointChanges {
                    probe_profile_id: Some(ProbeProfileId::STANDARD),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap();
    h.profiles
        .delete(&operator(), profile.id(), 1)
        .await
        .unwrap();

    assert_not_found(h.profiles.get(&operator(), profile.id()).await);
    assert_eq!(
        h.profiles
            .list(&operator(), every())
            .await
            .unwrap()
            .items
            .len(),
        3
    );
    let audit = h.store.audit_entries();
    let entry = audit.last().unwrap();
    assert_eq!(entry.action, "probe_profile.deleted");
    assert_eq!(entry.details["name"], "Wall clock");
    // A deleted profile can be used no more, and its name is free again.
    assert!(endpoint_on(&h, profile.id()).await.is_err());
    h.profiles
        .create(&operator(), create("Wall clock", &[]))
        .await
        .unwrap();
}

/// A move between probe profiles of one kind changes how the endpoint is judged and nothing
/// the agent fetches, so its probing goes on, in every direction. A move to another kind
/// starts it afresh, and so does a new URL in the same update as a move of one kind.
#[tokio::test]
async fn only_a_move_to_another_kind_of_profile_restarts_the_probing() {
    let h = harness();
    let wall = h
        .profiles
        .create(
            &operator(),
            create(
                "Wall clock",
                &[(CheckKind::TimestampsAhead, Severity::Degraded)],
            ),
        )
        .await
        .unwrap();
    let cadence = h
        .profiles
        .create(
            &operator(),
            create(
                "Cadence",
                &[(CheckKind::CadenceIrregular, Severity::Degraded)],
            ),
        )
        .await
        .unwrap();
    let premium = h
        .profiles
        .create(
            &operator(),
            CreateProbeProfile {
                kind: ProfileKind::Full,
                ..create("Premium", &[])
            },
        )
        .await
        .unwrap();
    endpoint_on(&h, ProbeProfileId::STANDARD).await.unwrap();
    let endpoint = h
        .endpoints
        .list(
            &operator(),
            &Default::default(),
            PageRequest {
                after: None,
                limit: 10,
            },
        )
        .await
        .unwrap()
        .items
        .remove(0);
    let mut version = endpoint.version();
    let mut update = async |changes: EndpointChanges| {
        let updated = h
            .endpoints
            .update(
                &operator(),
                endpoint.id(),
                UpdateEndpoint { version, changes },
            )
            .await
            .unwrap();
        version = updated.endpoint.version();
        h.store.restarted().len()
    };
    let to = |profile: ProbeProfileId| EndpointChanges {
        probe_profile_id: Some(profile),
        ..EndpointChanges::default()
    };

    // Built-in to profile, profile to profile, profile to built-in: all Standard.
    for profile in [wall.id(), cadence.id(), ProbeProfileId::STANDARD] {
        assert_eq!(update(to(profile)).await, 0, "{profile}");
    }
    // Standard to Full, then the Full built-in: one restart, for the first.
    assert_eq!(update(to(premium.id())).await, 1);
    assert_eq!(update(to(ProbeProfileId::FULL)).await, 1);
    // Back to a profile of the Full kind, with a new URL.
    let moved_and_new_url = EndpointChanges {
        source: Some(EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/b.m3u8").unwrap(),
        }),
        ..to(premium.id())
    };
    assert_eq!(update(moved_and_new_url).await, 2);
    assert_eq!(h.store.restarted(), [endpoint.id(), endpoint.id()]);
}

#[test]
fn a_viewer_lists_every_check_kind_in_the_order_reasons_are_chosen() {
    let h = harness();

    let kinds = h.profiles.check_kinds(&viewer()).unwrap();

    assert_eq!(kinds, CheckKind::ALL);
    assert!(format!("{:?}", h.profiles).starts_with("ProbeProfileService"));
}

//! Monitoring configuration services against in-memory fakes: permissions, versions, names,
//! references, audit entries and secret handling.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;

use jiff::SignedDuration;
use secrecy::{ExposeSecret, SecretString};
use stonefly_application::AppError;
use stonefly_application::audit::AuditEntry;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, CreateAuthProfile, CreateChannel, EndpointService,
    EndpointSpec, EndpointUrlService, ProbeProfileService, ProbeSecrets, UpdateAuthProfile,
    UpdateChannel, UpdateEndpoint,
};
use stonefly_application::ports::{
    AuthProfileRepository, CipherError, EndpointFilter, Page, PageRequest, RepoError, SealedSecret,
    SecretContext, StoredSecret, UrlRedaction, WriteOutcome,
};
use stonefly_domain::identity::{Actor, Forbidden, Permission, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileId, AuthProfileName, ChannelChanges, ChannelId,
    ChannelName, Credential, CredentialSummary, EndpointChanges, EndpointId, EndpointName,
    EndpointSource, LabelSelector, Labels, PlaybackUrl, ProbeProfileId, StaticCredential,
    StreamFormat,
};
use stonefly_testkit::{FakeCipher, FixedClock, InMemoryMonitoringStore, SequentialIds};
use uuid::Uuid;

struct Harness {
    store: Arc<InMemoryMonitoringStore>,
    cipher: Arc<FakeCipher>,
    clock: Arc<FixedClock>,
    channels: ChannelService,
    endpoints: EndpointService,
    auth: AuthProfileService,
    probes: ProbeProfileService,
    secrets: ProbeSecrets,
}

fn harness() -> Harness {
    let store = Arc::new(InMemoryMonitoringStore::default());
    let cipher = Arc::new(FakeCipher::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    Harness {
        channels: ChannelService::new(store.clone(), clock.clone(), ids.clone()),
        endpoints: EndpointService::new(store.clone(), clock.clone(), ids.clone()),
        auth: AuthProfileService::new(store.clone(), cipher.clone(), clock.clone(), ids),
        probes: ProbeProfileService::new(store.clone()),
        secrets: ProbeSecrets::new(store.clone(), cipher.clone()),
        store,
        cipher,
        clock,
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

fn labels(raw: &[(&str, &str)]) -> Labels {
    Labels::parse(raw.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))).unwrap()
}

fn spec(name: &str, url: &str) -> EndpointSpec {
    EndpointSpec {
        name: EndpointName::parse(name).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse(url).unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: None,
        enabled: true,
    }
}

fn create_channel(name: &str, endpoints: Vec<EndpointSpec>) -> CreateChannel {
    CreateChannel {
        name: ChannelName::parse(name).unwrap(),
        labels: labels(&[("customer", "Example Sports"), ("tier", "premium")]),
        schedule_id: None,
        endpoints,
    }
}

const SECRET_VALUE: &str = "header-secret-value";

fn credential(header_value: &str) -> Credential {
    Credential::Static(
        StaticCredential::new(
            vec![("X-Token".to_owned(), SecretString::from(header_value))],
            Vec::new(),
            Vec::new(),
            Some(SecretString::from("bearer.secret.value")),
        )
        .unwrap(),
    )
}

fn allowed(hosts: &[&str]) -> AllowedHosts {
    AllowedHosts::parse(hosts).unwrap()
}

fn first_page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

fn assert_forbidden<T: std::fmt::Debug>(result: Result<T, AppError>, permission: Permission) {
    match result {
        Err(AppError::Forbidden(Forbidden(p))) => assert_eq!(p, permission),
        other => panic!("expected forbidden {permission}, got {other:?}"),
    }
}

// --- permissions ------------------------------------------------------------------------------

#[tokio::test]
async fn a_viewer_reads_configuration_but_cannot_change_it() {
    let h = harness();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec("primary", "https://cdn.example.com/a.m3u8")],
            ),
        )
        .await
        .unwrap();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let endpoint_id = h
        .endpoints
        .list(&viewer(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items[0]
        .id();

    h.channels.get(&viewer(), channel.id()).await.unwrap();
    h.auth.get(&viewer(), profile.id()).await.unwrap();
    h.probes.list(&viewer()).await.unwrap();

    assert_forbidden(
        h.channels
            .create(&viewer(), create_channel("Sports 2", Vec::new()))
            .await,
        Permission::ChannelsWrite,
    );
    assert_forbidden(
        h.channels.delete(&viewer(), channel.id(), 1).await,
        Permission::ChannelsWrite,
    );
    assert_forbidden(
        h.endpoints
            .create(
                &viewer(),
                channel.id(),
                spec("backup", "https://cdn-b.example.com/a.m3u8"),
            )
            .await,
        Permission::ChannelsWrite,
    );
    assert_forbidden(
        h.endpoints
            .update(
                &viewer(),
                endpoint_id,
                UpdateEndpoint {
                    version: 1,
                    changes: EndpointChanges {
                        enabled: Some(false),
                        ..EndpointChanges::default()
                    },
                },
            )
            .await,
        Permission::ChannelsWrite,
    );
    assert_forbidden(
        h.auth
            .create(
                &viewer(),
                CreateAuthProfile {
                    name: AuthProfileName::parse("Other").unwrap(),
                    allowed_hosts: allowed(&["cdn.example.com"]),
                    credential: credential(SECRET_VALUE),
                },
            )
            .await,
        Permission::AuthProfilesWrite,
    );
    assert_forbidden(
        h.auth.delete(&viewer(), profile.id(), 1).await,
        Permission::AuthProfilesWrite,
    );
}

#[tokio::test]
async fn another_tenant_sees_nothing() {
    let h = harness();
    let channel = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let stranger = actor_in(5000, Role::Admin);

    let err = h.channels.get(&stranger, channel.id()).await.unwrap_err();
    assert!(
        matches!(err, AppError::NotFound { entity: "channel" }),
        "{err:?}"
    );
    let page = h
        .channels
        .list(&stranger, &LabelSelector::default(), first_page())
        .await
        .unwrap();
    assert!(page.items.is_empty());
}

#[tokio::test]
async fn another_tenant_can_neither_change_nor_delete_anything() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec("primary", "https://cdn.example.com/a.m3u8")],
            ),
        )
        .await
        .unwrap();
    let endpoint = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items
        .remove(0);
    let stranger = actor_in(5000, Role::Admin);
    let audit_before = h.store.audit_entries().len();
    let not_found = |result: Result<(), AppError>, entity: &str| match result {
        Err(AppError::NotFound { entity: e }) => assert_eq!(e, entity),
        other => panic!("{entity}: expected not found, got {other:?}"),
    };

    not_found(
        h.channels
            .update(
                &stranger,
                channel.id(),
                UpdateChannel {
                    version: 1,
                    changes: ChannelChanges {
                        name: Some(ChannelName::parse("Taken over").unwrap()),
                        labels: None,
                        schedule_id: None,
                    },
                },
            )
            .await
            .map(drop),
        "channel",
    );
    not_found(
        h.channels.delete(&stranger, channel.id(), 1).await,
        "channel",
    );
    not_found(
        h.endpoints
            .update(
                &stranger,
                endpoint.id(),
                UpdateEndpoint {
                    version: 1,
                    changes: EndpointChanges {
                        enabled: Some(false),
                        ..EndpointChanges::default()
                    },
                },
            )
            .await
            .map(drop),
        "endpoint",
    );
    not_found(
        h.endpoints.delete(&stranger, endpoint.id(), 1).await,
        "endpoint",
    );
    not_found(
        h.auth
            .update(
                &stranger,
                profile.id(),
                UpdateAuthProfile {
                    version: 1,
                    name: Some(AuthProfileName::parse("Taken over").unwrap()),
                    allowed_hosts: None,
                    credential: None,
                },
            )
            .await
            .map(drop),
        "auth profile",
    );
    not_found(
        h.auth.delete(&stranger, profile.id(), 1).await,
        "auth profile",
    );

    assert_eq!(h.store.audit_entries().len(), audit_before);
    assert_eq!(
        h.channels.get(&operator(), channel.id()).await.unwrap(),
        channel
    );
    assert_eq!(
        h.endpoints.get(&operator(), endpoint.id()).await.unwrap(),
        endpoint
    );
    assert_eq!(
        h.auth.get(&operator(), profile.id()).await.unwrap(),
        profile
    );
}

// --- channels ---------------------------------------------------------------------------------

#[tokio::test]
async fn creating_a_channel_stores_it_with_its_endpoints_and_an_audit_entry_each() {
    let h = harness();

    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![
                    spec("primary", "https://cdn.example.com/a.m3u8"),
                    spec("backup", "https://cdn-b.example.com/a.m3u8"),
                ],
            ),
        )
        .await
        .unwrap();

    assert_eq!(channel.version(), 1);
    let endpoints = h
        .endpoints
        .list(
            &operator(),
            &EndpointFilter {
                channel: Some(channel.id()),
                auth_profile: None,
                labels: LabelSelector::default(),
            },
            first_page(),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(endpoints.len(), 2);
    assert!(endpoints.iter().all(|e| e.channel_id() == channel.id()));
    assert!(
        endpoints
            .iter()
            .all(|e| e.probe_profile_id() == ProbeProfileId::STANDARD),
        "the standard profile is the default"
    );
    let audit = h.store.audit_entries();
    let actions: Vec<_> = audit.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        ["channel.created", "endpoint.created", "endpoint.created"]
    );
    assert_eq!(audit[0].details["labels"]["tier"], "premium");
    assert_eq!(audit[1].details["source"]["host"], "cdn.example.com");
    let audit_text = serde_json::to_string(&audit[1].details).unwrap();
    assert!(
        !audit_text.contains("a.m3u8"),
        "the URL path stays out of the audit: {audit_text}"
    );
}

#[tokio::test]
async fn inline_endpoints_with_the_same_name_are_refused_before_anything_is_written() {
    let h = harness();

    let err = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![
                    spec("primary", "https://cdn.example.com/a.m3u8"),
                    spec("PRIMARY", "https://cdn-b.example.com/a.m3u8"),
                ],
            ),
        )
        .await
        .unwrap_err();

    let AppError::Validation(errors) = err else {
        panic!("{err:?}")
    };
    assert_eq!(errors.as_slice()[0].field, "endpoints.name");
    assert!(h.store.audit_entries().is_empty());
}

#[tokio::test]
async fn a_channel_name_is_unique_in_its_tenant_ignoring_case() {
    let h = harness();
    h.channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();

    let err = h
        .channels
        .create(&operator(), create_channel("SPORTS 1", Vec::new()))
        .await
        .unwrap_err();

    assert!(
        matches!(&err, AppError::Conflict(what) if what.contains("SPORTS 1")),
        "{err:?}"
    );
    h.channels
        .create(
            &actor_in(5000, Role::Operator),
            create_channel("Sports 1", Vec::new()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn updating_with_a_stale_version_is_a_version_conflict() {
    let h = harness();
    let channel = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let rename = |version, name: &str| UpdateChannel {
        version,
        changes: ChannelChanges {
            name: Some(ChannelName::parse(name).unwrap()),
            labels: None,
            schedule_id: None,
        },
    };
    h.clock.advance(SignedDuration::from_secs(5));
    let updated = h
        .channels
        .update(&operator(), channel.id(), rename(1, "Sports One"))
        .await
        .unwrap();
    assert_eq!(updated.version(), 2);
    assert_eq!(updated.updated_at(), h.clock_now());

    let err = h
        .channels
        .update(&operator(), channel.id(), rename(1, "Sports Uno"))
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            AppError::VersionConflict {
                entity: "channel",
                current: 2
            }
        ),
        "{err:?}"
    );
    let audit = h.store.audit_entries();
    let last = audit.last().unwrap();
    assert_eq!(last.action, "channel.updated");
    assert_eq!(last.details["before"]["name"], "Sports 1");
    assert_eq!(last.details["after"]["name"], "Sports One");
}

#[tokio::test]
async fn an_update_that_changes_nothing_writes_nothing() {
    let h = harness();
    let channel = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let audit_before = h.store.audit_entries().len();

    let same = h
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateChannel {
                version: 1,
                changes: ChannelChanges {
                    name: Some(ChannelName::parse("Sports 1").unwrap()),
                    labels: Some(channel.labels().clone()),
                    schedule_id: None,
                },
            },
        )
        .await
        .unwrap();

    assert_eq!(same, channel);
    assert_eq!(h.store.audit_entries().len(), audit_before);
}

#[tokio::test]
async fn deleting_a_channel_deletes_its_endpoints_and_frees_its_name() {
    let h = harness();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec("primary", "https://cdn.example.com/a.m3u8")],
            ),
        )
        .await
        .unwrap();

    let err = h
        .channels
        .delete(&operator(), channel.id(), 7)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::VersionConflict { current: 1, .. }),
        "{err:?}"
    );

    h.channels
        .delete(&operator(), channel.id(), 1)
        .await
        .unwrap();

    let err = h.channels.get(&operator(), channel.id()).await.unwrap_err();
    assert!(matches!(err, AppError::NotFound { .. }), "{err:?}");
    let endpoints = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap();
    assert!(endpoints.items.is_empty());
    assert!(
        h.store
            .audit_entries()
            .iter()
            .any(|e| e.action == "channel.deleted")
    );
    h.channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let err = h
        .channels
        .delete(&operator(), channel.id(), 2)
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::NotFound { .. }), "{err:?}");
}

#[tokio::test]
async fn deleting_a_channel_audits_each_endpoint_it_takes_with_it() {
    let h = harness();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![
                    spec("primary", "https://cdn.example.com/a.m3u8"),
                    spec("backup", "https://cdn-b.example.com/a.m3u8"),
                    spec("retired", "https://cdn-c.example.com/a.m3u8"),
                ],
            ),
        )
        .await
        .unwrap();
    let mut live = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items;
    let retired = live.pop().unwrap();
    h.endpoints
        .delete(&operator(), retired.id(), 1)
        .await
        .unwrap();
    let before = h.store.audit_entries().len();

    h.channels
        .delete(&operator(), channel.id(), 1)
        .await
        .unwrap();

    let written = h.store.audit_entries().split_off(before);
    let actions: Vec<_> = written.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        ["channel.deleted", "endpoint.deleted", "endpoint.deleted"]
    );
    let mut targets: Vec<_> = written[1..].iter().map(|e| e.target_id).collect();
    targets.sort();
    let mut expected: Vec<_> = live.iter().map(|e| Some(e.id().as_uuid())).collect();
    expected.sort();
    assert_eq!(targets, expected, "one entry per endpoint the delete took");
    assert!(written[1..].iter().all(|e| e.details["channel_id"]
        == serde_json::json!(channel.id().as_uuid())
        && e.actor == written[0].actor
        && e.occurred_at == written[0].occurred_at));
}

#[tokio::test]
async fn lists_filter_by_labels_and_page_by_cursor() {
    let h = harness();
    for (name, tier) in [
        ("A", "premium"),
        ("B", "basic"),
        ("C", "premium"),
        ("D", "premium"),
    ] {
        h.channels
            .create(
                &operator(),
                CreateChannel {
                    name: ChannelName::parse(name).unwrap(),
                    labels: labels(&[("tier", tier)]),
                    schedule_id: None,
                    endpoints: Vec::new(),
                },
            )
            .await
            .unwrap();
    }
    let premium = LabelSelector::parse("tier=premium").unwrap();

    let first = h
        .channels
        .list(
            &viewer(),
            &premium,
            PageRequest {
                after: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    let second = h
        .channels
        .list(
            &viewer(),
            &premium,
            PageRequest {
                after: first.next_after,
                limit: 2,
            },
        )
        .await
        .unwrap();

    let names = |page: &Page<_>| -> Vec<String> {
        page.items
            .iter()
            .map(|c: &stonefly_domain::monitoring::Channel| c.name().as_str().to_owned())
            .collect()
    };
    assert_eq!(names(&first), ["A", "C"]);
    assert!(first.next_after.is_some());
    assert_eq!(names(&second), ["D"]);
    assert_eq!(second.next_after, None);
}

// --- endpoints --------------------------------------------------------------------------------

#[tokio::test]
async fn an_endpoint_must_name_a_live_channel_and_existing_profiles() {
    let h = harness();
    let channel = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let missing_channel = ChannelId::from_uuid(Uuid::from_u128(9999));
    let with_profile = |auth: Option<AuthProfileId>, probe: Option<ProbeProfileId>| EndpointSpec {
        auth_profile_id: auth,
        probe_profile_id: probe,
        ..spec("primary", "https://cdn.example.com/a.m3u8")
    };

    let cases = [
        (missing_channel, with_profile(None, None), "channel_id"),
        (
            channel.id(),
            with_profile(Some(AuthProfileId::from_uuid(Uuid::from_u128(9998))), None),
            "auth_profile_id",
        ),
        (
            channel.id(),
            with_profile(None, Some(ProbeProfileId::from_uuid(Uuid::from_u128(9997)))),
            "probe_profile_id",
        ),
    ];
    for (channel_id, spec, field) in cases {
        let err = h
            .endpoints
            .create(&operator(), channel_id, spec)
            .await
            .unwrap_err();
        let AppError::Validation(errors) = &err else {
            panic!("{field}: {err:?}")
        };
        assert_eq!(errors.as_slice()[0].field, field);
    }

    let endpoint = h
        .endpoints
        .create(
            &operator(),
            channel.id(),
            with_profile(None, Some(ProbeProfileId::FULL)),
        )
        .await
        .unwrap();
    assert_eq!(endpoint.probe_profile_id(), ProbeProfileId::FULL);
    let err = h
        .endpoints
        .create(
            &operator(),
            channel.id(),
            spec("Primary", "https://cdn-c.example.com/a.m3u8"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::Conflict(_)), "{err:?}");
}

#[tokio::test]
async fn an_endpoint_update_is_versioned_and_audited_without_the_url_path() {
    let h = harness();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec("primary", "https://cdn.example.com/a.m3u8")],
            ),
        )
        .await
        .unwrap();
    let endpoint = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items
        .remove(0);
    let changes = || EndpointChanges {
        source: Some(EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn-b.example.com/secret-path/b.m3u8").unwrap(),
        }),
        enabled: Some(false),
        ..EndpointChanges::default()
    };

    let updated = h
        .endpoints
        .update(
            &operator(),
            endpoint.id(),
            UpdateEndpoint {
                version: 1,
                changes: changes(),
            },
        )
        .await
        .unwrap()
        .endpoint;
    let err = h
        .endpoints
        .update(
            &operator(),
            endpoint.id(),
            UpdateEndpoint {
                version: 1,
                changes: changes(),
            },
        )
        .await
        .unwrap_err();

    assert_eq!(updated.version(), 2);
    assert!(!updated.enabled());
    assert_eq!(updated.channel_id(), channel.id());
    assert!(
        matches!(
            err,
            AppError::VersionConflict {
                entity: "endpoint",
                current: 2
            }
        ),
        "{err:?}"
    );
    let last = h.store.audit_entries().pop().unwrap();
    assert_eq!(last.action, "endpoint.updated");
    assert_eq!(last.details["before"]["source"]["host"], "cdn.example.com");
    assert_eq!(last.details["after"]["source"]["host"], "cdn-b.example.com");
    assert_eq!(last.details["after"]["enabled"], false);
    assert!(!last.details.to_string().contains("secret-path"));

    h.endpoints
        .delete(&operator(), endpoint.id(), 2)
        .await
        .unwrap();
    let err = h
        .endpoints
        .get(&operator(), endpoint.id())
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::NotFound { entity: "endpoint" }),
        "{err:?}"
    );
}

/// An update that changes how the endpoint is probed (its URL or its probe profile) asks the
/// store to start its probing afresh, in the same write; one that changes only its name,
/// labels, `enabled` or auth profile does not (ADR 0015). Nothing is asked for an update that
/// changes nothing, or that is refused.
#[tokio::test]
async fn only_an_update_that_changes_how_an_endpoint_is_probed_starts_it_afresh() {
    let h = harness();
    h.channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec("primary", "https://cdn.example.com/a.m3u8")],
            ),
        )
        .await
        .unwrap();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let id = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items[0]
        .id();
    let mut version = 1;
    let mut update = async |changes: EndpointChanges| {
        let updated = h
            .endpoints
            .update(&operator(), id, UpdateEndpoint { version, changes })
            .await
            .unwrap();
        version = updated.endpoint.version();
        h.store.restarted().len()
    };

    let kept = [
        EndpointChanges {
            name: Some(EndpointName::parse("backup").unwrap()),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            labels: Some(labels(&[("cdn", "b")])),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            enabled: Some(false),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            auth_profile_id: Some(Some(profile.id())),
            ..EndpointChanges::default()
        },
        // Nothing changes.
        EndpointChanges {
            enabled: Some(false),
            ..EndpointChanges::default()
        },
    ];
    for changes in kept {
        let shown = format!("{changes:?}");
        assert_eq!(update(changes).await, 0, "{shown}");
    }
    let afresh = [
        EndpointChanges {
            source: Some(EndpointSource::Static {
                url: PlaybackUrl::parse("https://cdn.example.com/a.m3u8?token=new").unwrap(),
            }),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            probe_profile_id: Some(ProbeProfileId::FULL),
            name: Some(EndpointName::parse("primary").unwrap()),
            ..EndpointChanges::default()
        },
    ];
    for (n, changes) in (1..).zip(afresh) {
        let shown = format!("{changes:?}");
        assert_eq!(update(changes).await, n, "{shown}");
    }
    assert_eq!(h.store.restarted(), [id, id]);

    // A stale version is refused before anything is asked of the store.
    let err = h
        .endpoints
        .update(
            &operator(),
            id,
            UpdateEndpoint {
                version: 1,
                changes: EndpointChanges {
                    probe_profile_id: Some(ProbeProfileId::STANDARD),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::VersionConflict { .. }), "{err:?}");
    assert_eq!(h.store.restarted().len(), 2);
}

#[tokio::test]
async fn an_endpoint_url_change_is_audited_by_the_parts_it_changed_never_their_values() {
    // The audit keeps only the URL's host, so a token in the path or query changing would
    // leave before and after equal. Which parts changed is recorded as booleans instead.
    let h = harness();
    h.channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec(
                    "primary",
                    "https://cdn.example.com/job/old-token/a.m3u8?sig=old-sig",
                )],
            ),
        )
        .await
        .unwrap();
    let endpoint = h
        .endpoints
        .list(&operator(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items
        .remove(0);
    let replace = |version, url: &str| UpdateEndpoint {
        version,
        changes: EndpointChanges {
            source: Some(EndpointSource::Static {
                url: PlaybackUrl::parse(url).unwrap(),
            }),
            ..EndpointChanges::default()
        },
    };

    h.endpoints
        .update(
            &operator(),
            endpoint.id(),
            replace(
                1,
                "https://cdn.example.com/job/new-token/a.m3u8?sig=old-sig",
            ),
        )
        .await
        .unwrap();
    let path_only = h.store.audit_entries().pop().unwrap();
    h.endpoints
        .update(
            &operator(),
            endpoint.id(),
            replace(
                2,
                "http://cdn-b.example.com:8080/job/new-token/a.m3u8?sig=new-sig",
            ),
        )
        .await
        .unwrap();
    let the_rest = h.store.audit_entries().pop().unwrap();
    h.endpoints
        .update(
            &operator(),
            endpoint.id(),
            UpdateEndpoint {
                version: 3,
                changes: EndpointChanges {
                    enabled: Some(false),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap();
    let untouched = h.store.audit_entries().pop().unwrap();

    assert_eq!(
        path_only.details["source_changes"],
        serde_json::json!({
            "kind": false, "scheme": false, "host": false, "port": false,
            "path": true, "query": false
        })
    );
    assert_eq!(
        the_rest.details["source_changes"],
        serde_json::json!({
            "kind": false, "scheme": true, "host": true, "port": true,
            "path": false, "query": true
        })
    );
    assert_eq!(
        untouched.details["source_changes"],
        serde_json::json!({
            "kind": false, "scheme": false, "host": false, "port": false,
            "path": false, "query": false
        })
    );
    for entry in [&path_only, &the_rest, &untouched] {
        let text = entry.details.to_string();
        assert!(
            !text.contains("token") && !text.contains("sig") && !text.contains("a.m3u8"),
            "{text}"
        );
    }
}

// --- auth profiles ----------------------------------------------------------------------------

#[tokio::test]
async fn an_auth_profile_is_sealed_for_its_own_context_and_never_audited_with_values() {
    let h = harness();

    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();

    assert_eq!(
        profile.summary(),
        &CredentialSummary::Static {
            header_names: vec!["x-token".to_owned()],
            query_parameter_names: Vec::new(),
            cookie_names: Vec::new(),
            bearer_token_set: true,
        }
    );
    let sealed = h
        .store
        .sealed_credential(profile.tenant_id(), profile.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sealed.generation, 1);
    assert_eq!(sealed.sealed.key_id, h.cipher.key_id());
    assert_eq!(
        h.cipher.last_context(),
        Some(SecretContext::auth_profile(
            profile.tenant_id(),
            profile.id(),
            1
        ))
    );
    let stored = String::from_utf8_lossy(&sealed.sealed.ciphertext).into_owned();
    assert!(!stored.contains(SECRET_VALUE), "plaintext in the store");
    let audit = h.store.audit_entries();
    let text =
        serde_json::to_string(&audit.iter().map(|e| &e.details).collect::<Vec<_>>()).unwrap();
    assert!(
        !text.contains(SECRET_VALUE) && !text.contains("bearer.secret"),
        "{text}"
    );
    assert_eq!(audit[0].action, "auth_profile.created");
    assert_eq!(audit[0].details["credential"]["header_names"][0], "x-token");

    let opened = h
        .secrets
        .credential(profile.tenant_id(), profile.id())
        .await
        .unwrap()
        .unwrap();
    let Credential::Static(opened) = opened;
    let headers: Vec<_> = opened
        .headers()
        .map(|(n, v)| (n.to_owned(), v.expose_secret().to_owned()))
        .collect();
    assert_eq!(headers, [("x-token".to_owned(), SECRET_VALUE.to_owned())]);
    assert_eq!(
        opened.bearer_token().unwrap().expose_secret(),
        "bearer.secret.value"
    );
}

#[tokio::test]
async fn renaming_keeps_the_sealed_credential_and_replacing_it_reseals() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let sealed = |h: &Harness| {
        let store = h.store.clone();
        let (tenant, id) = (profile.tenant_id(), profile.id());
        async move { store.sealed_credential(tenant, id).await.unwrap().unwrap() }
    };
    let original = sealed(&h).await;

    let renamed = h
        .auth
        .update(
            &operator(),
            profile.id(),
            UpdateAuthProfile {
                version: 1,
                name: Some(AuthProfileName::parse("CDN token v2").unwrap()),
                allowed_hosts: None,
                credential: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.version(), 2);
    assert_eq!(sealed(&h).await, original);

    let rotated = h
        .auth
        .update(
            &operator(),
            profile.id(),
            UpdateAuthProfile {
                version: 2,
                name: None,
                allowed_hosts: None,
                credential: Some(credential("rotated-value")),
            },
        )
        .await
        .unwrap();
    assert_eq!(rotated.version(), 3);
    assert_ne!(sealed(&h).await, original);
    assert_eq!(sealed(&h).await.generation, 3, "sealed for the new version");
    assert_eq!(
        h.cipher.last_context(),
        Some(SecretContext::auth_profile(
            profile.tenant_id(),
            profile.id(),
            3
        ))
    );
    let last = h.store.audit_entries().pop().unwrap();
    assert_eq!(last.action, "auth_profile.updated");
    assert_eq!(last.details["credential_replaced"], true);
    assert!(!last.details.to_string().contains("rotated-value"));
}

#[tokio::test]
async fn an_auth_profile_in_use_cannot_be_deleted() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let channel = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![EndpointSpec {
                    auth_profile_id: Some(profile.id()),
                    ..spec("primary", "https://cdn.example.com/a.m3u8")
                }],
            ),
        )
        .await
        .unwrap();

    let err = h
        .auth
        .delete(&operator(), profile.id(), 1)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AppError::Conflict(what) if what.contains("1 endpoint")),
        "{err:?}"
    );

    h.channels
        .delete(&operator(), channel.id(), 1)
        .await
        .unwrap();
    h.auth.delete(&operator(), profile.id(), 1).await.unwrap();
    let sealed = h
        .store
        .sealed_credential(profile.tenant_id(), profile.id())
        .await
        .unwrap();
    assert_eq!(sealed, None, "a deleted profile keeps no ciphertext");
}

#[tokio::test]
async fn without_a_configured_cipher_an_auth_profile_is_refused_and_nothing_is_stored() {
    let h = harness();
    h.cipher.set_configured(false);

    let err = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap_err();

    assert!(
        matches!(err, AppError::Secrets(CipherError::NotConfigured)),
        "{err:?}"
    );
    assert!(h.store.audit_entries().is_empty());
}

#[tokio::test]
async fn a_ciphertext_that_will_not_open_is_an_error_not_an_empty_credential() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    h.cipher.set_configured(false);

    let err = h
        .secrets
        .credential(profile.tenant_id(), profile.id())
        .await
        .unwrap_err();

    assert!(matches!(err, AppError::Secrets(_)), "{err:?}");
    assert!(
        h.secrets
            .credential(
                profile.tenant_id(),
                AuthProfileId::from_uuid(Uuid::from_u128(9999))
            )
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_credential_sealed_under_older_rules_still_opens() {
    // Sealed when `x-forwarded-host` was still allowed, before it joined the reserved headers:
    // tightening a rule must not make stored credentials unreadable for the agents.
    use stonefly_application::ports::Cipher;
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("Old token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let old = br#"{"kind":"static","headers":[["x-forwarded-host","origin.example.com"]],
        "query_parameters":[],"cookies":[],"bearer_token":null}"#;
    let sealed = h
        .cipher
        .seal(
            old,
            &SecretContext::auth_profile(profile.tenant_id(), profile.id(), 2),
        )
        .await
        .unwrap();
    let next = profile
        .apply(
            stonefly_domain::monitoring::AuthProfileChanges {
                summary: Some(profile.summary().clone()),
                ..stonefly_domain::monitoring::AuthProfileChanges::default()
            },
            h.clock_now(),
        )
        .unwrap();
    let audit = h.store.audit_entries()[0].clone();
    AuthProfileRepository::update(&*h.store, &next, Some(&sealed), 1, &audit)
        .await
        .unwrap();

    let opened = h
        .secrets
        .credential(profile.tenant_id(), profile.id())
        .await
        .unwrap()
        .unwrap();

    let Credential::Static(opened) = opened;
    let headers: Vec<_> = opened.headers().map(|(name, _)| name.to_owned()).collect();
    assert_eq!(headers, ["x-forwarded-host"]);
}

// --- where a credential may go ---------------------------------------------------------------

fn field_error(err: &AppError) -> (String, String) {
    let AppError::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}")
    };
    let first = &errors.as_slice()[0];
    (first.field.to_string(), first.reason.clone())
}

#[tokio::test]
async fn an_endpoint_uses_a_profile_only_with_a_url_on_one_of_its_hosts() {
    // Whoever may edit endpoints must not be able to send a profile's secrets to a host of
    // their choosing, by attaching the profile or by moving the URL.
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com", "*.example.net"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let with_profile = |name: &str, url: &str| EndpointSpec {
        auth_profile_id: Some(profile.id()),
        ..spec(name, url)
    };

    let err = h
        .channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![
                    with_profile("primary", "https://cdn.example.com/a.m3u8"),
                    with_profile("backup", "https://collector.example.org/a.m3u8"),
                ],
            ),
        )
        .await
        .unwrap_err();
    let (field, reason) = field_error(&err);
    assert_eq!(field, "endpoints.source.url");
    assert!(reason.starts_with("endpoint 2:"), "{reason}");
    assert!(
        h.store.audit_entries().len() == 1,
        "nothing but the profile was written"
    );

    let channel = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap();
    let edge = h
        .endpoints
        .create(
            &operator(),
            channel.id(),
            with_profile("edge", "https://edge-1.example.net/a.m3u8"),
        )
        .await
        .unwrap();
    let err = h
        .endpoints
        .create(
            &operator(),
            channel.id(),
            with_profile("other", "https://collector.example.org/a.m3u8"),
        )
        .await
        .unwrap_err();
    assert_eq!(field_error(&err).0, "source.url");

    let moved = h
        .endpoints
        .update(
            &operator(),
            edge.id(),
            UpdateEndpoint {
                version: 1,
                changes: EndpointChanges {
                    source: Some(EndpointSource::Static {
                        url: PlaybackUrl::parse("https://collector.example.org/a.m3u8").unwrap(),
                    }),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap_err();
    assert_eq!(field_error(&moved).0, "source.url");

    let plain = h
        .endpoints
        .create(
            &operator(),
            channel.id(),
            spec("plain", "https://collector.example.org/a.m3u8"),
        )
        .await
        .unwrap();
    let attached = h
        .endpoints
        .update(
            &operator(),
            plain.id(),
            UpdateEndpoint {
                version: 1,
                changes: EndpointChanges {
                    auth_profile_id: Some(Some(profile.id())),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap_err();
    assert_eq!(field_error(&attached).0, "source.url");
    assert_eq!(
        h.endpoints
            .get(&operator(), edge.id())
            .await
            .unwrap()
            .version(),
        1,
        "a refused update changes nothing"
    );
}

#[tokio::test]
async fn a_profile_s_hosts_cannot_be_narrowed_under_an_endpoint_using_it() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com", "*.example.net"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    h.channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![EndpointSpec {
                    auth_profile_id: Some(profile.id()),
                    ..spec("edge", "https://edge-1.example.net/a.m3u8")
                }],
            ),
        )
        .await
        .unwrap();
    let set_hosts = |version, hosts: &[&str]| UpdateAuthProfile {
        version,
        name: None,
        allowed_hosts: Some(allowed(hosts)),
        credential: None,
    };

    let err = h
        .auth
        .update(
            &operator(),
            profile.id(),
            set_hosts(1, &["cdn.example.com"]),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AppError::Conflict(what) if what.contains("1 endpoint")),
        "{err:?}"
    );

    let kept = h
        .auth
        .update(
            &operator(),
            profile.id(),
            set_hosts(1, &["cdn.example.com", "edge-1.example.net"]),
        )
        .await
        .unwrap();
    assert_eq!(kept.version(), 2);
    let last = h.store.audit_entries().pop().unwrap();
    assert_eq!(last.action, "auth_profile.updated");
    assert_eq!(
        last.details["before"]["allowed_hosts"],
        serde_json::json!(["cdn.example.com", "*.example.net"])
    );
    assert_eq!(
        last.details["after"]["allowed_hosts"],
        serde_json::json!(["cdn.example.com", "edge-1.example.net"])
    );
}

// --- probe profiles and outages ---------------------------------------------------------------

#[tokio::test]
async fn the_three_built_in_probe_profiles_are_listed() {
    let h = harness();

    let profiles = h.probes.list(&viewer()).await.unwrap();

    let ids: Vec<_> = profiles.iter().map(|p| p.id()).collect();
    assert_eq!(
        ids,
        [
            ProbeProfileId::LIGHT,
            ProbeProfileId::STANDARD,
            ProbeProfileId::FULL
        ]
    );
}

#[tokio::test]
async fn a_store_outage_is_unavailable_not_internal() {
    let h = harness();
    h.store.set_available(false);

    let err = h
        .channels
        .create(&operator(), create_channel("Sports 1", Vec::new()))
        .await
        .unwrap_err();

    assert!(matches!(err, AppError::Unavailable(_)), "{err:?}");
}

impl Harness {
    fn clock_now(&self) -> jiff::Timestamp {
        use stonefly_application::ports::Clock;
        self.clock.now()
    }
}

// --- copy full URL ----------------------------------------------------------------------------

/// Redaction as the agents' in its two simplest rules, enough for the service's own tests (the
/// real rules, and the fill against every case of them, are tested in the fetcher crate): a path
/// segment starting `eyJ` and every query value become `REDACTED`.
struct TestRedaction;

impl UrlRedaction for TestRedaction {
    fn redact(&self, url: &url::Url) -> String {
        let path: Vec<&str> = url
            .path()
            .split('/')
            .map(|segment| {
                if segment.starts_with("eyJ") {
                    "REDACTED"
                } else {
                    segment
                }
            })
            .collect();
        let mut shown = format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap(),
            path.join("/")
        );
        if let Some(query) = url.query() {
            let parts: Vec<String> = query
                .split('&')
                .map(|part| match part.split_once('=') {
                    Some((name, _)) => format!("{name}=REDACTED"),
                    None => "REDACTED".to_owned(),
                })
                .collect();
            shown.push('?');
            shown.push_str(&parts.join("&"));
        }
        shown
    }
}

/// The store's auth profiles, except that every one reads as gone: a profile deleted between
/// reading its endpoint and reading it.
struct ProfilesGone(Arc<InMemoryMonitoringStore>);

#[async_trait::async_trait]
impl AuthProfileRepository for ProfilesGone {
    async fn get(
        &self,
        _tenant: TenantId,
        _id: AuthProfileId,
    ) -> Result<Option<AuthProfile>, RepoError> {
        Ok(None)
    }

    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<AuthProfile>, RepoError> {
        self.0.list(tenant, page).await
    }

    async fn insert(
        &self,
        profile: &AuthProfile,
        credential: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.0.insert(profile, credential, audit).await
    }

    async fn update(
        &self,
        profile: &AuthProfile,
        credential: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        AuthProfileRepository::update(
            self.0.as_ref(),
            profile,
            credential,
            expected_version,
            audit,
        )
        .await
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        AuthProfileRepository::delete(self.0.as_ref(), tenant, id, expected_version, at, audit)
            .await
    }

    async fn sealed_credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<StoredSecret>, RepoError> {
        self.0.sealed_credential(tenant, id).await
    }
}

/// A JWT-shaped path token, in pieces so no source line holds one.
const PATH_TOKEN: &str = concat!(
    "eyJ",
    "hbGciOiJub25lIn0",
    ".",
    "eyJ",
    "zdWIiOiJ4In0",
    ".",
    "c2ln"
);

#[tokio::test]
async fn copy_full_url_fills_no_named_query_value_when_the_profile_is_gone() {
    let h = harness();
    let profile = h
        .auth
        .create(
            &operator(),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: allowed(&["cdn.example.com"]),
                credential: credential(SECRET_VALUE),
            },
        )
        .await
        .unwrap();
    let mut with_profile = spec(
        "primary",
        &format!("https://cdn.example.com/live/{PATH_TOKEN}/master.m3u8?session=abc123"),
    );
    with_profile.auth_profile_id = Some(profile.id());
    h.channels
        .create(&operator(), create_channel("Sports 1", vec![with_profile]))
        .await
        .unwrap();
    let endpoint = h
        .endpoints
        .list(&viewer(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items[0]
        .id();
    let present =
        EndpointUrlService::new(h.store.clone(), h.store.clone(), Arc::new(TestRedaction));
    let gone = EndpointUrlService::new(
        h.store.clone(),
        Arc::new(ProfilesGone(h.store.clone())),
        Arc::new(TestRedaction),
    );
    let shown = "https://cdn.example.com/live/REDACTED/master.m3u8?session=REDACTED";

    // The profile sets only a header: the query value is the endpoint URL's.
    assert_eq!(
        present
            .full_url(&viewer(), endpoint, shown)
            .await
            .unwrap()
            .as_str(),
        format!("https://cdn.example.com/live/{PATH_TOKEN}/master.m3u8?session=abc123")
    );
    // Gone, which names it set is not known: a named query value may be the credential's.
    match gone.full_url(&viewer(), endpoint, shown).await {
        Err(AppError::Validation(errors)) => {
            let [error] = errors.as_slice() else {
                panic!("{errors:?}")
            };
            assert_eq!(error.field, "url");
            assert!(
                error
                    .reason
                    .starts_with("has query parameter 1, which the auth profile sets")
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    // A path piece is still the endpoint URL's own.
    let rendition = "https://cdn.example.com/live/REDACTED/720p/index.m3u8";
    assert_eq!(
        gone.full_url(&viewer(), endpoint, rendition)
            .await
            .unwrap()
            .as_str(),
        format!("https://cdn.example.com/live/{PATH_TOKEN}/720p/index.m3u8")
    );
    assert!(matches!(
        gone.full_url(
            &viewer(),
            EndpointId::from_uuid(Uuid::from_u128(9)),
            rendition
        )
        .await,
        Err(AppError::NotFound { entity: "endpoint" })
    ));
}

#[tokio::test]
async fn copy_full_url_of_another_tenants_endpoint_is_not_found() {
    let h = harness();
    h.channels
        .create(
            &operator(),
            create_channel(
                "Sports 1",
                vec![spec(
                    "primary",
                    &format!(
                        "https://cdn.example.com/live/{PATH_TOKEN}/master.m3u8?session=abc123"
                    ),
                )],
            ),
        )
        .await
        .unwrap();
    let endpoint = h
        .endpoints
        .list(&viewer(), &EndpointFilter::default(), first_page())
        .await
        .unwrap()
        .items[0]
        .id();
    let service =
        EndpointUrlService::new(h.store.clone(), h.store.clone(), Arc::new(TestRedaction));
    let shown = "https://cdn.example.com/live/REDACTED/master.m3u8?session=REDACTED";
    // It fills for the endpoint's own tenant, so only the tenant stops the stranger.
    assert!(service.full_url(&viewer(), endpoint, shown).await.is_ok());

    let refused = service
        .full_url(&actor_in(2000, Role::Admin), endpoint, shown)
        .await;
    let said = format!("{refused:?}");
    assert!(
        matches!(refused, Err(AppError::NotFound { entity: "endpoint" })),
        "{said}"
    );
    assert!(
        !said.contains(PATH_TOKEN) && !said.contains("abc123"),
        "{said}"
    );
}

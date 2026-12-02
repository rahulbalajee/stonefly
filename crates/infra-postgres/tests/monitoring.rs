//! Monitoring configuration repositories against a real PostgreSQL: round trips, versions,
//! names, references, soft deletes, pages, audit rows written with each change, and secrets
//! that never reach an audit row or move between profiles. Start the database first:
//! `just deps-up`.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;

use jiff::Timestamp;
use secrecy::SecretString;
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::AppError;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, CreateAuthProfile, CreateChannel, EndpointSpec,
    ProbeSecrets,
};
use stonefly_application::ports::{
    AuthProfileRepository, ChannelRepository, EndpointFilter, EndpointRepository, PageRequest,
    ProbeProfileRepository, ProbeRestart, Reference, SealedSecret, StoredSecret, TenantRepository,
    WriteOutcome,
};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileId, AuthProfileName, Channel, ChannelChanges, ChannelId,
    ChannelName, Credential, CredentialSummary, Endpoint, EndpointChanges, EndpointId,
    EndpointName, EndpointSource, LabelSelector, Labels, NamedProbeProfile, NewAuthProfile,
    NewChannel, NewEndpoint, PlaybackUrl, ProbeProfileId, StaticCredential, StoredAuthProfile,
    StreamFormat,
};
use stonefly_infra_crypto::{AesGcmCipher, LocalKey};
use stonefly_infra_postgres::{
    PgAuthProfileRepository, PgChannelRepository, PgEndpointRepository, PgProbeProfileRepository,
    PgTenantRepository,
};
use stonefly_testkit::{FixedClock, SequentialIds};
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

fn labels(raw: &[(&str, &str)]) -> Labels {
    Labels::parse(raw.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))).unwrap()
}

fn channel(n: u128, tenant_n: u128, name: &str, tier: &str) -> Channel {
    Channel::new(NewChannel {
        id: ChannelId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: ChannelName::parse(name).unwrap(),
        labels: labels(&[("tier", tier), ("customer", "Example Sports")]),
        schedule_id: None,
        now: now(),
    })
}

fn endpoint(n: u128, channel: &Channel, name: &str, auth: Option<AuthProfileId>) -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(n)),
        tenant_id: channel.tenant_id(),
        channel_id: channel.id(),
        name: EndpointName::parse(name).unwrap(),
        labels: labels(&[("cdn", "a")]),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/job/eyJ0b2tlbiI6MX0/live.m3u8")
                .unwrap(),
        },
        auth_profile_id: auth,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: now(),
    })
}

fn profile(n: u128, tenant_n: u128, name: &str) -> AuthProfile {
    AuthProfile::new(NewAuthProfile {
        id: AuthProfileId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: AuthProfileName::parse(name).unwrap(),
        allowed_hosts: allowed(&["cdn.example.com"]),
        summary: CredentialSummary::Static {
            header_names: vec!["x-token".to_owned()],
            query_parameter_names: vec!["t".to_owned()],
            cookie_names: Vec::new(),
            bearer_token_set: true,
        },
        now: now(),
    })
}

fn allowed(hosts: &[&str]) -> AllowedHosts {
    AllowedHosts::parse(hosts).unwrap()
}

fn sealed(byte: u8) -> SealedSecret {
    SealedSecret {
        key_id: "local:0011223344556677".to_owned(),
        ciphertext: vec![byte; 40],
    }
}

fn stored_secret(byte: u8, generation: i64) -> StoredSecret {
    StoredSecret {
        sealed: sealed(byte),
        generation,
    }
}

async fn audit_actions(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("select action from audit_log where action not like 'tenant.%' order by id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The audit entry for an endpoint a channel delete takes with it, numbered after the endpoint.
fn cascade_audit(endpoint: &Endpoint) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(50_000 + endpoint.id().as_uuid().as_u128()),
        tenant_id: endpoint.tenant_id(),
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action: "endpoint.deleted",
        target_kind: "endpoint",
        target_id: Some(endpoint.id().as_uuid()),
        details: json!({ "name": endpoint.name().as_str() }),
    }
}

fn first_page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_migration_seeds_exactly_the_built_in_probe_profiles(pool: PgPool) {
    seed_tenants(&pool).await;
    let repo = PgProbeProfileRepository::new(pool.clone());

    let listed = repo.list(tenant(HOME)).await.unwrap();

    assert_eq!(listed, NamedProbeProfile::builtins());
    assert_eq!(
        repo.get(tenant(OTHER), ProbeProfileId::FULL).await.unwrap(),
        Some(NamedProbeProfile::builtin(
            stonefly_domain::probe::ProfileKind::Full
        ))
    );
    assert_eq!(
        repo.get(tenant(HOME), ProbeProfileId::from_uuid(Uuid::from_u128(77)))
            .await
            .unwrap(),
        None
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_and_its_endpoints_round_trip_within_their_tenant(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let primary = endpoint(20, &sports, "primary", None);
    let backup = endpoint(21, &sports, "backup", None);

    let outcome = channels
        .insert(
            &sports,
            &[primary.clone(), backup.clone()],
            &[
                audit(100, tenant(HOME), "channel.created"),
                audit(101, tenant(HOME), "endpoint.created"),
            ],
        )
        .await
        .unwrap();

    assert_eq!(outcome, WriteOutcome::Written);
    assert_eq!(
        channels.get(tenant(HOME), sports.id()).await.unwrap(),
        Some(sports.clone())
    );
    assert_eq!(
        channels.get(tenant(OTHER), sports.id()).await.unwrap(),
        None
    );
    assert_eq!(
        endpoints.get(tenant(HOME), primary.id()).await.unwrap(),
        Some(primary.clone())
    );
    assert_eq!(
        endpoints.get(tenant(OTHER), primary.id()).await.unwrap(),
        None
    );
    let listed = endpoints
        .list(
            tenant(HOME),
            &EndpointFilter {
                channel: Some(sports.id()),
                auth_profile: None,
                labels: LabelSelector::parse("cdn=a").unwrap(),
            },
            first_page(),
        )
        .await
        .unwrap();
    assert_eq!(listed.items, [primary, backup]);
    assert_eq!(
        audit_actions(&pool).await,
        ["channel.created", "endpoint.created"]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_channel_insert_writes_nothing(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let missing = AuthProfileId::from_uuid(Uuid::from_u128(999));

    let outcome = channels
        .insert(
            &sports,
            &[endpoint(20, &sports, "primary", Some(missing))],
            &[audit(100, tenant(HOME), "channel.created")],
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        WriteOutcome::MissingReference(Reference::AuthProfile)
    );
    assert_eq!(channels.get(tenant(HOME), sports.id()).await.unwrap(), None);
    assert!(audit_actions(&pool).await.is_empty());
}

#[sqlx::test(migrations = "../../migrations")]
async fn channel_names_are_unique_among_live_channels_of_a_tenant(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let first = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&first, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();

    let same = channels
        .insert(
            &channel(11, HOME, "SPORTS 1", "basic"),
            &[],
            &[audit(101, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    let other_tenant = channels
        .insert(
            &channel(12, OTHER, "Sports 1", "basic"),
            &[],
            &[audit(102, tenant(OTHER), "c")],
        )
        .await
        .unwrap();
    assert_eq!(same, WriteOutcome::NameTaken);
    assert_eq!(other_tenant, WriteOutcome::Written);

    let renamed_onto = channel(13, HOME, "Sports 2", "basic");
    channels
        .insert(&renamed_onto, &[], &[audit(103, tenant(HOME), "c")])
        .await
        .unwrap();
    let clash = renamed_onto
        .apply(
            ChannelChanges {
                name: Some(ChannelName::parse("sports 1").unwrap()),
                labels: None,
                schedule_id: None,
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        channels
            .update(&clash, 1, &audit(104, tenant(HOME), "c"))
            .await
            .unwrap(),
        WriteOutcome::NameTaken
    );

    channels
        .delete(
            tenant(HOME),
            first.id(),
            1,
            now(),
            &audit(105, tenant(HOME), "c"),
            &cascade_audit,
        )
        .await
        .unwrap();
    let reused = channels
        .insert(
            &channel(14, HOME, "Sports 1", "basic"),
            &[],
            &[audit(106, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    assert_eq!(reused, WriteOutcome::Written);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stale_version_is_a_conflict_and_writes_nothing(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let original = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(
            &original,
            &[],
            &[audit(100, tenant(HOME), "channel.created")],
        )
        .await
        .unwrap();
    let rename = |name: &str| {
        original
            .apply(
                ChannelChanges {
                    name: Some(ChannelName::parse(name).unwrap()),
                    labels: None,
                    schedule_id: None,
                },
                now(),
            )
            .unwrap()
    };

    let first = channels
        .update(
            &rename("Sports One"),
            1,
            &audit(101, tenant(HOME), "channel.updated"),
        )
        .await
        .unwrap();
    let stale = channels
        .update(
            &rename("Sports Uno"),
            1,
            &audit(102, tenant(HOME), "channel.updated"),
        )
        .await
        .unwrap();
    let missing = channels
        .update(
            &channel(99, HOME, "Ghost", "basic"),
            1,
            &audit(103, tenant(HOME), "channel.updated"),
        )
        .await
        .unwrap();

    assert_eq!(first, WriteOutcome::Written);
    assert_eq!(stale, WriteOutcome::VersionConflict { current: 2 });
    assert_eq!(missing, WriteOutcome::NotFound);
    let stored = channels
        .get(tenant(HOME), original.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.name().as_str(), stored.version()),
        ("Sports One", 2)
    );
    assert_eq!(
        audit_actions(&pool).await,
        ["channel.created", "channel.updated"]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_channel_soft_deletes_its_endpoints(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let primary = endpoint(20, &sports, "primary", None);
    channels
        .insert(
            &sports,
            std::slice::from_ref(&primary),
            &[audit(100, tenant(HOME), "c")],
        )
        .await
        .unwrap();

    let stale = channels
        .delete(
            tenant(HOME),
            sports.id(),
            5,
            now(),
            &audit(101, tenant(HOME), "channel.deleted"),
            &cascade_audit,
        )
        .await
        .unwrap();
    let done = channels
        .delete(
            tenant(HOME),
            sports.id(),
            1,
            now(),
            &audit(102, tenant(HOME), "channel.deleted"),
            &cascade_audit,
        )
        .await
        .unwrap();
    let again = channels
        .delete(
            tenant(HOME),
            sports.id(),
            2,
            now(),
            &audit(103, tenant(HOME), "channel.deleted"),
            &cascade_audit,
        )
        .await
        .unwrap();

    assert_eq!(stale, WriteOutcome::VersionConflict { current: 1 });
    assert_eq!(done, WriteOutcome::Written);
    assert_eq!(again, WriteOutcome::NotFound);
    assert_eq!(
        endpoints.get(tenant(HOME), primary.id()).await.unwrap(),
        None
    );
    let kept: i64 =
        sqlx::query_scalar("select count(*) from endpoints where deleted_at is not null")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, 1, "the row stays for history");
    let insert_into_deleted = endpoints
        .insert(
            &endpoint(21, &sports, "late", None),
            &audit(104, tenant(HOME), "e"),
        )
        .await
        .unwrap();
    assert_eq!(
        insert_into_deleted,
        WriteOutcome::MissingReference(Reference::Channel)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_channel_audits_every_endpoint_it_takes_with_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let primary = endpoint(20, &sports, "primary", None);
    let backup = endpoint(21, &sports, "backup", None);
    let retired = endpoint(22, &sports, "retired", None);
    channels
        .insert(
            &sports,
            &[primary.clone(), backup.clone(), retired.clone()],
            &[audit(100, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    endpoints
        .delete(
            tenant(HOME),
            retired.id(),
            1,
            now(),
            Uuid::now_v7(),
            &audit(101, tenant(HOME), "endpoint.deleted"),
        )
        .await
        .unwrap();

    let outcome = channels
        .delete(
            tenant(HOME),
            sports.id(),
            1,
            now(),
            &audit(102, tenant(HOME), "channel.deleted"),
            &cascade_audit,
        )
        .await
        .unwrap();

    assert_eq!(outcome, WriteOutcome::Written);
    let cascaded: Vec<(String, Uuid, String)> = sqlx::query_as(
        "select action, target_id, details->>'name' from audit_log
          where id >= '00000000-0000-0000-0000-00000000c350' order by target_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        cascaded,
        [
            (
                "endpoint.deleted".to_owned(),
                primary.id().as_uuid(),
                "primary".to_owned()
            ),
            (
                "endpoint.deleted".to_owned(),
                backup.id().as_uuid(),
                "backup".to_owned()
            ),
        ],
        "one row per endpoint the delete took, none for the one already deleted"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn endpoint_references_must_resolve_in_the_same_tenant(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&sports, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();
    let foreign = profile(30, OTHER, "Foreign token");
    profiles
        .insert(&foreign, &sealed(1), &audit(101, tenant(OTHER), "a"))
        .await
        .unwrap();
    let unknown_probe = Endpoint::restore(stonefly_domain::monitoring::StoredEndpoint {
        probe_profile_id: ProbeProfileId::from_uuid(Uuid::from_u128(77)),
        ..stored(&endpoint(22, &sports, "probe", None))
    });

    let cases = [
        (
            endpoint(20, &channel(11, HOME, "Ghost", "x"), "a", None),
            Reference::Channel,
        ),
        (
            endpoint(21, &sports, "b", Some(foreign.id())),
            Reference::AuthProfile,
        ),
        (unknown_probe, Reference::ProbeProfile),
    ];
    for (candidate, reference) in cases {
        let outcome = endpoints
            .insert(&candidate, &audit(102, tenant(HOME), "e"))
            .await
            .unwrap();
        assert_eq!(outcome, WriteOutcome::MissingReference(reference));
    }
    let foreign_channel = endpoint(23, &channel(10, OTHER, "Sports 1", "x"), "c", None);
    assert_eq!(
        endpoints
            .insert(&foreign_channel, &audit(103, tenant(OTHER), "e"))
            .await
            .unwrap(),
        WriteOutcome::MissingReference(Reference::Channel)
    );
    assert!(audit_actions(&pool).await.iter().all(|a| a != "e"));
}

fn stored(endpoint: &Endpoint) -> stonefly_domain::monitoring::StoredEndpoint {
    stonefly_domain::monitoring::StoredEndpoint {
        id: endpoint.id(),
        tenant_id: endpoint.tenant_id(),
        channel_id: endpoint.channel_id(),
        name: endpoint.name().clone(),
        labels: endpoint.labels().clone(),
        format: endpoint.format(),
        source: endpoint.source().clone(),
        auth_profile_id: endpoint.auth_profile_id(),
        probe_profile_id: endpoint.probe_profile_id(),
        enabled: endpoint.enabled(),
        created_at: endpoint.created_at(),
        updated_at: endpoint.updated_at(),
        version: endpoint.version(),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_update_and_delete_follow_versions_and_names(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let news = channel(11, HOME, "News", "basic");
    let primary = endpoint(20, &sports, "primary", None);
    let backup = endpoint(21, &sports, "backup", None);
    channels
        .insert(
            &sports,
            &[primary.clone(), backup.clone()],
            &[audit(100, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    channels
        .insert(
            &news,
            &[endpoint(22, &news, "primary", None)],
            &[audit(101, tenant(HOME), "c")],
        )
        .await
        .unwrap();

    let changed = primary
        .apply(
            EndpointChanges {
                source: Some(EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn-b.example.com/live.m3u8").unwrap(),
                }),
                probe_profile_id: Some(ProbeProfileId::LIGHT),
                enabled: Some(false),
                ..EndpointChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        endpoints
            .update(
                &changed,
                1,
                &audit(102, tenant(HOME), "endpoint.updated"),
                None
            )
            .await
            .unwrap()
            .outcome,
        WriteOutcome::Written
    );
    assert_eq!(
        endpoints.get(tenant(HOME), primary.id()).await.unwrap(),
        Some(changed.clone())
    );
    assert_eq!(
        endpoints
            .update(
                &changed,
                1,
                &audit(103, tenant(HOME), "endpoint.updated"),
                None
            )
            .await
            .unwrap()
            .outcome,
        WriteOutcome::VersionConflict { current: 2 }
    );
    let onto_backup = backup
        .apply(
            EndpointChanges {
                name: Some(EndpointName::parse("PRIMARY").unwrap()),
                ..EndpointChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        endpoints
            .update(
                &onto_backup,
                1,
                &audit(104, tenant(HOME), "endpoint.updated"),
                None
            )
            .await
            .unwrap()
            .outcome,
        WriteOutcome::NameTaken
    );

    assert_eq!(
        endpoints
            .delete(
                tenant(HOME),
                primary.id(),
                2,
                now(),
                Uuid::now_v7(),
                &audit(105, tenant(HOME), "endpoint.deleted")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        endpoints.get(tenant(HOME), primary.id()).await.unwrap(),
        None
    );
    assert_eq!(
        audit_actions(&pool).await,
        ["c", "c", "endpoint.updated", "endpoint.deleted"]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn another_tenant_can_neither_change_nor_delete_a_row(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let token = profile(30, HOME, "Token");
    profiles
        .insert(&token, &sealed(1), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let sports = channel(10, HOME, "Sports 1", "premium");
    let primary = endpoint(20, &sports, "primary", None);
    channels
        .insert(
            &sports,
            std::slice::from_ref(&primary),
            &[audit(101, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    let audit_before = audit_actions(&pool).await.len();
    // The same ids presented as another tenant's rows, one version on.
    let foreign_channel = Channel::restore(stonefly_domain::monitoring::StoredChannel {
        id: sports.id(),
        tenant_id: tenant(OTHER),
        name: ChannelName::parse("Taken over").unwrap(),
        labels: sports.labels().clone(),
        schedule_id: None,
        created_at: now(),
        updated_at: now(),
        version: 2,
    });
    let foreign_endpoint = Endpoint::restore(stonefly_domain::monitoring::StoredEndpoint {
        tenant_id: tenant(OTHER),
        enabled: false,
        version: 2,
        ..stored(&primary)
    });
    let foreign_profile = AuthProfile::restore(StoredAuthProfile {
        id: token.id(),
        tenant_id: tenant(OTHER),
        name: AuthProfileName::parse("Taken over").unwrap(),
        allowed_hosts: token.allowed_hosts().clone(),
        summary: token.summary().clone(),
        credential_generation: 2,
        created_at: now(),
        updated_at: now(),
        version: 2,
    });

    let outcomes = [
        channels
            .update(&foreign_channel, 1, &audit(200, tenant(OTHER), "x"))
            .await
            .unwrap(),
        // Asked to start the probing afresh too: nothing of the other tenant's is touched.
        endpoints
            .update(
                &foreign_endpoint,
                1,
                &audit(201, tenant(OTHER), "x"),
                Some(ProbeRestart {
                    ids: &SequentialIds::default(),
                }),
            )
            .await
            .unwrap()
            .outcome,
        profiles
            .update(
                &foreign_profile,
                Some(&sealed(9)),
                1,
                &audit(202, tenant(OTHER), "x"),
            )
            .await
            .unwrap(),
        endpoints
            .delete(
                tenant(OTHER),
                primary.id(),
                1,
                now(),
                Uuid::now_v7(),
                &audit(203, tenant(OTHER), "x"),
            )
            .await
            .unwrap(),
        profiles
            .delete(
                tenant(OTHER),
                token.id(),
                1,
                now(),
                &audit(204, tenant(OTHER), "x"),
            )
            .await
            .unwrap(),
        channels
            .delete(
                tenant(OTHER),
                sports.id(),
                1,
                now(),
                &audit(205, tenant(OTHER), "x"),
                &cascade_audit,
            )
            .await
            .unwrap(),
    ];

    assert_eq!(outcomes, [WriteOutcome::NotFound; 6]);
    assert_eq!(audit_actions(&pool).await.len(), audit_before);
    assert_eq!(
        channels.get(tenant(HOME), sports.id()).await.unwrap(),
        Some(sports)
    );
    assert_eq!(
        endpoints.get(tenant(HOME), primary.id()).await.unwrap(),
        Some(primary)
    );
    assert_eq!(
        profiles.get(tenant(HOME), token.id()).await.unwrap(),
        Some(token.clone())
    );
    assert_eq!(
        profiles
            .sealed_credential(tenant(HOME), token.id())
            .await
            .unwrap(),
        Some(stored_secret(1, 1))
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn endpoints_are_listed_by_the_auth_profile_they_use(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let token = profile(30, HOME, "Token");
    profiles
        .insert(&token, &sealed(1), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let sports = channel(10, HOME, "Sports 1", "premium");
    let with = endpoint(20, &sports, "with", Some(token.id()));
    let without = endpoint(21, &sports, "without", None);
    channels
        .insert(
            &sports,
            &[with.clone(), without],
            &[audit(101, tenant(HOME), "c")],
        )
        .await
        .unwrap();

    let listed = endpoints
        .list(
            tenant(HOME),
            &EndpointFilter {
                auth_profile: Some(token.id()),
                ..EndpointFilter::default()
            },
            first_page(),
        )
        .await
        .unwrap();
    let foreign = endpoints
        .list(
            tenant(OTHER),
            &EndpointFilter {
                auth_profile: Some(token.id()),
                ..EndpointFilter::default()
            },
            first_page(),
        )
        .await
        .unwrap();

    assert_eq!(listed.items, [with]);
    assert!(foreign.items.is_empty());
}

#[sqlx::test(migrations = "../../migrations")]
async fn lists_page_in_id_order_and_filter_by_labels(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    for (n, name, tier) in [
        (10, "A", "premium"),
        (11, "B", "basic"),
        (12, "C", "premium"),
        (13, "D", "premium"),
    ] {
        channels
            .insert(
                &channel(n, HOME, name, tier),
                &[],
                &[audit(100 + n, tenant(HOME), "c")],
            )
            .await
            .unwrap();
    }
    channels
        .insert(
            &channel(14, OTHER, "E", "premium"),
            &[],
            &[audit(120, tenant(OTHER), "c")],
        )
        .await
        .unwrap();
    let premium = LabelSelector::parse("tier=premium,customer=Example Sports").unwrap();

    let first = channels
        .list(
            tenant(HOME),
            &premium,
            PageRequest {
                after: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    let second = channels
        .list(
            tenant(HOME),
            &premium,
            PageRequest {
                after: first.next_after,
                limit: 2,
            },
        )
        .await
        .unwrap();
    let everything = channels
        .list(tenant(HOME), &LabelSelector::default(), first_page())
        .await
        .unwrap();

    let names = |items: &[Channel]| {
        items
            .iter()
            .map(|c| c.name().as_str().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&first.items), ["A", "C"]);
    assert_eq!(first.next_after, Some(Uuid::from_u128(12)));
    assert_eq!(names(&second.items), ["D"]);
    assert_eq!(second.next_after, None);
    assert_eq!(names(&everything.items), ["A", "B", "C", "D"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_auth_profile_keeps_its_secret_apart_and_erases_it_on_delete(pool: PgPool) {
    seed_tenants(&pool).await;
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let channels = PgChannelRepository::new(pool.clone());
    let token = profile(30, HOME, "CDN token");
    assert_eq!(
        profiles
            .insert(
                &token,
                &sealed(1),
                &audit(100, tenant(HOME), "auth_profile.created")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        profiles
            .insert(
                &profile(31, HOME, "cdn TOKEN"),
                &sealed(2),
                &audit(101, tenant(HOME), "a")
            )
            .await
            .unwrap(),
        WriteOutcome::NameTaken
    );
    assert_eq!(
        profiles.get(tenant(HOME), token.id()).await.unwrap(),
        Some(token.clone())
    );
    assert_eq!(profiles.get(tenant(OTHER), token.id()).await.unwrap(), None);
    assert_eq!(
        profiles
            .list(tenant(HOME), first_page())
            .await
            .unwrap()
            .items,
        std::slice::from_ref(&token)
    );
    assert_eq!(
        profiles
            .sealed_credential(tenant(HOME), token.id())
            .await
            .unwrap(),
        Some(stored_secret(1, 1))
    );

    let renamed = token
        .apply(
            stonefly_domain::monitoring::AuthProfileChanges {
                name: Some(AuthProfileName::parse("CDN token v2").unwrap()),
                ..stonefly_domain::monitoring::AuthProfileChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        profiles
            .update(
                &renamed,
                None,
                1,
                &audit(102, tenant(HOME), "auth_profile.updated")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        profiles
            .sealed_credential(tenant(HOME), token.id())
            .await
            .unwrap(),
        Some(stored_secret(1, 1))
    );
    let rotated = renamed
        .apply(
            stonefly_domain::monitoring::AuthProfileChanges {
                summary: Some(renamed.summary().clone()),
                ..stonefly_domain::monitoring::AuthProfileChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        profiles
            .update(
                &rotated,
                Some(&sealed(3)),
                2,
                &audit(103, tenant(HOME), "auth_profile.updated")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        profiles
            .sealed_credential(tenant(HOME), token.id())
            .await
            .unwrap(),
        Some(stored_secret(3, 3))
    );
    assert_eq!(
        profiles
            .update(&rotated, None, 2, &audit(104, tenant(HOME), "a"))
            .await
            .unwrap(),
        WriteOutcome::VersionConflict { current: 3 }
    );

    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(
            &sports,
            &[
                endpoint(20, &sports, "primary", Some(token.id())),
                endpoint(21, &sports, "backup", Some(token.id())),
            ],
            &[audit(105, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    assert_eq!(
        profiles
            .delete(
                tenant(HOME),
                token.id(),
                3,
                now(),
                &audit(106, tenant(HOME), "a")
            )
            .await
            .unwrap(),
        WriteOutcome::InUse { endpoints: 2 }
    );
    channels
        .delete(
            tenant(HOME),
            sports.id(),
            1,
            now(),
            &audit(107, tenant(HOME), "c"),
            &cascade_audit,
        )
        .await
        .unwrap();
    assert_eq!(
        profiles
            .delete(
                tenant(HOME),
                token.id(),
                3,
                now(),
                &audit(108, tenant(HOME), "auth_profile.deleted")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );

    assert_eq!(
        profiles
            .sealed_credential(tenant(HOME), token.id())
            .await
            .unwrap(),
        None
    );
    let (key_id, ciphertext): (Option<String>, Option<Vec<u8>>) =
        sqlx::query_as("select secret_key_id, secret_ciphertext from auth_profiles where id = $1")
            .bind(token.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (key_id, ciphertext),
        (None, None),
        "the ciphertext is erased, not hidden"
    );
}

// --- concurrent writers -----------------------------------------------------------------------

/// Long enough for a blocked writer to have reached its lock on any machine; the outcome, not
/// the timing, is what each test asserts.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(200);

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_write_waits_for_a_profile_delete_in_flight_and_then_sees_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&sports, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();
    let token = profile(30, HOME, "CDN token");
    profiles
        .insert(&token, &sealed(1), &audit(101, tenant(HOME), "a"))
        .await
        .unwrap();

    // A delete in flight: the profile row is locked and marked, not yet committed.
    let mut deleting = pool.begin().await.unwrap();
    sqlx::query(
        "update auth_profiles set deleted_at = now(), secret_key_id = null,
                secret_ciphertext = null, secret_generation = null where id = $1",
    )
    .bind(token.id().as_uuid())
    .execute(&mut *deleting)
    .await
    .unwrap();
    let endpoints = PgEndpointRepository::new(pool.clone());
    let candidate = endpoint(20, &sports, "primary", Some(token.id()));
    let insert = tokio::spawn(async move {
        endpoints
            .insert(&candidate, &audit(102, tenant(HOME), "e"))
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !insert.is_finished(),
        "the insert did not wait for the profile lock"
    );
    deleting.commit().await.unwrap();

    let outcome = insert.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        WriteOutcome::MissingReference(Reference::AuthProfile)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_profile_delete_waits_for_an_endpoint_write_in_flight_and_then_refuses(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&sports, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();
    let token = profile(30, HOME, "CDN token");
    profiles
        .insert(&token, &sealed(1), &audit(101, tenant(HOME), "a"))
        .await
        .unwrap();

    // An endpoint write in flight, as the repository makes it: profile held FOR SHARE, the
    // endpoint inserted, not yet committed.
    let mut writing = pool.begin().await.unwrap();
    sqlx::query("select id from auth_profiles where id = $1 for share")
        .bind(token.id().as_uuid())
        .execute(&mut *writing)
        .await
        .unwrap();
    sqlx::query(
        "insert into endpoints (id, tenant_id, channel_id, name, format, source_kind,
            source_config, auth_profile_id, probe_profile_id, enabled, created_at, updated_at,
            version)
         values ($1, $2, $3, 'primary', 'hls', 'static',
            '{\"url\": \"https://cdn.example.com/live.m3u8\"}', $4, $5, true, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(20))
    .bind(tenant(HOME).as_uuid())
    .bind(sports.id().as_uuid())
    .bind(token.id().as_uuid())
    .bind(ProbeProfileId::STANDARD.as_uuid())
    .execute(&mut *writing)
    .await
    .unwrap();
    let deleting = PgAuthProfileRepository::new(pool.clone());
    let profile_id = token.id();
    let delete = tokio::spawn(async move {
        deleting
            .delete(
                tenant(HOME),
                profile_id,
                1,
                now(),
                &audit(102, tenant(HOME), "a"),
            )
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !delete.is_finished(),
        "the delete did not wait for the endpoint write"
    );
    writing.commit().await.unwrap();

    let outcome = delete.await.unwrap().unwrap();
    assert_eq!(outcome, WriteOutcome::InUse { endpoints: 1 });
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_write_waits_for_a_host_change_in_flight_and_is_checked_against_it(
    pool: PgPool,
) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&sports, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();
    let token = profile(30, HOME, "CDN token");
    profiles
        .insert(&token, &sealed(1), &audit(101, tenant(HOME), "a"))
        .await
        .unwrap();

    // The profile's hosts narrowed in flight: locked and changed, not yet committed.
    let mut narrowing = pool.begin().await.unwrap();
    sqlx::query("update auth_profiles set allowed_hosts = '{other.example.com}' where id = $1")
        .bind(token.id().as_uuid())
        .execute(&mut *narrowing)
        .await
        .unwrap();
    let endpoints = PgEndpointRepository::new(pool.clone());
    let candidate = endpoint(20, &sports, "primary", Some(token.id()));
    let candidate_id = candidate.id();
    let insert = tokio::spawn(async move {
        endpoints
            .insert(&candidate, &audit(102, tenant(HOME), "e"))
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !insert.is_finished(),
        "the insert did not wait for the profile lock"
    );
    narrowing.commit().await.unwrap();

    let outcome = insert.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        WriteOutcome::HostNotAllowed {
            endpoint: candidate_id
        }
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_host_change_waits_for_an_endpoint_write_in_flight_and_then_refuses(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    channels
        .insert(&sports, &[], &[audit(100, tenant(HOME), "c")])
        .await
        .unwrap();
    let token = profile(30, HOME, "CDN token");
    profiles
        .insert(&token, &sealed(1), &audit(101, tenant(HOME), "a"))
        .await
        .unwrap();

    // An endpoint write in flight, as the repository makes it.
    let mut writing = pool.begin().await.unwrap();
    sqlx::query("select allowed_hosts from auth_profiles where id = $1 for share")
        .bind(token.id().as_uuid())
        .execute(&mut *writing)
        .await
        .unwrap();
    sqlx::query(
        "insert into endpoints (id, tenant_id, channel_id, name, format, source_kind,
            source_config, auth_profile_id, probe_profile_id, enabled, created_at, updated_at,
            version)
         values ($1, $2, $3, 'primary', 'hls', 'static',
            '{\"url\": \"https://cdn.example.com/live.m3u8\"}', $4, $5, true, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(20))
    .bind(tenant(HOME).as_uuid())
    .bind(sports.id().as_uuid())
    .bind(token.id().as_uuid())
    .bind(ProbeProfileId::STANDARD.as_uuid())
    .execute(&mut *writing)
    .await
    .unwrap();
    let narrowed = token
        .apply(
            stonefly_domain::monitoring::AuthProfileChanges {
                allowed_hosts: Some(allowed(&["other.example.com"])),
                ..stonefly_domain::monitoring::AuthProfileChanges::default()
            },
            now(),
        )
        .unwrap();
    let updating = PgAuthProfileRepository::new(pool.clone());
    let update = tokio::spawn(async move {
        updating
            .update(&narrowed, None, 1, &audit(102, tenant(HOME), "a"))
            .await
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !update.is_finished(),
        "the host change did not wait for the endpoint write"
    );
    writing.commit().await.unwrap();

    let outcome = update.await.unwrap().unwrap();
    assert_eq!(outcome, WriteOutcome::HostsInUse { endpoints: 1 });
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_endpoint_write_with_a_profile_checks_its_host(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let endpoints = PgEndpointRepository::new(pool.clone());
    let profiles = PgAuthProfileRepository::new(pool.clone());
    let token = AuthProfile::new(NewAuthProfile {
        id: AuthProfileId::from_uuid(Uuid::from_u128(30)),
        tenant_id: tenant(HOME),
        name: AuthProfileName::parse("Token").unwrap(),
        allowed_hosts: allowed(&["*.example.net"]),
        summary: profile(31, HOME, "x").summary().clone(),
        now: now(),
    });
    profiles
        .insert(&token, &sealed(1), &audit(100, tenant(HOME), "a"))
        .await
        .unwrap();
    let sports = channel(10, HOME, "Sports 1", "premium");
    let on_host = |n: u128, name: &str, url: &str| {
        Endpoint::restore(stonefly_domain::monitoring::StoredEndpoint {
            source: EndpointSource::Static {
                url: PlaybackUrl::parse(url).unwrap(),
            },
            ..stored(&endpoint(n, &sports, name, Some(token.id())))
        })
    };
    let allowed_one = on_host(20, "edge", "https://edge.example.net/a.m3u8");
    let refused = on_host(21, "other", "https://cdn.example.com/a.m3u8");

    let inline = channels
        .insert(
            &sports,
            &[allowed_one.clone(), refused.clone()],
            &[audit(101, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    assert_eq!(
        inline,
        WriteOutcome::HostNotAllowed {
            endpoint: refused.id()
        }
    );
    channels
        .insert(
            &sports,
            std::slice::from_ref(&allowed_one),
            &[audit(102, tenant(HOME), "c")],
        )
        .await
        .unwrap();
    assert_eq!(
        endpoints
            .insert(&refused, &audit(103, tenant(HOME), "e"))
            .await
            .unwrap(),
        WriteOutcome::HostNotAllowed {
            endpoint: refused.id()
        }
    );
    let moved = Endpoint::restore(stonefly_domain::monitoring::StoredEndpoint {
        source: refused.source().clone(),
        version: 2,
        ..stored(&allowed_one)
    });
    assert_eq!(
        endpoints
            .update(&moved, 1, &audit(104, tenant(HOME), "e"), None)
            .await
            .unwrap()
            .outcome,
        WriteOutcome::HostNotAllowed {
            endpoint: allowed_one.id()
        }
    );
    assert_eq!(
        endpoints.get(tenant(HOME), allowed_one.id()).await.unwrap(),
        Some(allowed_one)
    );
}

// --- through the services, with the real cipher -------------------------------------------------

const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const SECRET: &str = "never-in-an-audit-row";

fn auth_service(pool: &PgPool) -> AuthProfileService {
    AuthProfileService::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(AesGcmCipher::new(LocalKey::from_hex(KEY).unwrap())),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    )
}

fn secrets_service(pool: &PgPool) -> ProbeSecrets {
    ProbeSecrets::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(AesGcmCipher::new(LocalKey::from_hex(KEY).unwrap())),
    )
}

fn create_profile(name: &str) -> CreateAuthProfile {
    CreateAuthProfile {
        name: AuthProfileName::parse(name).unwrap(),
        allowed_hosts: allowed(&["cdn.example.com"]),
        credential: Credential::Static(
            StaticCredential::new(
                vec![("X-Token".to_owned(), SecretString::from(SECRET))],
                vec![("t".to_owned(), SecretString::from(SECRET))],
                vec![("sid".to_owned(), SecretString::from(SECRET))],
                Some(SecretString::from("bearer.never.audited")),
            )
            .unwrap(),
        ),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn secrets_never_reach_an_audit_row_or_the_clear_columns(pool: PgPool) {
    seed_tenants(&pool).await;
    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Admin,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'ops@example.com', 'Ops', 'admin', now(), now(), 1)",
    )
    .bind(actor.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let service = auth_service(&pool);

    let profile = service
        .create(&actor, create_profile("CDN token"))
        .await
        .unwrap();
    service
        .update(
            &actor,
            profile.id(),
            stonefly_application::monitoring::UpdateAuthProfile {
                version: 1,
                name: None,
                allowed_hosts: None,
                credential: Some(create_profile("ignored").credential),
            },
        )
        .await
        .unwrap();

    let rows: Vec<String> = sqlx::query_scalar(
        "select details::text from audit_log
         union all select credential_summary::text from auth_profiles
         union all select encode(secret_ciphertext, 'escape') from auth_profiles",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    // Two tenant rows, the profile created and updated, its summary, its ciphertext.
    assert_eq!(rows.len(), 6, "{rows:?}");
    for row in &rows {
        assert!(
            !row.contains(SECRET) && !row.contains("bearer.never"),
            "{row}"
        );
    }
    let opened = secrets_service(&pool)
        .credential(tenant(HOME), profile.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.summary(), *profile.summary());
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_ciphertext_copied_onto_another_profile_does_not_open(pool: PgPool) {
    seed_tenants(&pool).await;
    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Admin,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'ops@example.com', 'Ops', 'admin', now(), now(), 1)",
    )
    .bind(actor.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let service = auth_service(&pool);
    let source = service
        .create(&actor, create_profile("Source"))
        .await
        .unwrap();
    let target = service
        .create(&actor, create_profile("Target"))
        .await
        .unwrap();

    sqlx::query(
        "update auth_profiles set (secret_key_id, secret_ciphertext) =
            (select secret_key_id, secret_ciphertext from auth_profiles where id = $1)
         where id = $2",
    )
    .bind(source.id().as_uuid())
    .bind(target.id().as_uuid())
    .execute(&pool)
    .await
    .unwrap();

    let err = secrets_service(&pool)
        .credential(tenant(HOME), target.id())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            AppError::Secrets(stonefly_application::ports::CipherError::Open)
        ),
        "{err:?}"
    );
    secrets_service(&pool)
        .credential(tenant(HOME), source.id())
        .await
        .unwrap()
        .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_replaced_credential_cannot_be_put_back_by_copying_its_old_ciphertext(pool: PgPool) {
    seed_tenants(&pool).await;
    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Admin,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'ops@example.com', 'Ops', 'admin', now(), now(), 1)",
    )
    .bind(actor.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let service = auth_service(&pool);
    let profile = service
        .create(&actor, create_profile("Token"))
        .await
        .unwrap();
    let revoked: Vec<u8> =
        sqlx::query_scalar("select secret_ciphertext from auth_profiles where id = $1")
            .bind(profile.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    // A rename keeps the sealed credential, which still opens.
    service
        .update(
            &actor,
            profile.id(),
            stonefly_application::monitoring::UpdateAuthProfile {
                version: 1,
                name: Some(AuthProfileName::parse("Token v2").unwrap()),
                allowed_hosts: None,
                credential: None,
            },
        )
        .await
        .unwrap();
    secrets_service(&pool)
        .credential(tenant(HOME), profile.id())
        .await
        .unwrap()
        .unwrap();
    service
        .update(
            &actor,
            profile.id(),
            stonefly_application::monitoring::UpdateAuthProfile {
                version: 2,
                name: None,
                allowed_hosts: None,
                credential: Some(create_profile("ignored").credential),
            },
        )
        .await
        .unwrap();

    sqlx::query("update auth_profiles set secret_ciphertext = $1 where id = $2")
        .bind(&revoked)
        .bind(profile.id().as_uuid())
        .execute(&pool)
        .await
        .unwrap();

    let err = secrets_service(&pool)
        .credential(tenant(HOME), profile.id())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            AppError::Secrets(stonefly_application::ports::CipherError::Open)
        ),
        "{err:?}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_created_through_the_service_lands_with_its_endpoints(pool: PgPool) {
    seed_tenants(&pool).await;
    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Operator,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'ops@example.com', 'Ops', 'operator', now(), now(), 1)",
    )
    .bind(actor.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let service = ChannelService::new(
        Arc::new(PgChannelRepository::new(pool.clone())),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    );

    let created = service
        .create(
            &actor,
            CreateChannel {
                name: ChannelName::parse("Sports 1").unwrap(),
                labels: labels(&[("tier", "premium")]),
                schedule_id: None,
                endpoints: vec![EndpointSpec {
                    name: EndpointName::parse("primary").unwrap(),
                    labels: Labels::default(),
                    format: StreamFormat::Hls,
                    source: EndpointSource::Static {
                        url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8").unwrap(),
                    },
                    auth_profile_id: None,
                    probe_profile_id: None,
                    enabled: true,
                }],
            },
        )
        .await
        .unwrap();

    assert_eq!(service.get(&actor, created.id()).await.unwrap(), created);
    let details: serde_json::Value =
        sqlx::query_scalar("select details from audit_log where action = 'endpoint.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        details["source"],
        json!({ "kind": "static", "host": "cdn.example.com" })
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn inline_endpoints_whose_names_clash_in_the_database_are_reported_as_endpoints(
    pool: PgPool,
) {
    // PostgreSQL's lower() is the authority on name clashes. It folds "İ" to "i", which Rust's
    // to_lowercase does not, so only the database can tell these two names apart; its answer
    // must name the endpoint, not the channel.
    seed_tenants(&pool).await;
    let channels = PgChannelRepository::new(pool.clone());
    let sports = channel(10, HOME, "Sports 1", "premium");
    let first = endpoint(20, &sports, "İzmir", None);
    let second = endpoint(21, &sports, "izmir", None);

    let outcome = channels
        .insert(
            &sports,
            &[first, second.clone()],
            &[audit(100, tenant(HOME), "c")],
        )
        .await
        .unwrap();

    assert_eq!(
        outcome,
        WriteOutcome::EndpointNameTaken {
            endpoint: second.id()
        }
    );
    assert_eq!(channels.get(tenant(HOME), sports.id()).await.unwrap(), None);

    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Operator,
    );
    let service = ChannelService::new(
        Arc::new(PgChannelRepository::new(pool.clone())),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    );
    let spec = |name: &str| EndpointSpec {
        name: EndpointName::parse(name).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: None,
        enabled: true,
    };
    let err = service
        .create(
            &actor,
            CreateChannel {
                name: ChannelName::parse("Sports 2").unwrap(),
                labels: Labels::default(),
                schedule_id: None,
                endpoints: vec![spec("primary"), spec("İzmir"), spec("izmir")],
            },
        )
        .await
        .unwrap_err();
    let AppError::Validation(errors) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(errors.as_slice()[0].field, "endpoints.name", "{errors}");
    assert!(
        errors.as_slice()[0].reason.starts_with("endpoint 3:"),
        "{errors}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn rows_written_under_older_rules_still_read(pool: PgPool) {
    // Values validated when they were written are trusted when read: a rule tightened later
    // must not turn every stored row that predates it into a 500. These rows break today's
    // rules (a tab in a name, an uppercase label key, a user name in a URL) but are well formed.
    seed_tenants(&pool).await;
    sqlx::query(
        r#"insert into channels (id, tenant_id, name, labels, created_at, updated_at, version)
           values ($1, $2, E'Sports\t1', '{"Old Key": "v"}', now(), now(), 1)"#,
    )
    .bind(Uuid::from_u128(10))
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"insert into endpoints
            (id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
             probe_profile_id, enabled, created_at, updated_at, version)
           values ($1, $2, $3, E'pri\tmary', '{"CDN": "a,b"}', 'hls', 'static',
                   '{"url": "https://user:pw@cdn.example.com/a.m3u8"}',
                   '00000000-0000-0000-0000-000000000b02', true, now(), now(), 1)"#,
    )
    .bind(Uuid::from_u128(20))
    .bind(tenant(HOME).as_uuid())
    .bind(Uuid::from_u128(10))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"insert into auth_profiles
            (id, tenant_id, name, allowed_hosts, credential_kind, credential_summary,
             secret_key_id, secret_ciphertext, secret_generation, created_at, updated_at, version)
           values ($1, $2, E'Old\ttoken', '{"CDN.Example.com:443"}', 'static',
                   '{"header_names": ["Not A Token"], "query_parameter_names": [],
                     "cookie_names": [], "bearer_token_set": false}',
                   'local:0011223344556677', '\x01', 1, now(), now(), 1)"#,
    )
    .bind(Uuid::from_u128(30))
    .bind(tenant(HOME).as_uuid())
    .execute(&pool)
    .await
    .unwrap();

    let channel = PgChannelRepository::new(pool.clone())
        .get(tenant(HOME), ChannelId::from_uuid(Uuid::from_u128(10)))
        .await
        .unwrap()
        .unwrap();
    let endpoint = PgEndpointRepository::new(pool.clone())
        .get(tenant(HOME), EndpointId::from_uuid(Uuid::from_u128(20)))
        .await
        .unwrap()
        .unwrap();
    let profile = PgAuthProfileRepository::new(pool.clone())
        .get(tenant(HOME), AuthProfileId::from_uuid(Uuid::from_u128(30)))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(channel.name().as_str(), "Sports\t1");
    assert_eq!(channel.labels().iter().next(), Some(("Old Key", "v")));
    assert_eq!(endpoint.name().as_str(), "pri\tmary");
    let EndpointSource::Static { url } = endpoint.source();
    assert_eq!(url.host(), "cdn.example.com");
    assert_eq!(profile.name().as_str(), "Old\ttoken");
    assert_eq!(
        profile.allowed_hosts().to_strings(),
        ["CDN.Example.com:443"]
    );
}

//! The status reads and the live events' rules against in-memory fakes: the overview's
//! counts, reasons, measurements and strips; details; history with a reason on every cell;
//! the request log's pages; and how a follower resumes or is told to reload.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::json;
use stonefly_application::AppError;
use stonefly_application::monitoring::{AuthProfileService, CreateAuthProfile, RecordScrubber};
use stonefly_application::ports::{
    Bucket, ChangeRow, ChangeSource, ChannelStatusRow, EndpointDetailRow, EndpointStatusRow,
    FeedEvent, LatestMeasures, OverviewFilter, PageRequest, PollRow, Resolution, SampleRow,
    StatusEvent, StatusNow,
};
use stonefly_application::status::{
    EventSettings, GapReplay, Resume, ResyncReason, StatusEvents, StatusService, StatusSettings,
    TimelineResolution,
};
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileName, ChannelId, Credential, EndpointId, LabelSelector, Labels,
    StaticCredential,
};
use stonefly_domain::probe::{CheckKind, CheckResult, Level, Severity, Status, Verdict};
use stonefly_testkit::{
    FakeCipher, FakeStatusFeed, FixedClock, InMemoryMonitoringStore, InMemoryStatusStore,
    SequentialIds,
};
use uuid::Uuid;

const HOME: u128 = 0xaaaa;
const OTHER: u128 = 0xbbbb;

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn actor(n: u128) -> Actor {
    Actor::new(
        tenant(n),
        UserId::from_uuid(Uuid::from_u128(1)),
        Role::Viewer,
    )
}

/// 2027-01-15T08:00:00Z plus `seconds`.
fn at(seconds: i64) -> Timestamp {
    Timestamp::constant(1_800_000_000, 0) + SignedDuration::from_secs(seconds)
}

fn channel_id(n: u128) -> ChannelId {
    ChannelId::from_uuid(Uuid::from_u128(n))
}

fn endpoint_id(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

fn channel(n: u128, name: &str, status: Status, labels: &[(&str, &str)]) -> ChannelStatusRow {
    ChannelStatusRow {
        id: channel_id(n),
        name: name.to_owned(),
        labels: Labels::parse(
            labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        status,
        since: Some(at(-600)),
        version: 3,
    }
}

fn endpoint(n: u128, channel: u128, name: &str, status: Status, reason: &str) -> EndpointDetailRow {
    EndpointDetailRow {
        status: EndpointStatusRow {
            id: endpoint_id(n),
            channel_id: channel_id(channel),
            name: name.to_owned(),
            enabled: true,
            status,
            since: Some(at(-600)),
            reason: reason.to_owned(),
            version: 5,
            last_observation_at: Some(at(-2)),
            agent: Some(AgentId::from_uuid(Uuid::from_u128(0xa1))),
            unassigned_reason: None,
        },
        checks: vec![CheckResult {
            kind: CheckKind::LiveEdge,
            verdict: Verdict::new(Level::Ok, "9 s behind the live edge"),
            since: at(-600),
            severity: CheckKind::LiveEdge.default_severity(),
        }],
        stale_after: Some(at(30)),
        generation: Some(1),
        assigned_at: Some(at(-3_600)),
        auth_profile_id: None,
    }
}

/// A scrubber over auth profiles nobody created: nothing to scrub.
fn no_secrets() -> Arc<RecordScrubber> {
    Arc::new(RecordScrubber::new(
        Arc::new(InMemoryMonitoringStore::default()),
        Arc::new(FakeCipher::default()),
    ))
}

fn bucket(endpoint: u128, start: Timestamp, worst: Option<Status>) -> Bucket {
    Bucket {
        endpoint: endpoint_id(endpoint),
        start,
        worst,
        polls_up: i64::from(worst == Some(Status::Up)) * 30,
        polls_degraded: 0,
        polls_down: i64::from(worst == Some(Status::Down)) * 30,
        polls_unknown: 0,
        failed_reads: 0,
        samples: 15,
        failed_samples: 0,
        max_lag: Some(SignedDuration::from_secs(9)),
        max_speed_ratio: Some(0.2),
        bytes: 1_000,
        provisional: false,
    }
}

fn change(
    id: Uuid,
    endpoint: u128,
    from: Status,
    to: Status,
    when: Timestamp,
    reason: &str,
) -> ChangeRow {
    ChangeRow {
        id,
        endpoint_id: endpoint_id(endpoint),
        channel_id: channel_id(10),
        from,
        to,
        at: when,
        reason: reason.to_owned(),
        source: ChangeSource::Ingest,
        recorded_at: when,
    }
}

fn poll(when: Timestamp, status: Status, ladder: bool) -> PollRow {
    PollRow {
        observed_at: when,
        agent: AgentId::from_uuid(Uuid::from_u128(0xa1)),
        generation: 1,
        status,
        max_lag: Some(SignedDuration::from_secs(9)),
        failed_reads: 0,
        bytes: 900,
        ladder: ladder.then(|| json!({ "renditions": 3 })),
        renditions: vec![json!({ "rendition": "video/720p.m3u8" })],
    }
}

struct Harness {
    store: Arc<InMemoryStatusStore>,
    service: StatusService,
}

/// Channel 10 ("Sports 1", down because of its second endpoint) and 11 ("Sports 2",
/// premium, up) at home; channel 12 elsewhere.
fn harness() -> Harness {
    let store = Arc::new(InMemoryStatusStore::default());
    let clock = Arc::new(FixedClock::at(at(0)));
    store.add_channel(tenant(HOME), channel(10, "Sports 1", Status::Down, &[]));
    store.add_channel(
        tenant(HOME),
        channel(11, "Sports 2", Status::Up, &[("tier", "premium")]),
    );
    store.add_channel(tenant(OTHER), channel(12, "Elsewhere", Status::Up, &[]));
    store.add_endpoint(
        tenant(HOME),
        endpoint(20, 10, "primary", Status::Up, "all checks pass"),
    );
    store.add_endpoint(
        tenant(HOME),
        endpoint(
            21,
            10,
            "backup",
            Status::Down,
            "manifest_unreachable: 503 from the origin",
        ),
    );
    store.add_endpoint(
        tenant(HOME),
        endpoint(22, 11, "primary", Status::Up, "all checks pass"),
    );
    store.add_endpoint(
        tenant(OTHER),
        endpoint(23, 12, "primary", Status::Up, "all checks pass"),
    );
    let service = StatusService::new(
        store.clone(),
        no_secrets(),
        clock,
        StatusSettings::default(),
    );
    Harness { store, service }
}

fn first_page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

// --- current status ---------------------------------------------------------------------------

fn result(kind: CheckKind, level: Level, severity: Severity) -> CheckResult {
    CheckResult {
        kind,
        verdict: Verdict::new(level, "evidence"),
        since: at(-60),
        severity,
    }
}

#[tokio::test]
async fn the_overview_counts_each_rows_active_advisories_and_nothing_else() {
    let h = harness();
    // Channel 10: the primary has two active advisories (one a check judged as an advisory by
    // an override) beside results that are not advisories; the backup has one.
    let mut primary = endpoint(20, 10, "primary", Status::Up, "all checks pass");
    primary.checks = vec![
        result(CheckKind::PlaylistStalled, Level::Warn, Severity::Down),
        result(CheckKind::TimestampsAhead, Level::Warn, Severity::Advisory),
        result(CheckKind::WindowShort, Level::Ok, Severity::Advisory),
        result(CheckKind::LatencyHigh, Level::Unknown, Severity::Advisory),
        // Promoted: a warning that degrades, not an advisory.
        result(CheckKind::CadenceIrregular, Level::Warn, Severity::Degraded),
        // Demoted: a failure shown as an advisory.
        result(CheckKind::SegmentSlow, Level::Fail, Severity::Advisory),
    ];
    let mut backup = endpoint(21, 10, "backup", Status::Down, "manifest_unreachable: 503");
    backup.checks = vec![
        result(CheckKind::ManifestUnreachable, Level::Fail, Severity::Down),
        result(CheckKind::SpecBreach, Level::Warn, Severity::Advisory),
    ];
    h.store.add_endpoint(tenant(HOME), primary);
    h.store.add_endpoint(tenant(HOME), backup);

    let overview = h
        .service
        .overview(&actor(HOME), &OverviewFilter::default(), first_page())
        .await
        .unwrap();
    let counted: Vec<(String, u32, Vec<u32>)> = overview
        .channels
        .iter()
        .map(|channel| {
            (
                channel.channel.name.clone(),
                channel.advisory_count,
                channel.endpoints.iter().map(|e| e.advisory_count).collect(),
            )
        })
        .collect();
    assert_eq!(
        counted,
        [
            ("Sports 1".to_owned(), 3, vec![2, 1]),
            ("Sports 2".to_owned(), 0, vec![0]),
        ]
    );
    // The count changes neither the status nor the reason.
    assert_eq!(overview.channels[0].channel.status, Status::Down);
    assert_eq!(
        overview.channels[0].reason,
        "backup: manifest_unreachable: 503"
    );
}

#[tokio::test]
async fn the_overview_explains_each_channel_by_its_worst_endpoint_with_fresh_measures_and_strips() {
    let h = harness();
    h.store.set_measures(
        endpoint_id(20),
        at(-30),
        LatestMeasures {
            lag: Some(SignedDuration::from_millis(9_400)),
            speed_ratio: Some(0.21),
        },
    );
    // Older than the measures window: describes a stream nobody probes now.
    h.store.set_measures(
        endpoint_id(21),
        at(-3_600),
        LatestMeasures {
            lag: Some(SignedDuration::from_secs(60)),
            speed_ratio: None,
        },
    );
    // The current minute is the strip's last cell; 59 minutes before it, its first. The rollup
    // is two minutes behind, as it normally is.
    h.store.set_rolled_up_to(Some(at(-120)));
    h.store.add_bucket(
        tenant(HOME),
        Resolution::Minute,
        bucket(20, at(0), Some(Status::Up)),
    );
    h.store.add_bucket(
        tenant(HOME),
        Resolution::Minute,
        bucket(21, at(-59 * 60), Some(Status::Down)),
    );
    h.store.add_bucket(
        tenant(HOME),
        Resolution::Minute,
        bucket(21, at(-60 * 60), Some(Status::Down)),
    );

    let overview = h
        .service
        .overview(&actor(HOME), &OverviewFilter::default(), first_page())
        .await
        .unwrap();

    assert_eq!(overview.as_of, at(0));
    assert_eq!(overview.strip_start, at(-59 * 60));
    assert_eq!(overview.rollup_lag, Some(SignedDuration::from_mins(2)));
    assert_eq!(overview.strip_provisional_from, at(-120));
    let counts = overview.counts;
    assert_eq!(
        (counts.up, counts.down, counts.degraded, counts.unknown),
        (1, 1, 0, 0)
    );
    assert_eq!(overview.channels.len(), 2);
    let sports = &overview.channels[0];
    assert_eq!(
        sports.reason,
        "backup: manifest_unreachable: 503 from the origin"
    );
    let [primary, backup] = &sports.endpoints[..] else {
        panic!("{:?}", sports.endpoints);
    };
    assert_eq!(
        primary.measures.lag,
        Some(SignedDuration::from_millis(9_400))
    );
    assert_eq!(backup.measures, LatestMeasures::default());
    assert_eq!(primary.strip.len(), 60);
    assert_eq!(primary.strip[59], Some(Status::Up));
    assert!(primary.strip[..59].iter().all(Option::is_none));
    assert_eq!(backup.strip[0], Some(Status::Down));
    assert_eq!(primary.status.reason, "all checks pass");
    assert_eq!(overview.channels[1].reason, "primary: all checks pass");

    // Filtered by label and by status; counts follow the labels only.
    let premium = OverviewFilter {
        labels: LabelSelector::parse("tier=premium").unwrap(),
        statuses: Vec::new(),
    };
    let filtered = h
        .service
        .overview(&actor(HOME), &premium, first_page())
        .await
        .unwrap();
    assert_eq!(filtered.channels.len(), 1);
    assert_eq!(filtered.counts.up, 1);
    assert_eq!(filtered.counts.down, 0);
    let down = OverviewFilter {
        labels: LabelSelector::default(),
        statuses: vec![Status::Down],
    };
    let only_down = h
        .service
        .overview(&actor(HOME), &down, first_page())
        .await
        .unwrap();
    assert_eq!(only_down.channels[0].channel.id, channel_id(10));
    assert_eq!(only_down.counts.up, 1, "counts are over every status");

    // Paged.
    let one = h
        .service
        .overview(
            &actor(HOME),
            &OverviewFilter::default(),
            PageRequest {
                after: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(one.next_after, Some(Uuid::from_u128(10)));
}

#[tokio::test]
async fn details_are_found_only_in_the_callers_tenant() {
    let h = harness();
    h.store.add_poll(
        tenant(HOME),
        endpoint_id(21),
        poll(at(-40), Status::Down, true),
    );
    h.store.add_poll(
        tenant(HOME),
        endpoint_id(21),
        poll(at(-2), Status::Down, false),
    );
    let detail = h
        .service
        .channel(&actor(HOME), channel_id(10))
        .await
        .unwrap();
    assert_eq!(detail.endpoints.len(), 2);
    assert_eq!(detail.endpoints[0].0.checks[0].kind, CheckKind::LiveEdge);
    let endpoint = h
        .service
        .endpoint(&actor(HOME), endpoint_id(21))
        .await
        .unwrap();
    assert_eq!(endpoint.newest_poll.unwrap().observed_at, at(-2));
    assert_eq!(endpoint.newest_ladder.unwrap().observed_at, at(-40));

    for result in [
        h.service
            .channel(&actor(OTHER), channel_id(10))
            .await
            .map(|_| ()),
        h.service
            .endpoint(&actor(OTHER), endpoint_id(21))
            .await
            .map(|_| ()),
        h.service
            .channel(&actor(HOME), channel_id(12))
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(AppError::NotFound { .. })),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn a_store_outage_is_unavailable() {
    let h = harness();
    h.store.set_available(false);
    let result = h
        .service
        .overview(&actor(HOME), &OverviewFilter::default(), first_page())
        .await;
    assert!(
        matches!(result, Err(AppError::Unavailable(_))),
        "{result:?}"
    );
}

/// A strip counts from the raw rounds only the newest minutes the rollup has not done, so a
/// rollup that lags or never ran leaves older cells empty instead of making every overview read
/// an hour of rounds; the overview says how far behind it is.
#[tokio::test]
async fn a_strip_counts_only_its_newest_minutes_from_the_rounds_and_reports_the_rollup_lag() {
    let h = harness();
    for minute in -59..=0 {
        h.store.add_bucket(
            tenant(HOME),
            Resolution::Minute,
            bucket(20, at(minute * 60), Some(Status::Up)),
        );
    }
    let strip_of = |overview: &stonefly_application::status::Overview| {
        overview.channels[0].endpoints[0]
            .strip
            .iter()
            .map(Option::is_some)
            .collect::<Vec<_>>()
    };
    // `cells(n, m)`: the first n cells shown, the next m empty, the rest shown.
    let cells = |shown: usize, gap: usize| {
        let mut cells = vec![true; shown];
        cells.extend(vec![false; gap]);
        cells.extend(vec![true; 60 - shown - gap]);
        cells
    };
    let read = || async {
        h.service
            .overview(&actor(HOME), &OverviewFilter::default(), first_page())
            .await
            .unwrap()
    };

    // Never ran: only the last five minutes.
    let never = read().await;
    assert_eq!(never.rollup_lag, None);
    assert_eq!(never.strip_provisional_from, at(-4 * 60));
    assert_eq!(strip_of(&never), cells(0, 55));

    // Half an hour behind: the minutes rolled up, a gap, the last five.
    h.store.set_rolled_up_to(Some(at(-30 * 60)));
    let behind = read().await;
    assert_eq!(behind.rollup_lag, Some(SignedDuration::from_mins(30)));
    assert_eq!(behind.strip_provisional_from, at(-4 * 60));
    assert_eq!(strip_of(&behind), cells(29, 26));

    // Caught up: every minute, provisional only from where the rollup stopped.
    h.store.set_rolled_up_to(Some(at(-2 * 60)));
    let caught_up = read().await;
    assert_eq!(caught_up.rollup_lag, Some(SignedDuration::from_mins(2)));
    assert_eq!(caught_up.strip_provisional_from, at(-2 * 60));
    assert_eq!(strip_of(&caught_up), cells(60, 0));
}

// --- history ------------------------------------------------------------------------------------

#[tokio::test]
async fn every_cell_of_a_timeline_carries_the_reason_its_status_was_entered_for() {
    let h = harness();
    // Down from before the range, up at minute 2, down again at minute 4.
    h.store.add_change(
        tenant(HOME),
        change(
            Uuid::from_u128(1),
            21,
            Status::Up,
            Status::Down,
            at(-7_200),
            "503 from the origin",
        ),
    );
    h.store.add_change(
        tenant(HOME),
        change(
            Uuid::from_u128(2),
            21,
            Status::Down,
            Status::Up,
            at(-3_600 + 150),
            "all checks pass",
        ),
    );
    h.store.add_change(
        tenant(HOME),
        change(
            Uuid::from_u128(3),
            21,
            Status::Up,
            Status::Down,
            at(-3_600 + 250),
            "playlist stalled for 30 s",
        ),
    );
    for minute in 0..6 {
        let status = match minute {
            0 | 1 => Status::Down,
            2 | 3 => Status::Up,
            _ => Status::Down,
        };
        h.store.add_bucket(
            tenant(HOME),
            Resolution::Minute,
            bucket(21, at(-3_600 + minute * 60), Some(status)),
        );
    }
    let timeline = h
        .service
        .timeline(
            &actor(HOME),
            endpoint_id(21),
            TimelineResolution::Minute,
            Some(at(-3_600)),
            Some(at(0)),
        )
        .await
        .unwrap();
    let reasons: Vec<_> = timeline
        .cells
        .iter()
        .map(|cell| cell.reason.as_deref().unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            "503 from the origin",
            "503 from the origin",
            "all checks pass",
            "all checks pass",
            "playlist stalled for 30 s",
            "playlist stalled for 30 s",
        ]
    );
    assert!(!timeline.truncated);

    // A range longer than the resolution allows is refused, naming the bound.
    let too_long = h
        .service
        .timeline(
            &actor(HOME),
            endpoint_id(21),
            TimelineResolution::Poll,
            Some(at(-7_200)),
            Some(at(0)),
        )
        .await;
    let Err(AppError::Validation(errors)) = too_long else {
        panic!("{too_long:?}");
    };
    assert_eq!(
        errors.as_slice()[0].reason,
        "the range from from to to can be at most 1 hour"
    );
}

#[tokio::test]
async fn a_timeline_at_poll_resolution_keeps_the_newest_rounds_when_too_many() {
    let store = Arc::new(InMemoryStatusStore::default());
    store.add_endpoint(
        tenant(HOME),
        endpoint(21, 10, "backup", Status::Up, "all checks pass"),
    );
    for second in 0..5 {
        store.add_poll(
            tenant(HOME),
            endpoint_id(21),
            poll(at(-100 + second), Status::Up, false),
        );
    }
    let service = StatusService::new(
        store.clone(),
        no_secrets(),
        Arc::new(FixedClock::at(at(0))),
        StatusSettings {
            max_timeline_polls: 3,
            ..StatusSettings::default()
        },
    );
    let timeline = service
        .timeline(
            &actor(HOME),
            endpoint_id(21),
            TimelineResolution::Poll,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(timeline.truncated);
    let starts: Vec<_> = timeline.cells.iter().map(|cell| cell.start).collect();
    assert_eq!(starts, [at(-98), at(-97), at(-96)]);
    // Up to 3,601 rounds are read for a timeline: their status and counts, never their reads.
    assert_eq!(store.full_poll_reads(), 0);
}

#[tokio::test]
async fn the_request_log_says_when_more_rows_follow() {
    let h = harness();
    for second in 0..3 {
        h.store.add_poll(
            tenant(HOME),
            endpoint_id(21),
            poll(at(-10 + second), Status::Down, false),
        );
    }
    let first = h
        .service
        .polls(&actor(HOME), endpoint_id(21), None, None, None, 2)
        .await
        .unwrap();
    assert!(first.more);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.items[0].observed_at, at(-8));
    let all = h
        .service
        .polls(&actor(HOME), endpoint_id(21), None, None, None, 3)
        .await
        .unwrap();
    assert!(!all.more);
    let elsewhere = h
        .service
        .polls(&actor(OTHER), endpoint_id(21), None, None, None, 3)
        .await;
    assert!(matches!(elsewhere, Err(AppError::NotFound { .. })));
}

/// A value of the auth profile below, long enough to be scrubbed.
const SECRET: &str = "s3cr3t-T0ken/value";

#[tokio::test]
async fn the_request_log_and_the_newest_reads_are_scrubbed_of_the_endpoints_secret_values() {
    let monitoring = Arc::new(InMemoryMonitoringStore::default());
    let cipher = Arc::new(FakeCipher::default());
    let clock = Arc::new(FixedClock::at(at(0)));
    let admin = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(1)),
        Role::Admin,
    );
    let profile = AuthProfileService::new(
        monitoring.clone(),
        cipher.clone(),
        clock.clone(),
        Arc::new(SequentialIds::default()),
    )
    .create(
        &admin,
        CreateAuthProfile {
            name: AuthProfileName::parse("CDN token").unwrap(),
            allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
            credential: Credential::Static(
                StaticCredential::new(
                    Vec::new(),
                    vec![("token".to_owned(), SecretString::from(SECRET))],
                    Vec::new(),
                    None,
                )
                .unwrap(),
            ),
        },
    )
    .await
    .unwrap();
    let store = Arc::new(InMemoryStatusStore::default());
    let mut protected = endpoint(21, 10, "backup", Status::Down, "playlist_stalled");
    protected.auth_profile_id = Some(profile.id());
    store.add_endpoint(tenant(HOME), protected);
    // Where an agent's redaction can miss a value: an echoed URL, a redirect, an error.
    let encoded = "s3cr3t-T0ken%2Fvalue";
    let url = format!("https://cdn.example.com/live/720p.m3u8?token={encoded}");
    let mut round = poll(at(-10), Status::Down, true);
    round.ladder = Some(json!({ "request": { "url": url } }));
    round.renditions = vec![json!({
        "request": { "redirects": [{ "status": 302, "to": url }] },
        "outcome": { "failed": { "kind": "network", "detail": format!("refused {SECRET}") } },
    })];
    store.add_poll(tenant(HOME), endpoint_id(21), round);
    store.add_sample(
        tenant(HOME),
        endpoint_id(21),
        SampleRow {
            observed_at: at(-10),
            agent: AgentId::from_uuid(Uuid::from_u128(0xa1)),
            generation: 1,
            rendition: "720p.m3u8".to_owned(),
            sequence: 7,
            segment_duration_ms: 6_000.0,
            failure: Some(json!({ "kind": "timeout", "detail": format!("{SECRET} timed out") })),
            time_to_first_byte_ms: None,
            total_ms: None,
            bytes: 0,
            speed_ratio: None,
            request: Some(json!({ "url": url })),
        },
    );
    let service = StatusService::new(
        store,
        Arc::new(RecordScrubber::new(monitoring, cipher)),
        clock,
        StatusSettings::default(),
    );
    let polls = service
        .polls(&actor(HOME), endpoint_id(21), None, None, None, 10)
        .await
        .unwrap();
    let samples = service
        .samples(&actor(HOME), endpoint_id(21), None, None, None, 10)
        .await
        .unwrap();
    let detail = service
        .endpoint(&actor(HOME), endpoint_id(21))
        .await
        .unwrap();
    for (what, shown) in [
        ("polls", format!("{:?}", polls.items)),
        ("samples", format!("{:?}", samples.items)),
        ("newest poll", format!("{:?}", detail.newest_poll)),
        ("newest ladder", format!("{:?}", detail.newest_ladder)),
    ] {
        assert!(
            !shown.contains("s3cr3t"),
            "{what} shows the secret: {shown}"
        );
        assert!(shown.contains("REDACTED"), "{what}: {shown}");
    }
    assert_eq!(
        polls.items[0].ladder,
        Some(json!({ "request": {
            "url": "https://cdn.example.com/live/720p.m3u8?token=REDACTED"
        } }))
    );
}

// --- live events ----------------------------------------------------------------------------------

/// A UUIDv7 taken `seconds` after the fixed start.
fn id_at(seconds: i64, n: u8) -> Uuid {
    let millis = u64::try_from(at(seconds).as_millisecond()).unwrap();
    uuid::Builder::from_unix_timestamp_millis(millis, &[n; 10]).into_uuid()
}

/// A change of endpoint `endpoint`.
fn event_of(id: Uuid, tenant_n: u128, endpoint: u128) -> StatusEvent {
    StatusEvent {
        tenant_id: tenant(tenant_n),
        change: change(
            id,
            endpoint,
            Status::Up,
            Status::Down,
            at(0),
            "503 from the origin",
        ),
        endpoint: StatusNow {
            status: Status::Down,
            since: Some(at(0)),
            version: 6,
        },
        endpoint_reason: "manifest_unreachable: 503 from the origin".to_owned(),
        channel: StatusNow {
            status: Status::Down,
            since: Some(at(0)),
            version: 4,
        },
    }
}

fn events(
    feed: &Arc<FakeStatusFeed>,
    clock: &Arc<FixedClock>,
    settings: EventSettings,
) -> StatusEvents {
    StatusEvents::new(feed.clone(), clock.clone(), settings)
}

#[tokio::test]
async fn a_follower_resumes_from_shortly_before_its_last_event_and_never_skips_one() {
    let feed = Arc::new(FakeStatusFeed::default());
    let clock = Arc::new(FixedClock::at(at(120)));
    let settings = EventSettings::default();
    // Seen by the follower: `last`. Committed out of order around it: `early` took its id a
    // little before `last` but committed after it was sent; `old` is from before the lookback.
    let old = id_at(-300, 1);
    let early = id_at(59, 2);
    let last = id_at(60, 3);
    let later = id_at(90, 4);
    for (endpoint, id) in (21..).zip([old, early, last, later]) {
        feed.commit(event_of(id, HOME, endpoint));
    }
    feed.commit(event_of(id_at(95, 5), OTHER, 30));
    let events = events(&feed, &clock, settings);

    let tenant_home = events.follower(&actor(HOME)).unwrap();
    let resume = events
        .resume(tenant_home, Some(&last.to_string()))
        .await
        .unwrap();
    let Resume::Replay(replayed) = resume else {
        panic!("{resume:?}");
    };
    let ids: Vec<_> = replayed.iter().map(FeedEvent::id).collect();
    assert_eq!(ids, [early, later], "the last event itself is left out");

    assert_eq!(
        events.resume(tenant_home, None).await.unwrap(),
        Resume::Fresh
    );
    assert_eq!(
        events.resume(tenant_home, Some("  ")).await.unwrap(),
        Resume::Fresh
    );
}

#[tokio::test]
async fn a_follower_too_far_behind_is_told_to_reload_never_given_a_partial_replay() {
    let feed = Arc::new(FakeStatusFeed::default());
    let clock = Arc::new(FixedClock::at(at(3_600)));
    let settings = EventSettings {
        lookback: SignedDuration::from_secs(1),
        max_replay: 2,
        ..EventSettings::default()
    };
    for n in 1..=3 {
        feed.commit(event_of(
            id_at(3_500 + i64::from(n), n),
            HOME,
            20 + u128::from(n),
        ));
    }
    let events = events(&feed, &clock, settings);
    let home = tenant(HOME);
    let cases = [
        (Some("not-an-id".to_owned()), ResyncReason::UnknownEventId),
        // A version 4 id names no time.
        (
            Some(Uuid::from_u128(0x4000_8000_0000_0001).to_string()),
            ResyncReason::UnknownEventId,
        ),
        (Some(id_at(0, 9).to_string()), ResyncReason::TooOld),
        (Some(id_at(3_400, 9).to_string()), ResyncReason::TooMany),
    ];
    for (last, reason) in cases {
        assert_eq!(
            events.resume(home, last.as_deref()).await.unwrap(),
            Resume::Resync(reason),
            "{last:?}"
        );
    }
    // From the last of them, a second back: one change to replay, which fits.
    let fits = events
        .resume(home, Some(&id_at(3_503, 3).to_string()))
        .await
        .unwrap();
    assert_eq!(
        fits,
        Resume::Replay(vec![FeedEvent::Status(event_of(id_at(3_502, 2), HOME, 22))])
    );
}

/// An incident flips many endpoints, many times. A resume replays the newest change of each
/// endpoint (each carries the status now, so the ones before it add nothing), and only the
/// changes after the last event count toward the limit: those of the lookback before it are
/// there in case one committed late, and are mostly repeats.
#[tokio::test]
async fn a_resume_replays_each_endpoints_newest_change_and_counts_only_those_after_the_last() {
    let feed = Arc::new(FakeStatusFeed::default());
    let clock = Arc::new(FixedClock::at(at(120)));
    let settings = EventSettings {
        max_replay: 2,
        ..EventSettings::default()
    };
    // In the lookback before the last event: endpoint 31 three times, 32 once.
    for (n, (seconds, endpoint)) in [(10, 31), (20, 31), (25, 31), (30, 32)]
        .into_iter()
        .enumerate()
    {
        feed.commit(event_of(
            id_at(seconds, u8::try_from(n).unwrap()),
            HOME,
            endpoint,
        ));
    }
    let last = id_at(60, 9);
    feed.commit(event_of(last, HOME, 33));
    // After it: endpoint 34 twice, 35 once; two endpoints in all, as many as a resume takes.
    let after = [id_at(70, 10), id_at(80, 11), id_at(90, 12)];
    for (id, endpoint) in after.into_iter().zip([34, 34, 35]) {
        feed.commit(event_of(id, HOME, endpoint));
    }
    let events = events(&feed, &clock, settings);
    let resume = events
        .resume(tenant(HOME), Some(&last.to_string()))
        .await
        .unwrap();
    let Resume::Replay(replayed) = resume else {
        panic!("{resume:?}");
    };
    let ids: Vec<_> = replayed.iter().map(FeedEvent::id).collect();
    assert_eq!(ids, [id_at(25, 2), id_at(30, 3), after[1], after[2]]);

    // A third endpoint changing after the last event is one more than a resume takes.
    feed.commit(event_of(id_at(100, 13), HOME, 36));
    assert_eq!(
        events
            .resume(tenant(HOME), Some(&last.to_string()))
            .await
            .unwrap(),
        Resume::Resync(ResyncReason::TooMany)
    );
}

#[tokio::test]
async fn after_losing_its_connection_the_listener_replays_the_followed_tenants_gap_or_asks_all_to_reload()
 {
    let feed = Arc::new(FakeStatusFeed::default());
    let clock = Arc::new(FixedClock::at(at(600)));
    let settings = EventSettings {
        max_gap_replay: 3,
        ..EventSettings::default()
    };
    let both = [tenant(HOME), tenant(OTHER)];
    feed.commit_unannounced(event_of(id_at(500, 1), HOME, 21));
    feed.commit_unannounced(event_of(id_at(510, 2), OTHER, 30));
    let events = events(&feed, &clock, settings);
    let GapReplay::Replay(missed) = events.missed_since(at(505), &both).await.unwrap() else {
        panic!("not replayed");
    };
    assert_eq!(
        missed.len(),
        2,
        "from a lookback before the last good moment"
    );
    for n in 3..=4 {
        feed.commit_unannounced(event_of(
            id_at(520 + i64::from(n), n),
            HOME,
            20 + u128::from(n),
        ));
    }
    assert_eq!(
        events.missed_since(at(505), &both).await.unwrap(),
        GapReplay::Resync
    );
    // The busy tenant is followed nowhere here: its changes are not read, so they neither
    // reach the others nor count toward the limit.
    assert_eq!(
        events
            .missed_since(at(505), &[tenant(OTHER)])
            .await
            .unwrap(),
        GapReplay::Replay(vec![FeedEvent::Status(event_of(id_at(510, 2), OTHER, 30))])
    );
    // Nobody followed: nothing to read.
    assert_eq!(
        events.missed_since(at(505), &[]).await.unwrap(),
        GapReplay::Replay(Vec::new())
    );
    assert_eq!(
        events.missed_since(at(-3_600), &both).await.unwrap(),
        GapReplay::Resync
    );
}

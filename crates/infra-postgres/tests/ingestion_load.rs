//! What ingestion costs under an agent's real load, with warm state (ADR 0015). A measurement,
//! not a check: ignored by default, it prints its numbers.
//!
//! It seeds endpoints whose stored memory is at steady state for an eight-rendition ladder (five
//! video, two audio, one subtitle) at a 2 s target duration with EXT-X-PROGRAM-DATE-TIME, so each
//! rendition's memory carries its whole live-edge history (150 target durations of lag samples).
//! The warm-up goes through ingestion itself, so the memory is exactly what production stores.
//! Then it feeds the real ingest service, built as the server builds it (its scrubber included, so
//! the scrub's cost is in the figures), over the real PostgreSQL adapter the batches the agent
//! forms (its uploader's cut, replayed here as `AgentCut`: a batch once the oldest observation
//! waiting has waited 2 s, the endpoints oldest first, each one report of its 2 s window, up to
//! the protocol's 500 a batch; in a backlog every observation waits at once and each report runs
//! on past its window up to 20), one batch in flight, as fast as ingestion takes them. That rate
//! against the load is the headroom. The agent's own tests (`crates/agent/tests/uploader.rs`)
//! measure the shapes its uploader cuts from the same load: 8.0 observations a report and 62
//! reports a batch live, about 16 a report in a backlog; this prints the shapes it replays.
//!
//! The load: every endpoint reads all eight renditions each target duration and samples each
//! rendition once a minute (the standard profile), and reads the ladder every 30 s. With audio
//! half a target duration apart from video (the worst case for reports per second) that is about
//! 4.17 observations a second per endpoint in two rounds, so 300 endpoints send about 1,250
//! observations a second; the agent reports each endpoint about once every 2 s, about 150
//! reports a second (before option 1, a cut at 200 in arrival order made about 310).
//!
//! Where the time goes: statements per report and the client time of each (sqlx's own timing,
//! collected during a short profiled phase), the round trip of `select 1`, what the ingesting
//! sessions were doing (sampled from `pg_stat_activity`), `EXPLAIN (ANALYZE, BUFFERS)` of the
//! state write, the stored memory's size, and the in-process cost of decoding and encoding it.
//!
//! Run it in a release build against a database of its own, which it empties first (its name must
//! end in `_bench`):
//!
//! ```text
//! sqlx database create --database-url postgres://stonefly:stonefly@localhost:55432/stonefly_bench
//! STONEFLY_BENCH_DATABASE_URL=postgres://stonefly:stonefly@localhost:55432/stonefly_bench \
//!   cargo test --release -p stonefly-infra-postgres --test ingestion_load -- --ignored --nocapture
//! ```
//!
//! Settings (environment): `STONEFLY_BENCH_ENDPOINTS` (300), `STONEFLY_BENCH_SECONDS` of stream
//! time per throughput phase (60), `STONEFLY_BENCH_DRAIN_SECONDS` of backlog to drain for real at
//! the end (0: computed from the measured rate instead), `STONEFLY_BENCH_CONNECTIONS` ingestion may
//! hold at once (8), `STONEFLY_BENCH_CONCURRENCY` reports of one batch at once (as many),
//! `STONEFLY_BENCH_POOL` connections (two more), `STONEFLY_BENCH_WORKERS` runtime threads (4),
//! `STONEFLY_BENCH_REPORT` observations a backlog report runs to (20, the agent's),
//! `STONEFLY_BENCH_BEFORE` (`true` also runs the cut before option 1),
//! `STONEFLY_BENCH_EXTRA_REPORTS` other backlog report limits (`8,40`; none),
//! `STONEFLY_BENCH_EXTRA_CUTS` cuts in arrival order of other sizes (`2500,10000`; none) and
//! `STONEFLY_BENCH_CREDENTIAL` (1): every endpoint uses one auth profile with a static
//! credential (a query parameter, a header, a cookie and a bearer token), so ingestion opens and
//! looks for its values in every record, as it does for a tokenised stream; 0 for none.
//!
//! The scrub's in-process cost alone, which needs no database, is its own measurement:
//!
//! ```text
//! cargo test --release -p stonefly-infra-postgres --test ingestion_load \
//!   what_the_ingestion_scrub_costs_per_report -- --ignored --nocapture
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a measurement: it prints its numbers and panics on a broken setup"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use stonefly_application::agents::{AgentPrincipal, AgentService, AgentSettings};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{RendezvousPlanner, RetentionPlan};
use stonefly_application::ingest::{
    BatchInput, IngestService, IngestWindow, judge_report, scrub_report,
};
use stonefly_application::monitoring::{
    AuthProfileService, CreateAuthProfile, IngestScrubber, ProbeSecrets, Redactor, Scrub,
};
use stonefly_application::ports::{
    AgentCap, AgentRegistration, AgentRepository, AgentToken, AgentTokenRepository,
    AssignmentStore, ChannelRepository, LadderInput, PartitionStore, PollInput, ReadInput,
    RegisterOutcome, ReportInput, SampleInput, TenantRepository, TokenHash, WriteOutcome,
};
use stonefly_application::system::UuidV7Generator;
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileId, AuthProfileName, Channel, ChannelId, ChannelName, Credential,
    Endpoint, EndpointId, EndpointName, EndpointSource, Labels, NewChannel, NewEndpoint,
    PlaybackUrl, ProbeProfileId, StaticCredential, StreamFormat,
};
use stonefly_domain::probe::{
    EndpointState, LadderOutcome, LadderRead, LadderSnapshot, ProfileKind, ReadOutcome,
    RenditionKey, RenditionRead, RenditionSnapshot, SampleOutcome, SegmentSample,
};
use stonefly_infra_postgres::{
    DbConfig, PgAgentRepository, PgAgentTokenRepository, PgAuthProfileRepository,
    PgChannelRepository, PgEngineStore, PgIngestStore, PgProbeTestRepository, PgTenantRepository,
    connect_lazy,
};
use stonefly_protocol as protocol;
use stonefly_testkit::{FakeCipher, FixedClock};
use tracing_subscriber::layer::{Context, SubscriberExt};
use uuid::Uuid;

// --- the stream ---------------------------------------------------------------------------

/// Target and segment duration, in seconds.
const TD: f64 = 2.0;
/// A segment is listed this long after it ends (packaging and publishing).
const PUBLISH_DELAY: f64 = 0.3;
const FIRST_SEQUENCE: u64 = 1_000_000;
const VIDEO: [&str; 5] = [
    "video/1080p.m3u8",
    "video/720p.m3u8",
    "video/540p.m3u8",
    "video/360p.m3u8",
    "video/234p.m3u8",
];
const AUDIO: [&str; 2] = ["audio/en.m3u8", "audio/es.m3u8"];
const SUBTITLES: &str = "subtitles/en.m3u8";
/// Rounds between ladder reads: every 30 s.
const LADDER_EVERY: u64 = 15;
/// Each rendition is sampled once a minute, the eight staggered across it.
const SAMPLE_EVERY: f64 = 60.0;
/// Observations a second per busy endpoint at TD 2 s: 8 reads a TD, a ladder read every 30 s,
/// 8 samples a minute.
const PER_ENDPOINT_RATE: f64 = 8.0 / TD + 1.0 / 30.0 + 8.0 / 60.0;

/// 2027-01-15T08:00:00Z: stream time 0.
fn base() -> Timestamp {
    Timestamp::constant(1_800_000_000, 0)
}

fn at(seconds: f64) -> Timestamp {
    base()
        .checked_add(SignedDuration::from_nanos((seconds * 1e9).round() as i64))
        .unwrap()
}

fn renditions() -> Vec<&'static str> {
    VIDEO
        .iter()
        .chain(AUDIO.iter())
        .copied()
        .chain([SUBTITLES])
        .collect()
}

/// The newest segment a read starting at `t` lists.
fn newest_at(t: f64) -> u64 {
    FIRST_SEQUENCE + ((t - PUBLISH_DELAY) / TD - 1.0).floor() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phasing {
    /// Every playlist updates at the same moment: one round of eight reads a target duration.
    InStep,
    /// Audio half a target duration after video: two rounds a target duration (six and two).
    AudioApart,
}

/// One thing the agent's uploader queues: a reload round or a segment sample.
#[derive(Debug, Clone)]
enum Item {
    Round {
        endpoint: usize,
        at: f64,
        ladder: bool,
        renditions: Vec<&'static str>,
    },
    Sample {
        endpoint: usize,
        at: f64,
        rendition: &'static str,
    },
}

impl Item {
    fn at(&self) -> f64 {
        match self {
            Self::Round { at, .. } | Self::Sample { at, .. } => *at,
        }
    }

    fn endpoint(&self) -> usize {
        match self {
            Self::Round { endpoint, .. } | Self::Sample { endpoint, .. } => *endpoint,
        }
    }

    fn observations(&self) -> usize {
        match self {
            Self::Round {
                ladder, renditions, ..
            } => usize::from(*ladder) + renditions.len(),
            Self::Sample { .. } => 1,
        }
    }
}

/// Every endpoint's rounds and samples in `[from, to)`, in the order the agent queues them.
fn items(endpoints: usize, phasing: Phasing, from: f64, to: f64) -> Vec<Item> {
    let all = renditions();
    let mut items = Vec::new();
    for endpoint in 0..endpoints {
        // Spread evenly over a target duration, so endpoints do not report in lockstep.
        let phase = TD * endpoint as f64 / endpoints as f64;
        let first = ((from - phase) / TD).ceil().max(0.0) as u64;
        let mut k = first;
        loop {
            let t = phase + k as f64 * TD;
            if t >= to {
                break;
            }
            let mut round: Vec<&'static str> = VIDEO.to_vec();
            round.push(SUBTITLES);
            match phasing {
                Phasing::InStep => round.extend(AUDIO),
                Phasing::AudioApart => {
                    let audio = t + TD / 2.0;
                    if audio < to {
                        items.push(Item::Round {
                            endpoint,
                            at: audio,
                            ladder: false,
                            renditions: AUDIO.to_vec(),
                        });
                    }
                }
            }
            items.push(Item::Round {
                endpoint,
                at: t,
                ladder: k.is_multiple_of(LADDER_EVERY),
                renditions: round,
            });
            k += 1;
        }
        for (i, rendition) in all.iter().enumerate() {
            let offset = phase + i as f64 * SAMPLE_EVERY / all.len() as f64;
            let mut j = ((from - offset) / SAMPLE_EVERY).ceil().max(0.0) as u64;
            loop {
                let t = offset + j as f64 * SAMPLE_EVERY;
                if t >= to {
                    break;
                }
                items.push(Item::Sample {
                    endpoint,
                    at: t,
                    rendition,
                });
                j += 1;
            }
        }
    }
    items.sort_by(|a, b| {
        a.at()
            .total_cmp(&b.at())
            .then(a.endpoint().cmp(&b.endpoint()))
    });
    items
}

fn record(url: String, bytes: u64, elapsed_ms: i64) -> protocol::RequestRecord {
    let header = |name: &str, value: &str| protocol::Header {
        name: name.to_owned(),
        value: value.to_owned(),
    };
    protocol::RequestRecord {
        url,
        status: Some(200),
        server_ip: Some("203.0.113.24".parse().unwrap()),
        time_to_first_byte: Some(SignedDuration::from_millis(elapsed_ms / 2)),
        elapsed: SignedDuration::from_millis(elapsed_ms),
        bytes,
        headers: vec![
            header("age", "1"),
            header("cache-control", "max-age=1"),
            header("content-type", "application/vnd.apple.mpegurl"),
            header("x-cache", "Hit from cloudfront"),
        ],
        redirects: Vec::new(),
    }
}

fn url(endpoint: usize, path: &str) -> String {
    format!("https://cdn.example.com/live/job-{endpoint:04}/us-east-1/{path}?token=REDACTED")
}

fn snapshot(t: f64) -> RenditionSnapshot {
    let newest = newest_at(t);
    let start = (newest - FIRST_SEQUENCE) as f64 * TD;
    RenditionSnapshot {
        target_duration: SignedDuration::from_secs(2),
        newest_sequence: newest,
        segment_count: 6,
        newest_segment_duration: SignedDuration::from_millis(2_002),
        newest_segment_start: Some(at(start)),
        mean_segment_duration: SignedDuration::from_millis(2_000),
        cadence_spread: Some(SignedDuration::from_millis(4)),
        ended: false,
        gaps: None,
        timeline_breaks: Vec::new(),
        timeline_breaks_known_from: newest - 5,
        spec_warnings: Vec::new(),
        longest_segment_duration: None,
        skipped_segments: None,
    }
}

/// One endpoint's items of a batch as the agent sends them.
fn wire_report(endpoint: usize, items: &[&Item]) -> protocol::EndpointReport {
    let mut polls = Vec::new();
    let mut samples = Vec::new();
    for item in items {
        match item {
            Item::Round {
                at: t,
                ladder,
                renditions: names,
                ..
            } => {
                let ladder = ladder.then(|| {
                    let read = LadderRead {
                        started_at: at(*t),
                        outcome: LadderOutcome::Ok(LadderSnapshot {
                            renditions: renditions()
                                .into_iter()
                                .map(|name| RenditionKey::parse(name).unwrap())
                                .collect(),
                            spec_warnings: Vec::new(),
                        }),
                    };
                    protocol::LadderRead::from_domain(
                        &read,
                        Some(record(url(endpoint, "master.m3u8"), 1_400, 30)),
                    )
                });
                let reads = names
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let elapsed = 30 + 4 * i as i64;
                        let read = RenditionRead {
                            rendition: RenditionKey::parse(name).unwrap(),
                            started_at: at(*t),
                            elapsed: SignedDuration::from_millis(elapsed),
                            outcome: ReadOutcome::Ok(snapshot(*t)),
                        };
                        protocol::RenditionRead::from_domain(
                            &read,
                            Some(record(url(endpoint, name), 720, elapsed)),
                        )
                    })
                    .collect();
                polls.push(protocol::Poll {
                    ladder,
                    renditions: reads,
                });
            }
            Item::Sample {
                at: t, rendition, ..
            } => {
                let sequence = newest_at(*t);
                let sample = SegmentSample {
                    rendition: RenditionKey::parse(rendition).unwrap(),
                    sequence,
                    started_at: at(*t),
                    segment_duration: SignedDuration::from_millis(2_002),
                    outcome: SampleOutcome::Downloaded {
                        time_to_first_byte: SignedDuration::from_millis(25),
                        total: SignedDuration::from_millis(240),
                        bytes: 1_100_000,
                    },
                };
                let segment = rendition.replace(".m3u8", &format!("/{sequence}.ts"));
                samples.push(protocol::Sample::from_domain(
                    &sample,
                    Some(record(url(endpoint, &segment), 1_100_000, 240)),
                ));
            }
        }
    }
    protocol::EndpointReport {
        endpoint_id: endpoint_uuid(endpoint),
        generation: 1,
        clock_offset: Some(SignedDuration::ZERO),
        polls,
        samples,
    }
}

/// The transport's conversion (`stonefly_api::agent::convert::report`), repeated here: a
/// report as the application ingests it.
fn report_input(report: &protocol::EndpointReport) -> ReportInput {
    let observations = report.observations().unwrap();
    let mut ladders = observations.ladder_reads.into_iter();
    let mut reads = observations.rendition_reads.into_iter();
    let polls = report
        .polls
        .iter()
        .map(|poll| PollInput {
            ladder: poll.ladder.as_ref().map(|sent| LadderInput {
                read: ladders.next().unwrap(),
                stored: serde_json::to_value(sent).unwrap(),
                bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
            }),
            renditions: poll
                .renditions
                .iter()
                .map(|sent| ReadInput {
                    read: reads.next().unwrap(),
                    stored: serde_json::to_value(sent).unwrap(),
                    bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
                })
                .collect(),
        })
        .collect();
    let samples = report
        .samples
        .iter()
        .zip(observations.segment_samples)
        .map(|(sent, sample)| SampleInput {
            sample,
            request: sent
                .request
                .as_ref()
                .map(|request| serde_json::to_value(request).unwrap()),
            bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
        })
        .collect();
    ReportInput {
        endpoint_id: EndpointId::from_uuid(report.endpoint_id),
        generation: report.generation,
        clock_offset: report.clock_offset,
        polls,
        samples,
    }
}

/// A batch as the agent forms it: one report per endpoint, in the order the batch takes the
/// endpoints, each with its items in time order.
struct Batch {
    wire: protocol::ObservationBatch,
    observations: usize,
    /// Stream time of its newest item.
    newest: f64,
    /// Stream time the agent sends it, when the cut says (the agent's cut does).
    sent_at: Option<f64>,
}

fn batch_of(items: &[&Item], sent_at: Option<f64>) -> Batch {
    let mut order = Vec::new();
    let mut by_endpoint: HashMap<usize, Vec<&Item>> = HashMap::new();
    for item in items {
        by_endpoint
            .entry(item.endpoint())
            .or_insert_with(|| {
                order.push(item.endpoint());
                Vec::new()
            })
            .push(item);
    }
    let reports = order
        .iter()
        .map(|endpoint| wire_report(*endpoint, &by_endpoint[endpoint]))
        .collect();
    Batch {
        wire: protocol::ObservationBatch {
            agent_id: AGENT,
            batch_id: Uuid::now_v7(),
            reports,
        },
        observations: items.iter().map(|item| item.observations()).sum(),
        newest: items.iter().map(|item| item.at()).fold(0.0, f64::max),
        sent_at,
    }
}

/// One batch a cut planned: its items, as indices into the phase's queue, and the stream time
/// the agent sends it, when the cut says (the agent's cut does).
struct Planned {
    items: Vec<usize>,
    sent_at: Option<f64>,
}

/// The agent's cut before option 1: items from the front of the queue up to `most`
/// observations (always at least one), whatever their endpoints. Kept to price it against the
/// agent's cut on the same server.
fn in_arrival_order(queue: &[Item], most: usize) -> Vec<Planned> {
    let mut planned = Vec::new();
    let mut start = 0;
    while start < queue.len() {
        let mut count = 0;
        let mut end = start;
        while end < queue.len() {
            let size = queue[end].observations();
            if end > start && count + size > most {
                break;
            }
            count += size;
            end += 1;
        }
        planned.push(Planned {
            items: (start..end).collect(),
            sent_at: None,
        });
        start = end;
    }
    planned
}

/// The agent's uploader (`crates/agent/src/uploader.rs`): a batch goes once the oldest item
/// waiting has waited `FLUSH` seconds, and takes the endpoints in the order of the oldest item
/// each has waiting, each one report of its items from the oldest on: whole while they arrived
/// within `FLUSH` of its oldest (its window), then on while the report carries at most
/// `report` observations, up to `MAX_OBSERVATIONS_PER_BATCH` a batch. Items are indices into
/// one phase's queue, which is in arrival order.
struct AgentCut<'a> {
    items: &'a [Item],
    report: usize,
    queues: HashMap<usize, VecDeque<usize>>,
    /// Endpoints with items waiting, by the index of their oldest.
    order: BTreeSet<(usize, usize)>,
}

/// How long the agent's uploader gathers an endpoint's observations (`flush_after`).
const FLUSH: f64 = 2.0;

impl<'a> AgentCut<'a> {
    fn new(items: &'a [Item], report: usize) -> Self {
        Self {
            items,
            report,
            queues: HashMap::new(),
            order: BTreeSet::new(),
        }
    }

    fn arrive(&mut self, index: usize) {
        let endpoint = self.items[index].endpoint();
        let queue = self.queues.entry(endpoint).or_default();
        if queue.is_empty() {
            self.order.insert((index, endpoint));
        }
        queue.push_back(index);
    }

    fn oldest(&self) -> Option<usize> {
        self.order.first().map(|(index, _)| *index)
    }

    fn take(&mut self, sent_at: Option<f64>) -> Planned {
        let most = protocol::MAX_OBSERVATIONS_PER_BATCH;
        let mut taken: Vec<usize> = Vec::new();
        let mut count = 0;
        let endpoints: Vec<usize> = self.order.iter().map(|(_, endpoint)| *endpoint).collect();
        'endpoints: for endpoint in endpoints {
            let mut report = 0;
            let mut window_ends = f64::INFINITY;
            while let Some(&index) = self.queues.get(&endpoint).and_then(VecDeque::front) {
                let item = &self.items[index];
                let size = item.observations();
                if report > 0 && item.at() > window_ends && report + size > self.report {
                    continue 'endpoints;
                }
                if !taken.is_empty() && count + size > most {
                    break 'endpoints;
                }
                let queue = self.queues.get_mut(&endpoint).unwrap();
                queue.pop_front();
                self.order.remove(&(index, endpoint));
                match queue.front() {
                    Some(next) => {
                        self.order.insert((*next, endpoint));
                    }
                    None => {
                        self.queues.remove(&endpoint);
                    }
                }
                if report == 0 {
                    window_ends = item.at() + FLUSH;
                }
                report += size;
                count += size;
                taken.push(index);
            }
        }
        Planned {
            items: taken,
            sent_at,
        }
    }
}

/// The agent's batches of a phase. Live, items arrive at their stream time and a batch goes
/// once the oldest waiting has waited `FLUSH` (ingestion taking each before the next, as one
/// that keeps up does); in a backlog every item waits at once.
fn agent_batches(items: &[Item], report: usize, backlog: bool) -> Vec<Planned> {
    let mut cut = AgentCut::new(items, report);
    let mut planned = Vec::new();
    if backlog {
        for index in 0..items.len() {
            cut.arrive(index);
        }
        while cut.oldest().is_some() {
            planned.push(cut.take(None));
        }
        return planned;
    }
    let mut next = 0;
    let mut now = f64::NEG_INFINITY;
    loop {
        if cut.oldest().is_none() {
            if next == items.len() {
                return planned;
            }
            cut.arrive(next);
            next += 1;
        }
        let Some(oldest) = cut.oldest() else {
            continue;
        };
        now = now.max(items[oldest].at() + FLUSH);
        while next < items.len() && items[next].at() <= now {
            cut.arrive(next);
            next += 1;
        }
        planned.push(cut.take(Some(now)));
    }
}

// --- the server ------------------------------------------------------------------------------

const AGENT: Uuid = Uuid::from_u128(0x40);
const TENANT: Uuid = Uuid::from_u128(1);
const TOKEN: Uuid = Uuid::from_u128(0x30);
const APPLICATION: &str = "stonefly-ingest-bench";
/// Endpoints per channel: a stream seen through a few CDNs.
const PER_CHANNEL: usize = 3;

fn endpoint_uuid(endpoint: usize) -> Uuid {
    Uuid::from_u128(0x1000_0000 + endpoint as u128)
}

fn channel_uuid(channel: usize) -> Uuid {
    Uuid::from_u128(0x2000_0000 + channel as u128)
}

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

fn audit(n: u128, action: &'static str) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(0x9000 + n),
        tenant_id: TenantId::from_uuid(TENANT),
        occurred_at: base(),
        actor: AuditActor::System("bench"),
        action,
        target_kind: "bench",
        target_id: None,
        details: json!({}),
    }
}

/// Empties the bench database and migrates it.
async fn fresh_schema(url: &str) {
    let name = url.rsplit('/').next().unwrap_or_default();
    let name = name.split('?').next().unwrap_or_default();
    assert!(
        name.ends_with("_bench"),
        "STONEFLY_BENCH_DATABASE_URL must name a database ending in _bench (it is emptied)"
    );
    let mut conn = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql("drop schema if exists public cascade; create schema public")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
}

async fn seed(pool: &PgPool, endpoints: usize, credential: bool) {
    let tenant = TenantId::from_uuid(TENANT);
    PgTenantRepository::new(pool.clone())
        .insert(
            &Tenant::new(
                tenant,
                TenantSlug::parse("bench").unwrap(),
                TenantName::parse("bench").unwrap(),
                base(),
            ),
            &audit(1, "tenant.created"),
        )
        .await
        .unwrap();
    let auth_profile_id = if credential {
        Some(seed_profile(pool, tenant).await)
    } else {
        None
    };
    let channels = PgChannelRepository::new(pool.clone());
    for n in 0..endpoints.div_ceil(PER_CHANNEL) {
        let channel_id = ChannelId::from_uuid(channel_uuid(n));
        let members: Vec<Endpoint> = (n * PER_CHANNEL..((n + 1) * PER_CHANNEL).min(endpoints))
            .map(|endpoint| {
                Endpoint::new(NewEndpoint {
                    id: EndpointId::from_uuid(endpoint_uuid(endpoint)),
                    tenant_id: tenant,
                    channel_id,
                    name: EndpointName::parse(&format!("cdn {endpoint}")).unwrap(),
                    labels: Labels::default(),
                    format: StreamFormat::Hls,
                    source: EndpointSource::Static {
                        url: PlaybackUrl::parse(&format!(
                            "https://cdn.example.com/live/job-{endpoint:04}/master.m3u8"
                        ))
                        .unwrap(),
                    },
                    auth_profile_id,
                    probe_profile_id: ProbeProfileId::STANDARD,
                    enabled: true,
                    now: base(),
                })
            })
            .collect();
        let channel = Channel::new(NewChannel {
            id: channel_id,
            tenant_id: tenant,
            name: ChannelName::parse(&format!("channel {n}")).unwrap(),
            labels: Labels::default(),
            now: base(),
        });
        let outcome = channels
            .insert(
                &channel,
                &members,
                &[audit(100 + n as u128, "channel.created")],
            )
            .await
            .unwrap();
        assert_eq!(outcome, WriteOutcome::Written);
    }
    PgAgentTokenRepository::new(pool.clone())
        .insert(
            &AgentToken {
                id: AgentTokenId::from_uuid(TOKEN),
                tenant_id: tenant,
                name: AgentName::parse("bench agents").unwrap(),
                region: Region::parse("home").unwrap(),
                created_at: base(),
                revoked_at: None,
            },
            &TokenHash([7; 32]),
            &audit(2, "agent_token.created"),
        )
        .await
        .unwrap();
    let registered = PgAgentRepository::new(pool.clone())
        .register(
            &AgentRegistration {
                id: AgentId::from_uuid(AGENT),
                tenant_id: tenant,
                token_id: AgentTokenId::from_uuid(TOKEN),
                region: Region::parse("home").unwrap(),
                name: AgentName::parse("bench agent").unwrap(),
                agent_version: "0.1.0".to_owned(),
                protocol_version: 1,
                capabilities: Capabilities::all(),
                at: base(),
            },
            AgentCap {
                live_since: base().checked_sub(SignedDuration::from_hours(1)).unwrap(),
                max: 16,
            },
        )
        .await
        .unwrap();
    assert_eq!(registered, RegisterOutcome::Registered);
    let engine = PgEngineStore::new(pool.clone());
    engine
        .maintain(&RetentionPlan::default().at(base()))
        .await
        .unwrap()
        .unwrap();
    let summary = engine
        .rebalance(
            base(),
            base().checked_sub(SignedDuration::from_secs(15)).unwrap(),
            &RendezvousPlanner,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.moved as usize, endpoints);
}

/// One auth profile with a static credential of every part, sealed as the API seals it. The
/// agent redacts its values, as the bench's records show, so ingestion looks for each of them in
/// every record and finds none: its usual case.
async fn seed_profile(pool: &PgPool, tenant: TenantId) -> AuthProfileId {
    let user = UserId::from_uuid(Uuid::from_u128(0xbe));
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at,
                            version)
         values ($1, $2, 'bench@example.com', 'Bench', 'admin', now(), now(), 1)",
    )
    .bind(user.as_uuid())
    .bind(tenant.as_uuid())
    .execute(pool)
    .await
    .unwrap();
    let profile = AuthProfileService::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(FakeCipher::default()),
        Arc::new(FixedClock::at(base())),
        Arc::new(UuidV7Generator),
    )
    .create(
        &Actor::new(tenant, user, Role::Admin),
        CreateAuthProfile {
            name: AuthProfileName::parse("bench cdn token").unwrap(),
            allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
            credential: bench_credential(),
        },
    )
    .await
    .unwrap();
    profile.id()
}

/// A static credential of every part, each value long enough to be looked for.
fn bench_credential() -> Credential {
    let secret = |value: &str| SecretString::from(value.to_owned());
    Credential::Static(
        StaticCredential::new(
            vec![("x-cdn-key".to_owned(), secret("k3y-0f-the-bench-cdn-2027"))],
            vec![(
                "token".to_owned(),
                secret("exp=1800000000~acl=*~hmac=8f2a91c4"),
            )],
            vec![("session".to_owned(), secret("s3ss10n-bench-cookie"))],
            Some(secret("bench.bearer.token.value")),
        )
        .unwrap(),
    )
}

/// The in-process cost of scrubbing one live report (one endpoint's 2 s window, as the agent's
/// cut makes a live report) of the bench credential, apart from the database: the best
/// of five runs of 2,000 copies of the same report, so the figure is the scrub's and not the
/// machine's other work. The agent redacted the report, so the scrub finds nothing in it, its
/// usual case: every string of every record is still looked through for each value.
fn scrub_cost() -> String {
    let queue = items(1, Phasing::AudioApart, 400.0, 402.0);
    let report = report_input(&wire_report(0, &queue.iter().collect::<Vec<_>>()));
    let observations: usize = report
        .polls
        .iter()
        .map(|poll| poll.renditions.len() + usize::from(poll.ladder.is_some()))
        .sum::<usize>()
        + report.samples.len();
    let scrub = Scrub::Redact(Arc::new(Redactor::of(&bench_credential())));
    let rounds = 2_000;
    let mut best = f64::INFINITY;
    for _ in 0..5 {
        let mut copies: Vec<ReportInput> = (0..rounds).map(|_| report.clone()).collect();
        let started = Instant::now();
        for copy in &mut copies {
            scrub_report(&scrub, copy);
        }
        best = best.min(started.elapsed().as_secs_f64() * 1e6 / f64::from(rounds));
        assert_eq!(
            serde_json::to_string(&copies[0].polls[0].renditions[0].stored).unwrap(),
            serde_json::to_string(&report.polls[0].renditions[0].stored).unwrap(),
            "the agent's redacted record holds no value of the credential"
        );
    }
    format!(
        "scrub in process: {best:.1} us per report of {observations} observations \
         ({:.2} us per observation), best of 5 runs of {rounds}",
        best / observations as f64
    )
}

/// The ingestion scrub's in-process cost alone, without a database (ADR 0015): a fixed report
/// and credential, so it measures the same work every run.
#[test]
#[ignore = "a measurement; run it in release with --ignored --nocapture"]
fn what_the_ingestion_scrub_costs_per_report() {
    println!("{}", scrub_cost());
}

struct Bench {
    clock: Arc<FixedClock>,
    ingest: Arc<IngestService>,
    who: AgentPrincipal,
    endpoints: usize,
    /// Stream time the clock stands at.
    now: Mutex<f64>,
}

impl Bench {
    /// Moves the server's clock to stream time `t` (never back).
    fn clock_to(&self, t: f64) {
        let mut now = self.now.lock().unwrap();
        if t > *now {
            self.clock
                .advance(SignedDuration::from_nanos(((t - *now) * 1e9).round() as i64));
            *now = t;
        }
    }

    async fn ingest(&self, batch: &Batch) -> stonefly_application::ingest::BatchOutcome {
        self.ingest_wire(&batch.wire).await
    }

    async fn ingest_wire(
        &self,
        wire: &protocol::ObservationBatch,
    ) -> stonefly_application::ingest::BatchOutcome {
        let input = BatchInput {
            agent: AgentId::from_uuid(wire.agent_id),
            batch_id: wire.batch_id,
            reports: wire.reports.iter().map(report_input).collect(),
        };
        let outcome = self.ingest.ingest(&self.who, input).await.unwrap();
        assert!(outcome.fenced.is_empty() && outcome.newer_format.is_empty());
        assert_eq!(outcome.refused_too_old + outcome.refused_too_new, 0);
        outcome
    }
}

// --- what the sessions do --------------------------------------------------------------------

/// sqlx's own timing of each statement it runs, by the statement's first words, while on.
#[derive(Default)]
struct Statements {
    on: AtomicBool,
    seen: Mutex<BTreeMap<String, (u64, f64)>>,
}

struct Collect(Arc<Statements>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Collect {
    fn register_callsite(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if metadata.target() == "sqlx::query" {
            tracing::subscriber::Interest::sometimes()
        } else {
            tracing::subscriber::Interest::never()
        }
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>, _: Context<'_, S>) -> bool {
        metadata.target() == "sqlx::query" && self.0.on.load(Ordering::Relaxed)
    }

    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        #[derive(Default)]
        struct Fields {
            summary: String,
            elapsed: f64,
        }
        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "summary" {
                    value.clone_into(&mut self.summary);
                }
            }
            fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
                if field.name() == "elapsed_secs" {
                    self.elapsed = value;
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut seen = self.0.seen.lock().unwrap();
        let entry = seen.entry(fields.summary).or_default();
        entry.0 += 1;
        entry.1 += fields.elapsed;
    }
}

/// What the ingesting sessions were doing, sampled from `pg_stat_activity` on a connection of
/// its own until `stop`.
async fn sample_activity(url: String, stop: Arc<AtomicBool>) -> BTreeMap<String, u64> {
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    while !stop.load(Ordering::Relaxed) {
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "select coalesce(state, ''), wait_event_type, wait_event
               from pg_stat_activity
              where application_name = $1 and pid <> pg_backend_pid()",
        )
        .bind(APPLICATION)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        for (state, kind, event) in rows {
            let key = match (state.as_str(), kind, event) {
                ("active", None, _) => "active: on CPU".to_owned(),
                ("active", Some(kind), event) => {
                    format!("active: waiting {kind}/{}", event.unwrap_or_default())
                }
                ("idle in transaction", _, _) => "idle in transaction (client's turn)".to_owned(),
                (other, _, _) => other.to_owned(),
            };
            *seen.entry(key).or_default() += 1;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    conn.close().await.ok();
    seen
}

// --- phases ----------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Phase {
    batches: usize,
    reports: usize,
    observations: usize,
    wall: Duration,
    batch_times: Vec<Duration>,
    /// Decoding the batch's JSON and converting it, as the transport does before ingestion.
    transport: Duration,
}

impl Phase {
    fn rate(&self) -> f64 {
        self.observations as f64 / self.wall.as_secs_f64()
    }

    fn line(&self, name: &str, load: f64) -> String {
        let mut times = self.batch_times.clone();
        times.sort();
        let pick = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
        let wall = self.wall.as_secs_f64();
        format!(
            "{name:<44} {:>5} batches {:>6} reports {:>7} obs in {wall:>6.1} s: {:>6.0} obs/s \
             {:>5.0} reports/s ({:.1}x the load); {:.1} obs a report, {:.1} reports a batch; \
             per batch p50 {:>6.1} ms p95 {:>6.1} ms max {:>6.1} ms; {:.3} ms per report, \
             {:.3} ms per obs; transport decode {:.2} ms per batch",
            self.batches,
            self.reports,
            self.observations,
            self.rate(),
            self.reports as f64 / wall,
            self.rate() / load,
            self.observations as f64 / self.reports as f64,
            self.reports as f64 / self.batches as f64,
            ms(pick(0.5)),
            ms(pick(0.95)),
            ms(pick(1.0)),
            1000.0 * wall / self.reports as f64,
            1000.0 * wall / self.observations as f64,
            ms(self.transport) / self.batches as f64,
        )
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// How a phase's batches are cut.
#[derive(Debug, Clone, Copy)]
enum Cutting {
    /// The agent's uploader, each report carrying up to this many observations in a backlog.
    Agent { report: usize, backlog: bool },
    /// The cut before option 1: up to this many observations in arrival order.
    ArrivalOrder(usize),
}

/// Feeds stream time `[from, to)` as the cut's batches, one in flight, each as soon as the
/// previous one is answered.
async fn run(bench: &Bench, phasing: Phasing, cutting: Cutting, from: f64, to: f64) -> Phase {
    let queue = items(bench.endpoints, phasing, from, to);
    let planned = match cutting {
        Cutting::Agent { report, backlog } => agent_batches(&queue, report, backlog),
        Cutting::ArrivalOrder(most) => in_arrival_order(&queue, most),
    };
    let mut phase = Phase::default();
    for plan in planned {
        let items: Vec<&Item> = plan.items.iter().map(|index| &queue[*index]).collect();
        let batch = batch_of(&items, plan.sent_at);
        // What the transport does first: the batch as JSON, decoded.
        let bytes = serde_json::to_vec(&batch.wire).unwrap();
        bench.clock_to(batch.sent_at.unwrap_or(batch.newest + 0.3));
        let begun = Instant::now();
        let decoded: protocol::ObservationBatch = serde_json::from_slice(&bytes).unwrap();
        let _converted: Vec<ReportInput> = decoded.reports.iter().map(report_input).collect();
        phase.transport += begun.elapsed();
        let begun = Instant::now();
        let outcome = bench.ingest(&batch).await;
        phase.batch_times.push(begun.elapsed());
        assert_eq!(outcome.stored.len(), batch.wire.reports.len());
        phase.batches += 1;
        phase.reports += batch.wire.reports.len();
        phase.observations += batch.observations;
    }
    // Wall time counts ingestion only: building and encoding batches is the agent's work.
    phase.wall = phase.batch_times.iter().sum();
    phase
}

/// Every endpoint's first 299 s, one report each, so its memory holds a full live-edge window.
async fn warm_up(bench: &Arc<Bench>, phasing: Phasing, from: f64, to: f64) -> Duration {
    let queue = items(bench.endpoints, phasing, from, to);
    let mut by_endpoint: Vec<Vec<&Item>> = vec![Vec::new(); bench.endpoints];
    for item in &queue {
        by_endpoint[item.endpoint()].push(item);
    }
    bench.clock_to(to + 0.3);
    let batches: Vec<protocol::ObservationBatch> = by_endpoint
        .iter()
        .enumerate()
        .map(|(endpoint, items)| protocol::ObservationBatch {
            agent_id: AGENT,
            batch_id: Uuid::now_v7(),
            reports: vec![wire_report(endpoint, items)],
        })
        .collect();
    let started = Instant::now();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(8));
    let mut tasks = Vec::new();
    for batch in batches {
        let bench = bench.clone();
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        tasks.push(tokio::spawn(async move {
            let outcome = bench.ingest_wire(&batch).await;
            drop(permit);
            assert_eq!(outcome.stored.len(), 1);
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    started.elapsed()
}

async fn report_memory(pool: &PgPool) -> String {
    let (count, avg_stored, avg_text, max_text): (i64, f64, f64, i32) = sqlx::query_as(
        "select count(*), avg(pg_column_size(memory))::float8,
                avg(octet_length(memory::text))::float8, max(octet_length(memory::text))
           from endpoint_state",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let memory: Value = sqlx::query_scalar("select memory from endpoint_state limit 1")
        .fetch_one(pool)
        .await
        .unwrap();
    let state: EndpointState = serde_json::from_value(memory.clone()).unwrap();
    let mut lags = 0;
    let mut progress = 0;
    for (_, rendition) in state.history().renditions() {
        lags += rendition.lag_samples().len();
        progress += rendition.progress().len();
    }
    let compact = serde_json::to_vec(&memory).unwrap();
    let mut out = String::new();
    writeln!(
        out,
        "memory: {count} rows; stored (pg_column_size, compressed) avg {:.1} KB; as JSON text \
         avg {:.1} KB, max {:.1} KB; one endpoint holds {} renditions, {lags} lag samples, \
         {progress} progress points, status {}",
        avg_stored / 1024.0,
        avg_text / 1024.0,
        f64::from(max_text) / 1024.0,
        state.history().renditions().count(),
        state.status().as_str(),
    )
    .unwrap();
    // In process: what decoding and encoding the memory costs the server per report, straight
    // between the stored text and the state, as the adapter does.
    let rounds = 200;
    let started = Instant::now();
    for _ in 0..rounds {
        let decoded: EndpointState = serde_json::from_slice(&compact).unwrap();
        std::hint::black_box(decoded);
    }
    let decode = started.elapsed() / rounds;
    let started = Instant::now();
    for _ in 0..rounds {
        std::hint::black_box(serde_json::to_string(&state).unwrap());
    }
    let encode = started.elapsed() / rounds;
    writeln!(
        out,
        "memory in process: text to state {:.3} ms, state to text {:.3} ms",
        ms(decode),
        ms(encode),
    )
    .unwrap();
    // The judge alone, on a copy of the warm state, for one round of eight reads.
    let wire = wire_report(
        0,
        &[&Item::Round {
            endpoint: 0,
            at: 320.0,
            ladder: false,
            renditions: renditions(),
        }],
    );
    let input = report_input(&wire);
    let started = Instant::now();
    for _ in 0..rounds {
        let mut copy = state.clone();
        std::hint::black_box(judge_report(
            &mut copy,
            &input,
            ProfileKind::Standard,
            stonefly_domain::probe::CheckSeverities::defaults(),
        ));
    }
    writeln!(
        out,
        "judging one round of eight reads on the warm state (clone included): {:.3} ms",
        ms(started.elapsed() / rounds)
    )
    .unwrap();
    out
}

async fn round_trip(pool: &PgPool) -> String {
    let mut conn = pool.acquire().await.unwrap();
    for _ in 0..100 {
        sqlx::query("select 1").execute(&mut *conn).await.unwrap();
    }
    let rounds = 2_000;
    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = Instant::now();
        sqlx::query("select 1").execute(&mut *conn).await.unwrap();
        times.push(started.elapsed());
    }
    times.sort();
    let mean = times.iter().sum::<Duration>() / rounds as u32;
    format!(
        "round trip (select 1, prepared): mean {:.3} ms, p50 {:.3} ms, p99 {:.3} ms",
        ms(mean),
        ms(times[rounds / 2]),
        ms(times[rounds * 99 / 100]),
    )
}

async fn explain(pool: &PgPool) -> String {
    let mut out = String::new();
    let (endpoint, memory): (Uuid, Value) =
        sqlx::query_as("select endpoint_id, memory from endpoint_state limit 1")
            .fetch_one(pool)
            .await
            .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for (name, sql) in [
        (
            "state write (memory only)",
            "explain (analyze, buffers, wal) update endpoint_state set memory = $2 \
             where endpoint_id = $1",
        ),
        (
            "state read with the detoast forced",
            "explain (analyze, buffers) select octet_length(memory::text) from endpoint_state \
             where endpoint_id = $1 and $2::jsonb is not null",
        ),
    ] {
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(endpoint)
            .bind(&memory)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        writeln!(out, "EXPLAIN {name}:").unwrap();
        for line in plan {
            writeln!(out, "    {line}").unwrap();
        }
    }
    tx.rollback().await.unwrap();
    out
}

fn statements_line(statements: &Statements, reports: usize, transactions: usize) -> String {
    let seen = statements.seen.lock().unwrap();
    let mut out = String::new();
    let mut total = 0;
    let mut total_time = 0.0;
    for (summary, (count, time)) in seen.iter() {
        total += count;
        total_time += time;
        writeln!(
            out,
            "    {:>6.2} per report, {:>6.3} ms each, {:>6.3} ms per report: {summary}",
            *count as f64 / reports as f64,
            1000.0 * time / *count as f64,
            1000.0 * time / reports as f64,
        )
        .unwrap();
    }
    format!(
        "statements sqlx timed: {:.2} per report, {:.3} ms of client time per report, over \
         {reports} reports in {transactions} batches; each transaction's BEGIN is one more round \
         trip, and so is the pool's check of a connection it hands out, when sqlx makes one\n{out}",
        total as f64 / reports as f64,
        1000.0 * total_time / reports as f64,
    )
}

#[test]
#[ignore = "a measurement against a database of its own; run it in release with --ignored --nocapture"]
fn what_ingestion_costs_with_warm_state() {
    let url = std::env::var("STONEFLY_BENCH_DATABASE_URL")
        .expect("STONEFLY_BENCH_DATABASE_URL names the database to empty and measure in");
    let workers: usize = env_or("STONEFLY_BENCH_WORKERS", 4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .unwrap()
        .block_on(measure(url, workers));
}

async fn measure(url: String, workers: usize) {
    let statements = Arc::new(Statements::default());
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(Collect(statements.clone())),
    )
    .unwrap();
    let endpoints: usize = env_or("STONEFLY_BENCH_ENDPOINTS", 300);
    let seconds: f64 = env_or("STONEFLY_BENCH_SECONDS", 60.0);
    let drain: f64 = env_or("STONEFLY_BENCH_DRAIN_SECONDS", 0.0);
    // Ingestion's share of the pool, and how many of one batch's reports run at once; the pool
    // keeps two connections more, as the server keeps a reserve for everything else.
    let connections: usize = env_or("STONEFLY_BENCH_CONNECTIONS", 8);
    let concurrency: usize = env_or("STONEFLY_BENCH_CONCURRENCY", connections);
    let pool_size: u32 = env_or("STONEFLY_BENCH_POOL", connections as u32 + 2);
    let credential = env_or("STONEFLY_BENCH_CREDENTIAL", 1_u8) != 0;
    fresh_schema(&url).await;
    let pool = connect_lazy(
        &url,
        &DbConfig {
            max_connections: pool_size,
            acquire_timeout: Duration::from_secs(30),
            statement_timeout: Duration::from_secs(10),
            application_name: APPLICATION.to_owned(),
        },
    )
    .unwrap();
    stonefly_infra_postgres::migrate(&pool).await.unwrap();
    seed(&pool, endpoints, credential).await;

    // The clock starts at the warm-up's end; `clock_to` only moves it on.
    let warm_from = 21.0;
    let warm_to = 320.0;
    let clock = Arc::new(FixedClock::at(at(warm_to + 0.3)));
    let ids = Arc::new(UuidV7Generator);
    let secrets = Arc::new(ProbeSecrets::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(FakeCipher::default()),
    ));
    let scrubber = Arc::new(IngestScrubber::new(secrets.clone(), clock.clone()));
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone())),
        Arc::new(PgProbeTestRepository::new(pool.clone())),
        secrets,
        clock.clone(),
        ids.clone(),
        AgentSettings::default(),
    ));
    let ingest = IngestService::new(
        Arc::new(PgIngestStore::new(pool.clone()).with_connections(
            NonZeroUsize::new(connections).unwrap(),
            Duration::from_secs(30),
        )),
        agents,
        scrubber,
        clock.clone(),
        ids,
        IngestWindow::default(),
    )
    .with_batch_concurrency(NonZeroUsize::new(concurrency).unwrap());
    let bench = Arc::new(Bench {
        clock,
        ingest: Arc::new(ingest),
        who: AgentPrincipal {
            token_id: AgentTokenId::from_uuid(TOKEN),
            tenant: TenantId::from_uuid(TENANT),
            region: Region::parse("home").unwrap(),
        },
        endpoints,
        now: Mutex::new(warm_to + 0.3),
    });
    let load = PER_ENDPOINT_RATE * endpoints as f64;
    println!(
        "\n== ingestion with warm state: {endpoints} endpoints at TD 2 s, 8 renditions with PDT; \
         load {load:.0} obs/s; pool {pool_size}, ingestion connections {connections}, \
         {concurrency} reports of a batch at once, {workers} runtime threads; \
         credential: {credential}"
    );
    println!("{}", round_trip(&pool).await);
    let took = warm_up(&bench, Phasing::AudioApart, warm_from, warm_to).await;
    println!(
        "warm-up: {endpoints} reports of {:.0} s each in {:.1} s",
        warm_to - warm_from,
        took.as_secs_f64()
    );
    print!("{}", report_memory(&pool).await);
    println!("{}", scrub_cost());

    let mut t = warm_to;
    let mut phases = Vec::new();
    // The agent's cut: live, each endpoint's window a report; in a backlog, reports of up to
    // `STONEFLY_BENCH_REPORT` observations (the agent's default, 20).
    let report: usize = env_or("STONEFLY_BENCH_REPORT", 20);
    let agent = |backlog| Cutting::Agent { report, backlog };
    let mut runs = vec![
        (
            "audio apart, live (the agent's cut)".to_owned(),
            Phasing::AudioApart,
            agent(false),
        ),
        (
            "audio apart, backlog (the agent's cut)".to_owned(),
            Phasing::AudioApart,
            agent(true),
        ),
        (
            "in step, live (the agent's cut)".to_owned(),
            Phasing::InStep,
            agent(false),
        ),
        (
            "in step, backlog (the agent's cut)".to_owned(),
            Phasing::InStep,
            agent(true),
        ),
    ];
    // The cut before option 1, priced on the same server: 200 a batch in arrival order while
    // the agent kept up, 500 in a backlog.
    if env_or("STONEFLY_BENCH_BEFORE", false) {
        runs.push((
            "audio apart, live before (200 in arrival order)".to_owned(),
            Phasing::AudioApart,
            Cutting::ArrivalOrder(200),
        ));
        runs.push((
            "audio apart, backlog before (500 in arrival order)".to_owned(),
            Phasing::AudioApart,
            Cutting::ArrivalOrder(500),
        ));
    }
    // Other report limits for the agent's backlog cut, to price the choice of 20.
    for report in std::env::var("STONEFLY_BENCH_EXTRA_REPORTS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|raw| raw.trim().parse::<usize>().ok())
    {
        runs.push((
            format!("audio apart, backlog, reports of up to {report}"),
            Phasing::AudioApart,
            Cutting::Agent {
                report,
                backlog: true,
            },
        ));
    }
    // Cuts in arrival order of other sizes, as PR #13 priced them.
    for most in std::env::var("STONEFLY_BENCH_EXTRA_CUTS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|raw| raw.trim().parse::<usize>().ok())
    {
        runs.push((
            format!("audio apart, cut at {most} in arrival order"),
            Phasing::AudioApart,
            Cutting::ArrivalOrder(most),
        ));
    }
    for (name, phasing, cutting) in runs {
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = tokio::spawn(sample_activity(url.clone(), stop.clone()));
        let phase = run(&bench, phasing, cutting, t, t + seconds).await;
        stop.store(true, Ordering::Relaxed);
        let activity = sampler.await.unwrap();
        t += seconds;
        println!("{}", phase.line(&name, load));
        // Shares of the samples in which a pooled session was busy: in a statement on the
        // server, waiting there, or holding a transaction open while the client works.
        let busy: u64 = activity
            .iter()
            .filter(|(state, _)| state.as_str() != "idle")
            .map(|(_, count)| count)
            .sum();
        let mut line = String::from("    busy sessions sampled:");
        for (state, count) in activity
            .iter()
            .filter(|(state, _)| state.as_str() != "idle")
        {
            write!(
                line,
                " {state} {:.0}%;",
                100.0 * *count as f64 / busy as f64
            )
            .unwrap();
        }
        println!("{line}");
        phases.push((name, phase));
    }
    for (name, phase) in &phases {
        if name.contains("backlog") {
            let rate = phase.rate();
            let backlog = 300.0 * load;
            if rate > load {
                println!(
                    "drain of a 5-minute backlog ({backlog:.0} obs) while {load:.0}/s keep \
                     arriving, at the {name} rate: {:.0} s",
                    backlog / (rate - load)
                );
            } else {
                println!("drain at the {name} rate: never (below the load)");
            }
        }
    }

    // Where the time goes, on a short phase with sqlx's timing on.
    statements.seen.lock().unwrap().clear();
    statements.on.store(true, Ordering::Relaxed);
    let profiled = run(&bench, Phasing::AudioApart, agent(false), t, t + 10.0).await;
    statements.on.store(false, Ordering::Relaxed);
    t += 10.0;
    print!(
        "{}",
        statements_line(&statements, profiled.reports, profiled.batches)
    );
    print!("{}", explain(&pool).await);

    if drain > 0.0 {
        let phase = run(&bench, Phasing::AudioApart, agent(true), t, t + drain).await;
        println!(
            "{}",
            phase.line(&format!("drain of {drain:.0} s of backlog"), load)
        );
        let arriving = drain * load / (phase.rate() - load).max(f64::MIN_POSITIVE);
        println!(
            "    drained in {:.1} s of ingestion; with {load:.0}/s arriving meanwhile the queue \
             empties after about {arriving:.0} s",
            phase.wall.as_secs_f64()
        );
    }
    pool.close().await;
}

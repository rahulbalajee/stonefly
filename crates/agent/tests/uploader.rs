//! The uploader on paused time against a fake control plane that can go down: each endpoint's
//! observations of 2 s in one report, batches of up to the protocol's limit once the oldest
//! has waited 2 s, a backlog in reports of up to 20 of each endpoint's oldest, a 5-minute
//! buffer through an outage (3 minutes loses nothing, 10 drops the oldest and counts them) and
//! how long its backlog takes to drain against a plane costing what ingestion costs, retries
//! that keep their batch id, the 409 `stale_generation` that stops a fenced session and is
//! otherwise a receipt, and a 400 or 422 that loses only the observation the server cannot
//! take.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::supervisor::Event;
use stonefly_agent_core::uploader::{
    MAX_ISOLATING_REFUSALS, UploadStats, Uploader, UploaderSettings,
};
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest, EndpointReport, Failure,
    FailureKind, FencedEndpoint, LadderOutcome, LadderRead, MAX_OBSERVATIONS_PER_BATCH,
    ObservationBatch, Poll, ProbeTestResult, ReadOutcome, RegisterRequest, RegisterResponse,
    RenditionRead, RequestRecord, Sample, SampleOutcome, StaleGeneration,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct PausedClock {
    start: tokio::time::Instant,
}

impl Clock for PausedClock {
    fn now(&self) -> Timestamp {
        let elapsed = SignedDuration::try_from(self.start.elapsed()).unwrap();
        Timestamp::constant(1_800_000_000, 0)
            .checked_add(elapsed)
            .unwrap()
    }
}

/// One batch the plane received, with when and whether it was down then.
#[derive(Debug, Clone)]
struct Received {
    at: Duration,
    batch: ObservationBatch,
    answered: bool,
}

/// A control plane whose observations endpoint can be down, can lose its answers, and can
/// fence endpoints. Dedups by batch id per endpoint, as the server does.
struct FakePlane {
    start: tokio::time::Instant,
    clock: PausedClock,
    down: AtomicBool,
    lose_answers: AtomicBool,
    fence: Mutex<Option<FencedEndpoint>>,
    /// Answers for the next calls, before anything is stored.
    refusals: Mutex<Vec<ControlError>>,
    /// Samples, by sequence number, the plane cannot take, as a server refuses a value it does
    /// not know: a batch holding one is refused whole with `invalid_status`, nothing stored.
    /// Rendition reads of a rendition named `bad...` are refused the same way.
    invalid: Mutex<BTreeSet<u64>>,
    invalid_status: AtomicU16,
    /// Every batch is refused as invalid.
    refuse_all: AtomicBool,
    received: Mutex<Vec<Received>>,
    stored: Mutex<HashSet<(Uuid, Uuid)>>,
    /// What a batch costs to answer; `None` is a flat 50 ms round trip.
    cost: Mutex<Option<Cost>>,
    /// The sample sequence numbers stored, in the order stored.
    stored_samples: Mutex<Vec<u64>>,
    /// Every report stored, in the order stored.
    stored_reports: Mutex<Vec<EndpointReport>>,
}

impl FakePlane {
    fn new() -> Arc<Self> {
        let start = tokio::time::Instant::now();
        Arc::new(Self {
            start,
            clock: PausedClock { start },
            down: AtomicBool::new(false),
            lose_answers: AtomicBool::new(false),
            fence: Mutex::new(None),
            refusals: Mutex::new(Vec::new()),
            invalid: Mutex::new(BTreeSet::new()),
            invalid_status: AtomicU16::new(422),
            refuse_all: AtomicBool::new(false),
            received: Mutex::new(Vec::new()),
            stored: Mutex::new(HashSet::new()),
            cost: Mutex::new(None),
            stored_samples: Mutex::new(Vec::new()),
            stored_reports: Mutex::new(Vec::new()),
        })
    }

    fn stored_reports(&self) -> Vec<EndpointReport> {
        self.stored_reports.lock().unwrap().clone()
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    fn stored_sequences(&self) -> Vec<u64> {
        self.stored_samples.lock().unwrap().clone()
    }
}

#[async_trait]
impl ControlPlane for FakePlane {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        Ok(RegisterResponse {
            agent_id: Uuid::from_u128(0xa1),
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: self.clock.now(),
            liveness_timeout: SignedDuration::from_secs(15),
        })
    }

    async fn assignments(&self, _query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        std::future::pending().await
    }

    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        // The answer takes 50 ms, as a round trip would, or what the cost model says.
        let cost = *self.cost.lock().unwrap();
        tokio::time::sleep(cost.map_or(Duration::from_millis(50), |cost| cost.of(batch))).await;
        let refusal = {
            let mut refusals = self.refusals.lock().unwrap();
            (!refusals.is_empty()).then(|| refusals.remove(0))
        };
        let invalid = {
            let invalid = self.invalid.lock().unwrap();
            self.refuse_all.load(Ordering::SeqCst)
                || batch.reports.iter().any(|report| {
                    report
                        .samples
                        .iter()
                        .any(|sample| invalid.contains(&sample.sequence))
                        || report.polls.iter().any(|poll| {
                            poll.renditions
                                .iter()
                                .any(|read| read.rendition.starts_with("bad"))
                        })
                })
        };
        let refusal = refusal.or_else(|| {
            invalid.then(|| ControlError::Refused {
                status: self.invalid_status.load(Ordering::SeqCst),
                code: "invalid_report".to_owned(),
                detail: "outcome.kind: unknown variant `tls`".to_owned(),
            })
        });
        if let Some(refusal) = refusal {
            self.received.lock().unwrap().push(Received {
                at: self.start.elapsed(),
                batch: batch.clone(),
                answered: false,
            });
            return Err(refusal);
        }
        let down = self.down.load(Ordering::SeqCst);
        let mut stored_now = !down;
        let mut receipt = BatchReceipt::default();
        let mut fenced = Vec::new();
        if !down {
            let fence = self.fence.lock().unwrap().clone();
            let mut stored = self.stored.lock().unwrap();
            for report in &batch.reports {
                if let Some(fence) = fence.as_ref().filter(|fence| {
                    fence.endpoint_id == report.endpoint_id
                        && fence.current_generation != Some(report.generation)
                }) {
                    fenced.push(fence.clone());
                    continue;
                }
                let key = (batch.batch_id, report.endpoint_id);
                if stored.contains(&key) {
                    receipt.duplicates.push(report.endpoint_id);
                    stored_now = false;
                } else {
                    stored.insert(key);
                    receipt.stored.push(report.endpoint_id);
                    self.stored_samples
                        .lock()
                        .unwrap()
                        .extend(report.samples.iter().map(|sample| sample.sequence));
                    self.stored_reports.lock().unwrap().push(report.clone());
                }
            }
        }
        self.received.lock().unwrap().push(Received {
            at: self.start.elapsed(),
            batch: batch.clone(),
            answered: stored_now,
        });
        if down {
            return Err(ControlError::Unavailable("connection refused".to_owned()));
        }
        if self.lose_answers.swap(false, Ordering::SeqCst) {
            return Err(ControlError::Unavailable("the answer was lost".to_owned()));
        }
        if !fenced.is_empty() {
            return Err(ControlError::StaleGeneration(Box::new(
                StaleGeneration::new(fenced, receipt),
            )));
        }
        Ok(receipt)
    }

    async fn deregister(&self, _request: &DeregisterRequest) -> Result<(), ControlError> {
        Ok(())
    }

    async fn probe_test_result(
        &self,
        _agent_id: Uuid,
        _test: Uuid,
        _result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        Ok(())
    }
}

/// What a batch costs ingestion: a round trip, each endpoint's report (its transaction: the
/// fence, the state row's lock, the state written back) and each observation (judged and
/// inserted).
#[derive(Debug, Clone, Copy)]
struct Cost {
    base: Duration,
    per_report: Duration,
    per_observation: Duration,
}

impl Cost {
    fn of(&self, batch: &ObservationBatch) -> Duration {
        self.base
            + self.per_report * u32::try_from(batch.reports.len()).unwrap()
            + self.per_observation * u32::try_from(batch.observation_count()).unwrap()
    }
}

/// What a batch costs the real ingestion in a release build at the server's 6 connections, as
/// the ingestion benchmark (`crates/infra-postgres/tests/ingestion_load.rs`, ADR 0015) measured
/// it with the agent's own batches, on PostgreSQL 18 in Docker on a laptop: about 1.3 ms a
/// report whatever it carries, 20 microseconds an observation, and 4 ms for the round trip and
/// decoding the batch. It fits every cut the benchmark priced within 8 %: a live batch of 60
/// of 8 observations (89 ms measured with decoding), a backlog batch of 30 reports of 16 (51
/// ms), one of 126 reports of 4 before option 1 (194 ms). Ingestion's scrub of the records
/// (ADR 0015) left it there: 91 to 94 ms live and 51 ms in a backlog, with a credential.
const INGESTION: Cost = Cost {
    base: Duration::from_millis(4),
    per_report: Duration::from_micros(1_300),
    per_observation: Duration::from_micros(20),
};

fn sample(sequence: u64, at: Timestamp) -> Sample {
    Sample {
        rendition: "360p/index.m3u8".to_owned(),
        sequence,
        started_at: at,
        segment_duration: SignedDuration::from_secs(4),
        outcome: SampleOutcome::Downloaded {
            time_to_first_byte: SignedDuration::from_millis(40),
            total: SignedDuration::from_millis(300),
            bytes: 500_000,
        },
        request: None,
    }
}

/// The request behind an observation, with a URL of `length` bytes.
fn request(length: usize) -> RequestRecord {
    RequestRecord {
        url: format!("https://cdn.example.com/{}", "a".repeat(length)),
        status: Some(200),
        server_ip: None,
        time_to_first_byte: None,
        elapsed: SignedDuration::from_millis(40),
        bytes: 1_000,
        headers: Vec::new(),
        redirects: Vec::new(),
    }
}

/// A sample of endpoint 1 carrying a request whose URL is `length` bytes.
fn heavy(sequence: u64, at: Timestamp, length: usize) -> Observed {
    let mut sample = sample(sequence, at);
    sample.request = Some(request(length));
    Observed {
        endpoint_id: Uuid::from_u128(1),
        generation: 1,
        item: Item::Sample(sample),
        clock_offset: None,
    }
}

/// A round of endpoint 1: a ladder read and `renditions` failed rendition reads.
fn round(renditions: usize, at: Timestamp) -> Observed {
    let failure = Failure {
        kind: FailureKind::Timeout,
        status: None,
        detail: String::new(),
    };
    Observed {
        endpoint_id: Uuid::from_u128(1),
        generation: 1,
        item: Item::Poll(Poll {
            ladder: Some(LadderRead {
                started_at: at,
                outcome: LadderOutcome::Failed(failure.clone()),
                request: None,
            }),
            renditions: (0..renditions)
                .map(|index| RenditionRead {
                    rendition: format!("r{index}/index.m3u8"),
                    started_at: at,
                    elapsed: SignedDuration::from_millis(10),
                    outcome: ReadOutcome::Failed(failure.clone()),
                    request: Some(request(20)),
                })
                .collect(),
        }),
        clock_offset: None,
    }
}

fn observed(endpoint: u128, generation: i64, sequence: u64, at: Timestamp) -> Observed {
    Observed {
        endpoint_id: Uuid::from_u128(endpoint),
        generation,
        item: Item::Sample(sample(sequence, at)),
        clock_offset: None,
    }
}

struct Running {
    plane: Arc<FakePlane>,
    clock: PausedClock,
    /// The agent's clock offset, shared by the link and the sink as the agent shares it.
    offset: ClockOffset,
    sink: ObservationSink,
    events: mpsc::UnboundedReceiver<Event>,
    uploader: Uploader,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

fn start(settings: UploaderSettings) -> Running {
    let plane = FakePlane::new();
    let clock = plane.clock.clone();
    let offset = ClockOffset::default();
    let link = Arc::new(Link::new(
        plane.clone(),
        Arc::new(clock.clone()),
        RegisterRequest {
            name: "agent-1".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        offset.clone(),
    ));
    let (sink, receiver) = ObservationSink::channel(100_000);
    let sink = sink.stamping(offset.clone());
    let (events_tx, events) = mpsc::unbounded_channel();
    let uploader = Uploader::new(link, events_tx, settings);
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    Running {
        plane,
        clock,
        offset,
        sink,
        events,
        uploader,
        stop,
        task,
    }
}

impl Running {
    /// One sample a second of endpoint 1 for `seconds`, from sequence `from`.
    async fn produce(&self, from: u64, seconds: u64) {
        for sequence in from..from + seconds {
            assert!(self.sink.emit(observed(1, 1, sequence, self.clock.now())));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn finish(self) -> (Arc<FakePlane>, Uploader) {
        self.stop.cancel();
        self.task.await.unwrap();
        (self.plane, self.uploader)
    }
}

#[tokio::test(start_paused = true)]
async fn a_trickle_and_a_burst_each_go_once_their_oldest_has_waited_2_s() {
    let running = start(UploaderSettings::default());
    // One observation: it waits 2 s for company, then goes alone.
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    // A burst of 450 of one endpoint: its window, so one report of all of them, 2 s later.
    for sequence in 1..=450 {
        running
            .sink
            .emit(observed(1, 1, sequence, running.clock.now()));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    let shape: Vec<(u64, usize)> = plane
        .received()
        .iter()
        .map(|received| {
            (
                u64::try_from(received.at.as_millis()).unwrap(),
                received.batch.observation_count(),
            )
        })
        .collect();
    assert_eq!(shape, [(2_050, 1), (5_050, 450)]);
    assert_eq!(plane.stored_sequences(), (0..=450).collect::<Vec<_>>());
    assert_eq!(uploader.stats().delivered, 451);
    assert_eq!(uploader.stats().dropped, 0);
    // Reports carry the agent id and one report per endpoint and generation.
    let batch = &plane.received()[1].batch;
    assert_eq!(batch.agent_id, Uuid::from_u128(0xa1));
    assert_eq!(batch.reports.len(), 1);
    assert_eq!(batch.reports[0].generation, 1);
}

/// What one endpoint of the busy load hands the uploader at one moment.
#[derive(Debug, Clone, Copy)]
enum Busy {
    /// The five video variants and the subtitles, with the ladder every 15th time (30 s).
    Video { ladder: bool },
    /// The two audio renditions, half a target duration after the video.
    Audio,
    /// One segment sample.
    Sample,
}

/// The load of one agent's busiest endpoints, as the ingestion benchmark (ADR 0015) prices it:
/// eight renditions at a 2 s target duration, audio half a target duration apart from video
/// (the worst case for reports), the ladder every 30 s and each rendition sampled once a
/// minute. Every read and every sample is one observation: about 4.17 a second an endpoint,
/// 1,250 for 300. Phases spread evenly over a target duration. Events in `[from, to)`
/// seconds, in time order: (seconds, endpoint, what).
fn busy_load(endpoints: u64, from: f64, to: f64) -> Vec<(f64, u64, Busy)> {
    let mut events = Vec::new();
    for endpoint in 0..endpoints {
        #[expect(clippy::cast_precision_loss, reason = "small counts")]
        let phase = 2.0 * endpoint as f64 / endpoints as f64;
        let mut k = 0_u64;
        loop {
            #[expect(clippy::cast_precision_loss, reason = "small counts")]
            let t = phase + 2.0 * k as f64;
            if t >= to {
                break;
            }
            if t >= from {
                events.push((
                    t,
                    endpoint,
                    Busy::Video {
                        ladder: k.is_multiple_of(15),
                    },
                ));
            }
            if t + 1.0 >= from && t + 1.0 < to {
                events.push((t + 1.0, endpoint, Busy::Audio));
            }
            k += 1;
        }
        // Eight samples a minute, one every 7.5 s, between the rounds.
        let mut j = 0_u64;
        loop {
            #[expect(clippy::cast_precision_loss, reason = "small counts")]
            let t = phase + 0.5 + 7.5 * j as f64;
            if t >= to {
                break;
            }
            if t >= from {
                events.push((t, endpoint, Busy::Sample));
            }
            j += 1;
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    events
}

/// One event of the busy load as the session hands it over; `sequence` numbers samples.
fn busy_observed(endpoint: u64, what: Busy, sequence: u64, at: Timestamp) -> Observed {
    let failure = Failure {
        kind: FailureKind::Timeout,
        status: None,
        detail: String::new(),
    };
    let read = |name: &str| RenditionRead {
        rendition: name.to_owned(),
        started_at: at,
        elapsed: SignedDuration::from_millis(30),
        outcome: ReadOutcome::Failed(failure.clone()),
        request: Some(request(60)),
    };
    let item = match what {
        Busy::Video { ladder } => Item::Poll(Poll {
            ladder: ladder.then(|| LadderRead {
                started_at: at,
                outcome: LadderOutcome::Failed(failure.clone()),
                request: Some(request(60)),
            }),
            renditions: ["1080p", "720p", "540p", "360p", "234p", "subs"]
                .iter()
                .map(|name| read(&format!("{name}.m3u8")))
                .collect(),
        }),
        Busy::Audio => Item::Poll(Poll {
            ladder: None,
            renditions: vec![read("audio-en.m3u8"), read("audio-es.m3u8")],
        }),
        Busy::Sample => Item::Sample(sample(sequence, at)),
    };
    Observed {
        endpoint_id: Uuid::from_u128(u128::from(endpoint) + 1),
        generation: 1,
        item,
        clock_offset: None,
    }
}

/// Emits the busy load's events in `[from, to)` seconds of the test, each at its moment
/// (to the 10 ms), numbering samples from `*sequence`. Returns how many observations.
async fn emit_busy(
    running: &Running,
    endpoints: u64,
    from: f64,
    to: f64,
    sequence: &mut u64,
) -> usize {
    let mut count = 0;
    for (at, endpoint, what) in busy_load(endpoints, from, to) {
        let due = Duration::from_secs_f64(at);
        let elapsed = running.clock.start.elapsed();
        if due > elapsed + Duration::from_millis(10) {
            tokio::time::sleep(due - elapsed).await;
        }
        let observed = busy_observed(endpoint, what, *sequence, running.clock.now());
        count += observed.item.observation_count();
        *sequence += 1;
        assert!(running.sink.emit(observed));
    }
    let end = Duration::from_secs_f64(to);
    let elapsed = running.clock.start.elapsed();
    if end > elapsed {
        tokio::time::sleep(end - elapsed).await;
    }
    count
}

/// The shapes of the batches received from `after` on: observations per report and reports
/// per batch, checking the protocol's rules on the way (one report per endpoint, at most the
/// protocol's limit a batch).
#[derive(Debug, Default)]
struct Shapes {
    batches: usize,
    reports: usize,
    observations: usize,
    per_report: Vec<usize>,
}

impl Shapes {
    fn of(received: &[Received], after: Duration) -> Self {
        let mut shapes = Self::default();
        for received in received.iter().filter(|received| received.at >= after) {
            let batch = &received.batch;
            assert!(batch.observation_count() <= MAX_OBSERVATIONS_PER_BATCH);
            let endpoints: BTreeSet<Uuid> = batch.reports.iter().map(|r| r.endpoint_id).collect();
            assert_eq!(
                endpoints.len(),
                batch.reports.len(),
                "one report an endpoint"
            );
            shapes.batches += 1;
            shapes.reports += batch.reports.len();
            shapes.observations += batch.observation_count();
            shapes
                .per_report
                .extend(batch.reports.iter().map(EndpointReport::observation_count));
        }
        shapes.per_report.sort_unstable();
        shapes
    }

    #[expect(clippy::cast_precision_loss, reason = "small counts")]
    fn mean_per_report(&self) -> f64 {
        self.observations as f64 / self.reports as f64
    }

    #[expect(clippy::cast_precision_loss, reason = "small counts")]
    fn line(&self, seconds: f64) -> String {
        let pick = |q: f64| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "an index"
            )]
            let index = ((self.per_report.len() - 1) as f64 * q).round() as usize;
            self.per_report[index]
        };
        format!(
            "{} batches ({:.2}/s), {} reports ({:.1}/s), {} observations ({:.0}/s); \
             {:.1} observations a report (p5 {}, p50 {}, p95 {}, max {}); {:.1} reports a batch",
            self.batches,
            self.batches as f64 / seconds,
            self.reports,
            self.reports as f64 / seconds,
            self.observations,
            self.observations as f64 / seconds,
            self.mean_per_report(),
            pick(0.05),
            pick(0.5),
            pick(0.95),
            pick(1.0),
            self.reports as f64 / self.batches as f64,
        )
    }
}

/// When the oldest observation a batch carries was made.
fn oldest_in(batch: &ObservationBatch) -> Timestamp {
    batch
        .reports
        .iter()
        .flat_map(|report| {
            report
                .polls
                .iter()
                .flat_map(|poll| poll.renditions.iter().map(|read| read.started_at))
                .chain(report.samples.iter().map(|sample| sample.started_at))
        })
        .min()
        .unwrap()
}

/// Each endpoint's observations as stored, oldest first by when they were made: polls and
/// samples, each kind in the order stored.
fn stored_in_order(plane: &FakePlane) {
    let mut polls: std::collections::HashMap<Uuid, Timestamp> = std::collections::HashMap::new();
    let mut samples: std::collections::HashMap<Uuid, u64> = std::collections::HashMap::new();
    for report in plane.stored_reports() {
        for poll in &report.polls {
            let at = poll.renditions[0].started_at;
            let last = polls.insert(report.endpoint_id, at);
            assert!(last.is_none_or(|last| last <= at), "polls out of order");
        }
        for sample in &report.samples {
            let last = samples.insert(report.endpoint_id, sample.sequence);
            assert!(
                last.is_none_or(|last| last < sample.sequence),
                "samples out of order"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_busy_agent_reports_each_endpoints_window_whole() {
    // 300 busy endpoints, 1,250 observations a second: each endpoint's report carries its
    // 2 s window (about 8 observations), batches fill to the protocol's limit, so ingestion
    // takes about 150 reports a second instead of one per endpoint for every few reads.
    let running = start(UploaderSettings::default());
    let mut sequence = 0;
    let emitted = emit_busy(&running, 300, 0.0, 40.0, &mut sequence).await;
    let (plane, uploader) = running.finish().await;
    let shapes = Shapes::of(&plane.received(), Duration::from_secs(10));
    eprintln!("busy agent, live: {}", shapes.line(30.0));
    assert!(
        (7.0..=9.0).contains(&shapes.mean_per_report()),
        "{}",
        shapes.line(30.0)
    );
    // About every endpoint once a window: 300 / 2 s, and a few more where a batch filled.
    assert!(shapes.reports <= 30 * 180, "{}", shapes.line(30.0));
    assert!(
        shapes.per_report[shapes.per_report.len() / 20] >= 6,
        "{}",
        shapes.line(30.0)
    );
    stored_in_order(&plane);
    let stats = uploader.stats();
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.delivered, u64::try_from(emitted).unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_backlog_drains_in_reports_of_about_20_of_the_oldest_endpoints() {
    // A minute's outage of 50 busy endpoints: once the plane is back, each batch takes the
    // endpoints whose oldest observations are oldest, each its window and then up to 20
    // observations (whole rounds), so the backlog goes in reports twice as full as the live
    // ones and every endpoint catches up at the same pace.
    let running = start(UploaderSettings::default());
    let mut sequence = 0;
    emit_busy(&running, 50, 0.0, 10.0, &mut sequence).await;
    running.plane.down.store(true, Ordering::SeqCst);
    emit_busy(&running, 50, 10.0, 70.0, &mut sequence).await;
    running.plane.down.store(false, Ordering::SeqCst);
    let back = running.clock.start.elapsed();
    emit_busy(&running, 50, 70.0, 90.0, &mut sequence).await;
    let (plane, uploader) = running.finish().await;
    // The batches that went back to back after the plane came back: the backlog.
    let received = plane.received();
    let backlog: Vec<Received> = received
        .iter()
        .filter(|received| received.at > back && received.at < back + Duration::from_secs(12))
        .filter(|received| received.batch.observation_count() > 400)
        .cloned()
        .collect();
    let shapes = Shapes::of(&backlog, Duration::ZERO);
    eprintln!("backlog of 50 busy endpoints: {}", shapes.line(1.0));
    assert!(shapes.batches >= 10, "{}", shapes.line(1.0));
    assert!(shapes.mean_per_report() >= 14.0, "{}", shapes.line(1.0));
    // A report stops at 20 unless its window (2 s) holds more: whole rounds, so a round of
    // six can take it to 25 at most.
    assert!(
        shapes.per_report.iter().all(|count| *count <= 25),
        "{}",
        shapes.line(1.0)
    );
    // The oldest first: each batch starts from the oldest observation still waiting, so the
    // oldest each carries never goes back in time.
    let oldest: Vec<Timestamp> = backlog
        .iter()
        .map(|received| oldest_in(&received.batch))
        .collect();
    assert!(oldest.is_sorted(), "{oldest:?}");
    stored_in_order(&plane);
    assert_eq!(uploader.stats().dropped, 0);
}

#[tokio::test(start_paused = true)]
async fn an_endpoints_window_goes_whole_however_many_it_holds() {
    // Thirty observations within a second: past the 20 a backlog report stops at, but all of
    // them are the endpoint's window, which always goes whole.
    let running = start(UploaderSettings::default());
    for sequence in 0..30 {
        running
            .sink
            .emit(observed(1, 1, sequence, running.clock.now()));
        tokio::time::sleep(Duration::from_millis(33)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (plane, _) = running.finish().await;
    let reports: Vec<usize> = plane
        .received()
        .iter()
        .flat_map(|received| {
            received
                .batch
                .reports
                .iter()
                .map(EndpointReport::observation_count)
        })
        .collect();
    assert_eq!(reports, [30]);
}

#[tokio::test(start_paused = true)]
async fn the_api_down_for_3_minutes_loses_nothing() {
    let running = start(UploaderSettings::default());
    running.produce(0, 10).await;
    running.plane.down.store(true, Ordering::SeqCst);
    running.produce(10, 180).await;
    running.plane.down.store(false, Ordering::SeqCst);
    running.produce(190, 60).await;
    let (plane, uploader) = running.finish().await;

    let stored = plane.stored_sequences();
    assert_eq!(stored, (0..250).collect::<Vec<_>>(), "in order, each once");
    assert_eq!(uploader.stats().dropped, 0);
    assert_eq!(uploader.stats().delivered, 250);
    // The backlog is delivered within the longest retry wait of the API coming back.
    let caught_up = plane
        .received()
        .iter()
        .find(|received| {
            received.answered
                && received.batch.reports[0]
                    .samples
                    .iter()
                    .any(|sample| sample.sequence == 189)
        })
        .unwrap()
        .at;
    assert!(caught_up <= Duration::from_secs(190 + 11), "{caught_up:?}");
}

#[tokio::test(start_paused = true)]
async fn the_api_down_for_10_minutes_drops_the_oldest_and_counts_them() {
    let running = start(UploaderSettings::default());
    running.plane.down.store(true, Ordering::SeqCst);
    running.produce(0, 600).await;
    running.plane.down.store(false, Ordering::SeqCst);
    running.produce(600, 30).await;
    let (plane, uploader) = running.finish().await;

    let stored = plane.stored_sequences();
    let first = stored[0];
    // What is kept is the newest five minutes, in order, without holes.
    assert_eq!(stored, (first..630).collect::<Vec<_>>());
    // Kept: what was under 5 minutes old when the first retry after recovery went, which is
    // up to the longest retry wait (10 s) after it.
    assert!((300..=312).contains(&first), "first kept {first}");
    let stats = uploader.stats();
    assert_eq!(stats.dropped, first);
    assert_eq!(stats.delivered + stats.dropped, 630);
}

#[tokio::test(start_paused = true)]
async fn a_full_buffer_drops_the_oldest_first() {
    let settings = UploaderSettings {
        max_buffered: 100,
        ..UploaderSettings::default()
    };
    let running = start(settings);
    running.plane.down.store(true, Ordering::SeqCst);
    running.produce(0, 150).await;
    running.plane.down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let (plane, uploader) = running.finish().await;
    let stored = plane.stored_sequences();
    let first = stored[0];
    assert_eq!(stored, (first..150).collect::<Vec<_>>());
    assert!(stored.len() <= 100, "{}", stored.len());
    assert_eq!(uploader.stats().dropped, first);
}

#[tokio::test(start_paused = true)]
async fn a_retry_keeps_its_batch_id_and_backs_off_with_jitter() {
    let running = start(UploaderSettings::default());
    running.plane.down.store(true, Ordering::SeqCst);
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(40)).await;
    running.plane.down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(15)).await;
    let (plane, uploader) = running.finish().await;

    let received = plane.received();
    let ids: BTreeSet<Uuid> = received
        .iter()
        .map(|received| received.batch.batch_id)
        .collect();
    assert_eq!(ids.len(), 1, "one batch, sent {} times", received.len());
    let waits: Vec<Duration> = received
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at - Duration::from_millis(50))
        .collect();
    // Each wait lies between half its step and the step; steps double from 1 s up to 10 s.
    let steps = [1, 2, 4, 8, 10, 10, 10, 10];
    for (wait, step) in waits.iter().zip(steps) {
        let step = Duration::from_secs(step);
        assert!(
            *wait >= step / 2 && *wait <= step,
            "{wait:?} for a step of {step:?}"
        );
    }
    assert!(received.last().unwrap().answered);
    assert_eq!(uploader.stats().delivered, 1);
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_is_sent_again_under_the_same_id_and_stored_once() {
    let running = start(UploaderSettings::default());
    running.plane.lose_answers.store(true, Ordering::SeqCst);
    running.produce(0, 3).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    let received = plane.received();
    assert_eq!(received[0].batch.batch_id, received[1].batch.batch_id);
    assert_eq!(plane.stored_sequences(), [0, 1, 2]);
    assert_eq!(uploader.stats().delivered, 3);
}

#[tokio::test(start_paused = true)]
async fn a_stale_generation_stops_the_session_and_the_rest_counts_as_delivered() {
    let mut running = start(UploaderSettings::default());
    *running.plane.fence.lock().unwrap() = Some(FencedEndpoint {
        endpoint_id: Uuid::from_u128(1),
        current_generation: Some(2),
    });
    let now = running.clock.now();
    running.sink.emit(observed(1, 1, 0, now));
    running.sink.emit(observed(2, 5, 100, now));
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The fenced session's next observations are dropped; the new generation's go.
    let now = running.clock.now();
    running.sink.emit(observed(1, 1, 1, now));
    running.sink.emit(observed(1, 2, 2, now));
    tokio::time::sleep(Duration::from_secs(3)).await;

    let Event::Fenced(fenced) = running.events.try_recv().unwrap() else {
        panic!("not a fence");
    };
    assert_eq!(fenced.endpoint_id, Uuid::from_u128(1));
    assert_eq!(fenced.current_generation, Some(2));
    let (plane, uploader) = running.finish().await;
    let received = plane.received();
    assert_eq!(received.len(), 2, "the fenced batch is not sent again");
    let second: Vec<(u128, i64)> = received[1]
        .batch
        .reports
        .iter()
        .map(|report| (report.endpoint_id.as_u128(), report.generation))
        .collect();
    assert_eq!(second, [(1, 2)]);
    assert_eq!(plane.stored_sequences(), [100, 2]);
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.fenced), (2, 2));
}

#[tokio::test(start_paused = true)]
async fn a_configuration_change_drops_the_old_sessions_buffered_reports_on_the_409() {
    // A probe configuration change moves the assignment to a new generation with the same
    // agent (PR #13). Until the old session learns of it, it keeps reporting under the old
    // generation; batches take 2 s here, so its reports pile up behind the batch in flight.
    let mut running = start(UploaderSettings::default());
    *running.plane.cost.lock().unwrap() = Some(Cost {
        base: Duration::from_secs(2),
        per_report: Duration::ZERO,
        per_observation: Duration::ZERO,
    });
    running.produce(0, 3).await;
    *running.plane.fence.lock().unwrap() = Some(FencedEndpoint {
        endpoint_id: Uuid::from_u128(1),
        current_generation: Some(2),
    });
    // The old session's reports (generation 1), then the new session's (generation 2).
    running.produce(3, 4).await;
    for sequence in 100..104 {
        assert!(
            running
                .sink
                .emit(observed(1, 2, sequence, running.clock.now()))
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    tokio::time::sleep(Duration::from_secs(10)).await;

    let Event::Fenced(fence) = running.events.try_recv().unwrap() else {
        panic!("not a fence");
    };
    assert_eq!((fence.refused, fence.current_generation), (1, Some(2)));
    let (plane, uploader) = running.finish().await;
    // Only the batch in flight when the configuration changed carried generation 1: on its
    // 409 the reports buffered behind it were dropped, and what the old session emitted
    // after was dropped before it was sent. Nothing went again, under either generation.
    let generations: Vec<Vec<i64>> = plane
        .received()
        .iter()
        .map(|received| {
            received
                .batch
                .reports
                .iter()
                .map(|report| report.generation)
                .collect()
        })
        .collect();
    assert_eq!(
        generations
            .iter()
            .filter(|batch| batch.contains(&1))
            .count(),
        1,
        "{generations:?}"
    );
    assert!(
        generations[1..].iter().all(|batch| batch == &[2]),
        "{generations:?}"
    );
    assert_eq!(plane.stored_sequences(), [100, 101, 102, 103]);
    let stats = uploader.stats();
    assert_eq!(
        (stats.delivered, stats.fenced, stats.dropped),
        (4, 7, 0),
        "{stats:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn observations_lost_before_the_uploader_took_them_count_as_dropped() {
    let plane = FakePlane::new();
    let clock = plane.clock.clone();
    let link = Arc::new(Link::new(
        plane.clone(),
        Arc::new(clock.clone()),
        RegisterRequest {
            name: "agent-1".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ));
    let (sink, receiver) = ObservationSink::channel(1);
    let (events, _events) = mpsc::unbounded_channel();
    let uploader =
        Uploader::new(link, events, UploaderSettings::default()).counting_drops_of(&sink);
    // The queue holds one: the uploader has not run yet, so two of three are lost there.
    for sequence in 0..3 {
        sink.emit(observed(1, 1, sequence, clock.now()));
    }
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    stop.cancel();
    task.await.unwrap();
    assert_eq!(plane.stored_sequences(), [0]);
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn each_observation_is_judged_by_the_clock_offset_of_its_moment() {
    // Made while the agent's clock ran 3 s ahead; then, during an outage, the clock is
    // stepped right and the next poll measures it. Sent after the outage, the first must
    // still carry 3 s: its times are on the clock as it was.
    let running = start(UploaderSettings::default());
    running.plane.down.store(true, Ordering::SeqCst);
    running.offset.set(SignedDuration::from_secs(3));
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    running.offset.set(SignedDuration::from_millis(5));
    running.sink.emit(observed(1, 1, 1, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(20)).await;
    running.plane.down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let (plane, uploader) = running.finish().await;
    let reports: Vec<(Vec<u64>, Option<SignedDuration>)> = plane
        .stored_reports()
        .iter()
        .map(|report| {
            (
                report
                    .samples
                    .iter()
                    .map(|sample| sample.sequence)
                    .collect(),
                report.clock_offset,
            )
        })
        .collect();
    assert_eq!(
        reports,
        [
            (vec![0], Some(SignedDuration::from_secs(3))),
            (vec![1], Some(SignedDuration::from_millis(5)))
        ]
    );
    assert_eq!(uploader.stats().delivered, 2);
}

#[tokio::test(start_paused = true)]
async fn offsets_apart_by_measurement_jitter_share_a_report() {
    let running = start(UploaderSettings::default());
    for (sequence, millis) in [(0, 3_000), (1, 3_040), (2, 2_960), (3, 3_090)] {
        running.offset.set(SignedDuration::from_millis(millis));
        running
            .sink
            .emit(observed(1, 1, sequence, running.clock.now()));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, _) = running.finish().await;
    let received = plane.received();
    assert_eq!(received.len(), 1, "one batch");
    let report = &received[0].batch.reports[0];
    assert_eq!(report.samples.len(), 4);
    // The first observation's: each of the others is within 100 ms of it.
    assert_eq!(report.clock_offset, Some(SignedDuration::from_secs(3)));
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_has_one_report_in_a_batch_whatever_its_generations() {
    // Ingestion remembers a batch id per endpoint, so a second report of an endpoint in one
    // batch would be taken for a duplicate and lost: a session restarted under a new
    // generation goes in the next batch, after what its predecessor saw, while the other
    // endpoint's whole window goes in the first.
    let running = start(UploaderSettings::default());
    let now = running.clock.now();
    for (endpoint, generation, sequence) in [(1, 1, 0), (2, 1, 100), (1, 2, 1), (2, 1, 101)] {
        running
            .sink
            .emit(observed(endpoint, generation, sequence, now));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    for received in plane.received() {
        let endpoints: Vec<Uuid> = received
            .batch
            .reports
            .iter()
            .map(|report| report.endpoint_id)
            .collect();
        let unique: BTreeSet<&Uuid> = endpoints.iter().collect();
        assert_eq!(unique.len(), endpoints.len(), "{endpoints:?}");
    }
    let stored: Vec<(u128, i64, Vec<u64>)> = plane
        .stored_reports()
        .iter()
        .map(|report| {
            (
                report.endpoint_id.as_u128(),
                report.generation,
                report
                    .samples
                    .iter()
                    .map(|sample| sample.sequence)
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        stored,
        [(1, 1, vec![0]), (2, 1, vec![100, 101]), (1, 2, vec![1]),]
    );
    assert_eq!(uploader.stats().delivered, 4);
}

/// A 5-minute outage of the control plane under the busy load of `endpoints` endpoints, against
/// a plane that costs what the real ingestion costs. One batch is in flight at a time, so what
/// each endpoint observed after the outage waits for its backlog before it.
async fn drain_after_an_outage(settings: UploaderSettings, endpoints: u64) -> Drained {
    let running = start(settings);
    *running.plane.cost.lock().unwrap() = Some(INGESTION);
    let mut sequence = 0;
    emit_busy(&running, endpoints, 0.0, 10.0, &mut sequence).await;
    running.plane.down.store(true, Ordering::SeqCst);
    let backlog = emit_busy(&running, endpoints, 10.0, 310.0, &mut sequence).await;
    running.plane.down.store(false, Ordering::SeqCst);
    let recovered = running.plane.start.elapsed();
    let fresh_from = running.clock.now();
    emit_busy(&running, endpoints, 310.0, 400.0, &mut sequence).await;
    let (plane, uploader) = running.finish().await;
    let mut caught_up: HashSet<Uuid> = HashSet::new();
    let mut first_delivery = None;
    let mut first = None;
    let mut all = None;
    for received in plane
        .received()
        .iter()
        .filter(|received| received.answered && received.at >= recovered)
    {
        first_delivery.get_or_insert(received.at);
        for report in &received.batch.reports {
            let fresh = report
                .polls
                .iter()
                .flat_map(|poll| poll.renditions.iter().map(|read| read.started_at))
                .chain(report.samples.iter().map(|sample| sample.started_at))
                .any(|at| at >= fresh_from);
            if fresh {
                first.get_or_insert(received.at);
                caught_up.insert(report.endpoint_id);
            }
        }
        if all.is_none() && caught_up.len() == usize::try_from(endpoints).unwrap() {
            all = Some(received.at);
        }
    }
    let since = |at: Option<Duration>| at.map_or(Duration::MAX, |at| at - recovered);
    Drained {
        backlog,
        first_delivery: since(first_delivery),
        first: since(first),
        all: since(all),
        stats: uploader.stats(),
    }
}

/// How a backlog drained, from the moment the plane came back.
#[derive(Debug)]
struct Drained {
    /// Observations made during the outage.
    backlog: usize,
    /// Until the first batch was taken: the retry wait then running.
    first_delivery: Duration,
    /// Until the first endpoint had an observation made after the outage stored.
    first: Duration,
    /// Until every endpoint had: the backlog drained.
    all: Duration,
    stats: UploadStats,
}

#[tokio::test(start_paused = true)]
async fn a_5_minute_backlog_of_300_busy_endpoints_drains_within_a_minute() {
    // An agent's worst case (ADR 0015): 300 busy endpoints, 1,250 observations a second, each
    // read and each sample one, so about 375,000 wait when the plane comes back. The buffer
    // here holds all of them; the default one holds 100,000, the last 80 s of this load, and
    // drops the older ones (the `buffer_memory` test measures both). Reports of about 16 of each
    // endpoint's oldest, 30 reports a batch, go at about 9,000 observations a second against
    // the plane's cost, so the backlog goes in well under a minute; observations that reach
    // the 5-minute age limit meanwhile are dropped, as ingestion would refuse them.
    let settings = UploaderSettings {
        max_buffered: 500_000,
        max_buffered_bytes: 1 << 30,
        ..UploaderSettings::default()
    };
    let drained = drain_after_an_outage(settings, 300).await;
    eprintln!(
        "a 5-minute outage of 300 busy endpoints ({} observations made during it): the first \
         batch taken {:.1} s after the plane came back, the first endpoint caught up after \
         {:.1} s, every endpoint after {:.1} s ({} delivered, {} dropped)",
        drained.backlog,
        drained.first_delivery.as_secs_f64(),
        drained.first.as_secs_f64(),
        drained.all.as_secs_f64(),
        drained.stats.delivered,
        drained.stats.dropped,
    );
    assert!(drained.all < Duration::from_secs(60), "{drained:?}");
}

#[tokio::test(start_paused = true)]
async fn stopping_sends_what_is_buffered_first() {
    let running = start(UploaderSettings::default());
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (plane, _) = running.finish().await;
    assert_eq!(plane.stored_sequences(), [0]);
}

#[tokio::test(start_paused = true)]
async fn a_batch_too_large_is_split_and_a_refused_one_dropped() {
    let running = start(UploaderSettings::default());
    running.plane.refusals.lock().unwrap().extend([
        ControlError::TooLarge("the most is 500".to_owned()),
        ControlError::TooLarge("the most is 500".to_owned()),
    ]);
    for sequence in 0..4 {
        running
            .sink
            .emit(observed(1, 1, sequence, running.clock.now()));
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Halved twice: one observation, then the rest as they fit.
    let sizes: Vec<usize> = running
        .plane
        .received()
        .iter()
        .map(|received| received.batch.observation_count())
        .collect();
    assert_eq!(sizes[..3], [4, 2, 1]);
    assert_eq!(running.plane.stored_sequences(), [0, 1, 2, 3]);
    let ids: BTreeSet<Uuid> = running
        .plane
        .received()
        .iter()
        .map(|received| received.batch.batch_id)
        .collect();
    assert_eq!(
        ids.len(),
        running.plane.received().len(),
        "each split under a new id"
    );

    // A batch refused for good is dropped and counted, not sent again.
    running
        .plane
        .refusals
        .lock()
        .unwrap()
        .push(ControlError::Refused {
            status: 422,
            code: "invalid_report".to_owned(),
            detail: "poll 1, rendition read 1: rendition is empty".to_owned(),
        });
    running.sink.emit(observed(1, 1, 10, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(10)).await;
    running.sink.emit(observed(1, 1, 11, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    assert_eq!(plane.stored_sequences(), [0, 1, 2, 3, 11]);
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (5, 1));
}

#[tokio::test(start_paused = true)]
async fn a_single_observation_too_large_is_dropped() {
    let running = start(UploaderSettings::default());
    running
        .plane
        .refusals
        .lock()
        .unwrap()
        .push(ControlError::TooLarge("the most is 500".to_owned()));
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    running.sink.emit(observed(1, 1, 1, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    assert_eq!(plane.stored_sequences(), [1]);
    assert_eq!(uploader.stats().dropped, 1);
}

#[tokio::test(start_paused = true)]
async fn the_buffer_is_bounded_in_bytes_and_drops_the_oldest() {
    // Each sample carries a 2 KB request; 40 KB of buffer keeps about the newest 18.
    let settings = UploaderSettings {
        max_buffered_bytes: 40_000,
        ..UploaderSettings::default()
    };
    let running = start(settings);
    running.plane.down.store(true, Ordering::SeqCst);
    for sequence in 0..100 {
        assert!(
            running
                .sink
                .emit(heavy(sequence, running.clock.now(), 2_000))
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    running.plane.down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let (plane, uploader) = running.finish().await;
    let stored = plane.stored_sequences();
    let first = stored[0];
    assert_eq!(
        stored,
        (first..100).collect::<Vec<_>>(),
        "the newest, in order"
    );
    assert!((15..=22).contains(&stored.len()), "{} kept", stored.len());
    let stats = uploader.stats();
    assert_eq!((stats.dropped, stats.delivered), (first, 100 - first));
}

#[tokio::test(start_paused = true)]
async fn a_batch_is_bounded_in_bytes_as_well_as_in_observations() {
    let settings = UploaderSettings {
        batch_bytes: 10_000,
        ..UploaderSettings::default()
    };
    let running = start(settings);
    for sequence in 0..20 {
        running
            .sink
            .emit(heavy(sequence, running.clock.now(), 2_000));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    let sizes: Vec<usize> = plane
        .received()
        .iter()
        .map(|received| serde_json::to_vec(&received.batch).unwrap().len())
        .collect();
    assert!(sizes.len() >= 4, "{sizes:?}");
    assert!(sizes.iter().all(|size| *size <= 10_500), "{sizes:?}");
    assert_eq!(plane.stored_sequences(), (0..20).collect::<Vec<_>>());
    assert_eq!(uploader.stats().delivered, 20);
}

#[tokio::test(start_paused = true)]
async fn a_round_over_the_batch_limit_goes_as_rounds_that_fit() {
    // A setting over the protocol's limit is held to it.
    let running = start(UploaderSettings {
        batch_observations: 2_000,
        ..UploaderSettings::default()
    });
    running.sink.emit(round(1_100, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    let counts: Vec<usize> = plane
        .received()
        .iter()
        .map(|received| received.batch.observation_count())
        .collect();
    assert!(
        counts
            .iter()
            .all(|count| *count <= MAX_OBSERVATIONS_PER_BATCH),
        "{counts:?}"
    );
    assert_eq!(counts.iter().sum::<usize>(), 1_101);
    let reports = plane.stored_reports();
    let polls: Vec<&Poll> = reports.iter().flat_map(|report| &report.polls).collect();
    assert_eq!(polls.iter().filter(|poll| poll.ladder.is_some()).count(), 1);
    let read: BTreeSet<&str> = polls
        .iter()
        .flat_map(|poll| poll.renditions.iter().map(|read| read.rendition.as_str()))
        .collect();
    assert_eq!(read.len(), 1_100, "every read delivered once");
    assert_eq!(uploader.stats().delivered, 1_101);
    assert_eq!(uploader.stats().dropped, 0);
}

#[tokio::test(start_paused = true)]
async fn a_single_round_or_observation_too_large_is_split_or_trimmed_never_lost() {
    let running = start(UploaderSettings::default());
    // A round of five observations alone in its batch: halved into two rounds, the ladder
    // read with the first.
    running
        .plane
        .refusals
        .lock()
        .unwrap()
        .push(ControlError::TooLarge("over the body limit".to_owned()));
    running.sink.emit(round(4, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let reports = running.plane.stored_reports();
    let polls: Vec<usize> = reports
        .iter()
        .flat_map(|report| &report.polls)
        .map(|poll| usize::from(poll.ladder.is_some()) + poll.renditions.len())
        .collect();
    assert_eq!(polls, [3, 2]);

    // One observation too large: sent again without its request record, which is where a
    // server's size goes; delivered, counted as trimmed rather than dropped.
    running
        .plane
        .refusals
        .lock()
        .unwrap()
        .push(ControlError::TooLarge("over the body limit".to_owned()));
    running.sink.emit(heavy(7, running.clock.now(), 2_000));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let reports = running.plane.stored_reports();
    let sample = &reports.last().unwrap().samples[0];
    assert_eq!(sample.sequence, 7);
    assert_eq!(sample.request, None);

    // Still too large without it: dropped and counted.
    running.plane.refusals.lock().unwrap().extend([
        ControlError::TooLarge("over the body limit".to_owned()),
        ControlError::TooLarge("over the body limit".to_owned()),
    ]);
    running.sink.emit(heavy(8, running.clock.now(), 2_000));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    assert_eq!(plane.stored_sequences(), [7]);
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (6, 1));
}

#[tokio::test(start_paused = true)]
async fn a_batch_refused_as_invalid_loses_only_the_observation_it_cannot_take() {
    // A rolling deploy: the server does not know a value one observation carries, and
    // refuses any batch holding it, storing nothing. Only that observation may be lost.
    for status in [422, 400] {
        let running = start(UploaderSettings::default());
        running.plane.invalid_status.store(status, Ordering::SeqCst);
        running.plane.invalid.lock().unwrap().insert(13);
        for sequence in 0..40 {
            let endpoint = u128::from(sequence % 4);
            running
                .sink
                .emit(observed(endpoint, 1, sequence, running.clock.now()));
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        let (plane, uploader) = running.finish().await;
        let mut stored = plane.stored_sequences();
        stored.sort_unstable();
        let expected: Vec<u64> = (0..40).filter(|sequence| *sequence != 13).collect();
        assert_eq!(stored, expected, "{status}");
        let stats = uploader.stats();
        assert_eq!((stats.delivered, stats.dropped), (39, 1), "{status}");
        // Isolated by halving: a refusal per halving, each half under a new id. A half that is
        // delivered lets the next batch take the rest together again, by endpoint, with the
        // refused observation among them, so a search costs up to about a refusal and a
        // delivery per halving: never one send per observation.
        let received = plane.received();
        assert!(received.len() <= 3 * 6, "{} sends", received.len());
        let ids: BTreeSet<Uuid> = received.iter().map(|r| r.batch.batch_id).collect();
        assert_eq!(ids.len(), received.len(), "{status}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_round_refused_as_invalid_loses_only_the_read_it_cannot_take() {
    let running = start(UploaderSettings::default());
    let mut round = round(6, running.clock.now());
    if let Item::Poll(poll) = &mut round.item {
        poll.renditions[4].rendition = "bad/index.m3u8".to_owned();
    }
    running.sink.emit(round);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let (plane, uploader) = running.finish().await;
    let polls: Vec<Poll> = plane
        .stored_reports()
        .into_iter()
        .flat_map(|report| report.polls)
        .collect();
    let read: BTreeSet<String> = polls
        .iter()
        .flat_map(|poll| poll.renditions.iter().map(|read| read.rendition.clone()))
        .collect();
    assert_eq!(read.len(), 5, "{read:?}");
    assert!(!read.contains("bad/index.m3u8"));
    assert_eq!(polls.iter().filter(|poll| poll.ladder.is_some()).count(), 1);
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (6, 1));
}

#[test]
fn the_isolation_budget_follows_the_protocols_batch_limit() {
    // A batch holds at most the protocol's limit of observations, so of entries, and a round
    // alone is cut to at most that limit too. One search for a refused observation is then a
    // refusal at each size the entries halve through down to the one entry, and one at each
    // size that entry halves through down to one read: at most twice the halvings of the
    // limit, and one. The budget allows two searches back to back.
    let mut halvings = 0;
    while (1_usize << halvings) < MAX_OBSERVATIONS_PER_BATCH {
        halvings += 1;
    }
    assert_eq!(MAX_ISOLATING_REFUSALS, 2 * (2 * halvings + 1));
}

#[tokio::test(start_paused = true)]
async fn two_refused_reads_of_a_round_at_the_protocols_limit_are_each_lost_alone() {
    // The largest round a batch carries, two of its reads refused: two searches back to back,
    // within the budget, and only those two lost.
    let running = start(UploaderSettings::default());
    let mut round = round(MAX_OBSERVATIONS_PER_BATCH - 1, running.clock.now());
    if let Item::Poll(poll) = &mut round.item {
        poll.renditions[0].rendition = "bad-0/index.m3u8".to_owned();
        poll.renditions[1].rendition = "bad-1/index.m3u8".to_owned();
    }
    running.sink.emit(round);
    tokio::time::sleep(Duration::from_secs(30)).await;
    let (plane, uploader) = running.finish().await;
    let stats = uploader.stats();
    let total = u64::try_from(MAX_OBSERVATIONS_PER_BATCH).unwrap();
    assert_eq!((stats.delivered, stats.dropped), (total - 2, 2));
    // The longest run of refusals without a delivery between.
    let mut run = 0_u32;
    let mut longest = 0_u32;
    for received in plane.received() {
        if received.answered {
            run = 0;
        } else {
            run += 1;
            longest = longest.max(run);
        }
    }
    assert!(
        longest <= MAX_ISOLATING_REFUSALS,
        "{longest} refusals in a row"
    );
}

#[tokio::test(start_paused = true)]
async fn a_plane_that_refuses_everything_is_not_flooded_with_halves() {
    // Isolating one invalid observation in a full batch takes at most 19 refusals; a plane
    // that refuses everything would take about twice the batch size per batch. Past the
    // budget's refusals without a delivery, refused batches are dropped whole until one is
    // delivered.
    let running = start(UploaderSettings::default());
    running.plane.refuse_all.store(true, Ordering::SeqCst);
    for second in 0..60 {
        for sequence in 0..20 {
            running
                .sink
                .emit(observed(1, 1, second * 100 + sequence, running.clock.now()));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let sends = running.plane.received().len();
    // Thirty batches of 40 at a 2 s flush: the budget's refusals isolating, then one send per
    // batch.
    let budget = usize::try_from(MAX_ISOLATING_REFUSALS).unwrap();
    assert!(sends <= budget + 30, "{sends} sends");
    let before = running.uploader.stats();
    assert_eq!(before.delivered, 0);
    // The plane takes them again: delivered, and isolation is back for the next refusal.
    running.plane.refuse_all.store(false, Ordering::SeqCst);
    running
        .sink
        .emit(observed(1, 1, 9_000, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    running.plane.invalid.lock().unwrap().insert(9_013);
    for sequence in 9_010..9_020 {
        running
            .sink
            .emit(observed(1, 1, sequence, running.clock.now()));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (plane, uploader) = running.finish().await;
    let stored = plane.stored_sequences();
    assert!(stored.contains(&9_000));
    let late: Vec<u64> = stored
        .into_iter()
        .filter(|sequence| *sequence > 9_000)
        .collect();
    assert_eq!(late.len(), 9, "{late:?}");
    // What was refused is lost, what waited for the next flush is delivered with the rest,
    // and of the batch after only the one observation refused is lost.
    let stats = uploader.stats();
    assert_eq!(stats.delivered + stats.dropped, 60 * 20 + 11);
    assert_eq!(stats.dropped, before.dropped + 1);
}

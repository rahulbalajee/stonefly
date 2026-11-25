//! The uploader on paused time against a fake control plane that can go down: a batch once
//! 200 observations wait or after 2 s, up to 500 while more wait, a 5-minute buffer through an
//! outage (3 minutes loses nothing, 10 drops the oldest and counts them) and how long its
//! backlog takes to drain against a plane costing what ingestion costs, retries that keep
//! their batch id, the 409 `stale_generation` that stops a fenced session and is otherwise a
//! receipt, and a 400 or 422 that loses only the observation the server cannot take.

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
use stonefly_agent_core::uploader::{UploadStats, Uploader, UploaderSettings};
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

/// What a batch cost the real ingestion over PostgreSQL 18 in Docker on a laptop, debug build,
/// as `what_a_batch_costs_ingestion` (the agent binary's end-to-end tests) measured it: 200
/// observations over 50 endpoints took 275 to 281 ms, 500 over 50 took 305 to 318 ms, 200
/// over one took 26 ms and 500 over one 69 ms.
const INGESTION: Cost = Cost {
    base: Duration::from_millis(2),
    per_report: Duration::from_micros(5_300),
    per_observation: Duration::from_micros(140),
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
async fn a_trickle_is_sent_every_2_s_and_a_burst_as_soon_as_200_wait() {
    let running = start(UploaderSettings::default());
    // One observation: it waits 2 s for company, then goes alone.
    running.sink.emit(observed(1, 1, 0, running.clock.now()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    // A burst of 450: a batch as soon as 200 wait, then the 250 that waited behind it in one
    // batch (up to 500 go together while more than 200 wait).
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
    assert_eq!(shape, [(2_050, 1), (3_050, 200), (3_100, 250)]);
    assert_eq!(plane.stored_sequences(), (0..=450).collect::<Vec<_>>());
    assert_eq!(uploader.stats().delivered, 451);
    assert_eq!(uploader.stats().dropped, 0);
    // Reports carry the agent id and one report per endpoint and generation.
    let batch = &plane.received()[1].batch;
    assert_eq!(batch.agent_id, Uuid::from_u128(0xa1));
    assert_eq!(batch.reports.len(), 1);
    assert_eq!(batch.reports[0].generation, 1);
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
    // generation goes in the next batch, after what its predecessor saw.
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
        [
            (1, 1, vec![0]),
            (2, 1, vec![100]),
            (1, 2, vec![1]),
            (2, 1, vec![101])
        ]
    );
    assert_eq!(uploader.stats().delivered, 4);
}

/// How long after a 5-minute outage of the control plane the agent's fresh observations are
/// stored again: `endpoints` endpoints making `per_second` observations a second between
/// them, against a plane that costs what the real ingestion costs. One batch is in flight at
/// a time, so the first observation made after the outage waits for the backlog before it.
async fn drain_after_an_outage(
    settings: UploaderSettings,
    endpoints: u64,
    per_second: u64,
) -> (Duration, UploadStats) {
    let running = start(settings);
    *running.plane.cost.lock().unwrap() = Some(INGESTION);
    let tick = Duration::from_millis(100);
    let per_tick = per_second / 10;
    let mut sequence: u64 = 0;
    let produce = async |sequence: &mut u64, for_how_long: Duration| {
        let until = tokio::time::Instant::now() + for_how_long;
        while tokio::time::Instant::now() < until {
            for _ in 0..per_tick {
                let endpoint = u128::from(*sequence % endpoints) + 1;
                running
                    .sink
                    .emit(observed(endpoint, 1, *sequence, running.clock.now()));
                *sequence += 1;
            }
            tokio::time::sleep(tick).await;
        }
    };
    produce(&mut sequence, Duration::from_secs(10)).await;
    running.plane.down.store(true, Ordering::SeqCst);
    produce(&mut sequence, Duration::from_secs(300)).await;
    running.plane.down.store(false, Ordering::SeqCst);
    let recovered = running.plane.start.elapsed();
    let first_fresh = sequence;
    let mut stored_at = None;
    for _ in 0..60 {
        produce(&mut sequence, Duration::from_secs(10)).await;
        stored_at = running.plane.received().iter().find_map(|received| {
            (received.answered
                && received.batch.reports.iter().any(|report| {
                    report
                        .samples
                        .iter()
                        .any(|sample| sample.sequence == first_fresh)
                }))
            .then_some(received.at)
        });
        if stored_at.is_some() {
            break;
        }
    }
    let (_, uploader) = running.finish().await;
    (
        stored_at.map_or(Duration::MAX, |at| at - recovered),
        uploader.stats(),
    )
}

#[tokio::test(start_paused = true)]
async fn a_backlog_after_a_5_minute_outage_drains_in_about_a_minute() {
    // About 100,000 observations wait when the plane comes back: 50 endpoints making 330 a
    // second between them, as 50 endpoints of 8 playlists at 2 s with every new segment
    // sampled do. Each endpoint's report is most of what a batch costs, so taking up to 500
    // a batch while more wait spends each on more observations: measured, 146 s at 200 a
    // batch and 67 s at up to 500.
    let one_size = UploaderSettings {
        backlog_observations: 200,
        ..UploaderSettings::default()
    };
    let mut drained = Vec::new();
    for settings in [one_size, UploaderSettings::default()] {
        let (took, stats) = drain_after_an_outage(settings, 50, 330).await;
        eprintln!(
            "batches of 200 to {}: the first observation after the outage stored {:.1} s after \
             it ({} delivered; {} dropped, the fresh ones still held when the test stopped)",
            settings.backlog_observations,
            took.as_secs_f64(),
            stats.delivered,
            stats.dropped,
        );
        drained.push(took);
    }
    assert!(drained[0] > Duration::from_secs(140), "{drained:?}");
    assert!(drained[1] < Duration::from_secs(75), "{drained:?}");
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
        backlog_observations: 2_000,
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
        // Isolated by halving: a refusal per halving, each half under a new id.
        let received = plane.received();
        assert!(received.len() <= 2 * 6 + 1, "{} sends", received.len());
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

#[tokio::test(start_paused = true)]
async fn a_plane_that_refuses_everything_is_not_flooded_with_halves() {
    // Isolating one invalid observation in a full batch takes at most 15 refusals; a plane
    // that refuses everything would take about twice the batch size per batch. Past 32
    // refusals without a delivery, refused batches are dropped whole until one is delivered.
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
    // Thirty batches of 40 at a 2 s flush: 32 refusals isolating, then one send per batch.
    assert!(sends <= 32 + 30, "{sends} sends");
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

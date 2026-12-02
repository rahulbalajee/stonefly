//! What the upload buffer costs in memory, measured rather than estimated: the agent's
//! worst-case load (300 busy endpoints of eight renditions at a 2 s target, about 1,250
//! observations a second, ADR 0015) against a control plane that is down, with observations
//! shaped as a session reports them (good reads with their snapshot and request record, a
//! CloudFront-like URL and the response headers the fetcher keeps, every number jittered as
//! real reads are), made on session threads and freed on the uploader's. Each test reads the
//! process's resident memory before and after and prints what the buffer holds, plain and
//! compressed; under the default caps the buffer must hold 5 minutes of the load and fit the
//! chart's 512Mi memory limit beside `SESSIONS` and `HEADROOM`. Ignored, so CI never runs it:
//! run it in release, one test a process, as nextest does:
//!
//! ```text
//! cargo nextest run --release -p stonefly-agent-core --test buffer_memory --run-ignored only --no-capture
//! ```
//!
//! and on Linux with glibc, as the agent image runs, one test at a time from a checkout:
//!
//! ```text
//! docker run --rm -v "$PWD":/src:ro -w /src -e CARGO_TARGET_DIR=/tmp/target \
//!     -e RUSTUP_TOOLCHAIN=1.100.0 rust:1.100.0-trixie cargo test --release --locked \
//!     -p stonefly-agent-core --test buffer_memory -- --ignored --exact <test> --nocapture
//! ```
//!
//! The observations are made on 4 session threads, or on as many as
//! `BUFFER_MEMORY_SESSION_THREADS` says (`-e BUFFER_MEMORY_SESSION_THREADS=16`): the agent's
//! runtime has a worker per CPU it sees and the chart sets no CPU limit, so on a large node its
//! sessions run on more threads, and glibc may give each its own arena. Measured on glibc at 1,
//! 4, 8, 16 and 32 threads, resident memory grew about 0.3 MiB a thread.
//!
//! Resident memory is what `ps` reports. On macOS it leaves out pages the system has
//! compressed, so on a loaded machine it can read well under the heap; the heap itself was
//! measured with a counting global allocator in a copy of this test outside the workspace,
//! which forbids unsafe code. The figures, on glibc and on macOS, are in ADR 0015 ("The
//! agent's upload buffer").
//!
//! What it does not measure is the sessions: `SESSIONS` is what E5 measured for streams of
//! three renditions at 4 s, lighter than this load's, so passing `fits` says the buffer leaves
//! the sessions at least that much, not that an agent of this load fits.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "a measurement"
)]

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use metrics_exporter_prometheus::PrometheusBuilder;
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::uploader::{Uploader, UploaderSettings};
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest, Header, LadderOutcome,
    LadderRead, ObservationBatch, Poll, ProbeTestResult, ReadOutcome, RegisterRequest,
    RegisterResponse, RenditionRead, RequestRecord, Sample, SampleOutcome, Snapshot,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The worst case ADR 0015 prices: 300 endpoints of eight renditions at a 2 s target duration.
const ENDPOINTS: u64 = 300;

/// The agent's working set at 300 streams as E5 measured it on kind, on glibc (the chart's
/// `agent.resources` comment): streams of three renditions at a 4 s target. The sessions of
/// this file's load, eight renditions at 2 s, have not been measured, and likely hold more.
const SESSIONS: u64 = 150 * 1024 * 1024;

/// The chart's memory limit for an agent.
const LIMIT: u64 = 512 * 1024 * 1024;

/// What the measurement leaves for the allocator, the runtime and everything else the buffer
/// is not: a buffer that needs more than the rest does not fit.
const HEADROOM: u64 = 96 * 1024 * 1024;

/// Numbers that vary as real reads do (timings, sizes, which edge answered), so the buffer
/// compresses no better than it would in production: xorshift, seeded per value.
fn jitter(seed: u64, below: u64) -> u64 {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D) % below.max(1)
}

/// How long ingestion still takes an observation, so how long the buffer keeps one.
const KEPT: Duration = Duration::from_secs(300);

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

/// A control plane that takes nothing and keeps nothing: every batch is refused as if it were
/// unreachable, so the buffer holds all and only what the sessions saw.
struct DownPlane {
    clock: PausedClock,
}

#[async_trait]
impl ControlPlane for DownPlane {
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

    async fn observations(&self, _batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        Err(ControlError::Unavailable("connection refused".to_owned()))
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

/// A request record as the fetcher keeps one for a CloudFront edge: a redacted BLIVE-shaped
/// URL of the endpoint's own job to `file`, and the allowlisted headers such an edge answers
/// with, from one of the endpoint's edges.
fn request(endpoint: u64, file: &str, bytes: u64, seed: u64) -> RequestRecord {
    let header = |name: &str, value: String| Header {
        name: name.to_owned(),
        value,
    };
    let edge = jitter(seed, 8);
    let elapsed = 8_000 + jitter(seed + 1, 240_000);
    RequestRecord {
        url: format!(
            "https://d{:013x}.cdn.example.com/{:032x}/us-east-1/12345678900{:02}/REDACTED/{file}",
            jitter(endpoint, 1 << 52),
            (u128::from(jitter(endpoint + 7, u64::MAX)) << 64) | u128::from(endpoint),
            endpoint % 40,
        ),
        status: Some(200),
        server_ip: Some(IpAddr::V4(Ipv4Addr::new(
            192,
            0,
            2,
            u8::try_from(1 + ((endpoint * 8 + edge) % 250)).unwrap(),
        ))),
        time_to_first_byte: Some(SignedDuration::from_micros(
            i64::try_from(elapsed * 2 / 3).unwrap(),
        )),
        elapsed: SignedDuration::from_micros(i64::try_from(elapsed).unwrap()),
        bytes,
        headers: vec![
            header("age", jitter(seed + 2, 4).to_string()),
            header("cache-control", "max-age=1".to_owned()),
            header("server", "AmazonS3".to_owned()),
            header(
                "via",
                format!(
                    "1.1 {:032x}.cdn.example.com (CloudFront)",
                    u128::from(jitter(endpoint * 16 + edge, u64::MAX))
                ),
            ),
            header(
                "x-cache",
                [
                    "Hit from cloudfront",
                    "Miss from cloudfront",
                    "RefreshHit from cloudfront",
                ][usize::try_from(jitter(seed + 3, 3)).unwrap()]
                .to_owned(),
            ),
            header(
                "x-amz-cf-pop",
                format!("IAD{}-P{}", 50 + edge, 1 + edge % 3),
            ),
        ],
        redirects: Vec::new(),
    }
}

fn snapshot(newest: u64, at: Timestamp, seed: u64) -> Snapshot {
    Snapshot {
        target_duration: SignedDuration::from_secs(2),
        newest_sequence: newest,
        segment_count: 10,
        newest_segment_duration: SignedDuration::from_millis(
            [2_002, 1_968, 2_000, 2_035][usize::try_from(jitter(seed, 4)).unwrap()],
        ),
        newest_segment_start: Some(
            at.checked_sub(SignedDuration::from_millis(
                1_000 + i64::try_from(jitter(seed + 1, 5_000)).unwrap(),
            ))
            .unwrap(),
        ),
        mean_segment_duration: SignedDuration::from_micros(
            1_995_000 + i64::try_from(jitter(seed + 2, 10_000)).unwrap(),
        ),
        cadence_spread: Some(SignedDuration::from_micros(
            i64::try_from(jitter(seed + 3, 40_000)).unwrap(),
        )),
        ended: false,
        gaps: None,
        timeline_breaks: Vec::new(),
        timeline_breaks_known_from: newest - 9,
        spec_warnings: Vec::new(),
        longest_segment_duration: None,
        skipped_segments: None,
    }
}

const VIDEO: [&str; 6] = ["1080p", "720p", "540p", "360p", "234p", "subs"];
const AUDIO: [&str; 2] = ["audio-en", "audio-es"];

/// One round of good reads of `names`, with the ladder when `ladder`.
fn round(endpoint: u64, names: &[&str], ladder: bool, newest: u64, at: Timestamp) -> Observed {
    let read = |(n, name): (usize, &&str)| {
        let seed = (endpoint << 40) ^ (newest << 8) ^ (u64::try_from(n).unwrap() * 97);
        let started = at
            .checked_add(SignedDuration::from_nanos(
                i64::try_from(jitter(seed, 50_000_000)).unwrap(),
            ))
            .unwrap();
        RenditionRead {
            rendition: format!("{name}/index.m3u8"),
            started_at: started,
            elapsed: SignedDuration::from_micros(
                8_000 + i64::try_from(jitter(seed + 5, 240_000)).unwrap(),
            ),
            outcome: ReadOutcome::Ok(snapshot(newest, started, seed + 11)),
            request: Some(request(
                endpoint,
                &format!("{name}/index.m3u8"),
                900 + jitter(seed + 17, 900),
                seed + 23,
            )),
        }
    };
    Observed {
        endpoint_id: Uuid::from_u128(u128::from(endpoint) + 1),
        generation: 1,
        item: Item::Poll(Poll {
            ladder: ladder.then(|| LadderRead {
                started_at: at,
                outcome: LadderOutcome::Ok {
                    renditions: VIDEO
                        .iter()
                        .chain(&AUDIO)
                        .map(|name| format!("{name}/index.m3u8"))
                        .collect(),
                    spec_warnings: Vec::new(),
                },
                request: Some(request(
                    endpoint,
                    "master.m3u8",
                    900 + jitter(newest ^ endpoint, 500),
                    (newest << 20) ^ endpoint,
                )),
            }),
            renditions: names.iter().enumerate().map(read).collect(),
        }),
        clock_offset: None,
    }
}

fn sample(endpoint: u64, sequence: u64, at: Timestamp) -> Observed {
    let seed = (endpoint << 32) ^ sequence ^ 0x5a5a;
    let total = 80_000 + jitter(seed, 820_000);
    let bytes = 300_000 + jitter(seed + 1, 600_000);
    Observed {
        endpoint_id: Uuid::from_u128(u128::from(endpoint) + 1),
        generation: 1,
        item: Item::Sample(Sample {
            rendition: "360p/index.m3u8".to_owned(),
            sequence,
            started_at: at
                .checked_add(SignedDuration::from_nanos(
                    i64::try_from(jitter(seed + 2, 50_000_000)).unwrap(),
                ))
                .unwrap(),
            segment_duration: SignedDuration::from_millis(2_002),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_micros(i64::try_from(total / 5).unwrap()),
                total: SignedDuration::from_micros(i64::try_from(total).unwrap()),
                bytes,
            },
            request: Some(request(
                endpoint,
                &format!("360p/segment_{sequence}.ts"),
                bytes,
                seed + 3,
            )),
        }),
        clock_offset: None,
    }
}

/// An item's JSON, as the uploader counts it.
fn json(observed: &Observed) -> u64 {
    let bytes = match &observed.item {
        Item::Poll(poll) => serde_json::to_vec(poll).unwrap().len(),
        Item::Sample(sample) => serde_json::to_vec(sample).unwrap().len(),
    };
    u64::try_from(bytes).unwrap()
}

/// The resident memory of this process, in bytes, as `ps` reports it.
fn resident() -> u64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    let kib: u64 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kib * 1024
}

/// What the buffer held at the end of the outage.
#[derive(Debug)]
struct Held {
    outage: Duration,
    /// The session threads the observations were made on.
    threads: u64,
    emitted: u64,
    held: u64,
    /// The JSON of everything made during the outage, as the uploader counts it.
    json_made: u64,
    /// What the buffer held in memory: the JSON of its newest observations, held plain, and
    /// the blocks holding the rest compressed.
    plain_bytes: u64,
    compressed_bytes: u64,
    resident_before: u64,
    resident_after: u64,
}

impl Held {
    fn resident_growth(&self) -> u64 {
        self.resident_after.saturating_sub(self.resident_before)
    }

    /// Whether the agent fits its memory limit holding this: the sessions' working set, the
    /// buffer as resident memory grew with it, and headroom. A floor: see `SESSIONS`.
    fn fits(&self) {
        assert!(
            SESSIONS + self.resident_growth() + HEADROOM <= LIMIT,
            "the buffer grew resident memory by {} MiB: with the sessions' 150 MiB and 96 MiB \
             of headroom that is over the 512 MiB limit",
            self.resident_growth() / (1024 * 1024)
        );
        // Resident memory can read low when the system compresses pages; what the buffer
        // counts itself cannot.
        assert!(
            SESSIONS + self.plain_bytes + self.compressed_bytes + HEADROOM <= LIMIT,
            "{self:?}"
        );
    }
}

/// The threads the sessions' observations are made on: 4, or `BUFFER_MEMORY_SESSION_THREADS`.
/// The agent's runtime has a worker per CPU it sees, and each worker that allocates may get
/// an arena of glibc's own, so an agent on a larger node makes them on more threads than this.
fn session_threads() -> u64 {
    match std::env::var("BUFFER_MEMORY_SESSION_THREADS") {
        Err(_) => 4,
        Ok(threads) => threads
            .parse()
            .ok()
            .filter(|&count| count > 0)
            .unwrap_or_else(|| panic!("BUFFER_MEMORY_SESSION_THREADS={threads} is no count")),
    }
}

/// What one 2 s tick of one endpoint observes: its video round (the ladder every 30 s), its
/// audio round, and a sample every 7.5 s; how many observations, and their JSON.
fn observe(sink: &ObservationSink, endpoint: u64, tick: u64, at: Timestamp) -> (u64, u64) {
    let newest = 1_000 + tick;
    let video = round(endpoint, &VIDEO, tick.is_multiple_of(15), newest, at);
    let audio = round(endpoint, &AUDIO, false, newest, at);
    let mut made =
        u64::try_from(video.item.observation_count() + audio.item.observation_count()).unwrap();
    let mut json_made = json(&video) + json(&audio);
    assert!(sink.emit(video));
    assert!(sink.emit(audio));
    // A sample every 7.5 s: in the ticks where a multiple of 7.5 s falls.
    if (tick * 2 * 2) / 15 != ((tick + 1) * 2 * 2) / 15 {
        let sample = sample(endpoint, newest, at);
        json_made += json(&sample);
        assert!(sink.emit(sample));
        made += 1;
    }
    (made, json_made)
}

/// The sessions, on threads of their own as on the runtime's workers: the uploader frees on
/// its thread what was allocated on theirs, the pattern an allocator's per-thread arenas may
/// keep resident. The paused clock needs a runtime of one thread, so these stand in for the
/// others.
#[derive(Debug)]
struct Sessions(Vec<SessionThread>);

#[derive(Debug)]
struct SessionThread {
    ticks: std::sync::mpsc::Sender<(u64, Timestamp)>,
    made: std::sync::mpsc::Receiver<(u64, u64)>,
    thread: std::thread::JoinHandle<()>,
}

impl Sessions {
    /// Each of `threads` threads observes every `threads`-th endpoint.
    fn start(sink: &ObservationSink, threads: u64) -> Self {
        let step = usize::try_from(threads).unwrap();
        let threads = (0..threads)
            .map(|first| {
                let (ticks, tick_rx) = std::sync::mpsc::channel::<(u64, Timestamp)>();
                let (made_tx, made) = std::sync::mpsc::channel();
                let sink = sink.clone();
                let thread = std::thread::spawn(move || {
                    while let Ok((tick, at)) = tick_rx.recv() {
                        let observed = (first..ENDPOINTS)
                            .step_by(step)
                            .map(|endpoint| observe(&sink, endpoint, tick, at))
                            .fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
                        made_tx.send(observed).unwrap();
                    }
                });
                SessionThread {
                    ticks,
                    made,
                    thread,
                }
            })
            .collect();
        Self(threads)
    }

    /// One tick of every endpoint, made on the session threads; how many observations, and
    /// their JSON.
    fn tick(&self, tick: u64, at: Timestamp) -> (u64, u64) {
        for thread in &self.0 {
            thread.ticks.send((tick, at)).unwrap();
        }
        self.0
            .iter()
            .map(|thread| thread.made.recv().unwrap())
            .fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1))
    }

    fn stop(self) {
        for SessionThread { ticks, thread, .. } in self.0 {
            drop(ticks);
            thread.join().unwrap();
        }
    }
}

/// Every 2 s of an outage of `outage`, each endpoint's video round (the ladder every 30 s) and
/// audio round, and a sample every 7.5 s, made on the session threads: 8.33 observations an
/// endpoint every 2 s, 1,250 a second for 300. The plane is down throughout; the buffer is
/// read at the end, when the oldest it holds are just under the 5-minute age limit.
async fn fill(settings: UploaderSettings, outage: Duration) -> Held {
    let threads = session_threads();
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let start = tokio::time::Instant::now();
    let clock = PausedClock { start };
    let link = Arc::new(Link::new(
        Arc::new(DownPlane {
            clock: clock.clone(),
        }),
        Arc::new(clock.clone()),
        RegisterRequest {
            name: "agent-1".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ));
    // The agent's own queue from the sessions (AgentSettings::queue).
    let (sink, receiver) = ObservationSink::channel(10_000);
    let (events, _events) = mpsc::unbounded_channel();
    let uploader = Uploader::new(link, events, settings);
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    let sessions = Sessions::start(&sink, threads);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let resident_before = resident();

    let mut emitted = 0_u64;
    let mut json_made = 0_u64;
    let ticks = outage.as_secs() / 2;
    for tick in 0..ticks {
        let (made, json) = sessions.tick(tick, clock.now());
        emitted += made;
        json_made += json;
        // Lets the uploader take what the queue holds before the next tick.
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let resident_after = resident();
    sessions.stop();
    let rendered = handle.render();
    let gauge = |name: &str| -> u64 {
        let value = rendered
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name} ")))
            .map_or(0.0, |value| value.trim().parse::<f64>().unwrap());
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a byte count the gauge holds as a float"
        )]
        let bytes = value as u64;
        bytes
    };
    let stats = uploader.stats();
    stop.cancel();
    task.abort();
    let _ = task.await;
    Held {
        outage,
        threads,
        emitted,
        held: emitted - stats.dropped - stats.delivered,
        json_made,
        plain_bytes: gauge(r#"stonefly_agent_upload_buffer_bytes{form="plain"}"#),
        compressed_bytes: gauge(r#"stonefly_agent_upload_buffer_bytes{form="compressed"}"#),
        resident_before,
        resident_after,
    }
}

fn report(what: &str, held: &Held) {
    let growth = held.resident_growth();
    #[expect(clippy::cast_precision_loss, reason = "a printed measurement")]
    let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
    #[expect(clippy::cast_precision_loss, reason = "a printed measurement")]
    let per = |bytes: u64| bytes as f64 / held.held.max(1) as f64;
    #[expect(clippy::cast_precision_loss, reason = "a printed measurement")]
    let seconds = held.held as f64 / (held.emitted as f64 / held.outage.as_secs_f64());
    #[expect(clippy::cast_precision_loss, reason = "a printed measurement")]
    let json_each = held.json_made as f64 / held.emitted.max(1) as f64;
    eprintln!(
        "{what}, {} session threads: {} observations made in {} s ({json_each:.0} B of JSON \
         each), {} held ({seconds:.0} s of the load) in {:.1} MiB plain and {:.1} MiB \
         compressed ({:.0} B each held); resident {:.1} MiB before, {:.1} MiB after, +{:.1} MiB \
         ({:.0} B each held)",
        held.threads,
        held.emitted,
        held.outage.as_secs(),
        held.held,
        mib(held.plain_bytes),
        mib(held.compressed_bytes),
        per(held.plain_bytes + held.compressed_bytes),
        mib(held.resident_before),
        mib(held.resident_after),
        mib(growth),
        per(growth),
    );
}

/// Caps no load reaches: what 5 minutes of it take.
fn unbounded() -> UploaderSettings {
    UploaderSettings {
        max_buffered: 10_000_000,
        max_buffered_bytes: 8 << 30,
        ..UploaderSettings::default()
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "a measurement: run in release, see the module's documentation"]
async fn a_5_minute_backlog_of_the_worst_case_load_held_whole() {
    let held = fill(unbounded(), KEPT).await;
    report("5 minutes, unbounded", &held);
    assert_eq!(held.held, held.emitted, "nothing dropped: {held:?}");
}

#[tokio::test(start_paused = true)]
#[ignore = "a measurement: run in release, see the module's documentation"]
async fn a_5_minute_backlog_of_the_worst_case_load_under_the_default_caps() {
    let held = fill(UploaderSettings::default(), KEPT).await;
    report("5 minutes, default caps", &held);
    // All of it: neither cap binds before the age limit.
    assert_eq!(held.held, held.emitted, "{held:?}");
    held.fits();
}

/// An outage twice as long as the buffer keeps anything: from the fifth minute on, the oldest
/// age out as new ones arrive, so the allocator reuses what they free, or does not.
#[tokio::test(start_paused = true)]
#[ignore = "a measurement: run in release, see the module's documentation"]
async fn a_10_minute_outage_of_the_worst_case_load_under_the_default_caps() {
    let held = fill(UploaderSettings::default(), KEPT * 2).await;
    report("10 minutes, default caps", &held);
    // The newest 5 minutes, or within a few seconds of them.
    assert!(held.held * 100 >= held.emitted * 49, "{held:?}");
    held.fits();
}

#[tokio::test(start_paused = true)]
#[ignore = "a measurement: run in release, see the module's documentation"]
async fn a_10_minute_outage_of_the_worst_case_load_unbounded() {
    let held = fill(unbounded(), KEPT * 2).await;
    report("10 minutes, unbounded", &held);
}

//! Probe sessions against the fake origin, in process and on paused time: the reload cadence of
//! RFC 8216 6.3.4, the sampling schedule of each profile, the Light profile widening to the
//! whole ladder when a selected rendition fails, and the shapes of what a session reports.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use stonefly_agent_core::http::{Http, PlaylistSlots};
use stonefly_agent_core::registry::{Registries, Resolved, SourceResolver, Unusable};
use stonefly_agent_core::session::{ProbeSessions, SessionSettings};
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::supervisor::SessionFactory;
use stonefly_domain::probe::{
    CheckKind, CheckSet, EndpointState, Judging, Level, ProbeProfile, ProfileKind, RenditionKey,
    Status, StatusChange,
};
use stonefly_infra_http::{Fetch, FetchRequest, Limits};
use stonefly_protocol::{
    Assignment, EndpointReport, LadderOutcome, ReadOutcome, SampleOutcome, Source,
};
use stonefly_testkit::origin::{Fault, Name, Origin, Target};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use support::{
    LadderHttp, MasterAnswer, OriginHttp, PausedClock, START, assignment, origin, profile, split,
};

const MASTER: &str = "http://origin.example/live/demo/master.m3u8";

/// A `static` resolver standing in for a kind whose URL expires: the first answer asks to be
/// resolved again after 10 s, the second fails, the third gives a new token for good.
#[derive(Default)]
struct Expiring {
    calls: AtomicU32,
}

#[async_trait]
impl SourceResolver for Expiring {
    fn kind(&self) -> &'static str {
        "static"
    }

    async fn resolve(&self, _source: &Source) -> Result<Resolved, Unusable> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let url = |token: u32| {
            Url::parse(&format!(
                "http://origin.example/live/demo/master.m3u8?token={token}"
            ))
            .unwrap()
        };
        match call {
            0 => Ok(Resolved {
                url: url(1),
                refresh_after: Some(Duration::from_secs(10)),
            }),
            1 => Err(Unusable::Transient(
                "the playback API is unavailable".to_owned(),
            )),
            _ => Ok(Resolved {
                url: url(2),
                refresh_after: None,
            }),
        }
    }
}

struct Probe {
    http: Arc<OriginHttp>,
    receiver: mpsc::Receiver<Observed>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Probe {
    fn start(origin: &Origin, clock: &PausedClock, assignment: Assignment) -> Self {
        Self::with(origin, clock, assignment, Registries::builtin())
    }

    fn with(
        origin: &Origin,
        clock: &PausedClock,
        assignment: Assignment,
        registries: Registries,
    ) -> Self {
        let http = Arc::new(OriginHttp::new(origin, clock.clone()));
        let (sink, receiver) = ObservationSink::channel(100_000);
        let sessions = ProbeSessions::new(
            Arc::new(registries),
            http.clone(),
            Arc::new(clock.clone()),
            sink,
            SessionSettings::default(),
        );
        let stop = CancellationToken::new();
        let task = sessions.start(assignment, stop.clone());
        Self {
            http,
            receiver,
            stop,
            task,
        }
    }

    async fn finish(mut self) -> (Vec<Observed>, Vec<support::Served>) {
        self.stop.cancel();
        self.task.await.unwrap();
        let mut observed = Vec::new();
        while let Ok(item) = self.receiver.try_recv() {
            observed.push(item);
        }
        (observed, self.http.served())
    }
}

async fn sleep(seconds: f64) {
    tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
}

fn seconds_since_start(at: jiff::Timestamp) -> f64 {
    at.duration_since(START).as_secs_f64()
}

fn name(raw: &str) -> Name {
    Name::parse(raw).unwrap()
}

#[tokio::test(start_paused = true)]
async fn playlists_reload_one_target_after_a_change_and_half_of_one_after_none() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("standard"), None, &[]),
    );
    sleep(20.0).await;
    origin
        .apply_fault("demo", Fault::Stall { rendition: None })
        .unwrap();
    sleep(20.0).await;
    origin.clear_faults("demo").unwrap();
    sleep(20.5).await;
    let (_, served) = probe.finish().await;

    let reads: Vec<_> = served
        .iter()
        .filter(|served| served.path == "/live/demo/720p/index.m3u8")
        .collect();
    assert!(reads.len() > 12, "{} reads", reads.len());
    let (mut after_change, mut after_none) = (0, 0);
    let mut previous_body = None;
    for pair in reads.windows(2) {
        let changed = previous_body.as_ref() != Some(&pair[0].body);
        previous_body = Some(pair[0].body.clone());
        let gap = pair[1].at - pair[0].at;
        if changed {
            after_change += 1;
            assert_eq!(
                gap,
                Duration::from_secs(4),
                "after a change, at {:?}",
                pair[0].at
            );
        } else {
            after_none += 1;
            assert_eq!(
                gap,
                Duration::from_secs(2),
                "after no change, at {:?}",
                pair[0].at
            );
        }
    }
    // The stall gave reads with no change; the rest changed every segment.
    assert!(
        after_change >= 8 && after_none >= 6,
        "{after_change} {after_none}"
    );
}

#[tokio::test(start_paused = true)]
async fn light_reads_the_top_and_bottom_and_samples_the_lowest_once_a_minute() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("light"), None, &[]),
    );
    sleep(130.0).await;
    let (observed, _) = probe.finish().await;
    let (polls, samples) = split(&observed);

    let read: BTreeSet<String> = polls
        .iter()
        .flat_map(|poll| poll.renditions.iter().map(|read| read.rendition.clone()))
        .collect();
    assert_eq!(
        read,
        BTreeSet::from(["360p/index.m3u8".to_owned(), "720p/index.m3u8".to_owned()])
    );
    // The ladder at the start and 30 s after each read of it started, on its own schedule.
    let ladders: Vec<f64> = polls
        .iter()
        .filter_map(|poll| poll.ladder.as_ref())
        .map(|ladder| seconds_since_start(ladder.started_at))
        .collect();
    assert_eq!(ladders, [0.0, 30.0, 60.0, 90.0, 120.0]);
    let LadderOutcome::Ok { renditions, .. } = &polls[0].ladder.as_ref().unwrap().outcome else {
        panic!("the ladder failed");
    };
    assert_eq!(
        renditions,
        &["720p/index.m3u8", "540p/index.m3u8", "360p/index.m3u8"]
    );

    let sampled: Vec<(f64, &str)> = samples
        .iter()
        .map(|sample| {
            (
                seconds_since_start(sample.started_at),
                sample.rendition.as_str(),
            )
        })
        .collect();
    assert_eq!(
        sampled,
        [
            (0.0, "360p/index.m3u8"),
            (60.0, "360p/index.m3u8"),
            (120.0, "360p/index.m3u8")
        ]
    );
    for sample in &samples {
        let SampleOutcome::Downloaded { bytes, .. } = sample.outcome else {
            panic!("a sample failed: {sample:?}");
        };
        assert!(bytes > 0);
        // The newest segment the read listed: the one completed at the moment of the read.
        assert_eq!(sample.segment_duration, jiff::SignedDuration::from_secs(4));
    }
}

#[tokio::test(start_paused = true)]
async fn standard_samples_each_rendition_once_a_minute_staggered_across_the_ladder() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("standard"), None, &[]),
    );
    sleep(125.0).await;
    let (observed, _) = probe.finish().await;
    let (polls, samples) = split(&observed);
    let mut reads: BTreeMap<&str, usize> = BTreeMap::new();
    for read in polls.iter().flat_map(|poll| &poll.renditions) {
        *reads.entry(read.rendition.as_str()).or_default() += 1;
    }
    // Each rendition read every 4 s for 125 s, each on its own schedule.
    assert_eq!(reads.len(), 3, "{reads:?}");
    assert!(reads.values().all(|count| *count >= 31), "{reads:?}");

    let mut by_rendition: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for sample in &samples {
        by_rendition
            .entry(sample.rendition.as_str())
            .or_default()
            .push(seconds_since_start(sample.started_at));
    }
    assert_eq!(
        by_rendition,
        BTreeMap::from([
            ("720p/index.m3u8", vec![0.0, 60.0, 120.0]),
            ("540p/index.m3u8", vec![20.0, 80.0]),
            ("360p/index.m3u8", vec![40.0, 100.0]),
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn full_samples_every_new_segment_of_every_rendition_once() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("full"), None, &[]),
    );
    sleep(41.0).await;
    let (observed, _) = probe.finish().await;
    let (_, samples) = split(&observed);

    let mut by_rendition: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for sample in &samples {
        by_rendition
            .entry(sample.rendition.as_str())
            .or_default()
            .push(sample.sequence);
    }
    assert_eq!(by_rendition.len(), 3);
    for (rendition, mut sequences) in by_rendition {
        sequences.sort_unstable();
        let first = sequences[0];
        let expected: Vec<u64> = (first..first + 11).collect();
        assert_eq!(sequences, expected, "{rendition}");
    }
}

#[tokio::test(start_paused = true)]
async fn light_widens_to_the_whole_ladder_while_a_selected_rendition_fails() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("light"), None, &[]),
    );
    sleep(10.0).await;
    origin
        .apply_fault(
            "demo",
            Fault::HttpStatus {
                target: Target::Media,
                status: 500,
                rendition: Some(name("720p")),
            },
        )
        .unwrap();
    sleep(20.0).await;
    origin.clear_faults("demo").unwrap();
    sleep(30.0).await;
    let (observed, _) = probe.finish().await;
    let (polls, _) = split(&observed);

    // Every rendition read, in the order they started: when, which, and whether it read.
    let mut reads: Vec<(f64, String, bool)> = polls
        .iter()
        .flat_map(|poll| &poll.renditions)
        .map(|read| {
            (
                seconds_since_start(read.started_at),
                read.rendition.trim_end_matches("/index.m3u8").to_owned(),
                matches!(read.outcome, ReadOutcome::Ok(_)),
            )
        })
        .collect();
    reads.sort_by(|a, b| a.0.total_cmp(&b.0));
    let middle = |from: f64, to: f64| {
        reads
            .iter()
            .filter(move |(at, name, _)| *at >= from && *at < to && name == "540p")
            .count()
    };
    let failed = reads.iter().find(|(_, _, ok)| !ok).unwrap().0;
    assert!((10.0..=14.0).contains(&failed), "first failure at {failed}");
    assert_eq!(middle(0.0, failed), 0, "narrow before the failure");
    // Widened at once: the middle rendition is read from the moment the top one failed, on
    // its own cadence, for as long as the fault lasts.
    let first = reads.iter().find(|(_, name, _)| name == "540p").unwrap().0;
    assert!(
        (failed..failed + 1.0).contains(&first),
        "widened at {first}"
    );
    assert!(middle(failed, 30.0) >= 4, "{reads:?}");
    // The fault clears at 30 s; once every rendition read again, back to two.
    assert!(
        reads
            .iter()
            .any(|(at, name, ok)| *at >= 30.0 && name == "720p" && *ok)
    );
    assert_eq!(middle(40.0, 60.0), 0, "narrowed again: {reads:?}");
    assert!(
        reads
            .iter()
            .filter(|(at, _, _)| *at >= 40.0)
            .all(|(_, _, ok)| *ok)
    );
}

#[tokio::test(start_paused = true)]
async fn a_media_playlist_url_is_read_as_its_only_rendition_without_a_ladder() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let url = "http://origin.example/live/demo/540p/index.m3u8";
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(url, profile("standard"), None, &[]),
    );
    sleep(21.0).await;
    let (observed, served) = probe.finish().await;
    let (polls, samples) = split(&observed);
    assert!(polls.iter().all(|poll| poll.ladder.is_none()));
    assert!(
        polls
            .iter()
            .all(|poll| poll.renditions.len() == 1 && poll.renditions[0].rendition == "index.m3u8")
    );
    assert_eq!(polls.len(), 6, "reads at 0, 4, 8, 12, 16, 20");
    assert!(
        served
            .iter()
            .all(|served| !served.path.ends_with("master.m3u8"))
    );
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].rendition, "index.m3u8");
}

#[tokio::test(start_paused = true)]
async fn a_failing_ladder_is_read_every_round_until_it_answers() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    origin
        .apply_fault(
            "demo",
            Fault::HttpStatus {
                target: Target::Multivariant,
                status: 503,
                rendition: None,
            },
        )
        .unwrap();
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(MASTER, profile("standard"), None, &[]),
    );
    sleep(10.0).await;
    origin.clear_faults("demo").unwrap();
    sleep(50.0).await;
    let (observed, _) = probe.finish().await;
    let (polls, _) = split(&observed);
    let ladders: Vec<(f64, bool)> = polls
        .iter()
        .filter_map(|poll| poll.ladder.as_ref())
        .map(|ladder| {
            (
                seconds_since_start(ladder.started_at),
                matches!(ladder.outcome, LadderOutcome::Ok { .. }),
            )
        })
        .collect();
    // Half the default target duration (6 s) between failed reads; then 30 s after the read
    // that answered.
    assert_eq!(
        ladders,
        [
            (0.0, false),
            (3.0, false),
            (6.0, false),
            (9.0, false),
            (12.0, true),
            (42.0, true)
        ]
    );
    let first_rendition_read = polls
        .iter()
        .find(|poll| !poll.renditions.is_empty())
        .map(|poll| seconds_since_start(poll.renditions[0].started_at));
    assert_eq!(first_rendition_read, Some(12.0));
}

#[tokio::test(start_paused = true)]
async fn reports_carry_the_request_behind_each_read_redacted() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let url = "http://origin.example/live/demo/master.m3u8?token=s3cr3t-in-the-url";
    let probe = Probe::start(
        &origin,
        &clock,
        assignment(url, profile("standard"), None, &[]),
    );
    sleep(5.0).await;
    let (observed, _) = probe.finish().await;
    let (polls, samples) = split(&observed);
    let ladder = polls[0].ladder.as_ref().unwrap();
    let request = ladder.request.as_ref().unwrap();
    assert_eq!(
        request.url,
        "http://origin.example/live/demo/master.m3u8?token=REDACTED"
    );
    assert_eq!(request.status, Some(200));
    let renditions: Vec<_> = polls.iter().flat_map(|poll| &poll.renditions).collect();
    assert!(!renditions.is_empty());
    assert!(renditions.iter().all(|read| read.request.is_some()));
    assert!(samples.iter().all(|sample| sample.request.is_some()));
    let everything = format!("{observed:?}");
    assert!(!everything.contains("s3cr3t"), "the token leaked");
}

#[tokio::test(start_paused = true)]
async fn a_source_that_expires_is_resolved_again_and_kept_when_that_fails() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let resolver = Arc::new(Expiring::default());
    let probe = Probe::with(
        &origin,
        &clock,
        assignment(MASTER, profile("standard"), None, &[]),
        Registries::builtin().with_source(resolver.clone()),
    );
    sleep(45.0).await;
    let (_, served) = probe.finish().await;
    let ladders: Vec<(u64, &str)> = served
        .iter()
        .filter(|served| served.path.starts_with("/live/demo/master.m3u8"))
        .map(|served| (served.at.as_secs(), served.path.as_str()))
        .collect();
    // The first URL until the ladder is next read, after a failed and a good re-resolution.
    assert_eq!(
        ladders,
        [
            (0, "/live/demo/master.m3u8?token=1"),
            (30, "/live/demo/master.m3u8?token=2"),
        ]
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 3);
}

/// A `static` resolver whose service is down for the first `down_for` of the test.
struct DownThenUp {
    clock: PausedClock,
    down_for: Duration,
    calls: AtomicU32,
}

impl DownThenUp {
    fn new(clock: &PausedClock, down_for: Duration) -> Self {
        Self {
            clock: clock.clone(),
            down_for,
            calls: AtomicU32::new(0),
        }
    }
}

#[async_trait]
impl SourceResolver for DownThenUp {
    fn kind(&self) -> &'static str {
        "static"
    }

    async fn resolve(&self, _source: &Source) -> Result<Resolved, Unusable> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.clock.elapsed() < self.down_for {
            return Err(Unusable::Transient(
                "the playback API is unavailable".to_owned(),
            ));
        }
        Ok(Resolved {
            url: Url::parse(MASTER).unwrap(),
            refresh_after: None,
        })
    }
}

/// The ladder reads among what a session reported: when (seconds since the start) and the
/// failure's detail, `None` for one that read well.
fn ladder_reads(observed: &[Observed]) -> Vec<(f64, Option<String>)> {
    let (polls, _) = split(observed);
    polls
        .iter()
        .filter_map(|poll| poll.ladder.as_ref())
        .map(|ladder| {
            let detail = match &ladder.outcome {
                LadderOutcome::Failed(failure) => {
                    assert_eq!(failure.kind, stonefly_protocol::FailureKind::Invalid);
                    Some(failure.detail.clone())
                }
                LadderOutcome::Ok { .. } => None,
            };
            (seconds_since_start(ladder.started_at), detail)
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn an_assignment_that_cannot_be_probed_says_why_and_is_tried_again() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    // The resolver's own service is down for 40 s while the stream plays. The agent is blind,
    // not the stream: nothing is reported, so the endpoint reads unknown (the server's
    // staleness window), never down, and it is asked again with backoff until it answers.
    let resolver = Arc::new(DownThenUp::new(&clock, Duration::from_secs(40)));
    let probe = Probe::with(
        &origin,
        &clock,
        assignment(MASTER, profile("standard"), None, &[]),
        Registries::builtin().with_source(resolver.clone()),
    );
    sleep(60.0).await;
    let (observed, served) = probe.finish().await;
    let reads = ladder_reads(&observed);
    assert!(
        reads
            .iter()
            .all(|(at, detail)| detail.is_none() && *at >= 40.0),
        "{reads:?}"
    );
    // Asked at 0 s, then after waits of 1 to 2, 2 to 4, 4 to 8 and 5 to 10 s, the last one
    // that fails before 40 s at most 10 s before the first that answers.
    let first = reads.first().map(|(at, _)| *at).unwrap();
    assert!(first <= 50.0, "{reads:?}");
    let calls = resolver.calls.load(Ordering::SeqCst);
    assert!((6..=12).contains(&calls), "{calls} calls");
    assert!(served.iter().any(|served| served.path.contains("/720p/")));
    let (state, changes) = judged(&observed);
    assert_eq!(transitions(&changes), [Status::Up], "{}", state.reason());

    // One that can never be probed by this agent keeps saying so, at most 10 s apart, inside
    // the 15 s after which the server would forget the endpoint's state.
    let mut dash = assignment(MASTER, profile("standard"), None, &[]);
    dash.format = "dash".to_owned();
    let probe = Probe::start(&origin, &clock, dash);
    sleep(60.0).await;
    let (observed, served) = probe.finish().await;
    let reads = ladder_reads(&observed);
    assert!(reads.len() >= 6, "{reads:?}");
    assert!(
        reads.windows(2).all(|pair| pair[1].0 - pair[0].0 <= 10.0),
        "{reads:?}"
    );
    for (_, detail) in &reads {
        let detail = detail.as_deref().unwrap_or_default();
        assert!(detail.contains("cannot read the format"), "{detail}");
    }
    assert!(served.is_empty(), "nothing is fetched");
}

#[tokio::test(start_paused = true)]
async fn a_ladder_over_the_limit_is_read_as_far_as_the_limit_and_says_so() {
    let clock = PausedClock::new();
    let http = Arc::new(LadderHttp::new(&clock, 100, Duration::from_millis(10)));
    let (sink, mut receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(
        assignment(
            "http://origin.example/master.m3u8",
            profile("standard"),
            None,
            &[],
        ),
        stop.clone(),
    );
    sleep(10.0).await;
    stop.cancel();
    task.await.unwrap();
    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    let (polls, _) = split(&observed);

    let read: BTreeSet<String> = polls
        .iter()
        .flat_map(|poll| poll.renditions.iter().map(|read| read.rendition.clone()))
        .collect();
    assert_eq!(read.len(), 64);
    assert!(read.contains("r63/index.m3u8") && !read.contains("r64/index.m3u8"));
    let requested: BTreeSet<String> = http
        .served()
        .into_iter()
        .filter(|path| path.ends_with("index.m3u8"))
        .collect();
    assert_eq!(requested.len(), 64, "nothing past the limit is requested");

    let ladder = polls.iter().find_map(|poll| poll.ladder.as_ref()).unwrap();
    let LadderOutcome::Ok {
        renditions,
        spec_warnings,
    } = &ladder.outcome
    else {
        panic!("the ladder failed");
    };
    // The ladder read lists what is probed, so the checks can still call the endpoint down,
    // and says what was left out, so they never call it up.
    assert_eq!(renditions.len(), 64);
    assert_eq!(spec_warnings.len(), 1);
    assert!(
        spec_warnings[0].message.contains("lists 100 renditions"),
        "{spec_warnings:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_ladder_over_the_limit_whose_probed_renditions_all_fail_goes_down() {
    // A ladder of 100 renditions on an agent that reads 64: the first 64 fail, the 36 it
    // leaves out would play. The owner's rule: the first 64 are judged as the whole ladder, so
    // the endpoint goes down, with the warning that renditions were left out. The ladder read
    // must list exactly what is read: a listed key nobody reads keeps every failure a warning
    // (ADR 0012), the blind spot where down is impossible.
    let clock = PausedClock::new();
    let http = Arc::new(LadderHttp::new(&clock, 100, Duration::from_millis(10)).failing(64));
    let observed = session_over(http.clone(), &clock, profile("standard"), 40.0).await;

    let (state, _) = judged(&observed);
    assert_eq!(state.status(), Status::Down, "{}", state.reason());
    let unreachable = state.result(CheckKind::ManifestUnreachable).unwrap();
    assert_eq!(unreachable.verdict.level, Level::Fail, "{unreachable:?}");
    // Every rendition the ladder lists, as the agent reports it, was read.
    let history = state.history();
    let listed = history.ladder().baseline().unwrap();
    assert_eq!(listed.len(), 64);
    assert!(listed.iter().all(|key| history.rendition(key).is_some()));
    // The warning stays: the endpoint's verdicts say renditions were left out.
    let invalid = state.result(CheckKind::ManifestInvalid).unwrap();
    assert_eq!(invalid.verdict.level, Level::Warn, "{invalid:?}");
    assert!(
        invalid.verdict.summary.contains("lists 100 renditions"),
        "{invalid:?}"
    );
    let requested: BTreeSet<String> = http
        .served()
        .into_iter()
        .filter(|path| path.ends_with("index.m3u8"))
        .collect();
    assert_eq!(requested.len(), 64, "nothing past the limit is requested");
}

/// Runs one session of `http://origin.example/master.m3u8` over `http` for `seconds`; what it
/// reported, in order.
async fn session_over(
    http: Arc<dyn Http>,
    clock: &PausedClock,
    probe: stonefly_protocol::ProbeSettings,
    seconds: f64,
) -> Vec<Observed> {
    let (sink, mut receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http,
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(
        assignment("http://origin.example/master.m3u8", probe, None, &[]),
        stop.clone(),
    );
    sleep(seconds).await;
    stop.cancel();
    task.await.unwrap();
    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    observed
}

/// Judged as ingestion judges them, one observation after another in the order reported: the
/// endpoint's state at the end, and every change of status on the way.
fn judged(observed: &[Observed]) -> (EndpointState, Vec<StatusChange>) {
    let thresholds = ProbeProfile::builtin(ProfileKind::Standard).thresholds;
    let mut state = EndpointState::new();
    let mut changes = Vec::new();
    for item in observed {
        let mut report = EndpointReport {
            endpoint_id: item.endpoint_id,
            generation: item.generation,
            clock_offset: item.clock_offset,
            polls: Vec::new(),
            samples: Vec::new(),
        };
        match &item.item {
            Item::Poll(poll) => report.polls.push(poll.clone()),
            Item::Sample(sample) => report.samples.push(sample.clone()),
        }
        changes.extend(state.apply(
            &report.observations().unwrap(),
            &Judging::new(&CheckSet::transport(), &thresholds),
        ));
    }
    (state, changes)
}

/// Each change of status, in order.
fn transitions(changes: &[StatusChange]) -> Vec<Status> {
    changes.iter().map(|change| change.to).collect()
}

#[tokio::test(start_paused = true)]
async fn a_url_first_read_as_a_media_playlist_is_read_as_the_ladder_it_turns_out_to_be() {
    // The endpoint's URL is a ladder, but for its first 20 s it serves one rendition's media
    // playlist (a packager building its ladder, a failover origin), so the session took it for
    // a stream of one rendition. Once the URL serves its ladder, the session reads the ladder
    // and its renditions: the stream plays throughout, so the endpoint never reads down.
    let clock = PausedClock::new();
    let http = Arc::new(
        LadderHttp::new(&clock, 3, Duration::from_millis(10))
            .live()
            .master(&[(0, MasterAnswer::Media), (20, MasterAnswer::Ladder)]),
    );
    let observed = session_over(http.clone(), &clock, profile("standard"), 60.0).await;

    let (state, changes) = judged(&observed);
    assert_eq!(state.status(), Status::Up, "{}", state.reason());
    assert_eq!(
        transitions(&changes),
        [Status::Up],
        "up once, and never down or degraded after: {changes:?}"
    );
    // The ladder was read once it was served, then every 30 s, and its renditions with it.
    let (polls, _) = split(&observed);
    let ladders: Vec<f64> = polls
        .iter()
        .filter_map(|poll| poll.ladder.as_ref())
        .filter(|ladder| matches!(ladder.outcome, LadderOutcome::Ok { .. }))
        .map(|ladder| seconds_since_start(ladder.started_at))
        .collect();
    assert!(
        ladders.len() >= 2 && ladders[0] < 24.0,
        "the ladder read at {ladders:?}"
    );
    let read_after: BTreeSet<String> = polls
        .iter()
        .flat_map(|poll| &poll.renditions)
        .filter(|read| seconds_since_start(read.started_at) >= 30.0)
        .map(|read| read.rendition.clone())
        .collect();
    assert_eq!(
        read_after,
        BTreeSet::from(["r0/index.m3u8", "r1/index.m3u8", "r2/index.m3u8"].map(str::to_owned))
    );
}

#[tokio::test(start_paused = true)]
async fn a_url_that_turned_out_to_be_a_ladder_goes_down_when_its_renditions_fail() {
    // As above, the URL is read as one rendition, `master.m3u8`, until it serves its ladder at
    // 20 s; at 40 s every rendition fails. The server keeps `master.m3u8`, last read well, for
    // two minutes after its last read, and it must not stand for a rendition that plays:
    // down follows the failures' 15 s span, not the end of those two minutes.
    let clock = PausedClock::new();
    let http = Arc::new(
        LadderHttp::new(&clock, 3, Duration::from_millis(10))
            .live()
            .master(&[(0, MasterAnswer::Media), (20, MasterAnswer::Ladder)])
            .media_fails_from(40),
    );
    let observed = session_over(http, &clock, profile("standard"), 75.0).await;

    let (state, changes) = judged(&observed);
    assert_eq!(state.status(), Status::Down, "{}", state.reason());
    let down = changes
        .iter()
        .find(|change| change.to == Status::Down)
        .map(|change| seconds_since_start(change.at));
    assert!(
        down.is_some_and(|at| (55.0..=62.0).contains(&at)),
        "down at {down:?}: {changes:?}"
    );
    assert!(
        state
            .history()
            .rendition(&RenditionKey::parse("master.m3u8").unwrap())
            .is_some(),
        "the URL's own playlist is still kept"
    );
}

#[tokio::test(start_paused = true)]
async fn a_media_playlist_url_that_failed_before_its_stream_started_reads_up_once_it_plays() {
    // An endpoint added before its stream starts: its URL answers 404, and the session, not
    // knowing yet what the URL is, reports each failure as the ladder's, which reads down
    // after 15 s as it should. Then the stream starts, and the URL is one rendition's media
    // playlist, read as such: the endpoint must read up again, although no ladder read ever
    // comes to end the ladder's failures.
    let clock = PausedClock::new();
    let http = Arc::new(
        LadderHttp::new(&clock, 3, Duration::from_millis(10))
            .live()
            .master(&[(0, MasterAnswer::NotFound), (30, MasterAnswer::Media)]),
    );
    let observed = session_over(http, &clock, profile("standard"), 60.0).await;

    let (state, changes) = judged(&observed);
    let statuses = transitions(&changes);
    assert!(statuses.contains(&Status::Down), "{changes:?}");
    assert_eq!(statuses.last(), Some(&Status::Up), "{changes:?}");
    assert_eq!(state.status(), Status::Up, "{}", state.reason());
    let (polls, _) = split(&observed);
    assert!(
        polls
            .iter()
            .flat_map(|poll| &poll.renditions)
            .all(|read| read.rendition == "master.m3u8"),
        "read as its own rendition"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rendition_whose_uri_does_not_resolve_is_reported_failed_never_left_unread() {
    let clock = PausedClock::new();
    let http = Arc::new(LadderHttp::new(&clock, 3, Duration::from_millis(10)).unresolvable(2));
    let (sink, mut receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(
        assignment(
            "http://origin.example/master.m3u8",
            profile("light"),
            None,
            &[],
        ),
        stop.clone(),
    );
    sleep(20.0).await;
    stop.cancel();
    task.await.unwrap();
    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    let (polls, _) = split(&observed);
    let broken: Vec<&stonefly_protocol::RenditionRead> = polls
        .iter()
        .flat_map(|poll| &poll.renditions)
        .filter(|read| read.rendition == "r2/index.m3u8")
        .collect();
    // Read as a failing rendition is: at once, then every half target (3 s, the default).
    assert!(broken.len() >= 6, "{} reads", broken.len());
    for read in &broken {
        let ReadOutcome::Failed(failure) = &read.outcome else {
            panic!("an unresolvable URI read well");
        };
        assert_eq!(failure.kind, stonefly_protocol::FailureKind::Invalid);
        assert!(failure.detail.contains("does not resolve"), "{failure:?}");
        assert_eq!(read.request, None);
    }
    // Nothing was requested for it; it is the top rendition, so Light read the whole ladder.
    let requested: BTreeSet<String> = http
        .served()
        .into_iter()
        .filter(|path| path.ends_with(".m3u8"))
        .collect();
    assert_eq!(
        requested,
        BTreeSet::from(["/master.m3u8", "/r0/index.m3u8", "/r1/index.m3u8"].map(str::to_owned))
    );
}

#[tokio::test(start_paused = true)]
async fn playlist_reads_at_once_are_bounded_per_session_and_across_the_agent() {
    let clock = PausedClock::new();
    let run = |http: Arc<LadderHttp>, slots: Option<PlaylistSlots>, sessions_count: u128| {
        let clock = clock.clone();
        async move {
            let (sink, _receiver) = ObservationSink::channel(100_000);
            let mut sessions = ProbeSessions::new(
                Arc::new(Registries::builtin()),
                http.clone(),
                Arc::new(clock.clone()),
                sink,
                SessionSettings::default(),
            );
            if let Some(slots) = slots {
                sessions = sessions.sharing(slots);
            }
            let stop = CancellationToken::new();
            let tasks: Vec<_> = (0..sessions_count)
                .map(|n| {
                    let mut assignment = assignment(
                        "http://origin.example/master.m3u8",
                        profile("standard"),
                        None,
                        &[],
                    );
                    assignment.endpoint_id = uuid::Uuid::from_u128(0xe1 + n);
                    sessions.start(assignment, stop.clone())
                })
                .collect();
            sleep(12.0).await;
            stop.cancel();
            for task in tasks {
                task.await.unwrap();
            }
        }
    };
    // Forty renditions whose playlists each take a second: one session has 16 in flight at
    // most, and still reads them all.
    let http = Arc::new(LadderHttp::new(&clock, 40, Duration::from_secs(1)));
    run(http.clone(), None, 1).await;
    assert_eq!(http.peak(), 16);
    let read: BTreeSet<String> = http
        .served()
        .into_iter()
        .filter(|path| path.ends_with(".m3u8"))
        .collect();
    assert_eq!(read.len(), 41, "the ladder and every rendition");

    // Three sessions sharing four slots of the agent never have more than four in flight.
    let http = Arc::new(LadderHttp::new(&clock, 40, Duration::from_secs(1)));
    run(http.clone(), Some(PlaylistSlots::new(4)), 3).await;
    assert_eq!(http.peak(), 4);
}

/// The origin behind the session's port, shaped: one playlist answers after `slow`, and the
/// ladder may also list a subtitles track whose playlist states a ten-minute target duration,
/// as some packagers write them. Every request is logged with its time.
struct Shaped {
    inner: OriginHttp,
    clock: PausedClock,
    slow: Option<(&'static str, Duration)>,
    subtitles: bool,
    log: std::sync::Mutex<Vec<(Duration, String)>>,
}

impl Shaped {
    fn new(origin: &Origin, clock: &PausedClock) -> Self {
        Self {
            inner: OriginHttp::new(origin, clock.clone()),
            clock: clock.clone(),
            slow: None,
            subtitles: false,
            log: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// When each read of `path` started, in seconds since the test began.
    fn reads_of(&self, path: &str) -> Vec<f64> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, served)| served == path)
            .map(|(at, _)| at.as_secs_f64())
            .collect()
    }
}

#[async_trait]
impl Http for Shaped {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        let path = request.url().path().to_owned();
        self.log
            .lock()
            .unwrap()
            .push((self.clock.elapsed(), path.clone()));
        if let Some((slow, delay)) = self.slow
            && path == slow
        {
            tokio::time::sleep(delay).await;
        }
        if self.subtitles && path == "/live/demo/subs/index.m3u8" {
            let body = "#EXTM3U\n#EXT-X-TARGETDURATION:600\n#EXT-X-MEDIA-SEQUENCE:1\n\
                        #EXTINF:600.0,\nsubs1.vtt\n";
            let fetch = self.inner.fetch(request).await;
            return Fetch::new(fetch.record, Ok(Bytes::from(body)), request.url().clone());
        }
        let fetch = self.inner.fetch(request).await;
        if self.subtitles
            && path == "/live/demo/master.m3u8"
            && let Ok(body) = &fetch.outcome
        {
            let mut body = String::from_utf8(body.to_vec()).unwrap();
            body.push_str(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"en\",LANGUAGE=\"en\",\
                 URI=\"subs/index.m3u8\"\n",
            );
            return Fetch::new(
                fetch.record.clone(),
                Ok(Bytes::from(body)),
                request.url().clone(),
            );
        }
        fetch
    }

    fn limits(&self) -> Limits {
        Limits::default()
    }
}

/// Runs a session over `http` for `seconds`; returns what it reported, each with when (since
/// the test began) it was handed to the uploader.
async fn reported(
    http: Arc<dyn Http>,
    clock: &PausedClock,
    probe: stonefly_protocol::ProbeSettings,
    seconds: f64,
) -> Vec<(f64, Observed)> {
    let (sink, mut receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http,
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let collector = tokio::spawn({
        let log = log.clone();
        let clock = clock.clone();
        async move {
            while let Some(observed) = receiver.recv().await {
                log.lock()
                    .unwrap()
                    .push((clock.elapsed().as_secs_f64(), observed));
            }
        }
    });
    let stop = CancellationToken::new();
    let task = sessions.start(assignment(MASTER, probe, None, &[]), stop.clone());
    sleep(seconds).await;
    stop.cancel();
    task.await.unwrap();
    collector.abort();
    std::mem::take(&mut *log.lock().unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_slow_playlist_holds_back_no_other_read_or_report() {
    // One rendition's playlist answers 11 s late, just inside its 3 TD budget: the others keep
    // their 4 s cadence, and their reads are reported within the round's wait (2 s).
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let mut http = Shaped::new(&origin, &clock);
    http.slow = Some(("/live/demo/540p/index.m3u8", Duration::from_secs(11)));
    let http = Arc::new(http);
    let observed = reported(http.clone(), &clock, profile("standard"), 60.0).await;

    let fast = http.reads_of("/live/demo/720p/index.m3u8");
    assert!(fast.len() >= 14, "{fast:?}");
    for pair in fast.windows(2) {
        assert!(pair[1] - pair[0] <= 4.0, "720p read at {fast:?}");
    }
    let mut late = 0.0_f64;
    let mut slow_reported = 0;
    for (at, observed) in &observed {
        let Item::Poll(poll) = &observed.item else {
            continue;
        };
        for read in &poll.renditions {
            let started = seconds_since_start(read.started_at);
            if read.rendition.starts_with("540p") {
                slow_reported += 1;
            } else if started >= 4.0 {
                // Before the first reads state a target duration, rounds wait half the
                // default of 6 s; after, half of 4 s.
                late = late.max(at - started);
            }
        }
    }
    assert!(
        late <= 2.0,
        "a healthy read reported {late} s after it started"
    );
    assert!(
        slow_reported >= 4,
        "the slow one is still read and reported"
    );
}

#[tokio::test(start_paused = true)]
async fn a_long_target_duration_paces_only_its_own_playlist() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let mut http = Shaped::new(&origin, &clock);
    http.subtitles = true;
    let http = Arc::new(http);
    let observed = reported(http.clone(), &clock, profile("standard"), 90.0).await;

    let video = http.reads_of("/live/demo/720p/index.m3u8");
    assert!(video.len() >= 20, "{video:?}");
    for pair in video.windows(2) {
        assert!(pair[1] - pair[0] <= 4.0, "720p read at {video:?}");
    }
    // Ten minutes are held to 30 s for scheduling: read every 15 s unchanged.
    let subtitles = http.reads_of("/live/demo/subs/index.m3u8");
    assert!(subtitles.len() >= 4, "{subtitles:?}");
    for pair in subtitles.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            (15.0..=30.0).contains(&gap),
            "subtitles read at {subtitles:?}"
        );
    }
    let (polls, _) = split(&observed.into_iter().map(|(_, o)| o).collect::<Vec<_>>());
    let keys: BTreeSet<String> = polls
        .iter()
        .flat_map(|poll| poll.renditions.iter().map(|read| read.rendition.clone()))
        .collect();
    assert!(keys.contains("subs/index.m3u8"), "{keys:?}");
}

#[tokio::test(start_paused = true)]
async fn segment_samples_reach_every_rendition_of_a_long_ladder() {
    // Ten renditions under Full, each gaining a segment every 4 s, on a CDN where a segment
    // takes 6 s to download: demand outruns any fixed number of downloads at once. The last
    // renditions of the ladder (often its audio and subtitles) must still be sampled.
    let clock = PausedClock::new();
    let http = Arc::new(
        LadderHttp::new(&clock, 10, Duration::from_millis(10))
            .live()
            .segment_delay(Duration::from_secs(6)),
    );
    let (sink, _receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(
        assignment(
            "http://origin.example/master.m3u8",
            profile("full"),
            None,
            &[],
        ),
        stop.clone(),
    );
    sleep(60.0).await;
    stop.cancel();
    task.await.unwrap();

    let mut sampled: BTreeMap<String, usize> = BTreeMap::new();
    for path in http.served() {
        if let Some(segment) = path.strip_suffix(".ts") {
            let rendition = segment.split('/').nth(1).unwrap().to_owned();
            *sampled.entry(rendition).or_default() += 1;
        }
    }
    assert_eq!(sampled.len(), 10, "{sampled:?}");
    // One download at a time each, each taking 6 s, new segments every 4 s: one sample
    // every 8 s, about seven a minute, for the first rendition as for the last.
    assert!(sampled.values().all(|count| *count >= 6), "{sampled:?}");
}

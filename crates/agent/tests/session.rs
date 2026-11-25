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
use stonefly_agent_core::http::PlaylistSlots;
use stonefly_agent_core::registry::{Registries, Resolved, SourceResolver, Unusable};
use stonefly_agent_core::session::{ProbeSessions, SessionSettings};
use stonefly_agent_core::sink::{ObservationSink, Observed};
use stonefly_agent_core::supervisor::SessionFactory;
use stonefly_protocol::{Assignment, LadderOutcome, ReadOutcome, SampleOutcome, Source};
use stonefly_testkit::origin::{Fault, Name, Origin, Target};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use support::{LadderHttp, OriginHttp, PausedClock, START, assignment, origin, profile, split};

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
            1 => Err(Unusable("the playback API is unavailable".to_owned())),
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
    // The ladder at the start and once every 30 s (at the first round after).
    let ladders: Vec<f64> = polls
        .iter()
        .filter_map(|poll| poll.ladder.as_ref())
        .map(|ladder| seconds_since_start(ladder.started_at))
        .collect();
    assert_eq!(ladders, [0.0, 32.0, 64.0, 96.0, 128.0]);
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
    assert!(polls.iter().all(|poll| poll.renditions.len() == 3));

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

    let rounds: Vec<(f64, BTreeMap<String, bool>)> = polls
        .iter()
        .filter(|poll| !poll.renditions.is_empty())
        .map(|poll| {
            (
                seconds_since_start(poll.renditions[0].started_at),
                poll.renditions
                    .iter()
                    .map(|read| {
                        (
                            read.rendition.trim_end_matches("/index.m3u8").to_owned(),
                            matches!(read.outcome, ReadOutcome::Ok(_)),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    let narrow = |round: &BTreeMap<String, bool>| {
        round.keys().map(String::as_str).collect::<Vec<_>>() == ["360p", "720p"]
    };
    let first_failure = rounds
        .iter()
        .position(|(_, round)| round.values().any(|ok| !ok))
        .unwrap();
    assert!(
        rounds[..first_failure]
            .iter()
            .all(|(_, round)| narrow(round))
    );
    assert!(rounds[first_failure].0 >= 10.0);
    // Widened from the next round on: every rendition the ladder lists, until all read.
    let recovered = rounds
        .iter()
        .skip(first_failure + 1)
        .position(|(_, round)| round.len() == 3 && round.values().all(|ok| *ok))
        .unwrap()
        + first_failure
        + 1;
    for (at, round) in &rounds[first_failure + 1..=recovered] {
        assert_eq!(round.len(), 3, "not widened at {at}: {round:?}");
    }
    assert!(
        rounds[recovered].0 >= 30.0,
        "recovered before the fault cleared"
    );
    // Narrowed again after the round in which every rendition read.
    assert!(
        rounds[recovered + 1..]
            .iter()
            .all(|(_, round)| narrow(round))
    );
    assert!(rounds.len() > recovered + 3);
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
    // Half the default target duration (6 s) between failed reads; then every 30 s or so.
    assert_eq!(
        ladders,
        [
            (0.0, false),
            (3.0, false),
            (6.0, false),
            (9.0, false),
            (12.0, true),
            (44.0, true)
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
    assert!(
        polls[0]
            .renditions
            .iter()
            .all(|read| read.request.is_some())
    );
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
            (32, "/live/demo/master.m3u8?token=2"),
        ]
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 3);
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

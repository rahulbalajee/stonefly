//! Playlists through the parser, the snapshot and the probe rules together. What a read cannot
//! see in a playlist must leave a check measuring, never failing it. Synthetic playlists only.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckKind, CheckSet, EndpointState, FailureKind, FetchFailure, Judging, Level, Observations,
    ReadOutcome, RenditionKey, RenditionRead, Severity, Status, Thresholds, Verdict,
};
use stonefly_infra_media::hls::{Playlist, parse, rendition_snapshot};

/// Segment duration and target duration, in seconds.
const SEGMENT: i64 = 6;
/// Sequence number of the newest segment at the first read.
const FIRST: u64 = 100;
/// How long a read takes, in milliseconds.
const READ_MS: i64 = 100;
/// The pipeline's steady latency: how far the live edge sits behind a read's completion.
const LATENCY: i64 = 25;

/// A step of the encoder's clock: from segment `at` on, every timestamp is `by` seconds later
/// (earlier when negative). `signalled` puts `EXT-X-DISCONTINUITY` on segment `at`.
#[derive(Debug, Clone, Copy)]
struct Step {
    at: u64,
    by: i64,
    signalled: bool,
}

/// How the server answers: a sliding window of `window` segments, as a delta update listing
/// only the newest `listed` of them in full (`EXT-X-SKIP` for the rest) when `listed` is set,
/// which is what it sends a stored URL carrying `_HLS_skip=YES`.
#[derive(Debug, Clone, Copy)]
struct Server {
    window: u64,
    listed: Option<u64>,
    step: Option<Step>,
}

impl Server {
    fn epoch() -> Timestamp {
        "2026-11-23T10:00:00Z".parse().unwrap()
    }

    /// Start of the read that first lists segment `newest`: one read per segment.
    fn read_at(newest: u64) -> Timestamp {
        let index = i64::try_from(newest).unwrap() - i64::try_from(FIRST).unwrap();
        Self::epoch()
            .checked_add(SignedDuration::from_secs(SEGMENT * index))
            .unwrap()
    }

    /// The `EXT-X-PROGRAM-DATE-TIME` of segment `sequence`: the live edge sits `LATENCY`
    /// seconds behind the completion of the read that first lists it, until the clock steps.
    fn start(&self, sequence: u64) -> Timestamp {
        let stepped = self
            .step
            .filter(|step| sequence >= step.at)
            .map_or(0, |step| step.by);
        let edge_ms = READ_MS - 1_000 * (LATENCY + SEGMENT - stepped);
        Self::read_at(sequence)
            .checked_add(SignedDuration::from_millis(edge_ms))
            .unwrap()
    }

    fn playlist(&self, newest: u64) -> String {
        let oldest = newest + 1 - self.window;
        let first_listed = self
            .listed
            .map_or(oldest, |listed| newest + 1 - listed.min(self.window));
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:{SEGMENT}\n\
             #EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL={}\n#EXT-X-MEDIA-SEQUENCE:{oldest}\n",
            6 * SEGMENT
        );
        if first_listed > oldest {
            text.push_str(&format!(
                "#EXT-X-SKIP:SKIPPED-SEGMENTS={}\n",
                first_listed - oldest
            ));
        }
        for sequence in first_listed..=newest {
            if self
                .step
                .is_some_and(|step| step.signalled && step.at == sequence)
            {
                text.push_str("#EXT-X-DISCONTINUITY\n");
            }
            text.push_str(&format!(
                "#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:{SEGMENT}.0,\nseg{sequence}.ts\n",
                self.start(sequence)
            ));
        }
        text
    }
}

/// One rendition probed through the real parser and state machine, with the agent's clock
/// trusted.
struct Probe {
    server: Server,
    state: EndpointState,
    checks: CheckSet,
    thresholds: Thresholds,
}

impl Probe {
    fn new(server: Server) -> Self {
        Self {
            server,
            state: EndpointState::new(),
            checks: CheckSet::transport(),
            thresholds: Thresholds::default(),
        }
    }

    fn observe(&mut self, read: RenditionRead) {
        let observations = Observations {
            rendition_reads: vec![read],
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        };
        self.state
            .apply(&observations, &Judging::new(&self.checks, &self.thresholds));
    }

    /// The read that first lists segment `newest`.
    fn read(&mut self, newest: u64) {
        let text = self.server.playlist(newest);
        let parsed = parse(text.as_bytes()).unwrap();
        let Playlist::Media(playlist) = &parsed.playlist else {
            panic!("not a media playlist");
        };
        let snapshot = rendition_snapshot(playlist, &parsed.diagnostics);
        assert!(snapshot.spec_warnings.is_empty(), "{text}");
        assert_eq!(snapshot.newest_sequence, newest);
        self.observe(RenditionRead {
            rendition: RenditionKey::parse("720p.m3u8").unwrap(),
            started_at: Server::read_at(newest),
            elapsed: SignedDuration::from_millis(READ_MS),
            outcome: ReadOutcome::Ok(snapshot),
        });
    }

    /// A read, when segment `newest` would have been first listed, that the server refused.
    fn fail(&mut self, newest: u64) {
        self.observe(RenditionRead {
            rendition: RenditionKey::parse("720p.m3u8").unwrap(),
            started_at: Server::read_at(newest),
            elapsed: SignedDuration::from_millis(READ_MS),
            outcome: ReadOutcome::Failed(FetchFailure::new(FailureKind::HttpStatus(503), "")),
        });
    }

    fn live_edge(&self) -> &Verdict {
        &self.state.result(CheckKind::LiveEdge).unwrap().verdict
    }
}

#[track_caller]
fn assert_verdict(verdict: &Verdict, level: Level, words: &str) {
    assert_eq!(verdict.level, level, "{verdict:?}");
    assert!(
        verdict.summary.contains(words),
        "summary {:?} lacks {words:?}",
        verdict.summary
    );
}

/// Reads one per segment from `FIRST` up to `last_before`, refused reads until `FIRST + 35`,
/// then reads again up to `FIRST + 60`. From the first read after the refused ones the live
/// edge must never fail nor the endpoint go down, and the second must say why the live edge is
/// measured afresh (`afresh`). Returns the probe after the last read.
fn recover_after_refused_reads(server: Server, last_before: u64, afresh: &str) -> Probe {
    let mut probe = Probe::new(server);
    for newest in FIRST..=last_before {
        probe.read(newest);
    }
    assert_verdict(probe.live_edge(), Level::Ok, "pipeline latency");
    for newest in last_before + 1..FIRST + 35 {
        probe.fail(newest);
    }
    assert_eq!(probe.state.status(), Status::Down);
    for newest in FIRST + 35..=FIRST + 60 {
        probe.read(newest);
        assert_ne!(probe.live_edge().level, Level::Fail, "after {newest}");
        assert_ne!(probe.state.status(), Status::Down, "after {newest}");
        if newest == FIRST + 36 {
            assert_verdict(probe.live_edge(), Level::Unknown, afresh);
        }
    }
    // The new timeline's lag is a steady 85 s: no fault for the live edge, an advisory for
    // latency_high.
    assert_verdict(probe.live_edge(), Level::Ok, "steady");
    assert_verdict(
        &probe.state.result(CheckKind::LatencyHigh).unwrap().verdict,
        Level::Warn,
        "steady (85 to 85 s",
    );
    probe
}

/// A signalled step back of 60 s at segment `at`.
fn step_back_at(at: u64) -> Option<Step> {
    Some(Step {
        at,
        by: -60,
        signalled: true,
    })
}

#[test]
fn a_clock_step_a_delta_update_skipped_never_fails_the_live_edge() {
    // A stored URL asks for delta updates: each lists the newest six segments in full. Reads
    // are refused for a minute, during which the encoder's clock steps back 60 s at segment
    // 128 and the playlist signals it, but the first read after lists 130 to 135 in full and
    // skips the rest, the discontinuity included. Nothing this read shows tells a starve from
    // a clock step, so the live edge is measured afresh, and says why.
    let server = Server {
        window: 20,
        listed: Some(6),
        step: step_back_at(128),
    };
    recover_after_refused_reads(
        server,
        FIRST + 24,
        "measuring whether it is steady (latency) or growing (stall) afresh since segment \
         125: the next successful read after segments 125 to 129 reached the playlist could \
         not show whether the timestamps jump before them (it no longer listed what came \
         before, or a delta update skipped it), so a clock step there cannot be ruled out",
    );
}

#[test]
fn a_clock_step_that_left_the_window_never_fails_the_live_edge() {
    // The same step, read whole from a playlist that lists six segments: by the first read
    // after the refused ones the discontinuity has left the window.
    let server = Server {
        window: 6,
        listed: None,
        step: step_back_at(128),
    };
    recover_after_refused_reads(server, FIRST + 24, "afresh since segment 125: ");
}

#[test]
fn a_clock_step_into_the_oldest_segment_listed_never_fails_the_live_edge() {
    // The first read after lists 130 to 135 and the discontinuity before 130 with it, but no
    // longer 129, the segment the jump starts from, so the jump cannot be measured.
    let server = Server {
        window: 6,
        listed: None,
        step: step_back_at(130),
    };
    recover_after_refused_reads(
        server,
        FIRST + 29,
        "afresh since segment 130: the next successful read after segment 130 reached the \
         playlist could not show whether the timestamps jump before it",
    );
}

#[test]
fn delta_updates_read_in_time_measure_through_and_still_see_steps() {
    // Read every segment duration, each delta update lists every new segment in full: nothing
    // starts the measurement afresh until the playlist signals a step, at the live edge.
    let mut probe = Probe::new(Server {
        window: 20,
        listed: Some(6),
        step: Some(Step {
            at: FIRST + 30,
            by: -60,
            signalled: true,
        }),
    });
    for newest in FIRST..FIRST + 30 {
        probe.read(newest);
        // The trend is known once it spans 48 s, eight segments; a measurement started
        // afresh on any later read would read unknown again.
        if newest >= FIRST + 9 {
            assert_ne!(probe.live_edge().level, Level::Unknown, "after {newest}");
        }
    }
    assert_verdict(probe.live_edge(), Level::Ok, "pipeline latency");
    probe.read(FIRST + 30);
    probe.read(FIRST + 31);
    assert_verdict(
        probe.live_edge(),
        Level::Unknown,
        "afresh since segment 130, where the playlist signalled a timeline break and its \
         timestamps stepped back 60 s",
    );

    // Without the discontinuity the same step is still falling behind: a delta update read in
    // time leaves nothing unseen, so nothing excuses it.
    let mut probe = Probe::new(Server {
        window: 20,
        listed: Some(6),
        step: Some(Step {
            at: FIRST + 30,
            by: -60,
            signalled: false,
        }),
    });
    for newest in FIRST..FIRST + 34 {
        probe.read(newest);
    }
    assert_verdict(
        probe.live_edge(),
        Level::Fail,
        "falling behind real time: 85 s now, up from 25 s",
    );
}

/// The advisories that read a playlist's own shape, judged through the parser from one read of
/// `text`: the endpoint stays up, and only the checks in `warned` warn, each as an advisory.
#[track_caller]
fn judged_once(text: &str, warned: &[CheckKind]) -> EndpointState {
    let parsed = parse(text.as_bytes()).unwrap();
    let Playlist::Media(playlist) = &parsed.playlist else {
        panic!("not a media playlist");
    };
    let snapshot = rendition_snapshot(playlist, &parsed.diagnostics);
    let mut state = EndpointState::new();
    state.apply(
        &Observations {
            rendition_reads: vec![RenditionRead {
                rendition: RenditionKey::parse("720p.m3u8").unwrap(),
                started_at: Server::epoch(),
                elapsed: SignedDuration::from_millis(READ_MS),
                outcome: ReadOutcome::Ok(snapshot),
            }],
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        },
        &Judging::new(&CheckSet::transport(), &Thresholds::default()),
    );
    let advisories = [
        CheckKind::WindowShort,
        CheckKind::TargetDurationInflated,
        CheckKind::SegmentExceedsTarget,
        CheckKind::SpecBreach,
    ];
    for kind in advisories {
        let result = state.result(kind).unwrap();
        let expected = if warned.contains(&kind) {
            Level::Warn
        } else {
            Level::Ok
        };
        assert_eq!(result.verdict.level, expected, "{kind}: {result:?}\n{text}");
        assert_eq!(result.severity, Severity::Advisory);
    }
    assert_eq!(
        state
            .result(CheckKind::ManifestInvalid)
            .unwrap()
            .verdict
            .level,
        Level::Ok
    );
    assert_eq!(state.status(), Status::Up, "{}\n{text}", state.reason());
    state
}

/// A live media playlist: `count` segments of `extinf` seconds under `target`, the first
/// `skipped` of the window left out by a delta update, and `extra` header lines.
fn shaped(target: u64, extinf: &str, count: u64, skipped: u64, extra: &str) -> String {
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:{target}\n{extra}\
         #EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL={}\n#EXT-X-MEDIA-SEQUENCE:{FIRST}\n",
        6 * target
    );
    if skipped > 0 {
        text.push_str(&format!("#EXT-X-SKIP:SKIPPED-SEGMENTS={skipped}\n"));
    }
    for sequence in FIRST + skipped..FIRST + skipped + count {
        text.push_str(&format!("#EXTINF:{extinf},\nseg{sequence}.ts\n"));
    }
    text
}

#[test]
fn a_window_under_three_target_durations_is_an_advisory_unless_a_delta_update_skipped_it() {
    // Two segments of 6 s, 12 s, under 18 s.
    let short = judged_once(&shaped(6, "6.0", 2, 0, ""), &[CheckKind::WindowShort]);
    assert!(
        short
            .result(CheckKind::WindowShort)
            .unwrap()
            .verdict
            .summary
            .contains("lists 12 s (2 segments), under 3 target durations (18 s)")
    );
    judged_once(&shaped(6, "6.0", 3, 0, ""), &[]);
    // The same two listed in full by a delta update that skipped ten: 72 s.
    let delta = judged_once(&shaped(6, "6.0", 2, 10, ""), &[]);
    assert!(
        delta
            .result(CheckKind::WindowShort)
            .unwrap()
            .verdict
            .summary
            .contains("2 segments listed, 10 skipped")
    );
}

#[test]
fn a_target_far_above_the_longest_segment_is_an_advisory() {
    // VBL-193's shape: a target of 12 on 6 s segments, five listed (30 s, under 36 s).
    judged_once(
        &shaped(12, "6.000", 5, 0, ""),
        &[CheckKind::TargetDurationInflated, CheckKind::WindowShort],
    );
    // A target of the segment duration plus one is healthy.
    judged_once(&shaped(7, "6.000", 5, 0, ""), &[]);
}

#[test]
fn a_segment_over_the_target_and_other_breaches_are_each_one_advisory() {
    // An EXTINF that rounds to 7 under a target of 6: segment_exceeds_target only.
    judged_once(
        &shaped(6, "6.6", 5, 0, ""),
        &[CheckKind::SegmentExceedsTarget],
    );
    // A tag that may appear once appears twice: a breach players tolerate, spec_breach only.
    let breached = judged_once(
        &shaped(6, "6.0", 5, 0, "#EXT-X-TARGETDURATION:6\n"),
        &[CheckKind::SpecBreach],
    );
    assert!(
        breached
            .result(CheckKind::SpecBreach)
            .unwrap()
            .verdict
            .summary
            .contains("1 specification breach(es) players tolerate, first at line 4")
    );
}

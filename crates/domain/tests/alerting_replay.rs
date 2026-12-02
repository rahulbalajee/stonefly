//! Exit check E9: replay in both directions (master plan section 10). Streams simulated end to
//! end through the probe's state machine (the domain simulator in `support::sim`), their status
//! changes judged by the default alert rules as the evaluation hook and the alerts loop will
//! judge them, must give:
//!
//! - no incident on any healthy session: CDN cache TTLs from 0 to 2.5 segments, two edges out
//!   of step handed out in turn or at random, target durations up to twice the segment, RFC
//!   and jittered reload cadences, a single dropped read, and the pinned case where edges out
//!   of step take the probe down for one read (ADR 0012 option A), which the hold absorbs;
//! - exactly one "Stream down" incident, opened and resolved, on each broken session: a stall,
//!   an unreachable origin, and a 0.85x starve that an encoder restart ends; and no "Stream
//!   degraded" incident from any of them;
//! - exactly one "Stream degraded" incident, held 120 s each way, on a degraded spell of five
//!   minutes (an encoder 2.5 times faster than real time), and no "Stream down".
//!
//! Reports are uploaded every 2 s and ingested 0.3 s after their last read, as the agent's
//! uploader does; the alerts loop ticks every second. Two models of the loop are replayed: it
//! advances every state to the wall clock (the plan's loop), or only as far as ingestion has
//! brought the channel's readings (ADR 0018's rule for the loop). Both must pass.
//!
//! The counts are printed (`--nocapture`) for the PR:
//!
//! ```text
//! cargo nextest run -p stonefly-domain --test alerting_replay --no-capture
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    unreachable_pub,
    reason = "a replay that prints its counts"
)]

mod support;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::alerting::{
    AlertState, ChannelFacts, DefaultRule, IncidentId, Reading, Resolution, Transition,
    default_rules,
};
use stonefly_domain::probe::{
    CheckSet, EndpointState, FailureKind, FetchFailure, Judging, Observations, ReadOutcome,
    RenditionRead, Status, Thresholds, channel_status,
};
use support::sim::{Origin, Pacing, Slow, Spread, agent_reads_through, batches};
use support::{plus, ts};
use uuid::Uuid;

fn epoch() -> Timestamp {
    ts("2026-11-28T10:00:00Z")
}

/// The agent's uploader flushes a report every 2 s.
const FLUSH: f64 = 2.0;
/// From a report's flush to its ingestion.
const UPLOAD: f64 = 0.3;
/// The alerts loop's period.
const TICK: f64 = 1.0;

/// How the alerts loop moves time-driven holds forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loop {
    /// To the wall clock at every tick.
    WallClock,
    /// No further than the newest reading ingested for the channel.
    Observed,
}

/// One rule's transitions over a session.
#[derive(Debug, Default, Clone)]
struct Outcome {
    opened: Vec<Timestamp>,
    resolved: Vec<(Timestamp, Resolution)>,
}

/// A simulated session: what the agent read, and the faults in it.
struct Session {
    label: String,
    reads: Vec<RenditionRead>,
    /// Seconds after the epoch the fault began and ended, for broken sessions.
    fault_at: Option<f64>,
    fault_end: Option<f64>,
    end: f64,
}

/// What a replay found: each default rule's transitions, and every status the channel moved
/// to, which is what the rules' holds had to absorb on a healthy session.
struct Replayed {
    rules: Vec<(DefaultRule, Outcome)>,
    statuses: Vec<Status>,
}

/// Judges `session` end to end.
fn replay(session: &Session, model: Loop) -> Replayed {
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut endpoint = EndpointState::new();
    let mut rules: Vec<(DefaultRule, AlertState, Outcome)> = default_rules()
        .into_iter()
        .map(|rule| (rule, AlertState::new(), Outcome::default()))
        .collect();
    let mut next_id = 0_u128;
    let mut mint = || {
        next_id += 1;
        IncidentId::from_uuid(Uuid::from_u128(next_id))
    };
    let record = |outcome: &mut Outcome, transition: Transition| match transition {
        Transition::Opened { at, .. } => outcome.opened.push(at),
        Transition::Resolved { at, resolution, .. } => outcome.resolved.push((at, resolution)),
        Transition::Blind { .. } => {}
    };

    let reports = batches(epoch(), session.reads.clone(), FLUSH, SignedDuration::ZERO);
    let ingest_at = |report: &Observations| -> f64 {
        let first = report.rendition_reads[0]
            .started_at
            .duration_since(epoch())
            .as_secs_f64();
        ((first / FLUSH).floor() + 1.0) * FLUSH + UPLOAD
    };
    let mut known_to: Option<Timestamp> = None;
    let mut clock = 0.0;
    let mut tick = |to: f64,
                    known_to: Option<Timestamp>,
                    rules: &mut Vec<(DefaultRule, AlertState, Outcome)>,
                    mint: &mut dyn FnMut() -> IncidentId| {
        while clock + TICK <= to {
            clock += TICK;
            let now = plus(epoch(), clock);
            let reach = match model {
                Loop::WallClock => Some(now),
                Loop::Observed => known_to.map(|known| known.min(now)),
            };
            if let Some(reach) = reach {
                for (rule, state, outcome) in rules.iter_mut() {
                    if let Some(transition) = state.advance(reach, rule.hold, &mut || mint()) {
                        record(outcome, transition);
                    }
                }
            }
        }
    };
    let mut statuses = Vec::new();
    for report in &reports {
        let arrives = ingest_at(report);
        tick(arrives, known_to, &mut rules, &mut mint);
        for change in endpoint.apply(report, &Judging::new(&checks, &thresholds)) {
            statuses.push(change.to);
            let facts = ChannelFacts {
                status: channel_status([change.to]),
            };
            for (rule, state, outcome) in &mut rules {
                let reading = Reading::from(rule.condition.judge(&facts));
                for transition in state.read(change.at, reading, rule.hold, &mut mint) {
                    record(outcome, transition);
                }
            }
        }
        let newest = report
            .rendition_reads
            .iter()
            .map(RenditionRead::completed_at)
            .max();
        known_to = known_to.max(newest);
    }
    tick(session.end, known_to, &mut rules, &mut mint);
    Replayed {
        rules: rules
            .into_iter()
            .map(|(rule, _, outcome)| (rule, outcome))
            .collect(),
        statuses,
    }
}

fn origin(segment: f64, latency_segments: f64, ttl_segments: f64, phase: f64) -> Origin {
    let cache_ttl = segment * ttl_segments;
    Origin {
        epoch: epoch(),
        segment,
        latency: segment * latency_segments,
        cache_ttl,
        cache_phase: cache_ttl * phase,
        stalls: Vec::new(),
        slow: Vec::new(),
        steps: Vec::new(),
        window: 5,
        declared_target: None,
        publish_every: None,
    }
}

/// Segment durations: the field's (1 to 10 s, a fractional one), and ones just over a whole
/// second, whose rounded-up target duration is up to twice the segment.
const SEGMENTS: [f64; 10] = [1.0, 1.05, 2.0, 2.1, 3.05, 3.84, 4.0, 6.0, 6.006, 10.0];

fn pacings(seed: u64) -> [(&'static str, Pacing); 2] {
    [
        ("rfc", Pacing::Rfc),
        ("rfc jitter 10%", Pacing::Jittered { spread: 0.1, seed }),
    ]
}

/// Healthy sessions: one edge with a cache TTL of 0 to 2.5 segments, or two edges out of step
/// (each with its own TTL and refill phase, in turn or at random).
fn healthy_sessions() -> Vec<Session> {
    let end = 900.0;
    let mut out = Vec::new();
    for segment in SEGMENTS {
        for ttl in [0.0, 0.5, 1.0, 1.5, 2.0, 2.5] {
            for latency in [1.0, 3.5] {
                for (label, pacing) in pacings(7) {
                    let copy = origin(segment, latency, ttl, 0.37);
                    let reads = agent_reads_through(
                        std::slice::from_ref(&copy),
                        "v.m3u8",
                        segment * 2.0,
                        end,
                        0.05,
                        pacing,
                        Spread::Alternate,
                    );
                    out.push(Session {
                        label: format!(
                            "segment {segment} s, one edge TTL {ttl} seg, latency {latency} seg, {label}"
                        ),
                        reads,
                        fault_at: None,
                        fault_end: None,
                        end,
                    });
                }
            }
        }
        for (ttls, spread) in [
            ((0.0, 1.0), Spread::Alternate),
            ((0.5, 2.5), Spread::Alternate),
            ((1.0, 2.0), Spread::Shuffled(11)),
            ((2.5, 0.5), Spread::Shuffled(23)),
            ((1.5, 2.5), Spread::Alternate),
            ((0.25, 1.75), Spread::Shuffled(5)),
        ] {
            for (label, pacing) in pacings(13) {
                let copies = [
                    origin(segment, 1.0, ttls.0, 0.1),
                    origin(segment, 1.0, ttls.1, 0.73),
                ];
                let reads = agent_reads_through(
                    &copies,
                    "v.m3u8",
                    segment * 2.0,
                    end,
                    0.05,
                    pacing,
                    spread,
                );
                out.push(Session {
                    label: format!(
                        "segment {segment} s, two edges TTL {} and {} seg {spread:?}, {label}",
                        ttls.0, ttls.1
                    ),
                    reads,
                    fault_at: None,
                    fault_end: None,
                    end,
                });
            }
        }
        // One dropped request in the middle of a healthy stream.
        let copy = origin(segment, 1.0, 1.0, 0.5);
        let mut reads = agent_reads_through(
            std::slice::from_ref(&copy),
            "v.m3u8",
            segment * 2.0,
            end,
            0.05,
            Pacing::Rfc,
            Spread::Alternate,
        );
        let middle = reads.len() / 2;
        reads[middle].outcome =
            ReadOutcome::Failed(FetchFailure::new(FailureKind::HttpStatus(503), ""));
        out.push(Session {
            label: format!("segment {segment} s, one dropped read"),
            reads,
            fault_at: None,
            fault_end: None,
            end,
        });
    }
    out
}

/// What goes wrong in a broken session, from 300 s on.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The encoder publishes nothing for this long, then resumes.
    Stall(f64),
    /// Every read fails with 503 for this long.
    Unreachable(f64),
    /// The encoder runs at this rate for this long, then restarts (a short stall that resumes
    /// with a discontinuity at real time, as a restarted encoder does).
    Starve(f64, f64),
}

const FAULT_AT: f64 = 300.0;

fn broken_sessions() -> Vec<Session> {
    let mut out = Vec::new();
    for segment in SEGMENTS {
        let target = segment.ceil();
        for ttl in [0.0, 1.0, 2.5] {
            for (label, pacing) in pacings(3) {
                // Long enough to be down for well over the open hold: past four target
                // durations plus the cache's age before down, then a minute.
                let stall = 4.0 * target + ttl * segment + 90.0;
                for fault in [
                    Fault::Stall(stall),
                    Fault::Unreachable(120.0),
                    Fault::Starve(0.85, 1200.0),
                ] {
                    let mut copy = origin(segment, 1.0, ttl, 0.37);
                    let mut fault_end = FAULT_AT;
                    match fault {
                        Fault::Stall(length) => {
                            copy.stalls.push((FAULT_AT, FAULT_AT + length));
                            fault_end += length;
                        }
                        Fault::Starve(rate, length) => {
                            copy.slow.push(Slow {
                                from: FAULT_AT,
                                until: FAULT_AT + length,
                                rate,
                            });
                            // The restart's pause must hold a moment the slowed encoder would
                            // have published at, or it skips it and never resyncs: two slowed
                            // segment intervals.
                            let pause = 2.0 * segment / rate;
                            copy.stalls
                                .push((FAULT_AT + length, FAULT_AT + length + pause));
                            fault_end += length + pause;
                        }
                        Fault::Unreachable(length) => fault_end += length,
                    }
                    // Long enough after the fault for the stream to measure afresh and the
                    // incident to resolve.
                    let end = fault_end + 600.0;
                    let mut reads = agent_reads_through(
                        std::slice::from_ref(&copy),
                        "v.m3u8",
                        segment * 2.0,
                        end,
                        0.05,
                        pacing,
                        Spread::Alternate,
                    );
                    if let Fault::Unreachable(length) = fault {
                        let (from, until) =
                            (plus(epoch(), FAULT_AT), plus(epoch(), FAULT_AT + length));
                        for read in &mut reads {
                            if read.started_at >= from && read.started_at < until {
                                read.outcome = ReadOutcome::Failed(FetchFailure::new(
                                    FailureKind::HttpStatus(503),
                                    "",
                                ));
                            }
                        }
                    }
                    out.push(Session {
                        label: format!("{fault:?} segment {segment} s, TTL {ttl} seg, {label}"),
                        reads,
                        fault_at: Some(FAULT_AT),
                        fault_end: Some(fault_end),
                        end,
                    });
                }
            }
        }
    }
    out
}

fn seconds_after(at: Timestamp, from: f64) -> f64 {
    at.duration_since(plus(epoch(), from)).as_secs_f64()
}

#[test]
fn healthy_sessions_open_no_incident_under_the_default_rules() {
    let sessions = healthy_sessions();
    let mut failures = Vec::new();
    for model in [Loop::WallClock, Loop::Observed] {
        let (mut incidents, mut down, mut degraded) = (0, 0, 0);
        for session in &sessions {
            let replayed = replay(session, model);
            if replayed.statuses.is_empty() {
                failures.push(format!("{model:?} {}: no status to judge", session.label));
            }
            down += usize::from(replayed.statuses.contains(&Status::Down));
            degraded += usize::from(replayed.statuses.contains(&Status::Degraded));
            for (rule, outcome) in replayed.rules {
                if !outcome.opened.is_empty() {
                    incidents += outcome.opened.len();
                    failures.push(format!(
                        "{model:?} {}: {} opened at {:?}",
                        session.label, rule.name, outcome.opened
                    ));
                }
            }
        }
        println!(
            "E9 healthy, {model:?} loop: {} sessions, {incidents} incidents; the probe went \
             down in {down} of them and degraded in {degraded}, briefly enough for the holds",
            sessions.len()
        );
        // Zero incidents over sessions that never left `up` would prove nothing about the
        // 120 s hold of "Stream degraded".
        assert!(degraded > 0, "{model:?}: no healthy session went degraded");
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The fastest and slowest of some measured seconds.
#[derive(Debug, Clone, Copy)]
struct Range(f64, f64);

impl Range {
    fn of(range: Option<Self>, value: f64) -> Option<Self> {
        Some(range.map_or(Self(value, value), |Self(low, high)| {
            Self(low.min(value), high.max(value))
        }))
    }
}

#[test]
fn broken_sessions_open_exactly_one_incident_and_resolve_it() {
    let sessions = broken_sessions();
    let mut failures = Vec::new();
    for model in [Loop::WallClock, Loop::Observed] {
        // fault -> (sessions with exactly one, open after the fault, resolve after its end)
        let mut table: Vec<(String, u32, Option<Range>, Option<Range>)> = Vec::new();
        let mut wrong = 0;
        for session in &sessions {
            let kind = session.label.split([' ', '(']).next().unwrap().to_owned();
            let (fault_at, fault_end) = (session.fault_at.unwrap(), session.fault_end.unwrap());
            if !table.iter().any(|row| row.0 == kind) {
                table.push((kind.clone(), 0, None, None));
            }
            let row = table.iter_mut().find(|row| row.0 == kind).unwrap();
            for (rule, outcome) in replay(session, model).rules {
                let expected = usize::from(rule.name == "Stream down");
                let recovered = outcome
                    .resolved
                    .iter()
                    .all(|(_, resolution)| *resolution == Resolution::Recovered);
                let early = outcome
                    .opened
                    .iter()
                    .any(|at| *at < plus(epoch(), fault_at));
                if outcome.opened.len() != expected
                    || outcome.resolved.len() != expected
                    || !recovered
                    || early
                {
                    wrong += 1;
                    failures.push(format!(
                        "{model:?} {}: {} opened {:?}, resolved {:?}",
                        session.label, rule.name, outcome.opened, outcome.resolved
                    ));
                    continue;
                }
                if let (Some(opened), Some((resolved, _))) =
                    (outcome.opened.first(), outcome.resolved.first())
                {
                    row.1 += 1;
                    row.2 = Range::of(row.2, seconds_after(*opened, fault_at));
                    row.3 = Range::of(row.3, seconds_after(*resolved, fault_end));
                }
            }
        }
        println!(
            "E9 broken, {model:?} loop: {} sessions, {wrong} not exactly one Stream down incident \
             (or a Stream degraded one)",
            sessions.len()
        );
        for (kind, count, opened, resolved) in &table {
            let show = |range: &Option<Range>| {
                range.map_or("-".to_owned(), |Range(low, high)| {
                    format!("{low:.1} to {high:.1}")
                })
            };
            println!(
                "  {kind:<12} {count:>3} with one incident: opened {} s after the fault, \
                 resolved {} s after it ended",
                show(opened),
                show(resolved)
            );
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The brief false down ADR 0012 option A leaves behind CDN edges out of step, pinned in
/// `properties.rs` as `two_copies_that_never_step_back_can_alias`: two copies (TTLs of 7.93 and
/// 8.92 s over 3.84 s segments) read in turn every 4.32 s never serve a copy older than the
/// read before, so for one read the live edge calls the stream falling behind. The probe goes
/// down for one reload interval; D3's 10 s hold is what keeps that off the pager.
fn out_of_step_alias() -> Session {
    let segment = 3.84;
    let copy = |ttl_segments: f64, phase: f64| {
        let cache_ttl = segment * ttl_segments;
        Origin {
            epoch: epoch(),
            segment,
            latency: 2.955_764_376_053_357,
            cache_ttl,
            cache_phase: cache_ttl * phase,
            stalls: Vec::new(),
            slow: Vec::new(),
            steps: Vec::new(),
            window: 5,
            declared_target: None,
            publish_every: None,
        }
    };
    let copies = [
        copy(2.064_688_404_562_888, 0.403_112_466_211_733_7),
        copy(2.323_134_113_366_168, 0.0),
    ];
    let every = copies[1].cache_ttl * 0.484_384_836_019_556_56;
    let end = 900.0;
    Session {
        label: "the pinned out-of-step alias".to_owned(),
        reads: agent_reads_through(
            &copies,
            "v.m3u8",
            segment * 2.0,
            end,
            0.02,
            Pacing::Every(every),
            Spread::Alternate,
        ),
        fault_at: None,
        fault_end: None,
        end,
    }
}

#[test]
fn a_brief_false_down_behind_out_of_step_edges_opens_no_incident() {
    let session = out_of_step_alias();
    for model in [Loop::WallClock, Loop::Observed] {
        let replayed = replay(&session, model);
        let downs = replayed
            .statuses
            .iter()
            .filter(|status| **status == Status::Down)
            .count();
        assert_eq!(downs, 1, "the alias no longer shows: re-pin the case");
        for (rule, outcome) in replayed.rules {
            assert!(
                outcome.opened.is_empty(),
                "{model:?}: {} opened at {:?}",
                rule.name,
                outcome.opened
            );
        }
        println!("E9 out-of-step alias, {model:?} loop: probe down once, 0 incidents");
    }
}

#[test]
fn the_replay_feeds_the_rules_every_status_change() {
    // A harness that never fed the rules a change would pass every healthy session vacuously,
    // so this goes through `replay` itself.
    let healthy = replay(&healthy_sessions()[0], Loop::Observed);
    assert_eq!(healthy.statuses.first(), Some(&Status::Up));
    let broken = replay(&broken_sessions()[0], Loop::Observed);
    assert!(broken.statuses.contains(&Status::Down));
    let down = broken
        .rules
        .iter()
        .find(|(rule, _)| rule.name == "Stream down")
        .map(|(_, outcome)| outcome.opened.len());
    assert_eq!(down, Some(1), "the rules saw the down");
}

/// A degraded spell well over the 120 s hold, as the simulator can make one: from 300 s the
/// encoder publishes 2.5 times faster than real time for five minutes (`production_rate` calls
/// that degraded, and the live edge sees the timestamps run ahead of the clock), then
/// restarts on real time, as the starve does.
fn degraded_sessions() -> Vec<Session> {
    let (rate, length) = (2.5, 300.0);
    let mut out = Vec::new();
    for segment in [2.0, 4.0, 6.0] {
        for ttl in [0.0, 1.0] {
            for (label, pacing) in pacings(5) {
                let mut copy = origin(segment, 1.0, ttl, 0.37);
                copy.slow.push(Slow {
                    from: FAULT_AT,
                    until: FAULT_AT + length,
                    rate,
                });
                let pause = 2.0 * segment / rate;
                copy.stalls
                    .push((FAULT_AT + length, FAULT_AT + length + pause));
                let fault_end = FAULT_AT + length + pause;
                let end = fault_end + 600.0;
                out.push(Session {
                    label: format!("burst segment {segment} s, TTL {ttl} seg, {label}"),
                    reads: agent_reads_through(
                        std::slice::from_ref(&copy),
                        "v.m3u8",
                        segment * 2.0,
                        end,
                        0.05,
                        pacing,
                        Spread::Alternate,
                    ),
                    fault_at: Some(FAULT_AT),
                    fault_end: Some(fault_end),
                    end,
                });
            }
        }
    }
    out
}

#[test]
fn a_long_degraded_spell_opens_one_stream_degraded_incident_and_resolves_it() {
    // The broken sessions only require "Stream degraded" to stay silent; a rule that could
    // never open would pass them.
    let sessions = degraded_sessions();
    let mut failures = Vec::new();
    for model in [Loop::WallClock, Loop::Observed] {
        let (mut opened_after, mut resolved_after) = (None, None);
        for session in &sessions {
            let (fault_at, fault_end) = (session.fault_at.unwrap(), session.fault_end.unwrap());
            for (rule, outcome) in replay(session, model).rules {
                let expected = usize::from(rule.name == "Stream degraded");
                let recovered = outcome
                    .resolved
                    .iter()
                    .all(|(_, resolution)| *resolution == Resolution::Recovered);
                let early = outcome
                    .opened
                    .iter()
                    .any(|at| *at < plus(epoch(), fault_at));
                // Degraded at the earliest from the burst's start and at the latest to its
                // end, the holds put the open and the resolve at least 120 s after those.
                let held = outcome
                    .opened
                    .iter()
                    .all(|at| seconds_after(*at, fault_at) >= 120.0)
                    && outcome
                        .resolved
                        .iter()
                        .all(|(at, _)| seconds_after(*at, fault_end) >= 120.0);
                if outcome.opened.len() != expected
                    || outcome.resolved.len() != expected
                    || !recovered
                    || early
                    || !held
                {
                    failures.push(format!(
                        "{model:?} {}: {} opened {:?}, resolved {:?}",
                        session.label, rule.name, outcome.opened, outcome.resolved
                    ));
                    continue;
                }
                if let (Some(opened), Some((resolved, _))) =
                    (outcome.opened.first(), outcome.resolved.first())
                {
                    opened_after = Range::of(opened_after, seconds_after(*opened, fault_at));
                    resolved_after = Range::of(resolved_after, seconds_after(*resolved, fault_end));
                }
            }
        }
        let show = |range: Option<Range>| {
            range.map_or("-".to_owned(), |Range(low, high)| {
                format!("{low:.1} to {high:.1}")
            })
        };
        println!(
            "E9 degraded spell, {model:?} loop: {} sessions, one Stream degraded incident each: \
             opened {} s after the burst began, resolved {} s after it ended",
            sessions.len(),
            show(opened_after),
            show(resolved_after)
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

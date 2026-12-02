//! Sweeps of the stall unit (ADR 0012, "Playlist not advancing") over simulated streams whose
//! declared target duration is drawn apart from their segment duration: TD from the segment
//! duration rounded up to twice it, CDN cache TTLs from 0 to 2.5 segments, a packager that
//! publishes each segment as it completes or in bursts a target duration apart (and 1.5
//! apart, the latest RFC 8216 6.2.1 allows), reloads at RFC 8216 pacing on the declared TD,
//! jittered, and every half TD. Each run is judged twice from the same reads: as the agent
//! reports them, and with the longest segment left out, which the stall unit reads as an agent
//! older than it and so counts in target durations, the rule before the unit.
//!
//! The sweeps print tables and are ignored by default; run them in release:
//!
//! ```text
//! cargo test --release -p stonefly-domain --test stall_unit_sweep -- --ignored --nocapture --test-threads 1
//! ```
//!
//! - `healthy_streams` counts runs that went down and runs that degraded, by the check that
//!   changed the status first, under each rule. It fails if the unit took a run that publishes
//!   per segment or in bursts a target duration apart down by the stall, or any run that
//!   publishes per segment down at all.
//! - `stall_detection` gives the time from a stall to down under each rule.
//!
//! `inflated_targets_never_go_down_while_healthy` runs a small grid on every test run.

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    unreachable_pub,
    reason = "a test that prints its tables"
)]

mod support;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckSet, EndpointState, Judging, Observations, ReadOutcome, RenditionRead, Status,
    StatusChange, Thresholds,
};
use support::sim::{Origin, Pacing, agent_reads_paced, batches};
use support::{plus, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

/// How the packager publishes, as a share of the declared target duration between bursts.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Publishing {
    PerSegment,
    Bursts(f64),
}

impl Publishing {
    fn label(self) -> String {
        match self {
            Self::PerSegment => "per segment".to_owned(),
            Self::Bursts(targets) => format!("bursts {targets} TD"),
        }
    }
}

const PUBLISHING: [Publishing; 3] = [
    Publishing::PerSegment,
    Publishing::Bursts(1.0),
    Publishing::Bursts(1.5),
];

/// The rules a run is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// The stall unit from the longest segment the reads report.
    Unit,
    /// The same reads without the longest segment: the stall counted in target durations.
    Target,
}

fn stream(
    segment: f64,
    target: f64,
    latency: f64,
    ttl: f64,
    phase: f64,
    publishing: Publishing,
) -> Origin {
    Origin {
        epoch: epoch(),
        segment,
        latency,
        cache_ttl: ttl,
        cache_phase: phase,
        stalls: Vec::new(),
        slow: Vec::new(),
        steps: Vec::new(),
        window: 6,
        declared_target: Some(target),
        publish_every: match publishing {
            Publishing::PerSegment => None,
            Publishing::Bursts(targets) => Some(target * targets),
        },
    }
}

fn judged(reads: &[RenditionRead], rule: Rule) -> Vec<StatusChange> {
    let reads: Vec<RenditionRead> = reads
        .iter()
        .cloned()
        .map(|mut read| {
            if rule == Rule::Target
                && let ReadOutcome::Ok(snapshot) = &mut read.outcome
            {
                snapshot.longest_segment_duration = None;
            }
            read
        })
        .collect();
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut state = EndpointState::new();
    batches(epoch(), reads, 1.0, SignedDuration::ZERO)
        .iter()
        .flat_map(|report: &Observations| state.apply(report, &Judging::new(&checks, &thresholds)))
        .collect()
}

fn reads(origin: &Origin, until: f64, pacing: Pacing) -> Vec<RenditionRead> {
    agent_reads_paced(origin, "v.m3u8", origin.segment * 2.0, until, 0.02, pacing)
}

fn pacings(target: f64) -> [(&'static str, Pacing); 3] {
    [
        ("rfc", Pacing::Rfc),
        (
            "rfc jitter 10%",
            Pacing::Jittered {
                spread: 0.1,
                seed: 7,
            },
        ),
        ("every TD/2", Pacing::Every(target / 2.0)),
    ]
}

/// The declared target durations drawn for a segment duration: every whole second from the
/// segment duration rounded up to twice it.
fn targets(segment: f64) -> Vec<f64> {
    let low = segment.ceil();
    let high = (segment * 2.0).ceil();
    let mut out = Vec::new();
    let mut target = low;
    while target <= high {
        out.push(target);
        target += 1.0;
    }
    out
}

const SEGMENTS: [f64; 7] = [1.0, 2.0, 3.84, 4.0, 6.0, 6.006, 10.0];

/// The reason of the first change to `status`, if any: its check's name.
fn first_to(changes: &[StatusChange], status: Status) -> Option<String> {
    changes
        .iter()
        .find(|change| change.to == status)
        .map(|change| {
            change
                .reason
                .split(':')
                .next()
                .unwrap_or_default()
                .to_owned()
        })
}

/// One row of the healthy sweep: runs, and per rule (unit, target duration) the runs whose
/// first change to down was the stall check's, the live edge's or another's, and the runs
/// that degraded on the stall check.
#[derive(Default)]
struct Tally {
    runs: u32,
    stall_down: [u32; 2],
    edge_down: [u32; 2],
    other_down: [u32; 2],
    stall_degraded: [u32; 2],
    /// The smallest cache TTL, in target durations, of a run the unit took down by the stall.
    stall_down_ttl_min: Option<f64>,
    examples: Vec<String>,
}

impl Tally {
    fn count(&mut self, rule: usize, changes: &[StatusChange]) -> Option<String> {
        let down = first_to(changes, Status::Down);
        match down.as_deref() {
            Some(reason) if reason.starts_with("playlist_stalled") => self.stall_down[rule] += 1,
            Some(reason) if reason.starts_with("live_edge") => self.edge_down[rule] += 1,
            Some(_) => self.other_down[rule] += 1,
            None => {}
        }
        if first_to(changes, Status::Degraded)
            .is_some_and(|reason| reason.starts_with("playlist_stalled"))
        {
            self.stall_degraded[rule] += 1;
        }
        down
    }
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn healthy_streams() {
    let ttl_tenths: Vec<u32> = (0..=25).collect();
    let mut tallies: BTreeMap<(String, &str), Tally> = BTreeMap::new();
    for segment in SEGMENTS {
        for target in targets(segment) {
            let ratio = if target / segment > 1.5 {
                "TD 1.5-2x seg"
            } else {
                "TD 1-1.5x seg"
            };
            for publishing in PUBLISHING {
                let tally = tallies.entry((publishing.label(), ratio)).or_default();
                for &tenths in &ttl_tenths {
                    let ttl = segment * f64::from(tenths) / 10.0;
                    for phase_share in [0.0, 0.5] {
                        for latency_segments in [1.0, 3.5] {
                            let origin = stream(
                                segment,
                                target,
                                segment * latency_segments,
                                ttl,
                                ttl * phase_share,
                                publishing,
                            );
                            for (label, pacing) in pacings(target) {
                                let read = reads(&origin, 900.0, pacing);
                                tally.runs += 1;
                                let unit = tally.count(0, &judged(&read, Rule::Unit));
                                tally.count(1, &judged(&read, Rule::Target));
                                let Some(reason) = unit else { continue };
                                if reason.starts_with("playlist_stalled") {
                                    let share = ttl / target;
                                    tally.stall_down_ttl_min = Some(
                                        tally
                                            .stall_down_ttl_min
                                            .map_or(share, |min| min.min(share)),
                                    );
                                }
                                if tally.examples.len() < 4 {
                                    tally.examples.push(format!(
                                        "segment {segment} TD {target} TTL {:.1} seg latency \
                                         {latency_segments} seg {label}: {reason}",
                                        f64::from(tenths) / 10.0
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut table = String::new();
    writeln!(
        table,
        "down and degraded runs, unit / target-duration rule, by the check that changed the \
         status first"
    )
    .unwrap();
    writeln!(
        table,
        "{:<14} {:<14} {:>5}  {:>13}  {:>13}  {:>9}  {:>13}  smallest TTL of a stall down",
        "publishing", "target", "runs", "stall down", "edge down", "other", "stall degr."
    )
    .unwrap();
    let pair = |counts: [u32; 2]| format!("{}/{}", counts[0], counts[1]);
    let mut runs = 0;
    let mut stall_down_in_envelope = 0;
    let mut any_down_per_segment = 0;
    for ((publishing, ratio), tally) in &tallies {
        runs += tally.runs;
        if !publishing.starts_with("bursts 1.5") {
            stall_down_in_envelope += tally.stall_down[0];
        }
        if publishing.starts_with("per segment") {
            any_down_per_segment += tally.stall_down[0] + tally.edge_down[0] + tally.other_down[0];
        }
        writeln!(
            table,
            "{publishing:<14} {ratio:<14} {:>5}  {:>13}  {:>13}  {:>9}  {:>13}  {}",
            tally.runs,
            pair(tally.stall_down),
            pair(tally.edge_down),
            pair(tally.other_down),
            pair(tally.stall_degraded),
            tally
                .stall_down_ttl_min
                .map_or("-".to_owned(), |min| format!("{min:.2} TD")),
        )
        .unwrap();
        for example in &tally.examples {
            writeln!(table, "    {example}").unwrap();
        }
    }
    println!("{table}");
    println!(
        "{runs} healthy runs; down by the stall under the unit, publishing per segment or in \
         bursts a target duration apart: {stall_down_in_envelope}; down at all, per segment: \
         {any_down_per_segment}"
    );
    assert_eq!(stall_down_in_envelope, 0, "the unit took healthy runs down");
    assert_eq!(any_down_per_segment, 0, "healthy runs went down");
}

/// Seconds from `start` to the first change to down at or after it, if any.
fn down_after(changes: &[StatusChange], start: f64) -> Option<f64> {
    let start_at = plus(epoch(), start);
    changes
        .iter()
        .find(|change| change.to == Status::Down && change.at >= start_at)
        .map(|change| change.at.duration_since(start_at).as_secs_f64())
}

fn span(times: &[Option<f64>]) -> String {
    if times.iter().any(Option::is_none) {
        return "never".to_owned();
    }
    let times: Vec<f64> = times.iter().flatten().copied().collect();
    let low = times.iter().copied().fold(f64::INFINITY, f64::min);
    let high = times.iter().copied().fold(0.0_f64, f64::max);
    format!("{low:.0}-{high:.0}")
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn stall_detection() {
    println!(
        "seconds from a stall to down, best-worst over 16 stall moments across a target \
         duration and two cache phases, RFC pacing; unit / target duration rule"
    );
    for (segment, target) in [
        (1.0, 1.0),
        (1.0, 2.0),
        (2.0, 2.0),
        (2.0, 3.0),
        (2.0, 4.0),
        (4.0, 4.0),
        (4.0, 6.0),
        (4.0, 8.0),
        (6.0, 6.0),
        (6.0, 7.0),
        (6.0, 9.0),
        (6.0, 12.0),
        (10.0, 10.0),
        (10.0, 20.0),
    ] {
        for publishing in [Publishing::PerSegment, Publishing::Bursts(1.0)] {
            let mut line = format!(
                "segment {segment:>4} s TD {target:>4} s {:<12}:",
                publishing.label()
            );
            for ttl_segments in [0.0, 0.5, 1.0, 2.0] {
                let mut times = [Vec::new(), Vec::new()];
                for step in 0..16_u32 {
                    let stall = 300.0 + target * f64::from(step) / 16.0;
                    for phase_share in [0.0, 0.5] {
                        let ttl = segment * ttl_segments;
                        let mut origin = stream(
                            segment,
                            target,
                            segment * 2.0,
                            ttl,
                            ttl * phase_share,
                            publishing,
                        );
                        origin.stalls.push((stall, stall + 900.0));
                        let read = reads(&origin, stall + 300.0, Pacing::Rfc);
                        for (index, rule) in [Rule::Unit, Rule::Target].into_iter().enumerate() {
                            times[index].push(down_after(&judged(&read, rule), stall));
                        }
                    }
                }
                write!(
                    line,
                    "  TTL {ttl_segments:.1} seg {:>7} / {:<7}",
                    span(&times[0]),
                    span(&times[1])
                )
                .unwrap();
            }
            println!("{line}");
        }
    }
}

/// A small grid of the healthy sweep, run every time: the shapes seen live and in E8 behind
/// caches up to two segments, published per segment and in bursts a target duration apart.
#[test]
fn inflated_targets_never_go_down_while_healthy() {
    for (segment, target) in [(6.0, 12.0), (4.0, 8.0), (2.0, 6.0), (6.0, 7.0)] {
        for publishing in [Publishing::PerSegment, Publishing::Bursts(1.0)] {
            for ttl_segments in [0.0, 1.0, 2.0] {
                let ttl = segment * ttl_segments;
                let origin = stream(segment, target, segment * 3.5, ttl, ttl * 0.5, publishing);
                let changes = judged(&reads(&origin, 600.0, Pacing::Rfc), Rule::Unit);
                assert!(
                    changes.iter().all(|change| change.to != Status::Down),
                    "segment {segment} TD {target} {} TTL {ttl_segments} seg: {changes:?}",
                    publishing.label()
                );
            }
        }
    }
}

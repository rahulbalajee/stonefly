//! Sweeps of the live-edge rule over simulated streams. They print tables instead of asserting,
//! so they are ignored by default; the properties in `properties.rs` assert the bounds the
//! tables are read against. Run them in release:
//!
//! ```text
//! cargo test --release -p stonefly-domain --test live_edge_sweep -- --ignored --nocapture --test-threads 1
//! ```
//!
//! - `healthy_streams_behind_a_cache` counts healthy streams that go down, over segment
//!   durations, cache TTLs from 0.5 to 2.5 segments in steps of 0.01, cache phases, latencies
//!   and reload cadences: RFC 8216 pacing, jittered RFC pacing, fixed intervals of a target
//!   duration and half of one, and fixed intervals just off the TTL, half of it and twice it,
//!   which alias the cache's sawtooth into the slowest ramps.
//! - `slow_encoders` gives the time from an encoder turning slow (0.85x to 0.97x real time) to
//!   the stream going down, and from the encoder returning to real time (keeping the lag it
//!   built up) to the stream leaving down.
//! - `growth_window_tradeoff` gives the same two times for several lengths of the live edge's
//!   growth window, the threshold that trades one against the other.

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    unreachable_pub,
    reason = "a test that prints its tables"
)]

mod support;

use std::fmt::Write as _;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckSet, EndpointState, Judging, Observations, Status, StatusChange, Thresholds,
};
use support::sim::{Origin, Pacing, Slow, agent_reads_paced, batches};
use support::{plus, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

fn run(reports: &[Observations], thresholds: &Thresholds) -> Vec<StatusChange> {
    let checks = CheckSet::transport();
    let mut state = EndpointState::new();
    reports
        .iter()
        .flat_map(|report| state.apply(report, &Judging::new(&checks, thresholds)))
        .collect()
}

fn origin(segment: f64, latency: f64, cache_ttl: f64, cache_phase: f64) -> Origin {
    Origin {
        epoch: epoch(),
        segment,
        latency,
        cache_ttl,
        cache_phase,
        stalls: Vec::new(),
        slow: Vec::new(),
        steps: Vec::new(),
        window: 5,
        declared_target: None,
        publish_every: None,
    }
}

fn changes_for(
    origin: &Origin,
    until: f64,
    pacing: Pacing,
    thresholds: &Thresholds,
) -> Vec<StatusChange> {
    let reads = agent_reads_paced(origin, "v.m3u8", origin.segment * 2.0, until, 0.02, pacing);
    run(
        &batches(epoch(), reads, 1.0, SignedDuration::ZERO),
        thresholds,
    )
}

const SEGMENTS: [f64; 7] = [1.0, 2.0, 3.84, 4.0, 6.0, 6.006, 10.0];

fn pacings(origin: &Origin) -> Vec<(String, Pacing)> {
    let target = origin.target();
    let ttl = origin.cache_ttl;
    let mut out = vec![
        ("rfc".to_owned(), Pacing::Rfc),
        (
            "rfc jitter 10%".to_owned(),
            Pacing::Jittered {
                spread: 0.1,
                seed: 7,
            },
        ),
        ("every TD".to_owned(), Pacing::Every(target)),
        ("every TD/2".to_owned(), Pacing::Every(target / 2.0)),
    ];
    if ttl > 0.0 {
        for multiple in [0.5, 1.0, 2.0] {
            for off in [0.97, 0.99, 1.01, 1.03] {
                out.push((
                    format!("every {:.3} TTL", multiple * off),
                    Pacing::Every(ttl * multiple * off),
                ));
            }
        }
    }
    out
}

/// "0.95-1.01 2.00" for sorted ratios in hundredths.
fn ranges(ratios: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut start: Option<(u32, u32)> = None;
    for &ratio in ratios {
        start = match start {
            Some((first, last)) if ratio == last + 1 => Some((first, ratio)),
            Some((first, last)) => {
                out.push(range(first, last));
                Some((ratio, ratio))
            }
            None => Some((ratio, ratio)),
        };
    }
    if let Some((first, last)) = start {
        out.push(range(first, last));
    }
    if out.is_empty() {
        "-".to_owned()
    } else {
        out.join(" ")
    }
}

fn range(first: u32, last: u32) -> String {
    let (first, last) = (f64::from(first) / 100.0, f64::from(last) / 100.0);
    if first < last {
        format!("{first:.2}-{last:.2}")
    } else {
        format!("{first:.2}")
    }
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn healthy_streams_behind_a_cache() {
    let thresholds = Thresholds::default();
    // TTL in hundredths of a segment: none, then 0.50 to 2.50.
    let ratios: Vec<u32> = std::iter::once(0).chain(50..=250).collect();
    let mut total = 0_u32;
    let mut down_total = 0_u32;
    let mut table = String::new();
    for segment in SEGMENTS {
        // pacing label -> (runs, runs that went down, the TTL ratios that did)
        let mut rows: Vec<(String, u32, u32, Vec<u32>)> = Vec::new();
        for &hundredths in &ratios {
            let ttl = segment * f64::from(hundredths) / 100.0;
            for phase_share in [0.0, 0.5] {
                for latency_segments in [1.0, 3.5] {
                    let origin =
                        origin(segment, segment * latency_segments, ttl, ttl * phase_share);
                    for (label, pacing) in pacings(&origin) {
                        let changes = changes_for(&origin, 900.0, pacing, &thresholds);
                        let down = changes.iter().any(|change| change.to == Status::Down);
                        let row = match rows.iter_mut().find(|row| row.0 == label) {
                            Some(row) => row,
                            None => {
                                rows.push((label, 0, 0, Vec::new()));
                                rows.last_mut().unwrap()
                            }
                        };
                        row.1 += 1;
                        total += 1;
                        if down {
                            row.2 += 1;
                            down_total += 1;
                            if row.3.last() != Some(&hundredths) {
                                row.3.push(hundredths);
                            }
                        }
                    }
                }
            }
        }
        for (label, runs, down, ratios) in rows {
            writeln!(
                table,
                "segment {segment:>6} s  {label:<16} {down:>4} / {runs:<4} down  TTL/segment: {}",
                ranges(&ratios)
            )
            .unwrap();
        }
    }
    println!("{table}");
    println!("healthy runs that went down: {down_total} of {total}");
}

/// Seconds from `start` to the first change to down at or after it, if any.
fn first_down_after(changes: &[StatusChange], start: f64) -> Option<f64> {
    let start_at = plus(epoch(), start);
    changes
        .iter()
        .find(|change| change.to == Status::Down && change.at >= start_at)
        .map(|change| change.at.duration_since(start_at).as_secs_f64())
}

/// Seconds from `end` to the last change away from down, when the stream is no longer down.
fn cleared_after(changes: &[StatusChange], end: f64) -> Option<f64> {
    let end_at = plus(epoch(), end);
    let last = changes.last()?;
    if last.to == Status::Down {
        return None;
    }
    changes
        .iter()
        .rev()
        .find(|change| change.from == Status::Down)
        .map(|change| change.at.duration_since(end_at).as_secs_f64())
}

/// The worst detection and clearing times over three cache phases, and whether any run went
/// down before the encoder turned slow.
fn slow_encoder(
    segment: f64,
    ttl_segments: f64,
    latency_segments: f64,
    rate: f64,
    thresholds: &Thresholds,
) -> (Option<f64>, Option<f64>, bool) {
    let healthy_until = 600.0;
    let slow_until = healthy_until + 1800.0;
    let until = slow_until + 2400.0;
    let mut worst_detect = Some(0.0_f64);
    let mut worst_clear = Some(0.0_f64);
    let mut early = false;
    for phase_share in [0.0, 0.37, 0.71] {
        let ttl = segment * ttl_segments;
        let mut origin = origin(segment, segment * latency_segments, ttl, ttl * phase_share);
        origin.slow.push(Slow {
            from: healthy_until,
            until: slow_until,
            rate,
        });
        let changes = changes_for(&origin, until, Pacing::Rfc, thresholds);
        early |= changes
            .iter()
            .any(|change| change.to == Status::Down && change.at < plus(epoch(), healthy_until));
        worst_detect = worst_detect
            .zip(first_down_after(&changes, healthy_until))
            .map(|(worst, this)| worst.max(this));
        worst_clear = worst_clear
            .zip(cleared_after(&changes, slow_until))
            .map(|(worst, this)| worst.max(this));
    }
    (worst_detect, worst_clear, early)
}

fn cell(value: Option<f64>) -> String {
    value.map_or("-".to_owned(), |value| format!("{value:.0}"))
}

const RATES: [f64; 4] = [0.85, 0.9, 0.95, 0.97];

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn slow_encoders() {
    let thresholds = Thresholds::default();
    println!(
        "detect/clear: seconds from the encoder turning slow to down (worst of three cache \
         phases), then from it returning to real time to the stream leaving down; '-' = never \
         within 30 min of slowness and 40 min after; 'early' = down while still healthy"
    );
    for segment in [1.0, 2.0, 3.84, 4.0, 6.0, 10.0] {
        for ttl_segments in [0.0, 0.5, 1.0, 2.5] {
            for latency_segments in [1.0, 4.0] {
                let mut line = format!(
                    "segment {segment:>5} s TTL {ttl_segments:.1} seg latency \
                     {latency_segments:.0} seg:"
                );
                for rate in RATES {
                    let (detect, clear, early) =
                        slow_encoder(segment, ttl_segments, latency_segments, rate, &thresholds);
                    let flag = if early { " early" } else { "" };
                    write!(
                        line,
                        "  {rate}x {:>5}/{:<5}{flag}",
                        cell(detect),
                        cell(clear)
                    )
                    .unwrap();
                }
                println!("{line}");
            }
        }
    }
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn growth_window_tradeoff() {
    println!(
        "worst detect/clear seconds over TTL 0, 0.5, 1 and 2.5 segments, latency 4 segments; \
         window in target durations (1 = the two-minute trend window)"
    );
    for targets in [1.0, 50.0, 100.0, 150.0, 200.0] {
        let thresholds = Thresholds {
            lag_growth_window_targets: targets,
            ..Thresholds::default()
        };
        for segment in [2.0, 4.0, 6.0, 10.0] {
            let mut line = format!("window {targets:>3.0} TD segment {segment:>4} s:");
            for rate in RATES {
                let mut detect = Some(0.0_f64);
                let mut clear = Some(0.0_f64);
                for ttl_segments in [0.0, 0.5, 1.0, 2.5] {
                    let (this_detect, this_clear, _) =
                        slow_encoder(segment, ttl_segments, 4.0, rate, &thresholds);
                    detect = detect.zip(this_detect).map(|(a, b)| a.max(b));
                    clear = clear.zip(this_clear).map(|(a, b)| a.max(b));
                }
                write!(line, "  {rate}x {:>5}/{:<5}", cell(detect), cell(clear)).unwrap();
            }
            println!("{line}");
        }
    }
}

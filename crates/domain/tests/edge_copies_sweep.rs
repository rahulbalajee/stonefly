//! Sweeps of the probe rules behind two CDN edges whose copies of the playlist are out of step
//! (DNS round robin over caches that refill at different times), the measurements ADR 0012
//! quotes. They print tables instead of asserting, so they are ignored by default; the
//! properties in `properties.rs` assert the bounds the tables are read against. Run them in
//! release:
//!
//! ```text
//! cargo test --release -p stonefly-domain --test edge_copies_sweep -- --ignored --nocapture --test-threads 3
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::print_stdout,
    unreachable_pub,
    reason = "a test that prints its tables and draws its own random numbers"
)]

mod support;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckKind, CheckSet, EndpointState, Level, Observations, RenditionRead, Status, StatusChange,
    Thresholds,
};
use support::sim::{Origin, Pacing, Slow, Spread, agent_reads_through};
use support::{plus, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

struct Outcome {
    changes: Vec<StatusChange>,
    restarts: usize,
    rate_warnings: usize,
}

fn run_each(reads: Vec<RenditionRead>, thresholds: &Thresholds) -> Outcome {
    let checks = CheckSet::transport();
    let mut state = EndpointState::new();
    let mut changes = Vec::new();
    let mut restarts = 0;
    let mut rate_warnings = 0;
    let mut last = String::new();
    for read in reads {
        let report = Observations {
            rendition_reads: vec![read],
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        };
        changes.extend(state.apply(&report, &checks, thresholds));
        if let Some(rate) = state.result(CheckKind::ProductionRate)
            && rate.verdict.level == Level::Warn
            && rate.verdict.summary != last
        {
            last.clone_from(&rate.verdict.summary);
            if last.contains("went back") {
                restarts += 1;
            } else {
                rate_warnings += 1;
            }
        }
    }
    Outcome {
        changes,
        restarts,
        rate_warnings,
    }
}

fn copies(segment: f64, latency: f64, ttls: (f64, f64), phases: (f64, f64)) -> [Origin; 2] {
    let one = |ttl: f64, phase: f64| Origin {
        epoch: epoch(),
        segment,
        latency,
        cache_ttl: segment * ttl,
        cache_phase: segment * ttl * phase,
        stalls: Vec::new(),
        slow: Vec::new(),
        steps: Vec::new(),
        window: 6,
    };
    [one(ttls.0, phases.0), one(ttls.1, phases.1)]
}

const SEGMENTS: [f64; 6] = [1.0, 2.0, 3.84, 4.0, 6.0, 10.0];
const TTLS: [f64; 6] = [0.0, 0.5, 1.0, 1.5, 2.0, 2.5];
const PHASES: [(f64, f64); 3] = [(0.0, 0.0), (0.37, 0.71), (0.71, 0.13)];

fn spreads() -> Vec<(String, Spread)> {
    vec![
        ("alternate".to_owned(), Spread::Alternate),
        ("shuffled 7".to_owned(), Spread::Shuffled(7)),
        ("shuffled 99".to_owned(), Spread::Shuffled(99)),
    ]
}

/// RFC pacing, jittered, and fixed intervals of half and one TTL of the staler copy, where the
/// copies' sawtooth aliases into the slowest ramps (an interval outside a quarter to two target
/// durations is one no agent uses, and is skipped).
fn pacings(copies: &[Origin; 2]) -> Vec<(String, Pacing)> {
    let mut pacings = vec![
        ("rfc".to_owned(), Pacing::Rfc),
        (
            "rfc jitter 10%".to_owned(),
            Pacing::Jittered {
                spread: 0.1,
                seed: 7,
            },
        ),
    ];
    let target = copies[0].target();
    for multiple in [0.49, 0.51, 0.98, 1.02] {
        let interval = copies[1].cache_ttl.max(copies[0].cache_ttl) * multiple;
        if (target / 4.0..=target * 2.0).contains(&interval) {
            pacings.push((format!("every {multiple} ttl"), Pacing::Every(interval)));
        }
    }
    pacings
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn healthy_streams_behind_two_edges() {
    let thresholds = Thresholds::default();
    let (mut runs, mut down, mut restarts, mut rate) = (0, 0, 0, 0);
    for segment in SEGMENTS {
        let (mut seg_runs, mut seg_down) = (0, 0);
        let mut worst: Vec<String> = Vec::new();
        for (index, &first) in TTLS.iter().enumerate() {
            for &second in &TTLS[index..] {
                for phases in PHASES {
                    for latency in [1.0, 3.5] {
                        for (spread_label, spread) in spreads() {
                            let copies =
                                copies(segment, segment * latency, (first, second), phases);
                            for (pacing_label, pacing) in pacings(&copies) {
                                let reads = agent_reads_through(
                                    &copies,
                                    "v.m3u8",
                                    segment * 2.0,
                                    900.0,
                                    0.02,
                                    pacing,
                                    spread,
                                );
                                let outcome = run_each(reads, &thresholds);
                                runs += 1;
                                seg_runs += 1;
                                restarts += outcome.restarts;
                                rate += usize::from(outcome.rate_warnings > 0);
                                if let Some(change) = outcome
                                    .changes
                                    .iter()
                                    .find(|change| change.to == Status::Down)
                                {
                                    down += 1;
                                    seg_down += 1;
                                    if worst.len() < 10 {
                                        worst.push(format!(
                                            "    TTL {first}/{second} phases {phases:?} latency \
                                             {latency} {spread_label} {pacing_label}: {}",
                                            change.reason.chars().take(90).collect::<String>()
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        println!("segment {segment:>5} s: {seg_down} / {seg_runs} down");
        for line in worst {
            println!("{line}");
        }
    }
    println!(
        "healthy runs behind two edges: {down} of {runs} down, {restarts} restarts read, {rate} \
         with a production rate warning"
    );
}

/// Seconds from `start` to the first change to down at or after it, if any.
fn first_down_after(changes: &[StatusChange], start: f64) -> Option<f64> {
    let start_at = plus(epoch(), start);
    changes
        .iter()
        .find(|change| change.to == Status::Down && change.at >= start_at)
        .map(|change| change.at.duration_since(start_at).as_secs_f64())
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn slow_encoders_behind_two_edges() {
    slow_encoders(false);
}

#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn slow_encoders_behind_one_edge() {
    slow_encoders(true);
}

fn slow_encoders(one_edge: bool) {
    let thresholds = Thresholds::default();
    let healthy_until = 300.0;
    for segment in [2.0, 4.0, 6.0] {
        for rate in [0.85, 0.9, 0.95, 0.97] {
            let mut worst = Some(0.0_f64);
            let mut best = f64::INFINITY;
            let mut early = 0;
            for (index, &first) in TTLS.iter().enumerate() {
                for &second in &TTLS[index..] {
                    for phases in PHASES {
                        for (_, spread) in spreads() {
                            if one_edge && first != second {
                                continue;
                            }
                            let mut copies =
                                copies(segment, segment * 2.0, (first, second), phases);
                            if one_edge {
                                copies[1] = copies[0].clone();
                            }
                            for copy in &mut copies {
                                copy.slow.push(Slow {
                                    from: healthy_until,
                                    until: f64::INFINITY,
                                    rate,
                                });
                            }
                            let reads = agent_reads_through(
                                &copies,
                                "v.m3u8",
                                segment * 2.0,
                                healthy_until + 1800.0,
                                0.02,
                                Pacing::Rfc,
                                spread,
                            );
                            let outcome = run_each(reads, &thresholds);
                            early += usize::from(outcome.changes.iter().any(|change| {
                                change.to == Status::Down
                                    && change.at < plus(epoch(), healthy_until)
                            }));
                            let detect = first_down_after(&outcome.changes, healthy_until);
                            if let Some(detect) = detect {
                                best = best.min(detect);
                            }
                            worst = worst.zip(detect).map(|(worst, this)| worst.max(this));
                        }
                    }
                }
            }
            let worst = worst.map_or("never".to_owned(), |worst| format!("{worst:.0}"));
            let edges = if one_edge { "one edge" } else { "two edges" };
            println!(
                "{edges} segment {segment} s {rate}x: down after {best:.0} to {worst} s, {early} \
                 early"
            );
        }
    }
}

/// Xorshift, so the random sweep draws the same runs every time without a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1_u64 << 53) as f64
    }
    fn range(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.unit()
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }
}

/// Random healthy runs behind two edges drawn as the properties draw them, counted by whether
/// a stale copy had shown the copies out of step before the stream went down.
#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn random_healthy_two_edges() {
    let thresholds = Thresholds::default();
    let runs: u64 = std::env::var("RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(4000);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut by_kind: std::collections::BTreeMap<String, (u64, u64, u64)> =
        std::collections::BTreeMap::new();
    let mut examples = Vec::new();
    for _ in 0..runs {
        let segment = rng.pick(&[1.0, 2.0, 3.84, 4.0, 6.0, 10.0]);
        let latency = segment * rng.range(0.0, 4.0);
        let ttls = (rng.range(0.0, 2.5), rng.range(0.0, 2.5));
        let phases = (rng.unit(), rng.unit());
        let copies = copies(segment, latency, ttls, phases);
        let target = copies[0].target();
        let cadence = rng.next() % 4;
        let (label, pacing) = match cadence {
            0 => ("rfc", Pacing::Rfc),
            1 => (
                "jittered",
                Pacing::Jittered {
                    spread: 0.1,
                    seed: rng.next(),
                },
            ),
            2 => ("targets", Pacing::Every(target * rng.pick(&[0.5, 1.0]))),
            _ => {
                let multiple = rng.pick(&[0.5, 1.0, 2.0]) * (1.0 + rng.range(-0.04, 0.04));
                let interval = copies[1].cache_ttl * multiple;
                if (target / 4.0..=target * 2.0).contains(&interval) {
                    (
                        if multiple < 0.75 {
                            "half ttl"
                        } else {
                            "ttl or twice"
                        },
                        Pacing::Every(interval),
                    )
                } else {
                    ("rfc", Pacing::Rfc)
                }
            }
        };
        let (spread_label, spread) = if rng.next().is_multiple_of(3) {
            ("shuffled", Spread::Shuffled(rng.next()))
        } else {
            ("alternate", Spread::Alternate)
        };
        let reads = agent_reads_through(
            &copies,
            "v.m3u8",
            segment * 2.0,
            900.0,
            0.02,
            pacing,
            spread,
        );
        let checks = CheckSet::transport();
        let mut state = EndpointState::new();
        let mut stale_seen = false;
        let mut down = None;
        for read in reads {
            let report = Observations {
                rendition_reads: vec![read],
                clock_offset: Some(SignedDuration::ZERO),
                ..Observations::default()
            };
            let changes = state.apply(&report, &checks, &thresholds);
            if changes.iter().any(|change| change.to == Status::Down) && down.is_none() {
                down = Some(stale_seen);
            }
            stale_seen |= state
                .history()
                .rendition(&support::key("v.m3u8"))
                .is_some_and(|rendition| rendition.stale_copy().is_some());
        }
        let entry = by_kind
            .entry(format!("{spread_label:9} {label}"))
            .or_default();
        entry.0 += 1;
        match down {
            Some(true) => entry.2 += 1,
            Some(false) => entry.1 += 1,
            None => {}
        }
        if let Some(after_stale) = down
            && examples.len() < 6
        {
            examples.push(format!(
                "    segment {segment} latency {latency:?} ttls {ttls:?} phases {phases:?} \
                 {pacing:?} {spread:?}, after a stale copy: {after_stale}"
            ));
        }
    }
    for example in examples {
        println!("{example}");
    }
    for (kind, (count, before, after)) in by_kind {
        println!(
            "{kind:24} {count:6} runs: {before} down before any stale copy, {after} after one"
        );
    }
}

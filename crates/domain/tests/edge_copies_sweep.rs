//! Sweeps of the probe rules behind several CDN edges whose copies of the playlist are out of
//! step (DNS round robin over caches that refill at different times), the measurements ADR 0012
//! quotes. They print tables instead of asserting, so they are ignored by default; the
//! properties in `properties.rs` assert the bounds the tables are read against. Run them in
//! release:
//!
//! ```text
//! cargo test --release -p stonefly-domain --test edge_copies_sweep -- --ignored --nocapture --test-threads 3
//! ```
//!
//! `RUNS` sets how many runs the random sweeps draw (4,000 by default), and `EDGE_COUNTS` (as
//! `3,4`) which edge counts the sweeps over several edges run.

#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::print_stdout,
    unreachable_pub,
    reason = "a test that prints its tables and draws its own random numbers"
)]

mod support;

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckKind, CheckSet, EndpointState, Judging, Level, Observations, RenditionRead, Status,
    StatusChange, Thresholds,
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
    /// The first production rate warning other than a restart, with the start of the read
    /// after which it was given, if any.
    first_rate_warning: Option<(Timestamp, String)>,
    /// Start of the first read that served a stale copy, if one did.
    first_stale: Option<Timestamp>,
}

impl Outcome {
    /// Whether the stream went down before any read had served a stale copy.
    fn down_before_stale(&self) -> bool {
        self.changes.iter().any(|change| {
            change.to == Status::Down && self.first_stale.is_none_or(|stale| change.at < stale)
        })
    }

    /// Whether the stream went down once a read had served a stale copy: what the properties
    /// forbid.
    fn down_after_stale(&self) -> bool {
        self.changes.iter().any(|change| {
            change.to == Status::Down && self.first_stale.is_some_and(|stale| change.at >= stale)
        })
    }

    /// Whether production_rate warned (other than of a restart) before any read had served a
    /// stale copy, and whether it did after one.
    fn rate_warned(&self) -> (bool, bool) {
        self.first_rate_warning
            .as_ref()
            .map_or((false, false), |(at, _)| {
                let after = self.first_stale.is_some_and(|stale| *at >= stale);
                (!after, after)
            })
    }

    fn first_down(&self) -> Option<&StatusChange> {
        self.changes.iter().find(|change| change.to == Status::Down)
    }
}

fn read_started(report: &Observations) -> Timestamp {
    report
        .rendition_reads
        .first()
        .map_or_else(epoch, |read| read.started_at)
}

fn run_each(reads: Vec<RenditionRead>, thresholds: &Thresholds) -> Outcome {
    let checks = CheckSet::transport();
    let mut state = EndpointState::new();
    let mut changes = Vec::new();
    let mut restarts = 0;
    let mut rate_warnings = 0;
    let mut first_stale = None;
    let mut first_rate_warning = None;
    let mut last = String::new();
    for read in reads {
        let rendition = read.rendition.clone();
        let report = Observations {
            rendition_reads: vec![read],
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        };
        let at = read_started(&report);
        changes.extend(state.apply(&report, &Judging::new(&checks, thresholds)));
        if let Some(rate) = state.result(CheckKind::ProductionRate)
            && rate.verdict.level == Level::Warn
            && rate.verdict.summary != last
        {
            last.clone_from(&rate.verdict.summary);
            if last.contains("went back") {
                restarts += 1;
            } else {
                rate_warnings += 1;
                first_rate_warning.get_or_insert_with(|| (at, last.clone()));
            }
        }
        if first_stale.is_none() {
            first_stale = state
                .history()
                .rendition(&rendition)
                .and_then(|history| history.stale_copy())
                .map(|copy| copy.at);
        }
    }
    Outcome {
        changes,
        restarts,
        rate_warnings,
        first_rate_warning,
        first_stale,
    }
}

/// One origin behind an edge per entry of `caches`: the edge's TTL in segments and the phase of
/// its refills as a share of that TTL.
fn edges(segment: f64, latency: f64, caches: &[(f64, f64)]) -> Vec<Origin> {
    caches
        .iter()
        .map(|&(ttl, phase)| Origin {
            epoch: epoch(),
            segment,
            latency,
            cache_ttl: segment * ttl,
            cache_phase: segment * ttl * phase,
            stalls: Vec::new(),
            slow: Vec::new(),
            steps: Vec::new(),
            window: 6,
            declared_target: None,
            publish_every: None,
        })
        .collect()
}

fn copies(segment: f64, latency: f64, ttls: (f64, f64), phases: (f64, f64)) -> Vec<Origin> {
    edges(segment, latency, &[(ttls.0, phases.0), (ttls.1, phases.1)])
}

const SEGMENTS: [f64; 6] = [1.0, 2.0, 3.84, 4.0, 6.0, 10.0];
const TTLS: [f64; 6] = [0.0, 0.5, 1.0, 1.5, 2.0, 2.5];
const PHASES: [(f64, f64); 3] = [(0.0, 0.0), (0.37, 0.71), (0.71, 0.13)];
/// Refill phases for up to six edges, as shares of each edge's TTL: all in step, and two
/// spreads.
const MANY_PHASES: [[f64; 6]; 3] = [
    [0.0; 6],
    [0.37, 0.71, 0.13, 0.59, 0.89, 0.29],
    [0.71, 0.13, 0.89, 0.29, 0.47, 0.03],
];

fn spreads() -> Vec<(String, Spread)> {
    vec![
        ("alternate".to_owned(), Spread::Alternate),
        ("shuffled 7".to_owned(), Spread::Shuffled(7)),
        ("shuffled 99".to_owned(), Spread::Shuffled(99)),
    ]
}

/// RFC pacing, jittered, and fixed intervals of half and one TTL of the stalest copy, where the
/// copies' sawtooth aliases into the slowest ramps (an interval outside a quarter to two target
/// durations is one no agent uses, and is skipped).
fn pacings(copies: &[Origin]) -> Vec<(String, Pacing)> {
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
    let stalest = copies.iter().map(|copy| copy.cache_ttl).fold(0.0, f64::max);
    for multiple in [0.49, 0.51, 0.98, 1.02] {
        let interval = stalest * multiple;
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
    let (mut runs, mut down, mut after_stale, mut restarts, mut rate) = (0, 0, 0, 0, 0);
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
                                after_stale += usize::from(outcome.down_after_stale());
                                if let Some(change) = outcome.first_down() {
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
        "healthy runs behind two edges: {down} of {runs} down ({after_stale} after a stale copy), \
         {restarts} restarts read, {rate} with a production rate warning"
    );
}

/// Every multiset of `count` TTLs from [`TTLS`], so the grid holds each mix of edges once
/// whatever order DNS hands them out in.
fn ttl_mixes(count: usize) -> Vec<Vec<f64>> {
    fn extend(from: usize, left: usize, mix: &mut Vec<f64>, out: &mut Vec<Vec<f64>>) {
        if left == 0 {
            out.push(mix.clone());
            return;
        }
        for (index, &ttl) in TTLS.iter().enumerate().skip(from) {
            mix.push(ttl);
            extend(index, left - 1, mix, out);
            mix.pop();
        }
    }
    let mut out = Vec::new();
    extend(0, count, &mut Vec::new(), &mut out);
    out
}

/// Healthy streams behind three and four edges, every mix of TTLs from the grid, each with
/// three phase spreads, two latencies, the edges in turn or shuffled, and the reload cadences
/// of [`pacings`]. Counts the runs that went down, split by whether a stale copy had shown the
/// copies out of step before.
#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn healthy_streams_behind_several_edges() {
    let thresholds = Thresholds::default();
    for count in edge_counts(&[3, 4]) {
        let (mut runs, mut before, mut after, mut restarts) = (0, 0, 0, 0);
        let (mut rate_before, mut rate_after) = (0, 0);
        let mut examples: Vec<String> = Vec::new();
        for segment in SEGMENTS {
            let (mut seg_runs, mut seg_after) = (0, 0);
            for mix in ttl_mixes(count) {
                for phases in MANY_PHASES {
                    for latency in [1.0, 3.5] {
                        for (spread_label, spread) in spreads() {
                            let caches: Vec<(f64, f64)> = mix.iter().copied().zip(phases).collect();
                            let copies = edges(segment, segment * latency, &caches);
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
                                let (warned_before, warned_after) = outcome.rate_warned();
                                rate_before += usize::from(warned_before);
                                rate_after += usize::from(warned_after);
                                before += usize::from(outcome.down_before_stale());
                                if let Some((at, warning)) = &outcome.first_rate_warning
                                    && examples.len() < 4
                                {
                                    let into = at.duration_since(epoch()).as_secs_f64();
                                    let stale = outcome
                                        .first_stale
                                        .map(|stale| stale.duration_since(epoch()).as_secs_f64());
                                    examples.push(format!(
                                        "    segment {segment} TTLs {mix:?} phases {:?} latency \
                                         {latency} {spread_label} {pacing_label}: at {into:.1} \
                                         s, first stale copy at {stale:?} s: {warning}",
                                        &phases[..count]
                                    ));
                                }
                                if outcome.down_after_stale() {
                                    after += 1;
                                    seg_after += 1;
                                    if examples.len() < 8 {
                                        let reason = outcome
                                            .first_down()
                                            .map(|down| {
                                                down.reason.chars().take(80).collect::<String>()
                                            })
                                            .unwrap_or_default();
                                        examples.push(format!(
                                            "    segment {segment} TTLs {mix:?} phases \
                                             {:?} latency {latency} {spread_label} \
                                             {pacing_label}: {reason}",
                                            &phases[..count]
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            println!(
                "{count} edges segment {segment:>5} s: {seg_after} / {seg_runs} down after a \
                 stale copy"
            );
        }
        for example in examples {
            println!("{example}");
        }
        println!(
            "healthy runs behind {count} edges: {runs} runs, {before} down before any stale \
             copy, {after} down after one, {restarts} restarts read, production rate warnings \
             in {rate_before} before any stale copy and {rate_after} after one"
        );
    }
}

/// Seconds from `start` to the first change to down at or after it, if any.
fn first_down_after(changes: &[StatusChange], start: f64) -> Option<f64> {
    let start_at = plus(epoch(), start);
    changes
        .iter()
        .find(|change| change.to == Status::Down && change.at >= start_at)
        .map(|change| change.at.duration_since(start_at).as_secs_f64())
}

/// Detection times over many runs: the fastest, the slowest (`None` once one run never went
/// down), and how many went down while still healthy.
struct Detection {
    best: f64,
    worst: Option<f64>,
    early: usize,
    runs: usize,
}

impl Detection {
    fn new() -> Self {
        Self {
            best: f64::INFINITY,
            worst: Some(0.0),
            early: 0,
            runs: 0,
        }
    }

    fn add(&mut self, outcome: &Outcome, healthy_until: f64) {
        self.runs += 1;
        self.early +=
            usize::from(outcome.changes.iter().any(|change| {
                change.to == Status::Down && change.at < plus(epoch(), healthy_until)
            }));
        let detect = first_down_after(&outcome.changes, healthy_until);
        if let Some(detect) = detect {
            self.best = self.best.min(detect);
        }
        self.worst = self.worst.zip(detect).map(|(worst, this)| worst.max(this));
    }

    fn line(&self) -> String {
        let worst = self
            .worst
            .map_or("never".to_owned(), |worst| format!("{worst:.0}"));
        format!(
            "down after {:.0} to {worst} s, {} early, {} runs",
            self.best, self.early, self.runs
        )
    }
}

/// `copies` slowed to `rate` from `healthy_until` on, read with RFC pacing for 30 minutes
/// after.
fn starve(copies: &mut [Origin], rate: f64, healthy_until: f64, spread: Spread) -> Outcome {
    for copy in copies.iter_mut() {
        copy.slow.push(Slow {
            from: healthy_until,
            until: f64::INFINITY,
            rate,
        });
    }
    let segment = copies[0].segment;
    let reads = agent_reads_through(
        copies,
        "v.m3u8",
        segment * 2.0,
        healthy_until + 1800.0,
        0.02,
        Pacing::Rfc,
        spread,
    );
    run_each(reads, &Thresholds::default())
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
    let healthy_until = 300.0;
    for segment in [2.0, 4.0, 6.0] {
        for rate in [0.85, 0.9, 0.95, 0.97] {
            let mut detection = Detection::new();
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
                            let outcome = starve(&mut copies, rate, healthy_until, spread);
                            detection.add(&outcome, healthy_until);
                        }
                    }
                }
            }
            let edges = if one_edge { "one edge" } else { "two edges" };
            println!("{edges} segment {segment} s {rate}x: {}", detection.line());
        }
    }
}

/// Encoders turning slow behind three, four and six edges: for each segment duration and rate,
/// `RUNS / 10` random mixes of TTLs (0 to 2.5 segments) and phases per edge count, the edges in
/// turn or shuffled, RFC pacing.
#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn slow_encoders_behind_several_edges() {
    let draws: u64 = std::env::var("RUNS")
        .ok()
        .and_then(|runs| runs.parse::<u64>().ok())
        .map_or(60, |runs| runs / 10);
    let healthy_until = 300.0;
    for count in edge_counts(&[3, 4, 6]) {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for segment in [2.0, 4.0, 6.0] {
            for rate in [0.85, 0.9, 0.95, 0.97] {
                let mut detection = Detection::new();
                for _ in 0..draws {
                    let caches: Vec<(f64, f64)> = (0..count)
                        .map(|_| (rng.range(0.0, 2.5), rng.unit()))
                        .collect();
                    let spread = if rng.next().is_multiple_of(2) {
                        Spread::Alternate
                    } else {
                        Spread::Shuffled(rng.next())
                    };
                    let mut copies = edges(segment, segment * 2.0, &caches);
                    let outcome = starve(&mut copies, rate, healthy_until, spread);
                    detection.add(&outcome, healthy_until);
                }
                println!(
                    "{count} edges segment {segment} s {rate}x: {}",
                    detection.line()
                );
            }
        }
    }
}

/// Xorshift, so the random sweeps draw the same runs every time without a dependency.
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

/// A random healthy stream behind `count` edges, drawn as the properties draw them: the
/// segment, the latency, each edge's TTL (0 to 2.5 segments) and phase, the reload cadence
/// (RFC, jittered, a fixed share of a target duration, or about half, one or two TTLs of one
/// edge) and whether DNS hands the edges out in turn or at random.
fn random_healthy_run(rng: &mut Rng, count: usize) -> (String, Outcome, String) {
    let segment = rng.pick(&[1.0, 2.0, 3.84, 4.0, 6.0, 10.0]);
    let latency = segment * rng.range(0.0, 4.0);
    // Every TTL, then every phase, so two edges draw the runs the two-edge sweep always drew.
    let ttls: Vec<f64> = (0..count).map(|_| rng.range(0.0, 2.5)).collect();
    let caches: Vec<(f64, f64)> = ttls.into_iter().map(|ttl| (ttl, rng.unit())).collect();
    let copies = edges(segment, latency, &caches);
    let target = copies[0].target();
    let cadence = rng.next() % 4;
    let paced_by = copies[count - 1].cache_ttl;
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
            let interval = paced_by * multiple;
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
    let outcome = run_each(reads, &Thresholds::default());
    let description =
        format!("segment {segment} latency {latency:?} caches {caches:?} {pacing:?} {spread:?}");
    (format!("{spread_label:9} {label}"), outcome, description)
}

/// Prints how many of `runs` random healthy runs drawn by `draw` went down, by spread and
/// cadence, split by whether a stale copy had shown the copies out of step before.
fn random_healthy(title: &str, runs: u64, mut draw: impl FnMut() -> (String, Outcome, String)) {
    let mut by_kind: BTreeMap<String, (u64, u64, u64, u64, u64)> = BTreeMap::new();
    let mut examples = Vec::new();
    for _ in 0..runs {
        let (kind, outcome, description) = draw();
        let entry = by_kind.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += u64::from(outcome.down_before_stale());
        entry.2 += u64::from(outcome.down_after_stale());
        let (warned_before, warned_after) = outcome.rate_warned();
        entry.3 += u64::from(outcome.restarts > 0 || warned_before);
        entry.4 += u64::from(warned_after);
        if (outcome.down_before_stale() || outcome.down_after_stale()) && examples.len() < 6 {
            examples.push(format!(
                "    {description}, after a stale copy: {}",
                outcome.down_after_stale()
            ));
        }
    }
    println!("{title}");
    for example in examples {
        println!("{example}");
    }
    let mut total = (0, 0, 0, 0, 0);
    for (kind, (count, before, after, rate_before, rate_after)) in by_kind {
        println!(
            "  {kind:24} {count:6} runs: down in {before} before any stale copy and {after} \
             after one; a restart or production rate warning in {rate_before} before and \
             {rate_after} after"
        );
        total = (
            total.0 + count,
            total.1 + before,
            total.2 + after,
            total.3 + rate_before,
            total.4 + rate_after,
        );
    }
    println!(
        "  all {:6} runs: down in {} before any stale copy and {} after one; a restart or \
         production rate warning in {} before and {} after",
        total.0, total.1, total.2, total.3, total.4
    );
}

/// The edge counts `EDGE_COUNTS` lists, or `default`.
fn edge_counts(default: &[usize]) -> Vec<usize> {
    std::env::var("EDGE_COUNTS")
        .ok()
        .map(|counts| {
            counts
                .split(',')
                .filter_map(|count| count.trim().parse().ok())
                .collect()
        })
        .unwrap_or_else(|| default.to_vec())
}

fn runs() -> u64 {
    std::env::var("RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(4000)
}

/// Random healthy runs behind two edges drawn as the properties draw them, counted by whether
/// a stale copy had shown the copies out of step before the stream went down.
#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn random_healthy_two_edges() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    random_healthy("healthy behind two edges", runs(), || {
        random_healthy_run(&mut rng, 2)
    });
}

/// Random healthy runs behind three to six edges, each with its own TTL and phase, reported per
/// edge count.
#[test]
#[ignore = "a sweep that prints a table; run it in release with --ignored --nocapture"]
fn random_healthy_several_edges() {
    for count in edge_counts(&[3, 4, 5, 6]) {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ count as u64);
        random_healthy(&format!("healthy behind {count} edges"), runs(), || {
            random_healthy_run(&mut rng, count)
        });
    }
}

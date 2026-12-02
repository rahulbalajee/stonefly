//! Properties of the state machine over simulated streams and arbitrary observations.
//!
//! - A healthy stream never leaves "up", whatever its latency, CDN cache or batching, and a
//!   cache too old for the stall thresholds may degrade it but never takes it down, at any
//!   reload cadence an agent may use, including cadences just off the cache's TTL (or half or
//!   twice it), which alias the cache's sawtooth into slow ramps.
//! - A stalled encoder takes the stream down within about four target durations, and the stream
//!   recovers when it resumes.
//! - An encoder running at 0.85x to 0.97x real time takes the stream down within the bound
//!   stated on [`slow_encoder_deadline`].
//! - An encoder clock step the playlist signals never takes a healthy stream down, however far
//!   either way, and an encoder that starves after one is still caught within that bound,
//!   counted from the first read that could see the step.
//! - Behind two to six CDN edges whose copies are out of step, handed out in turn or at
//!   random, no read is taken for a restart; once one has served a stale copy, no new
//!   segment's arrival is bounded later than the refresh of the copy that served it, nothing
//!   takes a healthy stream down, and a slow encoder is still caught.
//! - How reports are batched never changes a transition or the verdict.
//! - An advisory never changes the status, its reason or a transition, whatever kinds the
//!   severities make advisories: judging without those checks gives the same change sequence.
//! - A stream whose every read fails is never up, whatever the severities: once each playlist
//!   has failed for a run the availability checks warn of, it reads unknown if its results
//!   would add up to up (ADR 0022).
//! - No input panics, and the status always agrees with the check results.
//!
//! `PROPTEST_CASES` raises every property's case count for a soak run (the committed counts
//! keep CI fast). A failure found in CI is pinned as a deterministic test at the end of this
//! file: proptest also saves its seed to `properties.proptest-regressions`, but a seed only
//! replays the same input while the test's strategies stay unchanged.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use stonefly_domain::probe::{
    CadenceIrregular, Check, CheckKind, CheckSet, CheckSeverities, EndpointState, FailureKind,
    FetchFailure, Judging, LadderOutcome, LadderRead, LadderSnapshot, LatencyHigh, Level, LiveEdge,
    ManifestInvalid, ManifestUnreachable, Observations, PlaylistStalled, ProductionRate,
    ReadOutcome, RenditionMissing, RenditionRead, RenditionSnapshot, SegmentExceedsTarget,
    SegmentMissing, SegmentSlow, Severity, SpecBreach, SpecWarning, Status, StatusChange,
    StreamEnded, TargetDurationInflated, Thresholds, TimestampsAhead, WindowShort,
};
use support::sim::{
    ClockStep, Origin, Pacing, Served, Slow, Spread, agent_reads, agent_reads_paced,
    agent_reads_served, agent_reads_through, batches,
};
use support::{key, plus, secs, snapshot, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

/// `cases` cases, or as many as `PROPTEST_CASES` asks for. Failures are saved next to this
/// file, in `properties.proptest-regressions`, named explicitly: proptest's default mirrors
/// the crate's `src` tree, which it looks for by walking up to a `lib.rs` or `main.rs`, and an
/// integration test has neither above it, so it warned on every failure before falling back
/// to this same file.
fn config(cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(cases);
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn run(reports: &[Observations]) -> (EndpointState, Vec<StatusChange>) {
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut state = EndpointState::new();
    let changes = reports
        .iter()
        .flat_map(|report| state.apply(report, &Judging::new(&checks, &thresholds)))
        .collect();
    (state, changes)
}

/// What judging reads one report each showed: every status change, each warning of the
/// production rate as it was first given, when a read first served a stale copy (a copy of the
/// playlist older than one an earlier read saw), if one did, and each read from then on whose
/// copy refreshed before the time the history bounds the arrival of its new segments by.
struct Judged {
    changes: Vec<StatusChange>,
    rate_warnings: Vec<String>,
    first_stale_copy: Option<Timestamp>,
    late_bounds: Vec<String>,
}

/// Judges `reads` one report each, so every verdict between them is seen.
fn run_each(reads: Vec<RenditionRead>) -> Judged {
    judge_each(reads.into_iter().map(|read| (read, None)))
}

/// [`run_each`] over reads whose copy's last refresh the simulation knows.
fn run_served(served: Vec<Served>) -> Judged {
    judge_each(
        served
            .into_iter()
            .map(|served| (served.read, Some(served.refreshed_at))),
    )
}

fn judge_each(reads: impl Iterator<Item = (RenditionRead, Option<Timestamp>)>) -> Judged {
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut state = EndpointState::new();
    let mut judged = Judged {
        changes: Vec::new(),
        rate_warnings: Vec::new(),
        first_stale_copy: None,
        late_bounds: Vec::new(),
    };
    for (read, refreshed_at) in reads {
        let rendition = read.rendition.clone();
        let started = read.started_at;
        let report = Observations {
            rendition_reads: vec![read],
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        };
        judged
            .changes
            .extend(state.apply(&report, &Judging::new(&checks, &thresholds)));
        if let Some(rate) = state.result(CheckKind::ProductionRate)
            && rate.verdict.level == Level::Warn
            && judged.rate_warnings.last() != Some(&rate.verdict.summary)
        {
            judged.rate_warnings.push(rate.verdict.summary.clone());
        }
        let history = state.history().rendition(&rendition);
        if judged.first_stale_copy.is_some()
            && let Some(refreshed_at) = refreshed_at
            && let Some(progress) = history.and_then(|history| history.progress().back())
            && progress.at == started
            && let Some(after) = progress.arrived_after
            && after > refreshed_at
        {
            judged.late_bounds.push(format!(
                "the read at {started} lists {} first, its copy refreshed at {refreshed_at}, \
                 bounded after {after}",
                progress.sequence
            ));
        }
        if judged.first_stale_copy.is_none() {
            judged.first_stale_copy = history
                .and_then(|history| history.stale_copy())
                .map(|copy| copy.at);
        }
    }
    judged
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
    }
}

prop_compose! {
    /// A stream as found in the field: 1 to 10 s segments (including a fractional one), up to
    /// four segments of pipeline latency, a CDN cache up to half a segment.
    fn field_stream()(
        segment in prop::sample::select(vec![1.0, 2.0, 3.84, 4.0, 6.0, 10.0]),
        latency_segments in 0.0..4.0_f64,
        cache_share in 0.0..0.5_f64,
        phase_share in 0.0..1.0_f64,
        read_time in 0.02..0.5_f64,
        batch_every in 1.0..10.0_f64,
    ) -> (Origin, f64, f64) {
        let cache_ttl = segment * cache_share;
        (origin(segment, segment * latency_segments, cache_ttl, cache_ttl * phase_share), read_time, batch_every)
    }
}

/// How an agent paces its reloads, before it is resolved against a stream.
#[derive(Debug, Clone, Copy)]
enum Cadence {
    /// RFC 8216 pacing, as the agent's plan prescribes.
    Rfc,
    /// RFC pacing with each interval off by up to 10%.
    Jittered(u64),
    /// A fixed interval of this many target durations.
    Targets(f64),
    /// A fixed interval of this many cache TTLs: near 0.5, 1 or 2 is where the cache's
    /// sawtooth aliases into the slowest ramps.
    Ttls(f64),
}

impl Cadence {
    /// The pacing for `origin`. A fixed interval outside a quarter to two target durations is
    /// not one an agent would use, so it falls back to RFC pacing.
    fn pacing(self, origin: &Origin) -> Pacing {
        let target = origin.target();
        let fixed = |interval: f64| {
            if (target / 4.0..=target * 2.0).contains(&interval) {
                Pacing::Every(interval)
            } else {
                Pacing::Rfc
            }
        };
        match self {
            Self::Rfc => Pacing::Rfc,
            Self::Jittered(seed) => Pacing::Jittered { spread: 0.1, seed },
            Self::Targets(multiple) => fixed(target * multiple),
            Self::Ttls(multiple) => fixed(origin.cache_ttl * multiple),
        }
    }
}

/// The longest time from the start of one read to the start of the next under `pacing`.
fn longest_reload(pacing: Pacing, origin: &Origin) -> f64 {
    match pacing {
        Pacing::Rfc => origin.target(),
        Pacing::Every(interval) => interval,
        Pacing::Jittered { spread, .. } => origin.target() * (1.0 + spread),
    }
}

fn cadence() -> impl Strategy<Value = Cadence> {
    prop_oneof![
        2 => Just(Cadence::Rfc),
        1 => any::<u64>().prop_map(Cadence::Jittered),
        1 => prop::sample::select(vec![0.5, 1.0]).prop_map(Cadence::Targets),
        4 => (prop::sample::select(vec![0.5, 1.0, 2.0]), -0.04..0.04_f64)
            .prop_map(|(multiple, off)| Cadence::Ttls(multiple * (1.0 + off))),
    ]
}

/// When an encoder that turns `rate` times real time at `start` must have taken the stream
/// down, read with `pacing`, and why the bound holds. The lag then grows by `1 - rate` each
/// second. `live_edge` calls that falling behind once two reads in a row that each list a new
/// segment show a lag, less the time since the previous read, above the floor (the lowest lag
/// of the window) by more than a segment and the margin. Against it work the floor's own
/// staleness (at most a segment plus the cache TTL), and each such read's view (up to a reload
/// interval older than the read, and a segment older than the origin). So the lag must grow by
/// two segments, the margin, the TTL and two reload intervals; and to more than three segments
/// in all, for the lag to count as behind at all. Then the next new segment must be read: a
/// slow segment, a TTL and a reload interval later. The bound is deliberately loose, taking
/// the worst staleness at every step; ADR 0012 has measured times.
fn slow_encoder_deadline(
    origin: &Origin,
    pacing: Pacing,
    rate: f64,
    start: f64,
    read_time: f64,
) -> f64 {
    let thresholds = Thresholds::default();
    let segment = origin.segment;
    let reload = longest_reload(pacing, origin) + read_time;
    let margin = thresholds.lag_growth_margin_targets * origin.target();
    let growth = 2.0 * segment + margin + origin.cache_ttl + 2.0 * reload;
    let behind = 3.0 * segment - origin.latency;
    start + growth.max(behind) / (1.0 - rate) + 2.0 * (segment / rate + origin.cache_ttl + reload)
}

/// A step of the encoder's clock, in target durations: within the growth margin either way
/// (which the live edge measures through), or anywhere up to 30 either way.
fn clock_step() -> impl Strategy<Value = f64> {
    prop_oneof![
        1 => -0.25..=0.25_f64,
        3 => -30.0..30.0_f64,
    ]
}

/// How long after a change of the stream at `at` a read first shows a segment published after
/// it: the next segment (`interval` seconds apart), a cache's age and a reload.
fn first_sight(origin: &Origin, pacing: Pacing, interval: f64, read_time: f64) -> f64 {
    interval + origin.cache_ttl + longest_reload(pacing, origin) + read_time
}

/// When an encoder that steps its clock by `by` seconds with a signalled break at `start`, and
/// turns `rate` times real time there, must have taken the stream down. The measurement starts
/// afresh at the first read that lists a segment from after the step, so the lag built before
/// that read does not count: from there, [`slow_encoder_deadline`] with the latency the new
/// timeline has. And the trend must be known again before anything fails: its minimum span
/// from that read, then the next new segment read. With short segments a fast starve outruns
/// that span, which is the "measuring" time the owner accepted after a restart.
fn starve_after_step_deadline(
    origin: &Origin,
    pacing: Pacing,
    rate: f64,
    start: f64,
    by: f64,
    read_time: f64,
) -> f64 {
    let sight = first_sight(origin, pacing, origin.segment / rate, read_time);
    let seen = start + sight;
    let stepped = Origin {
        latency: origin.latency - by,
        ..origin.clone()
    };
    let growing = slow_encoder_deadline(&stepped, pacing, rate, seen, read_time);
    let span = Thresholds::default()
        .lag_trend_min_span_for(origin.segment)
        .as_secs_f64();
    growing.max(seen + span + sight)
}

/// Which edge serves each read: in turn, or at random.
fn spread() -> impl Strategy<Value = Spread> {
    prop_oneof![
        2 => Just(Spread::Alternate),
        1 => any::<u64>().prop_map(Spread::Shuffled),
    ]
}

/// `origin` behind two CDN edges, as DNS round robin hands them out: each edge caches the
/// playlist for its own TTL (`ttls`, in segments) and refills at its own phase (`phases`, as
/// shares of its TTL), so consecutive reads can list an older newest segment than the read
/// before.
fn two_caches(origin: &Origin, ttls: (f64, f64), phases: (f64, f64)) -> [Origin; 2] {
    let cache = |segments: f64, phase: f64| {
        let cache_ttl = origin.segment * segments;
        Origin {
            cache_ttl,
            cache_phase: cache_ttl * phase,
            ..origin.clone()
        }
    };
    [cache(ttls.0, phases.0), cache(ttls.1, phases.1)]
}

/// `origin` behind one CDN edge per entry of `caches`, each with its own TTL (in segments) and
/// refill phase (as a share of its TTL): DNS round robin over more records than two, or a
/// resolver that spreads requests at random, puts a read on any of them.
fn several_caches(origin: &Origin, caches: &[(f64, f64)]) -> Vec<Origin> {
    caches
        .iter()
        .map(|&(segments, phase)| {
            let cache_ttl = origin.segment * segments;
            Origin {
                cache_ttl,
                cache_phase: cache_ttl * phase,
                ..origin.clone()
            }
        })
        .collect()
}

/// [`slow_encoder_deadline`] behind several caches, judged as behind the stalest. Once a stale
/// copy has shown the copies out of step, a read's new segment is taken to have reached its
/// copy no earlier than the oldest a copy may be ([`Thresholds::copy_age_max_for`]) before the
/// read, rather than at the previous read: that much more lag must build up in place of one
/// reload interval.
fn several_caches_deadline(
    copies: &[Origin],
    pacing: Pacing,
    rate: f64,
    start: f64,
    read_time: f64,
) -> f64 {
    let stalest = copies
        .iter()
        .max_by(|one, other| one.cache_ttl.total_cmp(&other.cache_ttl))
        .unwrap();
    let oldest_copy = Thresholds::default()
        .copy_age_max_for(secs(stalest.target()))
        .as_secs_f64();
    let reload = longest_reload(pacing, stalest) + read_time;
    let further = (oldest_copy + read_time - reload).max(0.0);
    slow_encoder_deadline(stalest, pacing, rate, start, read_time) + further / (1.0 - rate)
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn a_healthy_cached_stream_never_warns_its_production_rate(
        (mut origin, read_time, _) in field_stream(),
        cache_segments in 0.0..2.5_f64,
        phase_share in 0.0..1.0_f64,
        first_share in 0.0..1.0_f64,
        cadence in cadence(),
    ) {
        // From the very first read, whose copy may be as old as the cache's TTL, the count of
        // new segments never reads as slower or faster than real time.
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let pacing = cadence.pacing(&origin);
        let first = origin.segment * (2.0 + first_share);
        let reads = agent_reads_paced(&origin, "v.m3u8", first, 600.0, read_time, pacing);
        let warnings = run_each(reads).rate_warnings;
        prop_assert!(warnings.is_empty(), "read with {:?}: {:?}", pacing, warnings);
    }

    #[test]
    fn a_healthy_stream_behind_two_caches_never_reads_a_restart_or_goes_down(
        (origin, read_time, _) in field_stream(),
        ttls in (0.0..2.5_f64, 0.0..2.5_f64),
        phases in (0.0..1.0_f64, 0.0..1.0_f64),
        cadence in cadence(),
        spread in spread(),
    ) {
        // Every read that lists an older newest segment than the one before is a copy from
        // the staler edge: never a sequence restart, and nothing it shows takes the stream
        // down. playlist_stalled may warn, as behind one cache this old. Until a read has
        // served such a copy, nothing tells two copies from one, and the live edge bounds a
        // new segment's arrival as behind one cache; two copies whose sawtooths alias can
        // then pass for growth, as they did before stale copies were told apart (pinned as
        // `two_copies_that_never_step_back_can_alias`, measured in ADR 0012).
        let copies = two_caches(&origin, ttls, phases);
        let pacing = cadence.pacing(&copies[1]);
        let reads = agent_reads_through(&copies, "v.m3u8", origin.segment * 2.0, 900.0, read_time, pacing, spread);
        let judged = run_each(reads);
        let restarts: Vec<_> = judged.rate_warnings.iter().filter(|warning| warning.contains("went back")).collect();
        prop_assert!(restarts.is_empty(), "read with {:?} {:?}: {:?}", pacing, spread, restarts);
        if let Some(stale) = judged.first_stale_copy {
            for change in judged.changes.iter().filter(|change| change.at >= stale) {
                prop_assert!(
                    change.to != Status::Down,
                    "healthy stream behind two caches read with {:?} {:?} went down at {}, after a stale copy at {}: {}",
                    pacing,
                    spread,
                    change.at,
                    stale,
                    change.reason
                );
            }
        }
    }

    #[test]
    fn a_healthy_stream_behind_several_caches_never_goes_down_from_the_first_stale_copy(
        (origin, read_time, _) in field_stream(),
        caches in prop::collection::vec((0.0..2.5_f64, 0.0..1.0_f64), 2..=6),
        paced_by in any::<prop::sample::Index>(),
        cadence in cadence(),
        spread in spread(),
    ) {
        // Two to six edges, each caching for its own TTL within the stall tolerance, read in
        // turn or at random: the edge serving a read may have served any earlier read, not
        // the one two back. Once a stale copy has shown the copies out of step, a read that
        // lists a segment first never bounds its arrival later than the refresh of the copy
        // that served it (what the live edge's proof and the production rate rest on), and
        // nothing any copy serves takes a healthy stream down or reads as a restart.
        let copies = several_caches(&origin, &caches);
        let pacing = cadence.pacing(&copies[paced_by.index(copies.len())]);
        let served = agent_reads_served(&copies, "v.m3u8", origin.segment * 2.0, 900.0, read_time, pacing, spread);
        let judged = run_served(served);
        prop_assert!(
            judged.late_bounds.is_empty(),
            "behind {} caches read with {:?} {:?}: {:?}",
            copies.len(),
            pacing,
            spread,
            &judged.late_bounds[..judged.late_bounds.len().min(3)]
        );
        let restarts: Vec<_> = judged.rate_warnings.iter().filter(|warning| warning.contains("went back")).collect();
        prop_assert!(restarts.is_empty(), "read with {:?} {:?}: {:?}", pacing, spread, restarts);
        if let Some(stale) = judged.first_stale_copy {
            for change in judged.changes.iter().filter(|change| change.at >= stale) {
                prop_assert!(
                    change.to != Status::Down,
                    "healthy stream behind {} caches read with {:?} {:?} went down at {}, after a stale copy at {}: {}",
                    copies.len(),
                    pacing,
                    spread,
                    change.at,
                    stale,
                    change.reason
                );
            }
        }
    }

    #[test]
    fn a_slow_encoder_behind_several_caches_takes_the_stream_down_within_the_bound(
        (mut origin, read_time, _) in field_stream(),
        caches in prop::collection::vec((0.0..2.5_f64, 0.0..1.0_f64), 2..=6),
        paced_by in any::<prop::sample::Index>(),
        rate in 0.85..0.97_f64,
        cadence in cadence(),
        spread in spread(),
    ) {
        // Two to six edges in turn or at random: the arrival bound that holds for any of them
        // still catches a starve, within the looser bound it costs.
        let start = 300.0;
        origin.slow.push(Slow { from: start, until: f64::INFINITY, rate });
        let copies = several_caches(&origin, &caches);
        let pacing = cadence.pacing(&copies[paced_by.index(copies.len())]);
        let deadline = several_caches_deadline(&copies, pacing, rate, start, read_time);
        let reads = agent_reads_through(&copies, "v.m3u8", origin.segment * 2.0, deadline + 1.0, read_time, pacing, spread);
        let judged = run_each(reads);

        // Down while still healthy only before any read served a stale copy.
        let started = plus(epoch(), start);
        let early: Vec<_> = judged
            .changes
            .iter()
            .filter(|change| change.at < started && change.to == Status::Down)
            .filter(|change| judged.first_stale_copy.is_some_and(|stale| change.at >= stale))
            .collect();
        prop_assert!(early.is_empty(), "down while still healthy: {early:?}");
        let down = judged
            .changes
            .iter()
            .find(|change| change.at >= started && change.to == Status::Down);
        prop_assert!(
            down.is_some_and(|down| down.at <= plus(epoch(), deadline)),
            "{rate:.3}x behind {} caches read with {pacing:?} {spread:?} not down {:.0} s after it turned slow: {:?}",
            copies.len(),
            deadline - start,
            judged.changes.last()
        );
        let reason = &down.unwrap().reason;
        prop_assert!(reason.contains("live_edge") && reason.contains("falling behind"), "{reason}");
    }

    #[test]
    fn a_slow_encoder_behind_two_caches_takes_the_stream_down_within_the_bound(
        (mut origin, read_time, _) in field_stream(),
        ttls in (0.0..2.5_f64, 0.0..2.5_f64),
        phases in (0.0..1.0_f64, 0.0..1.0_f64),
        rate in 0.85..0.97_f64,
        cadence in cadence(),
        spread in spread(),
    ) {
        let start = 300.0;
        origin.slow.push(Slow { from: start, until: f64::INFINITY, rate });
        let copies = two_caches(&origin, ttls, phases);
        let pacing = cadence.pacing(&copies[1]);
        let deadline = several_caches_deadline(&copies, pacing, rate, start, read_time);
        let reads = agent_reads_through(&copies, "v.m3u8", origin.segment * 2.0, deadline + 1.0, read_time, pacing, spread);
        let judged = run_each(reads);

        // Down while still healthy only before any read served a stale copy, as in the
        // property above.
        let started = plus(epoch(), start);
        let early: Vec<_> = judged
            .changes
            .iter()
            .filter(|change| change.at < started && change.to == Status::Down)
            .filter(|change| judged.first_stale_copy.is_some_and(|stale| change.at >= stale))
            .collect();
        prop_assert!(early.is_empty(), "down while still healthy: {early:?}");
        let down = judged
            .changes
            .iter()
            .find(|change| change.at >= started && change.to == Status::Down);
        prop_assert!(
            down.is_some_and(|down| down.at <= plus(epoch(), deadline)),
            "{rate:.3}x behind two caches read with {pacing:?} {spread:?} not down {:.0} s after it turned slow: {:?}",
            deadline - start,
            judged.changes.last()
        );
        let reason = &down.unwrap().reason;
        prop_assert!(reason.contains("live_edge") && reason.contains("falling behind"), "{reason}");
    }
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn a_healthy_stream_stays_up((origin, read_time, batch_every) in field_stream()) {
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, 900.0, read_time);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (state, changes) = run(&reports);
        for change in &changes {
            prop_assert!(
                change.to == Status::Up,
                "healthy stream went {} at {}: {}",
                change.to,
                change.at,
                change.reason
            );
        }
        prop_assert_eq!(state.status(), Status::Up);
    }

    #[test]
    fn a_long_cdn_cache_never_takes_a_healthy_stream_down(
        (mut origin, read_time, batch_every) in field_stream(),
        cache_segments in 0.5..2.5_f64,
        phase_share in 0.0..1.0_f64,
        cadence in cadence(),
    ) {
        // A cache this old can legitimately hide new segments for more than 2.5 target
        // durations, so playlist_stalled may warn. Nothing may fail: the stream is healthy.
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let pacing = cadence.pacing(&origin);
        let reads = agent_reads_paced(&origin, "v.m3u8", origin.segment * 2.0, 900.0, read_time, pacing);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (_, changes) = run(&reports);
        for change in &changes {
            prop_assert!(
                change.to != Status::Down,
                "cached healthy stream read with {:?} went down at {}: {}",
                pacing,
                change.at,
                change.reason
            );
        }
    }

    #[test]
    fn a_slow_encoder_takes_the_stream_down_within_the_bound(
        (mut origin, read_time, batch_every) in field_stream(),
        cache_segments in 0.0..2.5_f64,
        phase_share in 0.0..1.0_f64,
        rate in 0.85..0.97_f64,
        cadence in cadence(),
    ) {
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let start = 300.0;
        origin.slow.push(Slow { from: start, until: f64::INFINITY, rate });
        let pacing = cadence.pacing(&origin);
        let deadline = slow_encoder_deadline(&origin, pacing, rate, start, read_time);
        let reads = agent_reads_paced(&origin, "v.m3u8", origin.segment * 2.0, deadline + 1.0, read_time, pacing);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (_, changes) = run(&reports);

        let started = plus(epoch(), start);
        let early: Vec<_> = changes
            .iter()
            .filter(|change| change.at < started && change.to == Status::Down)
            .collect();
        prop_assert!(early.is_empty(), "down while still healthy: {early:?}");
        let down = changes.iter().find(|change| change.to == Status::Down);
        prop_assert!(
            down.is_some_and(|down| down.at <= plus(epoch(), deadline)),
            "{rate:.3}x read with {pacing:?} not down {:.0} s after it turned slow: {:?}",
            deadline - start,
            changes.last()
        );
        let reason = &down.unwrap().reason;
        prop_assert!(reason.contains("live_edge") && reason.contains("falling behind"), "{reason}");
    }

    #[test]
    fn a_signalled_clock_step_never_takes_a_healthy_stream_down(
        (mut origin, read_time, batch_every) in field_stream(),
        cache_segments in 0.0..2.5_f64,
        phase_share in 0.0..1.0_f64,
        cadence in cadence(),
        step_targets in clock_step(),
    ) {
        // A step back beyond the margin, unsignalled, would read as falling behind for up to
        // the growth window (ADR 0012). Signalled, the live edge is measured afresh; within
        // the margin, it is measured through and the margin absorbs the jump.
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let by = step_targets * origin.target();
        origin.steps.push(ClockStep { at: 300.0, by, signalled: true });
        let pacing = cadence.pacing(&origin);
        let reads = agent_reads_paced(&origin, "v.m3u8", origin.segment * 2.0, 900.0, read_time, pacing);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (_, changes) = run(&reports);
        for change in &changes {
            prop_assert!(
                change.to != Status::Down,
                "healthy stream whose clock stepped {by:.1} s read with {:?} went down at {}: {}",
                pacing,
                change.at,
                change.reason
            );
        }
    }

    #[test]
    fn a_starve_after_a_signalled_clock_step_is_still_caught(
        (mut origin, read_time, batch_every) in field_stream(),
        cache_segments in 0.0..2.5_f64,
        phase_share in 0.0..1.0_f64,
        rate in 0.85..0.97_f64,
        cadence in cadence(),
        step_targets in -30.0..2.0_f64,
    ) {
        // A failover to a pipeline whose clock differs, which then starves.
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let start = 300.0;
        let by = step_targets * origin.target();
        origin.steps.push(ClockStep { at: start, by, signalled: true });
        origin.slow.push(Slow { from: start, until: f64::INFINITY, rate });
        let pacing = cadence.pacing(&origin);
        let deadline = starve_after_step_deadline(&origin, pacing, rate, start, by, read_time);
        let reads = agent_reads_paced(&origin, "v.m3u8", origin.segment * 2.0, deadline + 1.0, read_time, pacing);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (_, changes) = run(&reports);

        let started = plus(epoch(), start);
        let early: Vec<_> = changes
            .iter()
            .filter(|change| change.at < started && change.to == Status::Down)
            .collect();
        prop_assert!(early.is_empty(), "down while still healthy: {early:?}");
        let down = changes.iter().find(|change| change.to == Status::Down);
        prop_assert!(
            down.is_some_and(|down| down.at <= plus(epoch(), deadline)),
            "{rate:.3}x after a {by:.1} s step read with {pacing:?} not down {:.0} s after it turned slow: {:?}",
            deadline - start,
            changes.last()
        );
        let reason = &down.unwrap().reason;
        prop_assert!(reason.contains("live_edge") && reason.contains("falling behind"), "{reason}");
    }

    #[test]
    fn a_stalled_encoder_takes_the_stream_down_and_back_up(
        (mut origin, read_time, batch_every) in field_stream(),
        stall_targets in 7.0..12.0_f64,
    ) {
        // The stall must outlast what hides it: the first sighting of the last segment can trail
        // its publication by a cache age and a reload, so the stall is that much longer than the
        // span the failing threshold needs.
        let target = origin.target();
        let stall_start = 300.0;
        let stall_end = stall_start + stall_targets * target + origin.cache_ttl;
        origin.stalls.push((stall_start, stall_end));
        let until = stall_end + 240.0;
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, until, read_time);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (state, changes) = run(&reports);

        let started = plus(epoch(), stall_start);
        let before: Vec<_> = changes.iter().filter(|change| change.at < started).collect();
        prop_assert!(before.iter().all(|change| change.to == Status::Up), "{before:?}");

        // The last segment before the stall is first seen within a cache age and a target
        // duration; four target durations later (plus a half-target retry and the batch) the
        // stall is past the failing threshold.
        let deadline = plus(
            epoch(),
            stall_start + origin.cache_ttl + target * 5.5 + read_time + batch_every + 1.0,
        );
        let down = changes.iter().find(|change| change.to == Status::Down);
        prop_assert!(down.is_some(), "never went down: {changes:?}");
        let down = down.unwrap();
        prop_assert!(down.at <= deadline, "down at {} after deadline {}: {}", down.at, deadline, down.reason);
        prop_assert!(down.reason.contains("playlist_stalled") || down.reason.contains("live_edge"), "{}", down.reason);
        prop_assert_eq!(state.status(), Status::Up, "did not recover: {:?}", changes.last());
    }

    #[test]
    fn batching_never_changes_the_transitions_or_the_verdict(
        (mut origin, read_time, _) in field_stream(),
        small in 0.5..3.0_f64,
        large in 10.0..60.0_f64,
        stalled in any::<bool>(),
        slowed in any::<bool>(),
        stepped in any::<bool>(),
        second_cache in prop::option::of(0.5..2.5_f64),
    ) {
        if stalled {
            origin.stalls.push((200.0, 200.0 + origin.target() * 6.0));
        }
        if stepped {
            // A signalled step back, which starts the live edge's measurement afresh.
            origin.steps.push(ClockStep { at: 150.0, by: -10.0 * origin.target(), signalled: true });
        }
        if slowed {
            // Fast enough to fall behind within the run, so the failing path is covered too.
            origin.slow.push(Slow { from: 100.0, until: 400.0, rate: 0.6 });
        }
        let reads = match second_cache {
            // Behind a second edge, whose copies step back, read in turn with the first.
            Some(segments) => {
                let staler = Origin {
                    cache_ttl: origin.segment * segments,
                    cache_phase: origin.segment * segments * 0.37,
                    ..origin.clone()
                };
                let copies = [origin.clone(), staler];
                agent_reads_through(&copies, "v.m3u8", origin.segment * 2.0, 400.0, read_time, Pacing::Rfc, Spread::Alternate)
            }
            None => agent_reads(&origin, "v.m3u8", origin.segment * 2.0, 400.0, read_time),
        };
        let (fine, fine_changes) = run(&batches(epoch(), reads.clone(), small, SignedDuration::ZERO));
        let (coarse, coarse_changes) = run(&batches(epoch(), reads, large, SignedDuration::ZERO));
        prop_assert_eq!(fine_changes, coarse_changes);
        prop_assert_eq!(fine.status(), coarse.status());
        let results = |state: &EndpointState| -> Vec<_> { state.results().cloned().collect() };
        prop_assert_eq!(results(&fine), results(&coarse));
    }

    #[test]
    fn no_input_panics_and_status_agrees_with_the_results(
        reports in prop::collection::vec(arbitrary_report(), 1..12),
        silence in 0.0..120.0_f64,
        severities in severities(),
    ) {
        let checks = CheckSet::transport();
        let thresholds = Thresholds::default();
        let mut state = EndpointState::new();
        for report in &reports {
            state.apply(report, &Judging { checks: &checks, thresholds: &thresholds, severities: &severities });
            // The worst status any result causes through its severity: an advisory causes none.
            let caused: Vec<Status> = state.results().filter_map(|result| result.causes()).collect();
            let expected = [Status::Down, Status::Degraded].into_iter().find(|status| caused.contains(status));
            if let Some(expected) = expected {
                prop_assert_eq!(state.status(), expected);
            } else {
                prop_assert!(matches!(state.status(), Status::Up | Status::Unknown));
            }
            for result in state.results() {
                prop_assert_eq!(result.severity, severities.of(result.kind));
            }
        }
        let last = state.last_observation_at().unwrap_or_else(epoch);
        if let Some(change) = state.expire(last, plus(last, silence), &thresholds) {
            prop_assert_eq!(change.to, Status::Unknown);
        }
    }

    #[test]
    fn an_advisory_never_changes_the_status_the_reason_or_a_transition(
        reports in prop::collection::vec(arbitrary_report(), 1..12),
        severities in severities(),
    ) {
        // The same reports judged with every check, and with the checks the severities make
        // advisories left out: the change sequence, the status and the reason are the same
        // after every report, whatever kinds are advisories.
        prop_assert_eq!(judged_both_ways(&reports, &severities), None);
    }

    #[test]
    fn an_advisory_never_changes_a_simulated_streams_transitions(
        (mut origin, read_time, batch_every) in field_stream(),
        stalled in any::<bool>(),
        slowed in any::<bool>(),
        stepped in any::<bool>(),
        cadence in cadence(),
        severities in prop_oneof![1 => Just(CheckSeverities::default()), 3 => severities()],
    ) {
        // Streams that go down and recover, fall behind and step their clocks, so every
        // check reaches its warning and failing levels at some point.
        if stalled {
            origin.stalls.push((200.0, 200.0 + origin.target() * 6.0));
        }
        if stepped {
            origin.steps.push(ClockStep { at: 150.0, by: -10.0 * origin.target(), signalled: false });
        }
        if slowed {
            origin.slow.push(Slow { from: 100.0, until: 400.0, rate: 0.6 });
        }
        let pacing = cadence.pacing(&origin);
        let reads = agent_reads_paced(&origin, "v.m3u8", origin.segment * 2.0, 500.0, read_time, pacing);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        prop_assert_eq!(judged_both_ways(&reports, &severities), None);
    }

    #[test]
    fn a_stream_whose_every_read_fails_is_never_up(
        healthy in 0_u32..4,
        failing in 1_u32..10,
        renditions in 1_usize..4,
        through_ladder in any::<bool>(),
        interval in 0.5..9.0_f64,
        kinds in prop::collection::vec(failure_kind(), 1..5),
        severities in severities_demoting_availability(),
    ) {
        // Good reads first (none at all included), then every read failing: every rendition's
        // and, through a ladder, the multivariant playlist's too. Once every playlist has
        // failed as many reads in a row as the availability checks warn at, the stream is
        // never up, whatever the severities: unknown, or down or degraded by a check they did
        // not demote. With no good read at all it was never up.
        let checks = CheckSet::transport();
        let thresholds = Thresholds::default();
        let judging = Judging { checks: &checks, thresholds: &thresholds, severities: &severities };
        let names: Vec<String> = (0..renditions).map(|n| format!("r{n}.m3u8")).collect();
        let mut state = EndpointState::new();
        let mut kind = kinds.iter().cycle();
        for step in 0..healthy {
            let at = plus(epoch(), 6.0 * f64::from(step));
            state.apply(&step_report(through_ladder, &names, at, Ok(10 + u64::from(step))), &judging);
        }
        let from = 6.0 * f64::from(healthy);
        for step in 1..=failing {
            let at = plus(epoch(), from + interval * f64::from(step - 1));
            let failure = *kind.next().unwrap();
            state.apply(&step_report(through_ladder, &names, at, Err(failure)), &judging);
            if healthy == 0 || step >= thresholds.unreachable_warn_after {
                prop_assert_ne!(
                    state.status(),
                    Status::Up,
                    "{} failed reads in a row after {} good ones: {}",
                    step,
                    healthy,
                    state.reason()
                );
            }
        }
    }
}

/// How a read can fail.
fn failure_kind() -> impl Strategy<Value = FailureKind> {
    prop::sample::select(vec![
        FailureKind::HttpStatus(404),
        FailureKind::HttpStatus(503),
        FailureKind::Timeout,
        FailureKind::Invalid,
        FailureKind::Network,
    ])
}

/// [`severities`], with both availability checks demoted to advisories half the time: only
/// then can the results of a stream whose every read fails add up to up, which the derive step
/// must refuse.
fn severities_demoting_availability() -> impl Strategy<Value = CheckSeverities> {
    (severities(), any::<bool>()).prop_map(|(severities, demote)| {
        if !demote {
            return severities;
        }
        let mut overrides = severities.overrides().clone();
        overrides.insert(CheckKind::ManifestUnreachable, Severity::Advisory);
        overrides.insert(CheckKind::ManifestInvalid, Severity::Advisory);
        CheckSeverities::new(overrides)
    })
}

/// One reload of every playlist at `at`: through a ladder, its read first (listing `names`
/// when it reads), then each rendition's in turn. Every read lists `Ok(sequence)` as its newest
/// segment, or every read fails as `Err(kind)`.
fn step_report(
    through_ladder: bool,
    names: &[String],
    at: Timestamp,
    read: Result<u64, FailureKind>,
) -> Observations {
    let failure = |kind: FailureKind| FetchFailure::new(kind, "synthetic");
    let ladder_reads = through_ladder
        .then(|| LadderRead {
            started_at: at,
            outcome: match read {
                Ok(_) => LadderOutcome::Ok(LadderSnapshot {
                    renditions: names.iter().map(|name| key(name)).collect(),
                    spec_warnings: Vec::new(),
                }),
                Err(kind) => LadderOutcome::Failed(failure(kind)),
            },
        })
        .into_iter()
        .collect();
    let rendition_reads = names
        .iter()
        .zip(1_u32..)
        .map(|(name, n)| RenditionRead {
            rendition: key(name),
            started_at: plus(at, 0.01 * f64::from(n)),
            elapsed: secs(0.1),
            outcome: match read {
                Ok(sequence) => ReadOutcome::Ok(snapshot(sequence)),
                Err(kind) => ReadOutcome::Failed(failure(kind)),
            },
        })
        .collect();
    Observations {
        ladder_reads,
        rendition_reads,
        clock_offset: Some(SignedDuration::ZERO),
        ..Observations::default()
    }
}

/// Pinned from a CI failure of `a_long_cdn_cache_never_takes_a_healthy_stream_down` (proptest
/// cc 0241826c4888c89bd25916b5ca5b4ce7e68ca839f4aabd786043f7a61e4fac76). The cache's TTL of
/// 3.83 s sits just under the 4 s reload cadence, so each read finds the cached copy 0.17 s
/// older than the read before; it also sits just under the 3.84 s segments, so the cache's
/// refreshes creep against the segments until one misses a segment and the lag jumps by one.
/// Together they made the lag a ramp from 8 s to 16 s over 88 s on a healthy stream, which the
/// least-squares trend called falling behind.
#[test]
fn a_cache_ttl_beating_against_the_reload_cadence_is_not_falling_behind() {
    let segment = 3.84;
    let cache_ttl = segment * 0.996_316_157_812_544_6;
    let origin = origin(
        segment,
        8.244_607_103_114_328,
        cache_ttl,
        cache_ttl * 0.039_552_811_310_768_63,
    );
    let reads = agent_reads(&origin, "v.m3u8", segment * 2.0, 900.0, 0.02);
    let reports = batches(epoch(), reads, 1.0, SignedDuration::ZERO);
    let (_, changes) = run(&reports);
    let down: Vec<_> = changes
        .iter()
        .filter(|change| change.to == Status::Down)
        .collect();
    assert!(
        down.is_empty(),
        "cached healthy stream went down: {down:#?}"
    );
}

/// Pinned from the first soak of `a_starve_after_a_signalled_clock_step_is_still_caught`: with
/// 1 s segments a 0.85x encoder outgrows the staleness bound in about 21 s, but after the
/// signalled step the trend needs its 30 s minimum span again before the live edge can fail.
#[test]
fn a_starve_right_after_a_signalled_step_waits_for_the_trend() {
    let mut origin = origin(1.0, 0.0, 0.169_512_906_376_297_96, 0.0);
    let (start, rate, by) = (300.0, 0.85, -18.742_516_869_034_84);
    origin.steps.push(ClockStep {
        at: start,
        by,
        signalled: true,
    });
    origin.slow.push(Slow {
        from: start,
        until: f64::INFINITY,
        rate,
    });
    let pacing = Pacing::Every(origin.cache_ttl * 2.0);
    let deadline = starve_after_step_deadline(&origin, pacing, rate, start, by, 0.02);
    let reads = agent_reads_paced(&origin, "v.m3u8", 2.0, deadline + 1.0, 0.02, pacing);
    let (_, changes) = run(&batches(epoch(), reads, 1.0, SignedDuration::ZERO));
    let down = changes
        .iter()
        .find(|change| change.to == Status::Down)
        .unwrap();
    let after = down.at.duration_since(plus(epoch(), start)).as_secs_f64();
    // Down once the trend is known again: more than its 30 s span after the step, and within
    // the deadline.
    assert!(
        after > 30.0 && down.at <= plus(epoch(), deadline),
        "{after} s: {down:?}"
    );
    assert!(down.reason.contains("falling behind"), "{}", down.reason);
}

/// Pinned from the first soak of the two-cache properties: a known limit, not a requirement.
/// Two caches (TTLs of 7.93 and 8.92 s over 3.84 s segments) read in turn every 4.32 s, about
/// half the staler TTL, never serve a copy older than the read before, so nothing shows that
/// two copies serve the reads, and a new segment is taken to have reached its copy after the
/// previous read, which came from the other copy. For 22 s each read lists one new segment
/// while the lag climbs 0.48 s a read, and the live edge calls it falling behind; the stream
/// recovers at the next read. Stonefly behaved the same before stale copies were told apart,
/// since no read here steps back. Bounding every arrival from the first read on as once copies
/// are out of step closes it, at the cost ADR 0012 measures; the `Age` header would tell the
/// copies apart.
#[test]
fn two_copies_that_never_step_back_can_alias() {
    let origin = origin(3.84, 2.955_764_376_053_357, 0.0, 0.0);
    let copies = two_caches(
        &origin,
        (2.064_688_404_562_888, 2.323_134_113_366_168),
        (0.403_112_466_211_733_7, 0.0),
    );
    let pacing = Cadence::Ttls(0.484_384_836_019_556_56).pacing(&copies[1]);
    assert_eq!(
        pacing,
        Pacing::Every(copies[1].cache_ttl * 0.484_384_836_019_556_56)
    );
    let reads = agent_reads_through(
        &copies,
        "v.m3u8",
        3.84 * 2.0,
        300.0,
        0.02,
        pacing,
        Spread::Alternate,
    );
    let Judged {
        changes,
        rate_warnings,
        first_stale_copy,
        ..
    } = run_each(reads);
    assert!(rate_warnings.is_empty(), "{rate_warnings:?}");
    let down: Vec<_> = changes
        .iter()
        .filter(|change| change.to == Status::Down)
        .map(|change| change.at.duration_since(epoch()).as_secs_f64())
        .collect();
    assert_eq!(down.len(), 1, "{changes:#?}");
    assert!((141.0..142.0).contains(&down[0]), "{down:?}");
    // The first stale copy comes 17 s after: from then on the arrival bound reaches back as
    // far as a copy may be old, and the stream stays up.
    let stale = first_stale_copy.map(|stale| stale.duration_since(epoch()).as_secs_f64());
    assert!(stale.is_some_and(|stale| stale > down[0]), "{stale:?}");
}

/// Found by the random sweep in `edge_copies_sweep.rs` with the arrival bound kept at one
/// cache's after stale copies: two edges (TTLs of 7.64 and 9.03 s over 3.84 s segments) read
/// in turn at RFC pacing serve stale copies from early on, and a new segment that reached the
/// copy serving a read before the read before it (served by the other copy) looked up to a
/// reload interval fresher than it was, which passed for growth. Bounded by the oldest a copy
/// may be once a stale copy has shown the copies out of step, the stream stays up.
#[test]
fn a_healthy_stream_behind_copies_out_of_step_stays_up() {
    let origin = Origin {
        window: 6,
        ..origin(3.84, 13.792_859_817_048_514, 0.0, 0.0)
    };
    let copies = two_caches(
        &origin,
        (1.989_263_838_573_753_8, 2.351_342_498_460_437),
        (0.428_149_732_198_079_5, 0.213_293_988_409_670_84),
    );
    let reads = agent_reads_through(
        &copies,
        "v.m3u8",
        3.84 * 2.0,
        900.0,
        0.02,
        Pacing::Rfc,
        Spread::Alternate,
    );
    let judged = run_each(reads);
    assert!(judged.first_stale_copy.is_some());
    assert!(
        judged.rate_warnings.is_empty(),
        "{:?}",
        judged.rate_warnings
    );
    let down: Vec<_> = judged
        .changes
        .iter()
        .filter(|change| change.to == Status::Down)
        .collect();
    assert!(down.is_empty(), "{down:#?}");
}

/// Pinned from `healthy_streams_behind_several_edges` in `edge_copies_sweep.rs`: four edges
/// (TTLs of 0, 1.92, 7.68 and 9.6 s over 3.84 s segments, refreshing in step) handed out at
/// random, read at RFC pacing. The read two back is not the previous read of the copy serving
/// a read once more than two copies take turns: bounded by it, a new segment from a copy last
/// read further back was taken to have reached that copy later than it had, and the live edge
/// called the healthy stream falling behind after stale copies had shown the copies out of
/// step. Bounded by the oldest a copy may be, whichever served the read, it stays up.
#[test]
fn a_healthy_stream_behind_four_copies_handed_out_at_random_stays_up() {
    for latency in [1.0, 3.5] {
        let origin = Origin {
            window: 6,
            ..origin(3.84, 3.84 * latency, 0.0, 0.0)
        };
        let copies = several_caches(&origin, &[(0.0, 0.0), (0.5, 0.0), (2.0, 0.0), (2.5, 0.0)]);
        let served = agent_reads_served(
            &copies,
            "v.m3u8",
            3.84 * 2.0,
            900.0,
            0.02,
            Pacing::Rfc,
            Spread::Shuffled(7),
        );
        let judged = run_served(served);
        let stale = judged.first_stale_copy.unwrap();
        let down: Vec<_> = judged
            .changes
            .iter()
            .filter(|change| change.to == Status::Down)
            .map(|change| (change.at, &change.reason))
            .collect();
        assert!(
            down.is_empty(),
            "latency {latency}, stale copy at {stale}: {down:#?}"
        );
        assert!(
            judged.late_bounds.is_empty(),
            "{:?}",
            &judged.late_bounds[..judged.late_bounds.len().min(3)]
        );
    }
}

/// A severity for every kind, drawn at random: overrides a probe profile might set, promoting
/// or demoting any kind.
fn severities() -> impl Strategy<Value = CheckSeverities> {
    prop::collection::vec(
        prop::sample::select(Severity::ALL.to_vec()),
        CheckKind::ALL.len(),
    )
    .prop_map(|drawn| CheckSeverities::new(CheckKind::ALL.into_iter().zip(drawn).collect()))
}

/// Every transport check, one box each, so a test can leave some out.
fn transport_checks() -> Vec<Box<dyn Check>> {
    let checks: Vec<Box<dyn Check>> = vec![
        Box::new(ManifestUnreachable),
        Box::new(ManifestInvalid),
        Box::new(StreamEnded),
        Box::new(PlaylistStalled),
        Box::new(ProductionRate),
        Box::new(LiveEdge),
        Box::new(SegmentMissing),
        Box::new(SegmentSlow),
        Box::new(RenditionMissing),
        Box::new(CadenceIrregular),
        Box::new(TimestampsAhead),
        Box::new(LatencyHigh),
        Box::new(WindowShort),
        Box::new(TargetDurationInflated),
        Box::new(SegmentExceedsTarget),
        Box::new(SpecBreach),
    ];
    // A kind missing here would make the advisory property pass for it without trying it.
    let kinds: Vec<CheckKind> = checks.iter().map(|check| check.kind()).collect();
    assert_eq!(
        kinds,
        CheckKind::ALL,
        "every transport check, in reason order"
    );
    checks
}

/// Judges `reports` twice, with every transport check and with the ones `severities` makes
/// advisories left out, and describes the first report after which the two differ in a change,
/// the status or the reason; `None` when they never do.
fn judged_both_ways(reports: &[Observations], severities: &CheckSeverities) -> Option<String> {
    let thresholds = Thresholds::default();
    let every = CheckSet::transport();
    let judged = CheckSet::new(
        transport_checks()
            .into_iter()
            .filter(|check| severities.of(check.kind()) != Severity::Advisory)
            .collect(),
    )
    .unwrap();
    let with_every = Judging {
        checks: &every,
        thresholds: &thresholds,
        severities,
    };
    let without = Judging {
        checks: &judged,
        thresholds: &thresholds,
        severities,
    };
    let (mut all, mut some) = (EndpointState::new(), EndpointState::new());
    for (n, report) in reports.iter().enumerate() {
        let changes = all.apply(report, &with_every);
        let expected = some.apply(report, &without);
        if changes != expected || all.status() != some.status() || all.reason() != some.reason() {
            return Some(format!(
                "report {n}: {changes:?} against {expected:?}; {} ({}) against {} ({})",
                all.status(),
                all.reason(),
                some.status(),
                some.reason()
            ));
        }
        if let Some(result) = all
            .advisories()
            .find(|result| result.severity != Severity::Advisory)
        {
            return Some(format!("report {n}: {} listed as an advisory", result.kind));
        }
    }
    None
}

fn arbitrary_report() -> impl Strategy<Value = Observations> {
    let read = (
        prop::sample::select(vec!["a.m3u8", "b.m3u8"]),
        0.0..600.0_f64,
        0.0..3.0_f64,
        prop::option::of(arbitrary_snapshot()),
        prop::sample::select(vec![
            FailureKind::HttpStatus(404),
            FailureKind::Timeout,
            FailureKind::Invalid,
            FailureKind::Network,
        ]),
    )
        .prop_map(
            |(rendition, offset, elapsed, snapshot, kind)| RenditionRead {
                rendition: key(rendition),
                started_at: plus(epoch(), offset),
                elapsed: secs(elapsed),
                outcome: snapshot.map_or_else(
                    || ReadOutcome::Failed(FetchFailure::new(kind, "synthetic")),
                    ReadOutcome::Ok,
                ),
            },
        );
    (
        prop::collection::vec(read, 0..8),
        prop::option::of(-3.0..3.0_f64),
    )
        .prop_map(|(rendition_reads, offset)| Observations {
            rendition_reads,
            clock_offset: offset.map(secs),
            ..Observations::default()
        })
}

fn arbitrary_snapshot() -> impl Strategy<Value = RenditionSnapshot> {
    (
        -2.0..12.0_f64,
        0_u64..40,
        0.0..12.0_f64,
        prop::option::of(-120.0..700.0_f64),
        any::<bool>(),
        prop::option::of(0.0..3.0_f64),
        prop::option::of(0.0..14.0_f64),
        prop::option::of(0_u64..20),
        prop::collection::vec(
            prop::sample::select(vec![
                None,
                Some("segment_exceeds_target"),
                Some(SpecWarning::LADDER_TRUNCATED),
                Some("duplicate_tag"),
            ]),
            0..3,
        ),
    )
        .prop_map(
            |(target, sequence, duration, start, ended, spread, longest, skipped, codes)| {
                RenditionSnapshot {
                    target_duration: secs(target),
                    newest_sequence: sequence,
                    segment_count: 5,
                    newest_segment_duration: secs(duration),
                    newest_segment_start: start.map(|start| plus(epoch(), start)),
                    mean_segment_duration: secs(duration),
                    cadence_spread: spread.map(secs),
                    ended,
                    gaps: None,
                    timeline_breaks: Vec::new(),
                    timeline_breaks_known_from: sequence.saturating_sub(4),
                    spec_warnings: codes
                        .into_iter()
                        .map(|code| SpecWarning {
                            line: Some(4),
                            message: "breach".to_owned(),
                            code: code.map(str::to_owned),
                        })
                        .collect(),
                    longest_segment_duration: longest.map(secs),
                    skipped_segments: skipped,
                }
            },
        )
}

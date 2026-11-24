use std::collections::VecDeque;

use jiff::{SignedDuration, Timestamp};

use super::{per_rendition, secs};
use crate::probe::{
    Check, CheckKind, EndpointHistory, LagReading, LagSample, RenditionHistory, RenditionSnapshot,
    Thresholds, TimelineReset, Verdict,
};

/// How far the live edge (the end of the newest segment) sits behind the wall clock, and
/// whether that distance is growing.
///
/// A steady lag is latency, not a fault: contribution, encoder and packager together give a
/// constant 20 to 30 s on healthy streams. The check fails only when the lag is above 3
/// segment durations and has risen from its floor by more than the playlist's staleness can
/// explain (the origin receives segments slower than real time); a steady lag above 6 segment
/// durations warns. Ported from the NOC console's egress rule and `live-stream-health.py`, with
/// growth measured differently (see [`Growth`] and ADR 0012).
///
/// A new timeline is measured afresh: after a sequence restart, and after a timeline break the
/// playlist signals across which its timestamps jump by more than the growth margin (an encoder
/// stepping its clock, a failover). A jump the playlist does not signal is still judged as
/// growth: nothing tells it from an encoder that fell behind at once. So the measurement also
/// starts afresh when a read cannot show whether the timestamps jump before segments it lists
/// first (see [`TimelineReset::Unseen`]): a signal there would be unseen, not absent.
///
/// The check says only what the lags show. A lag that rises because the playlist has stood
/// still past the stall warning is named as such and left to `playlist_stalled`: no new
/// segment shows whether segments flow. And a stale copy from a CDN edge is no measurement
/// at all (see [`crate::probe::StaleCopy`]): its lag is the copy's age.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveEdge;

impl Check for LiveEdge {
    fn kind(&self) -> CheckKind {
        CheckKind::LiveEdge
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            if snapshot.ended {
                return Some(Verdict::unknown("stream ended"));
            }
            let verdict = match rendition.latest_lag()? {
                LagReading::NoTimestamps => Verdict::unknown(
                    "no EXT-X-PROGRAM-DATE-TIME, so the live edge cannot be measured",
                ),
                LagReading::ClockUntrusted { offset: None } => {
                    Verdict::unknown("the agent's clock offset is not measured yet")
                }
                LagReading::ClockUntrusted {
                    offset: Some(offset),
                } => {
                    let off = secs(*offset);
                    Verdict::unknown(format!(
                        "the agent's clock is {off:.1} s off the server's, so the live edge is \
                         not judged"
                    ))
                }
                LagReading::Measured { at, lag } => judge(
                    rendition.lag_samples(),
                    *at,
                    secs(*lag),
                    snapshot,
                    rendition.timeline_reset(),
                    standing_still(rendition, snapshot, thresholds),
                    thresholds,
                ),
            };
            Some(verdict)
        })
    }
}

/// How long the newest segment has been the newest, from the read that first listed it to the
/// latest successful read, when that is past the stall warning: a lag that rises only because
/// nothing new arrives is the stall `playlist_stalled` judges, not latency, and nothing in it
/// shows whether segments flow.
fn standing_still(
    rendition: &RenditionHistory,
    snapshot: &RenditionSnapshot,
    thresholds: &Thresholds,
) -> Option<f64> {
    let still = secs(
        rendition
            .last_ok_at()?
            .duration_since(rendition.newest_first_seen_at()?),
    );
    (still > thresholds.stall_warn_factor * secs(snapshot.target_duration)).then_some(still)
}

fn judge(
    samples: &VecDeque<LagSample>,
    now: Timestamp,
    lag: f64,
    snapshot: &RenditionSnapshot,
    reset: Option<&TimelineReset>,
    still: Option<f64>,
    thresholds: &Thresholds,
) -> Verdict {
    let segment = snapshot.segment_seconds();
    let Trend {
        known,
        min,
        max,
        span,
    } = Trend::measure(samples, now, lag, segment, thresholds);
    let growth = Growth::measure(samples, now, segment, snapshot.target_duration, thresholds);
    let behind = thresholds.lag_behind_segments * segment;
    if let Some(Growth { floor, floor_ago }) = growth
        && lag > behind
        && known
    {
        Verdict::fail(format!(
            "live edge falling behind real time: {lag:.0} s now, up from {floor:.0} s \
             {floor_ago:.0} s ago, more than a cached or late-read playlist explains: the origin \
             receives segments slower than real time (encoder starved or packager backlog); \
             players will reach the live edge and stall"
        ))
    } else if lag > behind && !known {
        Verdict::unknown(format!(
            "live edge {lag:.0} s behind real time; measuring whether it is steady (latency) \
             or growing (stall){}",
            afresh_since(reset, now, segment, thresholds)
        ))
    } else if lag > thresholds.lag_steady_warn_segments * segment {
        Verdict::warn(match still {
            Some(still) => format!(
                "live edge {lag:.0} s behind real time and rising: the playlist has listed no \
                 new segment for {still:.0} s (judged by playlist_stalled)"
            ),
            None => format!(
                "live edge {lag:.0} s behind real time and steady ({min:.0} to {max:.0} s over \
                 the last {span:.0} s): unusually high latency on the contribution path, not \
                 seen growing at new segments"
            ),
        })
    } else if lag > behind {
        Verdict::ok(match still {
            Some(still) => format!(
                "live edge {lag:.0} s behind real time while the playlist has listed no new \
                 segment for {still:.0} s (judged by playlist_stalled)"
            ),
            None => format!("live edge {lag:.0} s behind real time, steady: pipeline latency"),
        })
    } else if lag < -(thresholds.lag_ahead_segments * segment) {
        let ahead = -lag;
        Verdict::warn(format!(
            "playlist timestamps run {ahead:.0} s ahead of the clock: the encoder's timeline is \
             ahead of real time, which shifts ad cue timing and DVR positions"
        ))
    } else if lag < 0.0 {
        let ahead = -lag;
        Verdict::ok(format!(
            "playlist timestamps {ahead:.0} s ahead of the clock, within one segment"
        ))
    } else {
        Verdict::ok(format!(
            "live edge {lag:.0} s behind real time, tracking it"
        ))
    }
}

/// Why the trend starts late, when a timeline reset started it afresh within the trend
/// window: an operator who sees the live edge unjudged after a clock step should read that the
/// playlist said so, or that the probe could not see whether it did.
fn afresh_since(
    reset: Option<&TimelineReset>,
    now: Timestamp,
    segment: f64,
    thresholds: &Thresholds,
) -> String {
    let Some(reset) =
        reset.filter(|reset| now.duration_since(reset.at()) <= thresholds.lag_window_for(segment))
    else {
        return String::new();
    };
    match reset {
        TimelineReset::Step(step) => {
            let jump = secs(step.jump);
            let direction = if jump < 0.0 { "back" } else { "ahead" };
            let by = jump.abs();
            format!(
                " afresh since segment {}, where the playlist signalled a timeline break and its \
                 timestamps stepped {direction} {by:.0} s",
                step.sequence
            )
        }
        TimelineReset::Unseen(unseen) => {
            let (segments, them) = if unseen.first == unseen.last {
                (format!("segment {}", unseen.first), "it")
            } else {
                (
                    format!("segments {} to {}", unseen.first, unseen.last),
                    "them",
                )
            };
            format!(
                " afresh since segment {}: the next successful read after {segments} reached \
                 the playlist could not show whether the timestamps jump before {them} (it no \
                 longer listed what came before, or a delta update skipped it), so a clock step \
                 there cannot be ruled out",
                unseen.first
            )
        }
    }
}

/// The lag over the trend window before `now`: whether enough of it was seen to call it
/// steady, and its range. Fewer earlier samples than the minimum, or a span shorter than the
/// minimum, means nothing can be said yet.
#[derive(Debug, Clone, Copy)]
struct Trend {
    known: bool,
    min: f64,
    max: f64,
    span: f64,
}

impl Trend {
    fn measure(
        samples: &VecDeque<LagSample>,
        now: Timestamp,
        lag: f64,
        segment: f64,
        thresholds: &Thresholds,
    ) -> Self {
        let mut trend = Self {
            known: false,
            min: lag,
            max: lag,
            span: 0.0,
        };
        let window = thresholds.lag_window_for(segment);
        let earlier: Vec<&LagSample> = samples
            .iter()
            .filter(|sample| sample.at < now && now.duration_since(sample.at) <= window)
            .collect();
        let Some(oldest) = earlier.first() else {
            return trend;
        };
        trend.span = secs(now.duration_since(oldest.at));
        let enough = u32::try_from(earlier.len())
            .is_ok_and(|count| count >= thresholds.lag_trend_min_samples);
        let min_span = secs(thresholds.lag_trend_min_span_for(segment));
        if !enough || trend.span < min_span {
            return trend;
        }
        trend.known = true;
        for sample in earlier {
            let value = secs(sample.lag);
            trend.min = trend.min.min(value);
            trend.max = trend.max.max(value);
        }
        trend
    }
}

/// Proof that the stream itself fell behind, as opposed to the playlist being stale when it
/// was read.
///
/// A lag sample is the stream's latency plus the playlist's staleness: the age of the newest
/// segment when the agent read it. A CDN cache and the reload cadence make that staleness a
/// sawtooth whose period is the cache TTL and the segment duration beating against the reload
/// interval. Sampled at a cadence near the TTL, or near a multiple of it, the sawtooth aliases
/// into a slow ramp that rises steadily for minutes; a least-squares trend over two minutes
/// read such a ramp as falling behind (a property test found a 3.83 s TTL under a 4 s reload
/// rising 8 s in 88 s). No statistic over the lag alone can tell that ramp from a slow encoder
/// within the alias period, so this check bounds the staleness instead:
///
/// - Every lag is at least the stream's latency, so the lowest lag in the growth window, the
///   floor, is at least the latency the stream had then.
/// - A read that first lists a segment came from a copy that last refreshed within
///   `first_seen_within` before the end of the read (see
///   [`crate::probe::Progress::arrived_after`]), taking the segment as the origin's newest,
///   which is never more than one segment older than the origin's live edge. So such a read's
///   lag minus `first_seen_within` is at most the latency plus one segment duration, whatever
///   the cache TTL and the reload cadence. Behind one cache the span starts at the previous
///   read that listed the newest segment then known. Behind several CDN edges whose copies are
///   out of step any edge may serve any read, so it starts as long before the read as a copy
///   may be old (2.5 target durations, the stall tolerance): the proof then holds for any
///   number of edges in any order, at the cost of a growth noticed up to about one and a half
///   target durations of lag later.
///
/// The lag has therefore grown only when, at the two latest reads that each first listed a
/// segment, the lag minus `first_seen_within` exceeds the floor by more than a segment
/// duration plus a margin. Two in a row, so one read that took unusually long cannot page. A
/// playlist that stops advancing produces no such read, which leaves stalls to
/// `playlist_stalled`.
#[derive(Debug, Clone, Copy)]
struct Growth {
    floor: f64,
    floor_ago: f64,
}

impl Growth {
    fn measure(
        samples: &VecDeque<LagSample>,
        now: Timestamp,
        segment: f64,
        target: SignedDuration,
        thresholds: &Thresholds,
    ) -> Option<Self> {
        let window = thresholds.lag_growth_window_for(target, segment);
        let in_window = |sample: &&LagSample| now.duration_since(sample.at) <= window;
        let floor = samples
            .iter()
            .filter(in_window)
            .min_by_key(|sample| sample.lag)?;
        let mut sightings = samples.iter().filter(in_window).rev().filter_map(|sample| {
            sample
                .first_seen_within
                .map(|within| secs(sample.lag) - secs(within))
        });
        let latest = sightings.next()?;
        let before = sightings.next()?;
        let allowed = segment + thresholds.lag_growth_margin_targets * secs(target);
        let risen = latest.min(before) - secs(floor.lag);
        (risen > allowed).then(|| Self {
            floor: secs(floor.lag),
            floor_ago: secs(now.duration_since(floor.at)),
        })
    }
}

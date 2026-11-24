use std::collections::VecDeque;

use jiff::Timestamp;

use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, LagReading, LagSample, Thresholds, Verdict};

/// How far the live edge (the end of the newest segment) sits behind the wall clock, and
/// whether that distance is growing.
///
/// A steady lag is latency, not a fault: contribution, encoder and packager together give a
/// constant 20 to 30 s on healthy streams. The check fails only when the lag is above 3
/// segment durations and its trend over the last two minutes rose by more than two (the origin
/// receives segments slower than real time); a steady lag above 6 segment durations warns.
/// Ported from the NOC console's egress rule and `live-stream-health.py`, with the trend
/// measured differently (see [`Trend`] and ADR 0012).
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
                LagReading::Measured { at, lag } => {
                    let segment = snapshot.segment_seconds();
                    judge(
                        rendition.lag_samples(),
                        *at,
                        secs(*lag),
                        segment,
                        thresholds,
                    )
                }
            };
            Some(verdict)
        })
    }
}

fn judge(
    samples: &VecDeque<LagSample>,
    now: Timestamp,
    lag: f64,
    segment: f64,
    thresholds: &Thresholds,
) -> Verdict {
    let trend = Trend::measure(samples, now, lag, segment, thresholds);
    let behind = thresholds.lag_behind_segments * segment;
    let Trend {
        known,
        growing,
        first,
        min,
        max,
        span,
    } = trend;
    if lag > behind && growing {
        Verdict::fail(format!(
            "live edge falling behind real time: {lag:.0} s now, {first:.0} s {span:.0} s ago: \
             the origin receives segments slower than real time (encoder starved or packager \
             backlog); players will reach the live edge and stall"
        ))
    } else if lag > behind && !known {
        Verdict::unknown(format!(
            "live edge {lag:.0} s behind real time; measuring whether it is steady (latency) \
             or growing (stall)"
        ))
    } else if lag > thresholds.lag_steady_warn_segments * segment {
        Verdict::warn(format!(
            "live edge {lag:.0} s behind real time and steady ({min:.0} to {max:.0} s over the \
             last {span:.0} s): unusually high but constant latency on the contribution path, \
             segments flow at the right rate, not a stall"
        ))
    } else if lag > behind {
        Verdict::ok(format!(
            "live edge {lag:.0} s behind real time, steady: pipeline latency, not a stall"
        ))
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

/// The lag's trend over the window before `now`. Fewer earlier samples than the minimum, or a
/// span shorter than the minimum, means nothing can be said yet.
///
/// "Growing" fits a least-squares line to the lag over the window and asks whether it rises
/// by more than the growth threshold across the span. A stream falling behind drifts upward
/// however its samples scatter. A playlist served from a CDN cache makes the lag a sawtooth (it
/// climbs while the cached copy ages, then drops); a fit over several cycles averages it out,
/// where any comparison of the window's two ends inherits up to a whole tooth of noise.
///
/// The NOC console compares the current lag with the mean of the oldest third. A property test
/// showed the sawtooth's peaks making that rule call a healthy stream behind a cache "falling
/// behind" (ADR 0012).
#[derive(Debug, Clone, Copy)]
struct Trend {
    known: bool,
    growing: bool,
    first: f64,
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
            growing: false,
            first: lag,
            min: lag,
            max: lag,
            span: 0.0,
        };
        let window = thresholds.lag_window_for(segment);
        let in_window =
            |sample: &&LagSample| sample.at < now && now.duration_since(sample.at) <= window;
        let Some(oldest) = samples.iter().find(in_window) else {
            return trend;
        };
        // (seconds since the oldest sample, lag), the current lag last.
        let mut points: Vec<(f64, f64)> = samples
            .iter()
            .filter(in_window)
            .map(|sample| (secs(sample.at.duration_since(oldest.at)), secs(sample.lag)))
            .collect();
        trend.span = secs(now.duration_since(oldest.at));
        let enough = u32::try_from(points.len())
            .is_ok_and(|count| count >= thresholds.lag_trend_min_samples);
        let min_span = secs(thresholds.lag_trend_min_span_for(segment));
        if !enough || trend.span < min_span {
            return trend;
        }
        points.push((trend.span, lag));
        trend.known = true;
        for (_, value) in &points {
            trend.min = trend.min.min(*value);
            trend.max = trend.max.max(*value);
        }
        let slope = least_squares_slope(&points);
        trend.first = lag - slope * trend.span;
        trend.growing = slope * trend.span > thresholds.lag_growth_segments * segment;
        trend
    }
}

/// Slope of the least-squares line through `points`; 0 when they share one x.
fn least_squares_slope(points: &[(f64, f64)]) -> f64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "a live-edge window holds a few dozen samples"
    )]
    let count = points.len().max(1) as f64;
    let mean_x = points.iter().map(|(x, _)| x).sum::<f64>() / count;
    let mean_y = points.iter().map(|(_, y)| y).sum::<f64>() / count;
    let (covariance, variance) = points.iter().fold((0.0, 0.0), |(cov, var), (x, y)| {
        let dx = x - mean_x;
        (cov + dx * (y - mean_y), var + dx * dx)
    });
    if variance > 0.0 {
        covariance / variance
    } else {
        0.0
    }
}

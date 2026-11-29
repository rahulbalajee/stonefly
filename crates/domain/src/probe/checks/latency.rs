use super::live_edge::{Shape, Trend, lag_of};
use super::per_current_read;
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// The live edge is held far behind real time: the lag stays steady above
/// `lag_steady_warn_segments` segment durations.
///
/// An advisory by default: every viewer watches the same constant delay, which is unusual
/// latency on the contribution path (contribution, encoder, packager), not a fault. It shares
/// the live edge's measurement ([`super::LiveEdge`]), so it says "steady" only when the live
/// edge would: over a known trend, with no growth beyond what staleness explains. A lag that
/// grows is the live edge's to judge, and one that rises while the playlist stands still is
/// `playlist_stalled`'s: both read unknown here. Split from the console's egress rule, which
/// calls it amber.
#[derive(Debug, Clone, Copy, Default)]
pub struct LatencyHigh;

impl Check for LatencyHigh {
    fn kind(&self) -> CheckKind {
        CheckKind::LatencyHigh
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_current_read(history, thresholds, "no successful read yet", |rendition| {
            Some(match lag_of(rendition)? {
                Err(unknown) => unknown,
                Ok(lag) => judge(
                    &Shape::measure(rendition, &lag, thresholds),
                    lag.lag,
                    thresholds,
                ),
            })
        })
    }
}

fn judge(shape: &Shape, lag: f64, thresholds: &Thresholds) -> Verdict {
    let most = thresholds.lag_steady_warn_segments;
    let Trend {
        known,
        min,
        max,
        span,
    } = shape.trend;
    if let Some(still) = shape.still {
        Verdict::unknown(format!(
            "live edge {lag:.0} s behind real time and rising: the playlist has listed no new \
             segment for {still:.0} s (judged by playlist_stalled)"
        ))
    } else if lag <= most * shape.segment {
        Verdict::ok(format!(
            "live edge {lag:.0} s behind real time, within {most} segments"
        ))
    } else if !known {
        Verdict::unknown(format!(
            "live edge {lag:.0} s behind real time; measuring whether it is steady (latency) \
             or growing (stall)"
        ))
    } else if shape.growth.is_some() {
        Verdict::unknown(format!(
            "live edge {lag:.0} s behind real time and growing (judged by live_edge)"
        ))
    } else {
        Verdict::warn(format!(
            "live edge {lag:.0} s behind real time and steady ({min:.0} to {max:.0} s over the \
             last {span:.0} s): unusually high latency on the contribution path, not seen \
             growing at new segments"
        ))
    }
}

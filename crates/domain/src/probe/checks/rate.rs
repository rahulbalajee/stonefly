use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// New segments appear at the rate real time demands.
///
/// The count of new segments over the reads of the last two minutes (four target durations
/// when that is longer) is compared with elapsed time over the mean segment duration, once
/// those reads span at least two target durations: below 0.4x the expected count warns (the origin produces slower than real time),
/// above 2x warns (a burst, usually a backlog flushing). A long window makes a sustained
/// shortfall visible and dilutes a single stall, which [`super::PlaylistStalled`] reports on its
/// own. A sequence going backwards warns for the same window (encoder restart or failover).
/// From the NOC console's egress rule.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProductionRate;

impl Check for ProductionRate {
    fn kind(&self) -> CheckKind {
        CheckKind::ProductionRate
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            let latest = rendition.progress().back()?;
            if let Some(restart) = rendition.restart() {
                let ago = secs(latest.at.duration_since(restart.at));
                if ago <= secs(thresholds.lag_window) {
                    return Some(Verdict::warn(format!(
                        "segment sequence went back from {} to {} {ago:.0} s ago (encoder \
                         restart or failover)",
                        restart.from, restart.to
                    )));
                }
            }
            if snapshot.ended {
                return Some(Verdict::unknown("stream ended"));
            }
            let target = secs(snapshot.target_duration);
            if target <= 0.0 {
                return Some(Verdict::unknown(
                    "target duration is zero, so the rate cannot be judged",
                ));
            }
            let window = target * thresholds.rate_window_factor;
            let horizon = secs(thresholds.rate_horizon_for(snapshot.target_duration));
            let anchor = rendition
                .progress()
                .iter()
                .find(|point| secs(latest.at.duration_since(point.at)) <= horizon)
                .filter(|point| secs(latest.at.duration_since(point.at)) >= window);
            let Some(anchor) = anchor else {
                return Some(Verdict::unknown(format!(
                    "measuring: needs {window:.0} s of reads"
                )));
            };
            let elapsed = secs(latest.at.duration_since(anchor.at));
            let produced = latest.sequence.saturating_sub(anchor.sequence);
            if produced == 0 {
                return Some(Verdict::unknown(
                    "no new segments in the window (judged by playlist_stalled)",
                ));
            }
            let mean = secs(snapshot.mean_segment_duration);
            let segment = if mean > 0.0 { mean } else { target };
            let expected = elapsed / segment;
            #[allow(
                clippy::cast_precision_loss,
                reason = "segment counts stay far below 2^52"
            )]
            let count = produced as f64;
            let verdict = if count < thresholds.rate_low_factor * expected {
                Verdict::warn(format!(
                    "{produced} new segments in {elapsed:.0} s, expected about {expected:.1}: \
                     the origin produces slower than real time"
                ))
            } else if count > thresholds.rate_high_factor * expected {
                Verdict::warn(format!(
                    "{produced} new segments in {elapsed:.0} s, expected about {expected:.1}: \
                     a burst faster than real time, usually a backlog flushing"
                ))
            } else {
                Verdict::ok(format!(
                    "{produced} new segments in {elapsed:.0} s at {segment:.1} s segments \
                     (expected about {expected:.1})"
                ))
            };
            Some(verdict)
        })
    }
}

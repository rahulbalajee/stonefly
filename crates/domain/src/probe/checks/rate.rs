use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, Progress, Thresholds, Verdict};

/// New segments appear at the rate real time demands.
///
/// The new segments between the reads that first listed them, over the last two minutes (four
/// target durations when that is longer), are compared with the time over the mean segment
/// duration, once those reads span at least two target durations: below 0.4x the expected
/// count warns (the origin produces slower than real time), above 2x warns (a burst, usually a
/// backlog flushing). A long window makes a sustained shortfall visible and dilutes a single
/// stall, which [`super::PlaylistStalled`] reports on its own. A sequence going backwards
/// warns for the same window (encoder restart or failover); a stale copy from a CDN edge does
/// not (see [`crate::probe::StaleCopy`]). From the NOC console's egress rule.
///
/// When the reads happened to look is not when the segments arrived. Behind a CDN cache a
/// read sees the copy of its last refill, up to a TTL old, so counting from one read to
/// another made a healthy stream behind a 1.5 target-duration cache look slower than real
/// time in its first 10 s. A segment a read lists first was the origin's newest when the copy
/// read last refreshed, after an earlier read that did not list it (behind copies out of step,
/// after the oldest a copy may be before this read), and the copy held it by the end of the
/// read (see [`Progress`]); the first read's copy may be any age. So the count is slow only if
/// it is short of the band over the shortest time those bounds allow between the two segments,
/// which the first read cannot bound. The latest segment may have been completed up to a
/// segment before that refresh: one segment short of the count, which the 0.4x band absorbs
/// over the two target durations a count needs.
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
            let now = rendition.last_ok_at()?;
            if let Some(restart) = rendition.restart() {
                let ago = secs(now.duration_since(restart.at));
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
            let window = target * thresholds.rate_window_factor;
            let horizon = secs(thresholds.rate_horizon_for(snapshot.target_duration));
            if secs(now.duration_since(latest.at)) > horizon {
                return Some(Verdict::unknown(
                    "no new segments in the window (judged by playlist_stalled)",
                ));
            }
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
            let mean = secs(snapshot.mean_segment_duration);
            let segment = if mean > 0.0 { mean } else { target };
            let (count, elapsed, expected) = describe(anchor, latest, segment);
            #[allow(
                clippy::cast_precision_loss,
                reason = "segment counts stay far below 2^52"
            )]
            let produced = count as f64;

            // Slower than real time even if the anchor's segment arrived as late, and the
            // latest one as early, as the reads allow.
            let shortest = latest
                .arrived_after
                .map(|after| secs(after.duration_since(anchor.arrived_by)));
            if let Some(shortest) = shortest
                && shortest >= window
                && produced < thresholds.rate_low_factor * shortest / segment
            {
                return Some(Verdict::warn(format!(
                    "{count} new segments in {elapsed:.0} s, expected about {expected:.1}: \
                     the origin produces slower than real time"
                )));
            }
            // A burst is judged on the reads' own span: a copy's age moves both ends of it,
            // and within the stall tolerance it cannot halve the span a count is due over.
            if produced > thresholds.rate_high_factor * expected {
                return Some(Verdict::warn(format!(
                    "{count} new segments in {elapsed:.0} s, expected about {expected:.1}: a \
                     burst faster than real time, usually a backlog flushing"
                )));
            }
            Some(Verdict::ok(format!(
                "{count} new segments in {elapsed:.0} s at {segment:.1} s segments (expected \
                 about {expected:.1})"
            )))
        })
    }
}

/// The count, the time between the reads that first listed the two segments, and the count
/// that time is worth at `segment` seconds a segment, as the verdicts state them.
fn describe(from: &Progress, latest: &Progress, segment: f64) -> (u64, f64, f64) {
    let elapsed = secs(latest.at.duration_since(from.at));
    (
        latest.sequence.saturating_sub(from.sequence),
        elapsed,
        elapsed / segment,
    )
}

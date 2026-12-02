use super::{per_current_read, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// A live playlist lists less than `window_min_targets` target durations of segments: RFC 8216
/// section 6.2.2 requires at least three.
///
/// The duration listed is the mean segment duration times the segments, those a delta update
/// skipped (`EXT-X-SKIP`) included, since a delta update lists only part of its window. An
/// advisory by default: a player starting three target durations from the end starts at the
/// oldest segment, with no room before the live edge to absorb a late one. Unknown when the
/// agent does not report skipped segments: whether the read was a delta update is then
/// unknown, and so is the window. A playlist that has ended may be of any length.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowShort;

impl Check for WindowShort {
    fn kind(&self) -> CheckKind {
        CheckKind::WindowShort
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_current_read(history, thresholds, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            if snapshot.ended {
                return Some(Verdict::ok(
                    "the playlist has ended: the window applies to live playlists",
                ));
            }
            let Some(skipped) = snapshot.skipped_segments else {
                return Some(Verdict::unknown(
                    "the agent does not report delta updates, so the window is not measured",
                ));
            };
            let listed_count = snapshot.segment_count;
            let skipped_count = f64::from(u32::try_from(skipped).unwrap_or(u32::MAX));
            let listed = snapshot.segment_seconds() * (f64::from(listed_count) + skipped_count);
            let targets = thresholds.window_min_targets;
            let least = targets * secs(snapshot.target_duration);
            let segments = if skipped == 0 {
                format!("{listed_count} segments")
            } else {
                format!("{listed_count} segments listed, {skipped} skipped")
            };
            Some(if listed < least {
                Verdict::warn(format!(
                    "the playlist lists {listed:.0} s ({segments}), under {targets} target \
                     durations ({least:.0} s): a player starting that far from the end starts \
                     at its oldest segment, with no room for a late one"
                ))
            } else {
                Verdict::ok(format!(
                    "the playlist lists {listed:.0} s ({segments}), at least {targets} target \
                     durations"
                ))
            })
        })
    }
}

/// The declared target duration is far above the longest segment listed: at least
/// `target_inflation_factor` times it and at least `target_inflation_min` more.
///
/// An advisory by default: players and the probe time reloads and stall tolerance by the
/// target duration, so an inflated one hides a stall for longer, and three target durations
/// from the end sit further behind the live edge. Unknown when the agent does not report the
/// longest segment.
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetDurationInflated;

impl Check for TargetDurationInflated {
    fn kind(&self) -> CheckKind {
        CheckKind::TargetDurationInflated
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_current_read(history, thresholds, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            let Some(longest) = snapshot.longest_segment_duration else {
                return Some(Verdict::unknown(
                    "the agent does not report the longest segment",
                ));
            };
            let (target, longest) = (secs(snapshot.target_duration), secs(longest));
            if longest <= 0.0 {
                return Some(Verdict::unknown("no segment with a duration listed"));
            }
            let ratio = target / longest;
            Some(
                if target >= thresholds.target_inflation_factor * longest
                    && target - longest >= secs(thresholds.target_inflation_min)
                {
                    Verdict::warn(format!(
                        "target duration {target:.0} s is {ratio:.1} times the longest segment \
                         listed ({longest:.1} s): reloads and stall tolerance are timed by it, \
                         so a stall shows later than the segments would allow"
                    ))
                } else {
                    Verdict::ok(format!(
                        "target duration {target:.0} s for segments up to {longest:.1} s"
                    ))
                },
            )
        })
    }
}

use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// The newest segment has not changed for too long.
///
/// Judged only between successful reads: from the read that first listed the newest segment
/// to the latest successful read. Time with no read at all is unknown, never stalled. Warns
/// past 2.5 and fails past 4 target durations by default: a playlist behind a CDN cache can
/// legitimately show no new segment for about two (the playback monitor page's rule).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaylistStalled;

impl Check for PlaylistStalled {
    fn kind(&self) -> CheckKind {
        CheckKind::PlaylistStalled
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            if snapshot.ended {
                return Some(Verdict::unknown("stream ended"));
            }
            let still = secs(
                rendition
                    .last_ok_at()?
                    .duration_since(rendition.newest_first_seen_at()?),
            );
            let target = secs(snapshot.target_duration);
            if target <= 0.0 {
                return Some(Verdict::unknown(
                    "target duration is zero, so stalls cannot be judged",
                ));
            }
            let factor = still / target;
            let sequence = snapshot.newest_sequence;
            let verdict = if factor > thresholds.stall_fail_factor {
                Verdict::fail(format!(
                    "no new segment for {still:.0} s ({factor:.1} x the {target:.0} s target \
                     duration), stuck at segment {sequence}"
                ))
            } else if factor > thresholds.stall_warn_factor {
                Verdict::warn(format!(
                    "playlist not advancing for {still:.0} s ({factor:.1} x the {target:.0} s \
                     target duration) at segment {sequence}"
                ))
            } else if rendition.has_advanced() {
                Verdict::ok(format!("advancing, newest segment {sequence}"))
            } else if still > 0.0 {
                Verdict::ok(format!("no new segment yet in {still:.0} s of reads"))
            } else {
                Verdict::unknown("one read so far")
            };
            Some(verdict)
        })
    }
}

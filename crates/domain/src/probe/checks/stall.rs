use jiff::SignedDuration;

use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, RenditionSnapshot, Thresholds, Verdict};

/// The newest segment has not changed for too long.
///
/// Judged only between successful reads: from the read that first listed the newest segment
/// to the latest successful read. Time with no read at all is unknown, never stalled. Counted
/// in stall units ([`Thresholds::stall_unit_for`]: the longest segment listed, held between
/// half the target duration and the target duration): warns past 2.5 and fails past 4 by
/// default, a playlist behind a CDN cache legitimately showing no new segment for about two
/// segments (the playback monitor page's rule, in target durations there). The warning never
/// comes before 1.5 target durations, which RFC 8216 section 6.2.1 lets a server take between
/// playlist versions.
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
            let still = rendition
                .last_ok_at()?
                .duration_since(rendition.newest_first_seen_at()?);
            let seconds = secs(still);
            let unit = thresholds.stall_unit_for(snapshot);
            let factor = seconds / secs(unit);
            let of = unit_named(unit, snapshot);
            let sequence = snapshot.newest_sequence;
            let verdict = if still > thresholds.stall_fail_after(snapshot) {
                Verdict::fail(format!(
                    "no new segment for {seconds:.0} s ({factor:.1} x {of}), stuck at segment \
                     {sequence}"
                ))
            } else if still > thresholds.stall_warn_after(snapshot) {
                Verdict::warn(format!(
                    "playlist not advancing for {seconds:.0} s ({factor:.1} x {of}) at segment \
                     {sequence}"
                ))
            } else if rendition.has_advanced() {
                Verdict::ok(format!("advancing, newest segment {sequence}"))
            } else if seconds > 0.0 {
                Verdict::ok(format!("no new segment yet in {seconds:.0} s of reads"))
            } else {
                Verdict::unknown("one read so far")
            };
            Some(verdict)
        })
    }
}

/// What the stall unit of `snapshot` is, for a summary: the target duration, the longest
/// segment under it, or half of it.
fn unit_named(unit: SignedDuration, snapshot: &RenditionSnapshot) -> String {
    let target = secs(snapshot.target_duration);
    let seconds = secs(unit);
    match snapshot.longest_segment_duration {
        Some(longest) if unit < snapshot.target_duration && longest == unit => format!(
            "{seconds:.0} s, the longest segment listed under the {target:.0} s target duration"
        ),
        Some(longest) if unit < snapshot.target_duration => {
            let longest = secs(longest);
            format!(
                "{seconds:.0} s, half the {target:.0} s target duration, as segments of up to \
                 {longest:.1} s may be published together"
            )
        }
        Some(_) | None => format!("the {target:.0} s target duration"),
    }
}

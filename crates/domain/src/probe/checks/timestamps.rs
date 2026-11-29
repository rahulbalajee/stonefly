use super::live_edge::{Lag, lag_of};
use super::per_current_read;
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// The playlist's timestamps run ahead of the clock: its newest segment ends more than
/// `lag_ahead_segments` segment durations in the future (`EXT-X-PROGRAM-DATE-TIME` against the
/// agent's trusted clock).
///
/// An advisory by default. Players time by media timestamps, so playback is unaffected, while
/// anything keyed to wall-clock time is shifted by the offset: DVR and seek-by-time positions,
/// clips cut by time, ad timing, and latency figures, ours included. A customer who relies on
/// wall-clock time can promote it. Split from the console's egress rule, which calls it amber.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimestampsAhead;

impl Check for TimestampsAhead {
    fn kind(&self) -> CheckKind {
        CheckKind::TimestampsAhead
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_current_read(history, thresholds, "no successful read yet", |rendition| {
            Some(match lag_of(rendition)? {
                Err(unknown) => unknown,
                Ok(Lag { snapshot, lag, .. }) => {
                    let ahead = -lag;
                    if ahead > thresholds.lag_ahead_segments * snapshot.segment_seconds() {
                        Verdict::warn(format!(
                            "playlist timestamps run {ahead:.0} s ahead of the clock: the \
                             encoder's timeline is ahead of real time, which shifts whatever is \
                             timed by the clock (ad cue timing, DVR positions, latency figures); \
                             playback is unaffected"
                        ))
                    } else if ahead > 0.0 {
                        Verdict::ok(format!(
                            "playlist timestamps {ahead:.0} s ahead of the clock, within one \
                             segment"
                        ))
                    } else {
                        Verdict::ok("playlist timestamps not ahead of the clock")
                    }
                }
            })
        })
    }
}

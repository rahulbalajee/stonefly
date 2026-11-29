use super::{per_current_read, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// Segment durations vary more than an encoder's steady cadence allows.
///
/// Segments next to a discontinuity are left out: ad breaks and restarts legitimately shorten
/// those. From the NOC console's egress rule, which flags a spread of a second or more. An
/// advisory by default: at an ad cue a packager cuts a short segment and lengthens the next
/// without a discontinuity, on healthy streams viewers watch without a hitch.
#[derive(Debug, Clone, Copy, Default)]
pub struct CadenceIrregular;

impl Check for CadenceIrregular {
    fn kind(&self) -> CheckKind {
        CheckKind::CadenceIrregular
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_current_read(history, thresholds, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            let verdict = match snapshot.cadence_spread {
                None => Verdict::unknown("fewer than two comparable segments"),
                Some(spread) if spread >= thresholds.cadence_spread => {
                    let spread = secs(spread);
                    Verdict::warn(format!(
                        "segment durations vary by {spread:.2} s across the playlist"
                    ))
                }
                Some(spread) => {
                    let spread = secs(spread);
                    Verdict::ok(format!("segment durations steady within {spread:.2} s"))
                }
            };
            Some(verdict)
        })
    }
}

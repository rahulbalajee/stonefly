use super::per_rendition;
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// A sampled segment could not be downloaded (404, 410, 5xx, refused).
#[derive(Debug, Clone, Copy, Default)]
pub struct SegmentMissing;

/// Segments download slower than they play: a player on this rendition would rebuffer.
///
/// Speed ratio is download time over segment duration (the NOC's "Speed %"). At 0.8 or more on
/// consecutive samples it warns, at 1.0 or more it fails. A download that times out counts as
/// the slowest possible.
#[derive(Debug, Clone, Copy, Default)]
pub struct SegmentSlow;

impl Check for SegmentMissing {
    fn kind(&self) -> CheckKind {
        CheckKind::SegmentMissing
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no segment sampled yet", |rendition| {
            let runs = rendition.segments();
            if !runs.sampled {
                return None;
            }
            let verdict = match &runs.last_missing {
                Some(missing) if runs.missing >= thresholds.segment_missing_fail_after => {
                    Verdict::fail(format!(
                        "{} sampled segments in a row missing, latest segment {}: {}",
                        runs.missing, missing.sequence, missing.failure
                    ))
                }
                Some(missing) => Verdict::warn(format!(
                    "sampled segment {} missing: {}",
                    missing.sequence, missing.failure
                )),
                None => Verdict::ok("sampled segments download"),
            };
            Some(verdict)
        })
    }
}

impl Check for SegmentSlow {
    fn kind(&self) -> CheckKind {
        CheckKind::SegmentSlow
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no segment sampled yet", |rendition| {
            let runs = rendition.segments();
            if !runs.sampled {
                return None;
            }
            let Some(ratio) = runs.last_ratio else {
                return Some(Verdict::unknown("no timed download yet"));
            };
            let speed = describe_ratio(ratio);
            let verdict = if runs.slow_fail >= thresholds.speed_consecutive {
                Verdict::fail(format!(
                    "segments download slower than real time: speed ratio {speed} on {} samples \
                     in a row",
                    runs.slow_fail
                ))
            } else if runs.slow_warn >= thresholds.speed_consecutive {
                Verdict::warn(format!(
                    "segments download close to real time: speed ratio {speed} on {} samples in \
                     a row",
                    runs.slow_warn
                ))
            } else {
                Verdict::ok(format!("speed ratio {speed}"))
            };
            Some(verdict)
        })
    }
}

fn describe_ratio(ratio: f64) -> String {
    if ratio.is_finite() {
        format!("{ratio:.2}")
    } else {
        "timed out".to_owned()
    }
}

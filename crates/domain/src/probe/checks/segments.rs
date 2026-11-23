use super::{per_rendition, secs};
use crate::probe::{Check, CheckKind, EndpointHistory, RenditionSnapshot, Thresholds, Verdict};

/// Segments are missing: a sampled one could not be downloaded (404, 410, 5xx, refused), or
/// the playlist itself declares one as having no media (HLS `EXT-X-GAP`) within the last two
/// minutes of the stream. Players skip a declared gap, so viewers see a jump.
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
            let declared = rendition
                .latest()
                .and_then(|snapshot| declared_gap(snapshot, thresholds));
            let runs = rendition.segments();
            let sampled = runs.sampled.then(|| match &runs.last_missing {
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
            });
            Verdict::worst(sampled.into_iter().chain(declared))
        })
    }
}

/// A gap the playlist declares within the live-edge window before its newest segment.
fn declared_gap(snapshot: &RenditionSnapshot, thresholds: &Thresholds) -> Option<Verdict> {
    let gaps = snapshot.gaps?;
    let behind = snapshot
        .newest_sequence
        .saturating_sub(gaps.newest_sequence);
    #[allow(
        clippy::cast_precision_loss,
        reason = "a playlist lists at most a few thousand segments"
    )]
    let age = behind as f64 * snapshot.segment_seconds();
    if age > secs(thresholds.lag_window) {
        return None;
    }
    let position = match behind {
        0 => "the newest segment".to_owned(),
        1 => "1 segment before the newest".to_owned(),
        _ => format!("{behind} segments before the newest"),
    };
    let count = gaps.count;
    Some(Verdict::warn(format!(
        "segment {} declared as having no media, {position} ({count} declared in the \
         playlist): the packager published a hole in the stream, which players skip",
        gaps.newest_sequence
    )))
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
                let why = if runs.missing > 0 {
                    "the latest sampled segment could not be timed (judged by segment_missing)"
                } else {
                    "no timed download yet"
                };
                return Some(Verdict::unknown(why));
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

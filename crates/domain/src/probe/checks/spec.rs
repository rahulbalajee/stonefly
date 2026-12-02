use super::availability::{baseline, warned};
use crate::probe::{Check, CheckKind, EndpointHistory, SpecWarning, Thresholds, Verdict};

/// A segment whose `EXTINF`, rounded to the nearest integer, exceeds the target duration: the
/// parser's `segment_exceeds_target` warning (RFC 8216 section 4.3.3.1).
///
/// An advisory by default: players tolerate it, while a player that times its reloads by the
/// target duration may wait on a segment longer than it planned for. Its own check, apart from
/// `spec_breach`, because it is the breach seen on live streams (at ad cue splits) and the one
/// a customer may want to promote.
#[derive(Debug, Clone, Copy, Default)]
pub struct SegmentExceedsTarget;

impl Check for SegmentExceedsTarget {
    fn kind(&self) -> CheckKind {
        CheckKind::SegmentExceedsTarget
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let found = warned(history, thresholds, self.kind(), |warnings| {
            describe(warnings, "segment(s) longer than the target duration")
        });
        Verdict::worst(found)
            .unwrap_or_else(|| baseline(history, "no segment longer than the target duration"))
    }
}

/// Every other breach of the specification that players tolerate, and a rendition's warning
/// without a code (from an agent that sends none): advisories by default (decision D8).
///
/// Each warning is judged by exactly one check ([`SpecWarning::judged_by`]), so none is
/// reported twice.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpecBreach;

impl Check for SpecBreach {
    fn kind(&self) -> CheckKind {
        CheckKind::SpecBreach
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let found = warned(history, thresholds, self.kind(), |warnings| {
            describe(warnings, "specification breach(es) players tolerate")
        });
        Verdict::worst(found).unwrap_or_else(|| baseline(history, "no breach of the specification"))
    }
}

/// How many warnings, and the first with its line, or `None` when there are none.
fn describe(warnings: &[&SpecWarning], what: &str) -> Option<String> {
    let first = warnings.first()?;
    let count = warnings.len();
    Some(format!("{count} {what}, first at {first}"))
}

use super::availability::{baseline, run_warns, warned};
use crate::probe::{
    Check, CheckKind, EndpointHistory, FailureRun, SpecWarning, Thresholds, Verdict,
};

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
        Verdict::worst(found).unwrap_or_else(|| {
            unwarned(
                history,
                thresholds,
                "no segment longer than the target duration",
            )
        })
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
        Verdict::worst(found)
            .unwrap_or_else(|| unwarned(history, thresholds, "no breach of the specification"))
    }
}

/// The verdict when no playlist's current read carries a warning the check judges. Each
/// playlist that read well is judged as `per_current_read` judges a rendition: one whose
/// failures are now a warning themselves ([`run_warns`]) says nothing of its last good read,
/// and one whose latest read is current says `healthy`, which outranks it. So the check is
/// unknown once every playlist that read well fails, rather than calling breaches absent on
/// reads that are no longer current; one dropped request changes nothing.
fn unwarned(history: &EndpointHistory, thresholds: &Thresholds, healthy: &str) -> Verdict {
    let fails = |run: &FailureRun| run_warns(run, thresholds);
    let ladder = history.ladder();
    let ladder_read = ladder
        .baseline()
        .is_some()
        .then(|| ladder.failures().is_some_and(fails));
    let renditions_read = history
        .renditions()
        .filter(|(_, rendition)| rendition.latest().is_some())
        .map(|(_, rendition)| rendition.failures().is_some_and(fails));
    let read: Vec<bool> = ladder_read.into_iter().chain(renditions_read).collect();
    if !read.is_empty() && read.iter().all(|failing| *failing) {
        return Verdict::unknown(if read.len() == 1 {
            "the latest reads of the playlist fail, so its last successful read is not judged"
        } else {
            "the latest reads of every playlist fail, so their last successful reads are not \
             judged"
        });
    }
    baseline(history, healthy)
}

/// How many warnings, and the first with its line, or `None` when there are none.
fn describe(warnings: &[&SpecWarning], what: &str) -> Option<String> {
    let first = warnings.first()?;
    let count = warnings.len();
    Some(format!("{count} {what}, first at {first}"))
}

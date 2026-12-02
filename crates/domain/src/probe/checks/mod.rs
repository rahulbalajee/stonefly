//! The transport checks, and [`CheckSet`], the registry that runs them.

mod availability;
mod cadence;
mod ended;
mod latency;
mod live_edge;
mod rate;
mod segments;
mod spec;
mod stall;
mod timestamps;
mod window;

use std::collections::BTreeSet;

use jiff::SignedDuration;

pub(super) use availability::run_warns;
pub use availability::{ManifestInvalid, ManifestUnreachable, RenditionMissing};
pub use cadence::CadenceIrregular;
pub use ended::StreamEnded;
pub use latency::LatencyHigh;
pub use live_edge::LiveEdge;
pub use rate::ProductionRate;
pub use segments::{SegmentMissing, SegmentSlow};
pub use spec::{SegmentExceedsTarget, SpecBreach};
pub use stall::PlaylistStalled;
pub use timestamps::TimestampsAhead;
pub use window::{TargetDurationInflated, WindowShort};

use super::{
    Check, CheckKind, EndpointHistory, RenditionHistory, RenditionKey, Thresholds, Verdict,
};
use crate::ValidationError;

/// The checks an endpoint is judged by. Each kind appears at most once.
#[derive(Debug)]
pub struct CheckSet {
    checks: Vec<Box<dyn Check>>,
}

impl CheckSet {
    pub fn new(checks: Vec<Box<dyn Check>>) -> Result<Self, ValidationError> {
        let mut kinds = BTreeSet::new();
        for check in &checks {
            if !kinds.insert(check.kind()) {
                return Err(ValidationError::new(
                    "checks",
                    format!("{} appears more than once", check.kind()),
                ));
            }
        }
        Ok(Self { checks })
    }

    /// The transport checks, in reason order: they need no keys and work on every stream,
    /// encrypted or not.
    pub fn transport() -> Self {
        Self {
            checks: vec![
                Box::new(ManifestUnreachable),
                Box::new(ManifestInvalid),
                Box::new(StreamEnded),
                Box::new(PlaylistStalled),
                Box::new(ProductionRate),
                Box::new(LiveEdge),
                Box::new(SegmentMissing),
                Box::new(SegmentSlow),
                Box::new(RenditionMissing),
                Box::new(CadenceIrregular),
                Box::new(TimestampsAhead),
                Box::new(LatencyHigh),
                Box::new(WindowShort),
                Box::new(TargetDurationInflated),
                Box::new(SegmentExceedsTarget),
                Box::new(SpecBreach),
            ],
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn Check> {
        self.checks.iter().map(AsRef::as_ref)
    }

    pub fn kinds(&self) -> impl Iterator<Item = CheckKind> + '_ {
        self.iter().map(|check| check.kind())
    }
}

/// The worst verdict over the renditions, each tagged with its rendition. `judge` returns
/// `None` for a rendition it has nothing to say about; with nothing said at all the verdict is
/// unknown with `nothing_yet` as its reason.
fn per_rendition(
    history: &EndpointHistory,
    nothing_yet: &str,
    judge: impl Fn(&RenditionHistory) -> Option<Verdict>,
) -> Verdict {
    Verdict::worst(
        history
            .renditions()
            .filter_map(|(key, rendition)| judge(rendition).map(|verdict| verdict.on(key))),
    )
    .unwrap_or_else(|| Verdict::unknown(nothing_yet))
}

/// [`per_rendition`] for a check that reports what a rendition's latest successful read showed,
/// which holds only while its reads succeed: once its failures are a warning themselves
/// ([`run_warns`]), that read is no longer a current fact (an advisory from it
/// would present an old read as now), and the failures are the availability checks' to judge.
/// Such a rendition reads unknown, which never hides a verdict on another one. One dropped
/// request is no warning, so through it the verdict stands, and with it the result's `since`.
fn per_current_read(
    history: &EndpointHistory,
    thresholds: &Thresholds,
    nothing_yet: &str,
    judge: impl Fn(&RenditionHistory) -> Option<Verdict>,
) -> Verdict {
    per_rendition(history, nothing_yet, |rendition| {
        let failing = rendition
            .failures()
            .is_some_and(|run| run_warns(run, thresholds));
        if rendition.latest().is_some() && failing {
            return Some(Verdict::unknown(
                "the latest reads of the playlist fail, so its last successful read is not \
                 judged",
            ));
        }
        judge(rendition)
    })
}

fn secs(duration: SignedDuration) -> f64 {
    duration.as_secs_f64()
}

fn list(keys: &[RenditionKey]) -> String {
    keys.iter()
        .map(RenditionKey::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transport_set_has_every_kind_once() {
        let set = CheckSet::transport();
        let kinds: Vec<_> = set.kinds().collect();
        assert_eq!(kinds, CheckKind::ALL);
        let again = CheckSet::new(vec![Box::new(StreamEnded), Box::new(PlaylistStalled)]).unwrap();
        assert_eq!(again.kinds().count(), 2);
    }

    #[test]
    fn a_kind_cannot_be_registered_twice() {
        let err = CheckSet::new(vec![Box::new(StreamEnded), Box::new(StreamEnded)]).unwrap_err();
        assert_eq!(err.field, "checks");
        assert!(err.reason.contains("stream_ended"), "{err}");
    }

    #[test]
    fn lists_join_rendition_keys() {
        let keys = [
            RenditionKey::parse("a.m3u8").unwrap(),
            RenditionKey::parse("b.m3u8").unwrap(),
        ];
        assert_eq!(list(&keys), "a.m3u8, b.m3u8");
    }
}

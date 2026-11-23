use super::{list, secs};
use crate::probe::{
    Check, CheckKind, EndpointHistory, FailureKind, FailureRun, Level, RenditionKey, SpecWarning,
    Thresholds, Verdict,
};

/// Playlists cannot be fetched.
///
/// A rendition warns after consecutive failed reads and fails when its failures span more than
/// 15 s, measured from the first to the latest failed read, never to "now" (the playback
/// monitor page's rule). The endpoint is unreachable only when the multivariant playlist fails
/// or every rendition does; one rendition failing while others work is
/// [`RenditionMissing`]'s finding.
#[derive(Debug, Clone, Copy, Default)]
pub struct ManifestUnreachable;

/// Playlists arrive but cannot be used, or breach the specification in ways players tolerate.
#[derive(Debug, Clone, Copy, Default)]
pub struct ManifestInvalid;

/// Renditions the stream had are gone: missing from the ladder, or failing while others work.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenditionMissing;

impl Check for ManifestUnreachable {
    fn kind(&self) -> CheckKind {
        CheckKind::ManifestUnreachable
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let failing = FailingRenditions::find(history, thresholds);
        let ladder = history
            .ladder()
            .failures()
            .filter(|run| run.last.kind != FailureKind::Invalid)
            .map(|run| judge_run("multivariant playlist", run, thresholds));
        let renditions = failing.everywhere(false);
        Verdict::worst(ladder.into_iter().chain(renditions))
            .unwrap_or_else(|| baseline(history, "playlists reachable"))
    }
}

impl Check for ManifestInvalid {
    fn kind(&self) -> CheckKind {
        CheckKind::ManifestInvalid
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let failing = FailingRenditions::find(history, thresholds);
        let ladder = history
            .ladder()
            .failures()
            .filter(|run| run.last.kind == FailureKind::Invalid)
            .map(|run| judge_run("multivariant playlist", run, thresholds));
        let renditions = failing.everywhere(true);
        let ladder_breaches = history
            .ladder()
            .failures()
            .is_none()
            .then(|| breaches(history.ladder().spec_warnings()))
            .flatten()
            .map(|message| Verdict::warn(format!("multivariant playlist: {message}")));
        let rendition_breaches = history.renditions().filter_map(|(key, rendition)| {
            if rendition.failures().is_some() {
                return None;
            }
            let message = breaches(&rendition.latest()?.spec_warnings)?;
            Some(Verdict::warn(message).on(key))
        });
        Verdict::worst(
            ladder
                .into_iter()
                .chain(renditions)
                .chain(ladder_breaches)
                .chain(rendition_breaches),
        )
        .unwrap_or_else(|| baseline(history, "playlists valid"))
    }
}

/// Describes tolerated breaches, or `None` when there are none.
fn breaches(warnings: &[SpecWarning]) -> Option<String> {
    let first = warnings.first()?;
    let count = warnings.len();
    Some(format!(
        "{count} specification breach(es) players tolerate, first at {first}"
    ))
}

impl Check for RenditionMissing {
    fn kind(&self) -> CheckKind {
        CheckKind::RenditionMissing
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let failing = FailingRenditions::find(history, thresholds);
        let ladder = history.ladder();
        let gap = ladder.gap().map(|gap| {
            let missing = list(&gap.missing);
            let age = ladder
                .last_read_at()
                .map_or(0.0, |last| secs(last.duration_since(gap.since)));
            Verdict::warn(format!(
                "{missing} missing from the multivariant playlist for {age:.0} s"
            ))
        });
        let partial = failing.partial().map(|(key, verdict)| {
            Verdict::warn(format!(
                "failing while other renditions work: {}",
                verdict.summary
            ))
            .on(key)
        });
        Verdict::worst(gap.into_iter().chain(partial)).unwrap_or_else(|| {
            let count = ladder
                .baseline()
                .map_or_else(|| history.renditions().count(), |baseline| baseline.len());
            if count == 0 {
                Verdict::unknown("no renditions read yet")
            } else {
                Verdict::ok(format!("all {count} renditions present"))
            }
        })
    }
}

fn baseline(history: &EndpointHistory, healthy: &str) -> Verdict {
    if history.has_successful_read() {
        Verdict::ok(healthy)
    } else {
        Verdict::unknown("no successful read yet")
    }
}

fn judge_run(what: &str, run: &FailureRun, thresholds: &Thresholds) -> Verdict {
    let span = secs(run.span());
    let count = run.count;
    let last = &run.last;
    if run.span() > thresholds.unreachable_fail_span {
        Verdict::fail(format!(
            "{what} failing for {span:.0} s ({count} reads in a row): {last}"
        ))
    } else if count >= thresholds.unreachable_warn_after {
        Verdict::warn(format!("{what}: {count} reads in a row failed: {last}"))
    } else {
        Verdict::ok(format!("{what}: {count} failed read: {last}"))
    }
}

/// The renditions whose latest reads fail, judged by [`judge_run`].
struct FailingRenditions<'a> {
    total: usize,
    failing: Vec<(&'a RenditionKey, Verdict, bool)>,
}

impl<'a> FailingRenditions<'a> {
    fn find(history: &'a EndpointHistory, thresholds: &Thresholds) -> Self {
        let total = history.renditions().count();
        let failing = history
            .renditions()
            .filter_map(|(key, rendition)| {
                let run = rendition.failures()?;
                let verdict = judge_run("playlist", run, thresholds).on(key);
                Some((key, verdict, run.last.kind == FailureKind::Invalid))
            })
            .collect();
        Self { total, failing }
    }

    fn all_failing(&self) -> bool {
        self.total > 0
            && self
                .failing
                .iter()
                .filter(|(_, verdict, _)| verdict.level.severity() >= Level::Warn.severity())
                .count()
                == self.total
    }

    /// When every rendition fails: the mildest verdict among the ones of the requested kind
    /// (invalid content or not), since the endpoint is only as unreachable as its best
    /// rendition.
    fn everywhere(&self, invalid: bool) -> Option<Verdict> {
        if !self.all_failing() {
            return None;
        }
        self.failing
            .iter()
            .filter(|(_, _, is_invalid)| *is_invalid == invalid)
            .map(|(_, verdict, _)| verdict.clone())
            .fold(None, |mildest: Option<Verdict>, verdict| match mildest {
                Some(current) if current.level.severity() <= verdict.level.severity() => {
                    Some(current)
                }
                Some(_) | None => Some(verdict),
            })
    }

    /// When not every rendition fails: the ones failing outright.
    fn partial(&self) -> impl Iterator<Item = (&'a RenditionKey, &Verdict)> {
        let all = self.all_failing();
        self.failing
            .iter()
            .filter(move |(_, verdict, _)| !all && verdict.level == Level::Fail)
            .map(|(key, verdict, _)| (*key, verdict))
    }
}

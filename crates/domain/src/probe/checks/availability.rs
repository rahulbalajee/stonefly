use super::{list, secs};
use crate::probe::{
    Check, CheckKind, EndpointHistory, FailureKind, FailureRun, Level, PlaylistKind, RenditionKey,
    SpecWarning, Thresholds, Verdict,
};

/// Playlists cannot be fetched.
///
/// A rendition warns after consecutive failed reads and fails when its failures span more than
/// 15 s, measured from the first to the latest failed read, never to "now" (the playback
/// monitor page's rule). The endpoint is unreachable only when the multivariant playlist fails
/// or every rendition does; one rendition failing while others work is
/// [`RenditionMissing`]'s finding. When the ladder lists renditions nobody read (the Light
/// profile reads only the top and bottom ones), every probed rendition failing is at most a
/// warning: the others may still play. The agent then widens its reads to the whole ladder,
/// and the verdict over every rendition follows.
#[derive(Debug, Clone, Copy, Default)]
pub struct ManifestUnreachable;

/// Playlists arrive but cannot be used (fatal parse failures), or the agent left renditions of
/// a ladder over its limit unread ([`SpecWarning::LADDER_TRUNCATED`], a warning that keeps the
/// endpoint degraded, as does a ladder warning without a code from an agent older than the
/// codes). Breaches of the specification that players tolerate are advisories of their own:
/// `segment_exceeds_target` and `spec_breach` ([`SpecWarning::judged_by`]).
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
        let truncated = warned(
            history,
            thresholds,
            CheckKind::ManifestInvalid,
            |warnings| warnings.first().map(|first| first.message.clone()),
        );
        Verdict::worst(ladder.into_iter().chain(renditions).chain(truncated))
            .unwrap_or_else(|| baseline(history, "playlists valid"))
    }
}

/// A warning for each playlist whose latest successful read carries warnings judged by
/// `kind`, described by `describe`: the multivariant playlist's first, then each rendition's.
/// A playlist whose failed reads are a warning themselves ([`run_warns`]) is judged by them,
/// not by an older read's warnings. Through one dropped request its warnings stand, so a
/// ladder over the agent's limit stays degraded instead of reading up for one reload, and an
/// advisory keeps its `since`.
pub(super) fn warned<'a>(
    history: &'a EndpointHistory,
    thresholds: &'a Thresholds,
    kind: CheckKind,
    describe: impl Fn(&[&SpecWarning]) -> Option<String> + 'a,
) -> impl Iterator<Item = Verdict> + 'a {
    let ladder = history.ladder();
    let on_ladder = if ladder
        .failures()
        .is_some_and(|run| run_warns(run, thresholds))
    {
        None
    } else {
        describe(&judged(ladder.spec_warnings(), PlaylistKind::Ladder, kind))
            .map(|message| Verdict::warn(format!("multivariant playlist: {message}")))
    };
    let on_renditions = history.renditions().filter_map(move |(key, rendition)| {
        if rendition
            .failures()
            .is_some_and(|run| run_warns(run, thresholds))
        {
            return None;
        }
        let warnings = &rendition.latest()?.spec_warnings;
        let message = describe(&judged(warnings, PlaylistKind::Rendition, kind))?;
        Some(Verdict::warn(message).on(key))
    });
    on_ladder.into_iter().chain(on_renditions)
}

fn judged(warnings: &[SpecWarning], on: PlaylistKind, kind: CheckKind) -> Vec<&SpecWarning> {
    warnings
        .iter()
        .filter(|warning| warning.judged_by(on) == kind)
        .collect()
}

impl Check for RenditionMissing {
    fn kind(&self) -> CheckKind {
        CheckKind::RenditionMissing
    }

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict {
        let failing = FailingRenditions::find(history, thresholds);
        let ladder = history.ladder();
        let gap = ladder.gap().map(|gap| {
            let keys: Vec<RenditionKey> = gap.missing.keys().cloned().collect();
            let missing = list(&keys);
            let age = ladder
                .last_read_at()
                .zip(gap.since())
                .map_or(0.0, |(last, since)| secs(last.duration_since(since)));
            let up_to = if keys.len() > 1 { "up to " } else { "" };
            Verdict::warn(format!(
                "{missing} missing from the multivariant playlist for {up_to}{age:.0} s"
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

pub(super) fn baseline(history: &EndpointHistory, healthy: &str) -> Verdict {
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
    } else if run_warns(run, thresholds) {
        Verdict::warn(format!("{what}: {count} reads in a row failed: {last}"))
    } else {
        Verdict::ok(format!("{what}: {count} failed read: {last}"))
    }
}

/// Whether [`judge_run`] rates a run of failed reads a warning or worse. Only then is the
/// playlist judged by its failures instead of by what its last successful read showed: one
/// dropped request rates ok (failures warn from two in a row, ADR 0012), so that read's
/// findings stand through it, with their `since`.
pub(in crate::probe) fn run_warns(run: &FailureRun, thresholds: &Thresholds) -> bool {
    run.count >= thresholds.unreachable_warn_after || run.span() > thresholds.unreachable_fail_span
}

/// The renditions whose latest reads fail, judged by [`judge_run`].
struct FailingRenditions<'a> {
    probed: usize,
    /// Renditions the latest ladder lists that no read covers.
    unprobed: usize,
    failing: Vec<(&'a RenditionKey, Verdict, bool)>,
}

impl<'a> FailingRenditions<'a> {
    fn find(history: &'a EndpointHistory, thresholds: &Thresholds) -> Self {
        let ladder = history.ladder();
        // Once a ladder is known, a rendition it never listed is one the agent no longer reads:
        // the URL's own playlist before the URL turned out to be a ladder, kept until it has
        // not been read for a while. Its last good read must not stand for a rendition that
        // plays while every one the ladder lists fails.
        let listed = |key: &RenditionKey| {
            ladder
                .baseline()
                .is_none_or(|baseline| baseline.contains(key))
        };
        let probed = history.renditions().filter(|(key, _)| listed(key)).count();
        let unprobed = ladder.baseline().map_or(0, |baseline| {
            baseline
                .iter()
                .filter(|key| history.rendition(key).is_none())
                .filter(|key| {
                    !ladder
                        .gap()
                        .is_some_and(|gap| gap.missing.contains_key(key))
                })
                .count()
        });
        let failing = history
            .renditions()
            .filter(|(key, _)| listed(key))
            .filter_map(|(key, rendition)| {
                let run = rendition.failures()?;
                let verdict = judge_run("playlist", run, thresholds).on(key);
                Some((key, verdict, run.last.kind == FailureKind::Invalid))
            })
            .collect();
        Self {
            probed,
            unprobed,
            failing,
        }
    }

    fn all_failing(&self) -> bool {
        self.probed > 0
            && self
                .failing
                .iter()
                .filter(|(_, verdict, _)| verdict.level.severity() >= Level::Warn.severity())
                .count()
                == self.probed
    }

    /// When every probed rendition fails: the mildest verdict among the ones of the requested
    /// kind (invalid content or not), since the endpoint is only as unreachable as its best
    /// rendition. With renditions left unprobed it is at most a warning that says so.
    fn everywhere(&self, invalid: bool) -> Option<Verdict> {
        if !self.all_failing() {
            return None;
        }
        let mildest = self
            .failing
            .iter()
            .filter(|(_, _, is_invalid)| *is_invalid == invalid)
            .map(|(_, verdict, _)| verdict.clone())
            .fold(None, |mildest: Option<Verdict>, verdict| match mildest {
                Some(current) if current.level.severity() <= verdict.level.severity() => {
                    Some(current)
                }
                Some(_) | None => Some(verdict),
            })?;
        if self.unprobed == 0 {
            return Some(mildest);
        }
        let level = if mildest.level == Level::Fail {
            Level::Warn
        } else {
            mildest.level
        };
        let (probed, unprobed) = (self.probed, self.unprobed);
        let listed = probed + unprobed;
        Some(Verdict {
            level,
            summary: format!(
                "every probed rendition failing ({probed} of {listed} listed; {unprobed} not \
                 probed): {}",
                mildest.summary
            ),
            rendition: mildest.rendition,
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

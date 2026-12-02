//! The state machine: observations in, check results and one status out.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};

use super::checks::judge_run;
use super::{
    CheckKind, CheckResult, CheckSet, CheckSeverities, EndpointHistory, FailureRun, LadderRead,
    Level, Observations, RenditionKey, RenditionRead, SegmentSample, Status, StatusChange,
    Thresholds,
};

/// What an endpoint is judged by: its checks, the thresholds they judge by, and the severity
/// each kind's findings carry.
#[derive(Debug, Clone, Copy)]
pub struct Judging<'a> {
    pub checks: &'a CheckSet,
    pub thresholds: &'a Thresholds,
    pub severities: &'a CheckSeverities,
}

impl<'a> Judging<'a> {
    /// `checks` and `thresholds` with every kind at its default severity.
    pub fn new(checks: &'a CheckSet, thresholds: &'a Thresholds) -> Self {
        Self {
            checks,
            thresholds,
            severities: CheckSeverities::defaults(),
        }
    }
}

/// Everything known about one endpoint as seen from one region.
///
/// [`apply`](Self::apply) folds a report of observations in, re-running every check after each
/// one;
/// [`expire`](Self::expire) turns the endpoint unknown when reports stop. Both are pure and
/// deterministic, which is what lets ingestion run them inside one database transaction on
/// any API replica.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointState {
    history: EndpointHistory,
    results: BTreeMap<CheckKind, CheckResult>,
    status: Status,
    status_since: Option<Timestamp>,
    last_observation_at: Option<Timestamp>,
}

impl Default for EndpointState {
    fn default() -> Self {
        Self::new()
    }
}

impl EndpointState {
    /// The version of the stored form: what the serde derives on this type, and on everything
    /// it holds, write. Ingestion keeps the state in the endpoint's state row between reports
    /// and reads it back only when the row's format is this one; any other row resumes afresh
    /// ([`Self::resume`]) instead of being misread.
    ///
    /// The rule (ADR 0015, CONTRIBUTING): any change to the stored form raises this number in
    /// the same change. A field added, removed, renamed or retyped, a variant added, a serde
    /// attribute changed, a stored value given a new meaning: each would otherwise be decoded
    /// blindly by the next build, or fail to decode and be set aside as damaged. The test in
    /// `state/memory_format.rs` pins the form of each number and fails until it is raised.
    ///
    /// 4: rendition keys are no longer the URI as the ladder lists it but its last two path
    /// segments with any that may carry a credential replaced ([`super::RenditionKey`]), so a
    /// memory of format 3 names renditions by keys this build never makes, and may hold a path
    /// token in them.
    ///
    /// 5: each check result keeps the [`super::Severity`] it was judged with, which decides
    /// what its verdict does to the status.
    pub const MEMORY_FORMAT: u32 = 5;

    pub fn new() -> Self {
        Self {
            history: EndpointHistory::default(),
            results: BTreeMap::new(),
            status: Status::Unknown,
            status_since: None,
            last_observation_at: None,
        }
    }

    /// A fresh state for an endpoint whose stored memory is not read back: it was stored in
    /// another [`Self::MEMORY_FORMAT`] (older, or unknown to this build), or it does not
    /// decode. Nothing measured survives, so nothing is judged across what was lost, as after a
    /// gap in observations, and the endpoint reads unknown until the checks have measured
    /// afresh: it is never left down, or up, on measurements it can no longer show.
    ///
    /// `status` and its age are what the row kept. Unless that was unknown already, the second
    /// value is the change to unknown, for the caller to record like any other. It is stamped
    /// at the last observation the lost memory had seen (`now` without one), so it comes before
    /// every change the next report judges. The time of that observation is kept, as after
    /// [`Self::expire`]: a late observation still never moves the endpoint's clock backwards.
    pub fn resume(
        status: Status,
        status_since: Option<Timestamp>,
        last_observation_at: Option<Timestamp>,
        now: Timestamp,
    ) -> (Self, Option<StatusChange>) {
        let at = [status_since, last_observation_at]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(now);
        Self::afresh(
            status,
            status_since,
            last_observation_at,
            "measuring afresh: the measurements behind the previous status were stored in a \
             form this version cannot read",
            at,
        )
    }

    /// A fresh state for an endpoint whose probe configuration changed (another source or
    /// format, or a probe profile of another kind, [`Endpoint::probing_change`]): what was
    /// measured describes the old configuration, so nothing of it is kept, and the endpoint
    /// reads unknown until the checks have measured the new one, never down, or up, on the old
    /// one's measurements.
    ///
    /// As [`Self::resume`], with the change to unknown stamped `changed_at`, when the new
    /// configuration was stored (never before the status it leaves began).
    ///
    /// [`Endpoint::probing_change`]: crate::monitoring::Endpoint::probing_change
    pub fn reconfigured(
        status: Status,
        status_since: Option<Timestamp>,
        last_observation_at: Option<Timestamp>,
        changed_at: Timestamp,
    ) -> (Self, Option<StatusChange>) {
        Self::afresh(
            status,
            status_since,
            last_observation_at,
            "measuring afresh: the endpoint's probe configuration changed (stream URL, format \
             or probe profile)",
            changed_at,
        )
    }

    /// No measurements, the stored status and its age, and the change to unknown stamped `at`.
    fn afresh(
        status: Status,
        status_since: Option<Timestamp>,
        last_observation_at: Option<Timestamp>,
        reason: &str,
        at: Timestamp,
    ) -> (Self, Option<StatusChange>) {
        let mut state = Self {
            status,
            status_since,
            last_observation_at,
            ..Self::new()
        };
        let change = state.transition(Status::Unknown, reason.to_owned(), at);
        (state, change)
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn status_since(&self) -> Option<Timestamp> {
        self.status_since
    }

    pub fn last_observation_at(&self) -> Option<Timestamp> {
        self.last_observation_at
    }

    /// Why the current results and history add up to the current status: the first result, in
    /// reason order, that causes it through its severity; else that every check passes, that
    /// every playlist read now fails (an endpoint whose results would add up to up but which
    /// reads nothing is unknown, ADR 0022), or that nothing was read yet. An advisory never
    /// causes a status, so it is never the reason: "all checks pass" stands beside advisories.
    /// The reason can change while the status holds (down for a stall, then down because the
    /// playlist is unreachable), which the console shows. After [`Self::expire`] the results
    /// are gone and the expiry's own [`StatusChange`] carries the reason.
    pub fn reason(&self) -> String {
        self.explain(self.status)
    }

    pub fn history(&self) -> &EndpointHistory {
        &self.history
    }

    /// Current results in reason order (see [`CheckKind::ALL`]).
    pub fn results(&self) -> impl Iterator<Item = &CheckResult> {
        self.results.values()
    }

    pub fn result(&self, kind: CheckKind) -> Option<&CheckResult> {
        self.results.get(&kind)
    }

    /// The active advisories, in reason order: results of kinds judged as advisories that warn
    /// or fail. They are facts for the stream page; the status never counts them.
    pub fn advisories(&self) -> impl Iterator<Item = &CheckResult> {
        self.results.values().filter(|result| result.is_advisory())
    }

    /// Records a report and judges the endpoint after each observation in it, in time order.
    /// Returns every status change the report caused, each stamped with the time of the
    /// observation that caused it, so a stall that starts and clears inside one report is
    /// still seen, and how an agent batches its reports never changes the transitions.
    pub fn apply(
        &mut self,
        observations: &Observations,
        judging: &Judging<'_>,
    ) -> Vec<StatusChange> {
        let thresholds = judging.thresholds;
        let mut events: Vec<(Timestamp, u8, Event<'_>)> = Vec::new();
        events.extend(
            observations
                .ladder_reads
                .iter()
                .map(|read| (read.started_at, 0, Event::Ladder(read))),
        );
        events.extend(
            observations
                .rendition_reads
                .iter()
                .map(|read| (read.completed_at(), 1, Event::Rendition(read))),
        );
        events.extend(
            observations
                .segment_samples
                .iter()
                .map(|sample| (sample.started_at, 2, Event::Sample(sample))),
        );
        // Stable: observations at the same time keep the report's order.
        events.sort_by_key(|(at, order, _)| (*at, *order));

        let mut changes = Vec::new();
        for (at, _, event) in events {
            match event {
                Event::Ladder(read) => self.history.record_ladder(read, thresholds),
                Event::Rendition(read) => {
                    self.history
                        .record_rendition(read, observations.clock_offset, thresholds);
                }
                Event::Sample(sample) => self.history.record_sample(sample, thresholds),
            }
            changes.extend(self.judge(at, judging));
        }
        changes
    }

    fn judge(&mut self, at: Timestamp, judging: &Judging<'_>) -> Option<StatusChange> {
        let Judging {
            checks,
            thresholds,
            severities,
        } = *judging;
        // A late observation is recorded (the history ignores what it already superseded) but
        // never moves the endpoint's clock backwards.
        let at = self
            .last_observation_at
            .map_or(at, |previous| previous.max(at));
        self.last_observation_at = Some(at);
        let cutoff = at.checked_sub(thresholds.rendition_retention).unwrap_or(at);
        self.history.forget_renditions_idle_since(cutoff);

        self.results
            .retain(|kind, _| checks.iter().any(|check| check.kind() == *kind));
        for check in checks.iter() {
            let kind = check.kind();
            let verdict = check.evaluate(&self.history, thresholds);
            let since = match self.results.get(&kind) {
                Some(previous) if previous.verdict.level == verdict.level => previous.since,
                Some(_) | None => at,
            };
            self.results.insert(
                kind,
                CheckResult {
                    kind,
                    verdict,
                    since,
                    severity: severities.of(kind),
                },
            );
        }

        let status = self.derive_status(thresholds);
        let reason = self.explain(status);
        self.transition(status, reason, at)
    }

    /// How long reports may stop before the endpoint becomes unknown: the larger of the
    /// minimum and a multiple of the longest target duration seen.
    pub fn staleness_window(&self, thresholds: &Thresholds) -> SignedDuration {
        let scaled = self
            .history
            .longest_target_duration()
            .and_then(|target| {
                SignedDuration::try_from_secs_f64(
                    target.as_secs_f64() * thresholds.staleness_factor,
                )
                .ok()
            })
            .unwrap_or(SignedDuration::ZERO);
        scaled.max(thresholds.staleness_min)
    }

    /// When the endpoint turns unknown unless another observation arrives: `heard_at` plus the
    /// staleness window. `heard_at` is the newest observation on the server's clock, as
    /// ingestion places it (the agent's time corrected by its reported clock offset, never
    /// later than its arrival; ADR 0015): the engine compares the result with its own clock,
    /// so an agent clock running behind or ahead must not move it. `None` before the first
    /// observation. The engine schedules its staleness pass by this.
    pub fn stale_after(&self, heard_at: Timestamp, thresholds: &Thresholds) -> Option<Timestamp> {
        self.last_observation_at?;
        heard_at.checked_add(self.staleness_window(thresholds)).ok()
    }

    /// Turns the endpoint unknown when `now` (the server's clock) is past
    /// [`stale_after`](Self::stale_after) for `heard_at`, and forgets what was measured so
    /// nothing is judged across the gap. The change is stamped at the end of the window, not
    /// at `now`, so it does not depend on when the engine happened to look.
    pub fn expire(
        &mut self,
        heard_at: Timestamp,
        now: Timestamp,
        thresholds: &Thresholds,
    ) -> Option<StatusChange> {
        let stale_after = self.stale_after(heard_at, thresholds)?;
        if now <= stale_after {
            return None;
        }
        let seconds = self.staleness_window(thresholds).as_secs_f64();
        self.history.reset_after_gap();
        self.results.clear();
        self.transition(
            Status::Unknown,
            format!(
                "no observations for more than {seconds:.0} s: the agent probing this stream \
                 stopped reporting"
            ),
            stale_after,
        )
    }

    /// The status the results and the history add up to. The worst status any result causes,
    /// down or degraded, stands as derived. Otherwise the endpoint is up once a read succeeded,
    /// unless every playlist it reads has failed since for a run the availability checks warn
    /// of ([`failing_reads`]): a stream with no successful read is never shown up, even when a
    /// probe profile demotes the checks that judge failed reads (ADR 0022). It is unknown then,
    /// which never notifies (ADR 0018), and the demoted findings stay listed as advisories. One
    /// failed read is no warning, so it never moves an up endpoint.
    fn derive_status(&self, thresholds: &Thresholds) -> Status {
        let caused = [Status::Down, Status::Degraded].into_iter().find(|status| {
            self.results
                .values()
                .any(|result| result.causes() == Some(*status))
        });
        if let Some(status) = caused {
            return status;
        }
        let blind = failing_reads(&self.history)
            .is_some_and(|runs| runs.iter().all(|(_, run)| warns(run, thresholds)));
        if self.history.has_successful_read() && !blind {
            Status::Up
        } else {
            Status::Unknown
        }
    }

    /// Why the results and the history add up to `status`: the first result, in reason
    /// order, that causes it; else the failed reads that keep the endpoint unknown, or that
    /// every check passes, or that nothing was read yet.
    fn explain(&self, status: Status) -> String {
        if let Some(result) = self
            .results
            .values()
            .find(|result| result.causes() == Some(status))
        {
            return describe(result);
        }
        if status == Status::Up {
            return "all checks pass".to_owned();
        }
        // The run that began last: no playlist has read successfully since it began.
        match failing_reads(&self.history)
            .and_then(|runs| runs.into_iter().max_by_key(|(_, run)| run.first_at))
        {
            Some((rendition, run)) => {
                let what = rendition.map_or("multivariant playlist", RenditionKey::as_str);
                format!(
                    "no successful read: {what}: {} reads in a row failed: {}",
                    run.count, run.last
                )
            }
            None => "no successful read yet".to_owned(),
        }
    }

    /// Moves to `status`, stamped `at` but never before the current status began: a batch
    /// delayed past a change (staleness stamps the end of its window, which observations made
    /// earlier can reach only later) records its change at that change instead, so the history
    /// ordered by time ends on the status in force and `status_since` never moves backwards.
    fn transition(
        &mut self,
        status: Status,
        reason: String,
        at: Timestamp,
    ) -> Option<StatusChange> {
        if status == self.status {
            return None;
        }
        let at = self.status_since.map_or(at, |since| since.max(at));
        let change = StatusChange {
            from: self.status,
            to: status,
            at,
            reason,
        };
        self.status = status;
        self.status_since = Some(at);
        Some(change)
    }
}

#[derive(Debug, Clone, Copy)]
enum Event<'a> {
    Ladder(&'a LadderRead),
    Rendition(&'a RenditionRead),
    Sample(&'a SegmentSample),
}

fn describe(result: &CheckResult) -> String {
    match &result.verdict.rendition {
        Some(rendition) => format!("{} on {rendition}: {}", result.kind, result.verdict.summary),
        None => format!("{}: {}", result.kind, result.verdict.summary),
    }
}

/// The failed reads of every playlist the endpoint reads, when the latest read of each failed
/// after an earlier read succeeded: each rendition's, or the multivariant playlist's while no
/// rendition is held. A multivariant playlist lists the renditions and says nothing of whether
/// they play, so while renditions are read, theirs decide. Once a ladder is known, a rendition
/// it no longer lists is one the agent stopped reading, kept a while with its last read, and
/// does not count, as for the availability checks. `None` while any of them reads, and before
/// any read succeeded ("no successful read yet").
fn failing_reads(history: &EndpointHistory) -> Option<Vec<(Option<&RenditionKey>, &FailureRun)>> {
    if !history.has_successful_read() {
        return None;
    }
    let ladder = history.ladder();
    let listed: Vec<_> = history
        .renditions()
        .filter(|(key, _)| {
            ladder
                .baseline()
                .is_none_or(|baseline| baseline.contains(*key))
        })
        .collect();
    if listed.is_empty() {
        return ladder.failures().map(|run| vec![(None, run)]);
    }
    listed
        .into_iter()
        .map(|(key, rendition)| rendition.failures().map(|run| (Some(key), run)))
        .collect()
}

/// Whether the availability checks rate `run` a warning or worse: their own rule
/// ([`judge_run`]), so the endpoint turns unknown exactly when they would warn of its reads,
/// with no threshold of its own.
fn warns(run: &FailureRun, thresholds: &Thresholds) -> bool {
    matches!(
        judge_run("", run, thresholds).level,
        Level::Warn | Level::Fail
    )
}

#[cfg(test)]
mod memory_format;

//! Ingestion: an agent's batch of observations in, judged and stored per endpoint.
//!
//! Health is judged here, at ingestion, inside one transaction per endpoint and batch (master
//! plan 4.2): the store locks the endpoint's state row and calls a [`ReportJudge`], which runs
//! the pure state machine on the stored state. So the same observations give the same verdict
//! on any API replica, two replicas ingesting for one endpoint at once take turns on the row
//! and record each transition once, and nothing judged is lost between judging and writing.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use stonefly_domain::ValidationError;
use stonefly_domain::agents::AgentId;
use stonefly_domain::monitoring::EndpointId;
use stonefly_domain::probe::{
    CheckSet, EndpointState, FailureKind, LadderOutcome, Observations, ProbeProfile, ProfileKind,
    ReadOutcome, SampleOutcome, Status, StatusChange,
};
use uuid::Uuid;

use crate::AppError;
use crate::agents::{AgentPrincipal, AgentService};
use crate::ports::{
    Clock, IdGenerator, IngestOutcome, IngestStore, IngestUnit, JudgedPoll, JudgedSample,
    Judgement, MemoryReset, PollInput, ReportInput, ReportJudge, SampleInput,
};

/// How far an observation's time may be from the server's clock, once corrected by the clock
/// offset its agent reported. Older observations are a backlog too stale to judge by (the
/// staleness window has long passed); newer ones come from an agent whose clock is wrong and
/// that does not know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestWindow {
    pub past: SignedDuration,
    pub future: SignedDuration,
}

impl Default for IngestWindow {
    fn default() -> Self {
        Self {
            past: SignedDuration::from_mins(5),
            future: SignedDuration::from_secs(30),
        }
    }
}

/// A batch from one agent.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchInput {
    pub agent: AgentId,
    pub batch_id: Uuid,
    pub reports: Vec<ReportInput>,
}

/// What became of a batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    pub stored: Vec<EndpointId>,
    pub duplicates: Vec<EndpointId>,
    /// Endpoints whose session no longer holds the assignment, with the generation now
    /// current (`None`: assigned to nobody).
    pub fenced: Vec<(EndpointId, Option<i64>)>,
    pub refused_too_old: u32,
    pub refused_too_new: u32,
    pub changes: Vec<(EndpointId, StatusChange)>,
    /// Endpoints whose stored memory was set aside instead of decoded (ADR 0015), for the
    /// transport to log and count.
    pub memory_resets: Vec<MemoryReset>,
    /// Endpoints a newer build is judging, with the format it stored: their reports were not
    /// stored, and the transport answers 503 so the agent sends the batch again (the rest of
    /// it is then recognised as already stored).
    pub newer_format: Vec<(EndpointId, i64)>,
}

pub struct IngestService {
    store: Arc<dyn IngestStore>,
    agents: Arc<AgentService>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    window: IngestWindow,
}

impl std::fmt::Debug for IngestService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestService")
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

impl IngestService {
    pub fn new(
        store: Arc<dyn IngestStore>,
        agents: Arc<AgentService>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        window: IngestWindow,
    ) -> Self {
        Self {
            store,
            agents,
            clock,
            ids,
            window,
        }
    }

    /// Judges and stores each endpoint's report in its own transaction. A report whose session
    /// lost its assignment is fenced and nothing of it is written; the others are stored.
    /// Observations outside the time window (on the server's clock) are dropped and counted.
    /// The upload also counts as the agent's heartbeat, and it must come from an agent
    /// registered under the token.
    pub async fn ingest(
        &self,
        who: &AgentPrincipal,
        batch: BatchInput,
    ) -> Result<BatchOutcome, AppError> {
        // A second report of one endpoint would share the batch id and be taken for a retry
        // of the first: refused, as the transport refuses it, never dropped without a word.
        let mut endpoints = std::collections::HashSet::with_capacity(batch.reports.len());
        if let Some(twice) = batch
            .reports
            .iter()
            .find(|report| !endpoints.insert(report.endpoint_id))
        {
            return Err(ValidationError::new(
                "reports",
                format!(
                    "endpoint {} is reported twice in one batch",
                    twice.endpoint_id
                ),
            )
            .into());
        }
        self.agents.heartbeat(who, batch.agent, None).await?;
        let received_at = self.clock.now();
        let oldest = received_at
            .checked_sub(self.window.past)
            .unwrap_or(received_at);
        let newest = received_at
            .checked_add(self.window.future)
            .unwrap_or(received_at);
        let mut outcome = BatchOutcome::default();
        for report in batch.reports {
            let (report, refused) = within(report, oldest, newest);
            outcome.refused_too_old += refused.too_old;
            outcome.refused_too_new += refused.too_new;
            let Some(heard_at) = heard_at(&report, received_at) else {
                continue;
            };
            let endpoint = report.endpoint_id;
            let judge = TransportJudge { report: &report };
            let unit = IngestUnit {
                tenant: who.tenant,
                agent: batch.agent,
                batch_id: batch.batch_id,
                report: &report,
                received_at,
                heard_at,
            };
            match self.store.ingest(unit, &judge, self.ids.as_ref()).await? {
                IngestOutcome::Stored {
                    changes,
                    memory_reset,
                } => {
                    outcome.stored.push(endpoint);
                    outcome
                        .changes
                        .extend(changes.into_iter().map(|change| (endpoint, change)));
                    outcome.memory_resets.extend(memory_reset);
                }
                IngestOutcome::Duplicate => outcome.duplicates.push(endpoint),
                IngestOutcome::Fenced { current_generation } => {
                    outcome.fenced.push((endpoint, current_generation));
                }
                IngestOutcome::NewerFormat { stored_format } => {
                    outcome.newer_format.push((endpoint, stored_format));
                }
            }
        }
        Ok(outcome)
    }
}

/// An agent's time on the server's clock: minus the clock offset the agent reported (its
/// clock minus the server's, ADR 0013). An agent that reports none is taken at its word.
/// Observations keep their agent times everywhere else: the checks compare them with each
/// other, never with the server's clock.
pub fn on_server_clock(at: Timestamp, clock_offset: Option<SignedDuration>) -> Timestamp {
    clock_offset.map_or(at, |offset| at.checked_sub(offset).unwrap_or(at))
}

/// When the server heard the report's newest observation, on its own clock: the newest
/// observation as the state machine orders them (a ladder read and a sample when they start, a
/// rendition read when it completes) corrected by the agent's clock offset, and never later
/// than `received_at`, so an offset that overstates how far behind the agent runs cannot keep
/// the endpoint fresh beyond what reached the server. A retried batch's old observations give
/// an old time, so it never refreshes an endpoint it has no news of. `None` for an empty
/// report.
pub fn heard_at(report: &ReportInput, received_at: Timestamp) -> Option<Timestamp> {
    let polls = report.polls.iter().flat_map(|poll| {
        poll.ladder
            .iter()
            .map(|ladder| ladder.read.started_at)
            .chain(poll.renditions.iter().map(|read| read.read.completed_at()))
    });
    let newest = polls
        .chain(report.samples.iter().map(|sample| sample.sample.started_at))
        .max()?;
    Some(on_server_clock(newest, report.clock_offset).min(received_at))
}

#[derive(Debug, Clone, Copy, Default)]
struct Refused {
    too_old: u32,
    too_new: u32,
}

impl Refused {
    fn count(&mut self, at: Timestamp, oldest: Timestamp, newest: Timestamp) -> bool {
        if at < oldest {
            self.too_old += 1;
            false
        } else if at > newest {
            self.too_new += 1;
            false
        } else {
            true
        }
    }
}

/// The report without the observations outside `[oldest, newest]` (server times), and how
/// many were dropped. A round left without reads is dropped with them.
fn within(report: ReportInput, oldest: Timestamp, newest: Timestamp) -> (ReportInput, Refused) {
    let mut refused = Refused::default();
    let offset = report.clock_offset;
    let mut keep = |at: Timestamp| refused.count(on_server_clock(at, offset), oldest, newest);
    let polls = report
        .polls
        .into_iter()
        .filter_map(|poll| {
            let ladder = poll.ladder.filter(|ladder| keep(ladder.read.started_at));
            let renditions: Vec<_> = poll
                .renditions
                .into_iter()
                .filter(|read| keep(read.read.started_at))
                .collect();
            (ladder.is_some() || !renditions.is_empty()).then_some(PollInput { ladder, renditions })
        })
        .collect();
    let samples = report
        .samples
        .into_iter()
        .filter(|sample| keep(sample.sample.started_at))
        .collect();
    (
        ReportInput {
            polls,
            samples,
            ..report
        },
        refused,
    )
}

/// Judges a report with the transport checks and the endpoint's probe profile thresholds.
struct TransportJudge<'a> {
    report: &'a ReportInput,
}

impl ReportJudge for TransportJudge<'_> {
    fn judge(&self, state: &mut EndpointState, profile: ProfileKind) -> Judgement {
        judge_report(state, self.report, profile)
    }
}

/// The pure step of ingestion: applies the report to the state and describes what to store.
pub fn judge_report(
    state: &mut EndpointState,
    report: &ReportInput,
    profile: ProfileKind,
) -> Judgement {
    let thresholds = ProbeProfile::builtin(profile).thresholds;
    let observations = Observations {
        ladder_reads: report
            .polls
            .iter()
            .filter_map(|poll| poll.ladder.as_ref().map(|ladder| ladder.read.clone()))
            .collect(),
        rendition_reads: report
            .polls
            .iter()
            .flat_map(|poll| poll.renditions.iter().map(|read| read.read.clone()))
            .collect(),
        segment_samples: report
            .samples
            .iter()
            .map(|sample| sample.sample.clone())
            .collect(),
        clock_offset: report.clock_offset,
    };
    let before = state.status();
    let changes = state.apply(&observations, &CheckSet::transport(), &thresholds);
    // The status in force once an observation at `at` was judged. Changes are stamped with the
    // time of the observation that caused them, never earlier than the one before.
    let status_at = |at: Timestamp| -> Status {
        changes
            .iter()
            .take_while(|change| change.at <= at)
            .last()
            .map_or(before, |change| change.to)
    };
    let trusted_clock = thresholds.trusts_clock_offset(report.clock_offset);
    let polls = report
        .polls
        .iter()
        .filter_map(|poll| judge_poll(poll, trusted_clock, &status_at))
        .collect();
    let samples = report.samples.iter().map(judge_sample).collect();
    Judgement {
        polls,
        samples,
        changes,
    }
}

fn judge_poll(
    poll: &PollInput,
    trusted_clock: bool,
    status_at: &dyn Fn(Timestamp) -> Status,
) -> Option<JudgedPoll> {
    let starts = poll
        .ladder
        .iter()
        .map(|ladder| ladder.read.started_at)
        .chain(poll.renditions.iter().map(|read| read.read.started_at));
    let observed_at = starts.min()?;
    let judged_at = poll
        .ladder
        .iter()
        .map(|ladder| ladder.read.started_at)
        .chain(poll.renditions.iter().map(|read| read.read.completed_at()))
        .max()
        .unwrap_or(observed_at);
    let ladder_failed = poll
        .ladder
        .as_ref()
        .is_some_and(|ladder| matches!(ladder.read.outcome, LadderOutcome::Failed(_)));
    let failed_renditions = poll
        .renditions
        .iter()
        .filter(|read| matches!(read.read.outcome, ReadOutcome::Failed(_)))
        .count();
    // The live-edge lag as the check measures it, when the agent's clock can be trusted:
    // completion of the read minus the end of the newest segment.
    let max_lag = trusted_clock
        .then(|| {
            poll.renditions
                .iter()
                .filter_map(|read| match &read.read.outcome {
                    ReadOutcome::Ok(snapshot) => snapshot
                        .live_edge()
                        .map(|edge| read.read.completed_at().duration_since(edge)),
                    ReadOutcome::Failed(_) => None,
                })
                .max()
        })
        .flatten();
    Some(JudgedPoll {
        observed_at,
        status: status_at(judged_at),
        max_lag,
        failed_reads: u32::try_from(failed_renditions + usize::from(ladder_failed))
            .unwrap_or(u32::MAX),
        // Saturating: the protocol bounds each count, and a sum must still never wrap.
        bytes: poll
            .ladder
            .iter()
            .map(|ladder| ladder.bytes)
            .chain(poll.renditions.iter().map(|read| read.bytes))
            .fold(0, u64::saturating_add),
        ladder: poll.ladder.as_ref().map(|ladder| ladder.stored.clone()),
        renditions: poll
            .renditions
            .iter()
            .map(|read| read.stored.clone())
            .collect(),
    })
}

fn judge_sample(input: &SampleInput) -> JudgedSample {
    let sample = &input.sample;
    let (failure, time_to_first_byte, total, bytes) = match &sample.outcome {
        SampleOutcome::Downloaded {
            time_to_first_byte,
            total,
            bytes,
        } => (None, Some(*time_to_first_byte), Some(*total), *bytes),
        // What the request read before it failed is egress all the same.
        SampleOutcome::Failed(failure) => {
            let (kind, status) = match failure.kind {
                FailureKind::HttpStatus(status) => ("http_status", Some(status)),
                FailureKind::Timeout => ("timeout", None),
                FailureKind::Network => ("network", None),
                FailureKind::Blocked => ("blocked", None),
                FailureKind::TooLarge => ("too_large", None),
                FailureKind::Invalid => ("invalid", None),
            };
            (
                Some(json!({ "kind": kind, "status": status, "detail": failure.detail })),
                None,
                None,
                input.bytes,
            )
        }
    };
    JudgedSample {
        observed_at: sample.started_at,
        rendition: sample.rendition.as_str().to_owned(),
        sequence: sample.sequence,
        segment_duration: sample.segment_duration,
        failure,
        time_to_first_byte,
        total,
        bytes,
        speed_ratio: sample.speed_ratio(),
        request: input.request.clone(),
    }
}

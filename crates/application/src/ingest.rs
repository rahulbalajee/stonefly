//! Ingestion: an agent's batch of observations in, judged and stored per endpoint.
//!
//! Health is judged here, at ingestion, inside one transaction per endpoint and batch (master
//! plan 4.2): the store locks the endpoint's state row and calls a [`ReportJudge`], which runs
//! the pure state machine on the stored state. So the same observations give the same verdict
//! on any API replica, two replicas ingesting for one endpoint at once take turns on the row
//! and record each transition once, and nothing judged is lost between judging and writing.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesOrdered;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use stonefly_domain::ValidationError;
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, EndpointId};
use stonefly_domain::probe::{
    CheckSet, CheckSeverities, EndpointState, FailureKind, Judging, LadderOutcome, Observations,
    ProbeProfile, ProfileKind, ReadOutcome, SampleOutcome, SpecWarning, Status, StatusChange,
};
use uuid::Uuid;

use crate::AppError;
use crate::agents::{AgentPrincipal, AgentService};
use crate::monitoring::{IngestScrubber, Scrub};
use crate::ports::{
    Clock, IdGenerator, IngestOutcome, IngestStore, IngestUnit, JudgedPoll, JudgedSample,
    Judgement, MemoryReset, PollInput, RepoError, ReportInput, ReportJudge, SampleInput,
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
    /// Endpoints whose report was stored with its records withheld ([`Scrub::Withhold`]): their
    /// credential could not be opened to scrub them. For the transport to log and count.
    pub records_withheld: Vec<EndpointId>,
}

/// How many of one batch's reports are ingested at once unless set otherwise
/// ([`IngestService::with_batch_concurrency`]).
pub const DEFAULT_BATCH_CONCURRENCY: NonZeroUsize = match NonZeroUsize::new(4) {
    Some(limit) => limit,
    None => NonZeroUsize::MIN,
};

pub struct IngestService {
    store: Arc<dyn IngestStore>,
    agents: Arc<AgentService>,
    scrubber: Arc<IngestScrubber>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    window: IngestWindow,
    batch_concurrency: NonZeroUsize,
}

impl std::fmt::Debug for IngestService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestService")
            .field("window", &self.window)
            .field("batch_concurrency", &self.batch_concurrency)
            .finish_non_exhaustive()
    }
}

impl IngestService {
    /// `scrubber` makes every report safe to store before it is judged: required, so no
    /// ingestion stores what an agent sent as it came.
    pub fn new(
        store: Arc<dyn IngestStore>,
        agents: Arc<AgentService>,
        scrubber: Arc<IngestScrubber>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        window: IngestWindow,
    ) -> Self {
        Self {
            store,
            agents,
            scrubber,
            clock,
            ids,
            window,
            batch_concurrency: DEFAULT_BATCH_CONCURRENCY,
        }
    }

    /// Ingests up to `limit` of one batch's reports at once. Each report is still its own
    /// transaction on its own endpoint (one report per endpoint per batch), so running them side
    /// by side changes no endpoint's order of observations; the store's own limit bounds how many
    /// run across every batch in the process.
    pub fn with_batch_concurrency(mut self, limit: NonZeroUsize) -> Self {
        self.batch_concurrency = limit;
        self
    }

    /// Judges and stores each endpoint's report in its own transaction, up to the batch
    /// concurrency of them at once, and answers with every endpoint's outcome in the batch's
    /// order. A report whose session lost its assignment is fenced and nothing of it is written;
    /// the others are stored. Observations outside the time window (on the server's clock) are
    /// dropped and counted. The upload also counts as the agent's heartbeat, and it must come
    /// from an agent registered under the token.
    ///
    /// A report that fails (the database is unavailable, its transaction ran past its bound)
    /// does not stop the others: every report runs to its end, and the batch then answers the
    /// first failure in the batch's order, so the agent sends it again and the reports stored
    /// meanwhile are recognised as duplicates.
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
        let mut reports = Vec::with_capacity(batch.reports.len());
        for report in batch.reports {
            let (report, refused) = within(report, oldest, newest);
            outcome.refused_too_old += refused.too_old;
            outcome.refused_too_new += refused.too_new;
            if let Some(heard_at) = heard_at(&report, received_at) {
                reports.push((report, heard_at));
            }
        }
        let mut scrubs = self.scrubs(who.tenant, &reports).await?;
        // In the batch's order, up to the limit at once, each run to its end: reports start in
        // order as earlier ones finish, results are kept in order, and every one is awaited.
        let limit = self.batch_concurrency.get();
        let mut waiting = reports.into_iter();
        let mut running = FuturesOrdered::new();
        let mut endpoints = Vec::with_capacity(waiting.len());
        let mut withheld = Vec::with_capacity(waiting.len());
        let mut results = Vec::with_capacity(waiting.len());
        loop {
            while running.len() < limit {
                let Some((report, heard_at)) = waiting.next() else {
                    break;
                };
                endpoints.push(report.endpoint_id);
                let scrub = scrubs
                    .remove(&report.endpoint_id)
                    .unwrap_or_else(Scrub::nothing);
                withheld.push(matches!(scrub, Scrub::Withhold));
                let task = ReportTask {
                    store: self.store.clone(),
                    ids: self.ids.clone(),
                    tenant: who.tenant,
                    agent: batch.agent,
                    batch_id: batch.batch_id,
                    received_at,
                    heard_at,
                    report,
                    scrub,
                };
                // A task of its own: judging a report and decoding and encoding its endpoint's
                // memory are most of a report's work in this process, and on their own tasks
                // they spread over every runtime thread instead of taking turns on the one
                // this request runs on. A report also runs to its end, committed or rolled
                // back, if the request that brought it is dropped meanwhile.
                running.push_back(tokio::spawn(task.run()));
            }
            match running.next().await {
                Some(joined) => results.push(
                    joined.unwrap_or_else(|panicked| Err(RepoError::Other(Box::new(panicked)))),
                ),
                None => break,
            }
        }
        let mut failed = None;
        for ((endpoint, result), withheld) in endpoints.into_iter().zip(results).zip(withheld) {
            let stored = match result {
                Ok(stored) => stored,
                Err(err) => {
                    failed.get_or_insert(err);
                    continue;
                }
            };
            match stored {
                IngestOutcome::Stored {
                    changes,
                    memory_reset,
                } => {
                    outcome.stored.push(endpoint);
                    outcome
                        .changes
                        .extend(changes.into_iter().map(|change| (endpoint, change)));
                    outcome.memory_resets.extend(memory_reset);
                    if withheld {
                        outcome.records_withheld.push(endpoint);
                    }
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
        match failed {
            Some(err) => Err(err.into()),
            None => Ok(outcome),
        }
    }

    /// How each report's endpoint is scrubbed, from one read of which credential each uses:
    /// opened credentials are cached, so a batch costs that read, not an open per report.
    /// Every endpoint is asked for, those without an auth profile too: one that just left its
    /// profile still has that credential's values looked for a while.
    async fn scrubs(
        &self,
        tenant: TenantId,
        reports: &[(ReportInput, Timestamp)],
    ) -> Result<HashMap<EndpointId, Scrub>, AppError> {
        if reports.is_empty() {
            return Ok(HashMap::new());
        }
        let endpoints: Vec<EndpointId> = reports
            .iter()
            .map(|(report, _)| report.endpoint_id)
            .collect();
        let credentials: HashMap<EndpointId, (AuthProfileId, i64)> = self
            .store
            .credential_keys(tenant, &endpoints)
            .await?
            .into_iter()
            .map(|key| (key.endpoint, (key.profile, key.generation)))
            .collect();
        let mut scrubs = HashMap::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let credential = credentials.get(&endpoint).copied();
            let scrub = self.scrubber.scrub(tenant, endpoint, credential).await;
            scrubs.insert(endpoint, scrub);
        }
        Ok(scrubs)
    }
}

/// One report of a batch, with what its transaction needs, owned, so it can run on a task of
/// its own.
struct ReportTask {
    store: Arc<dyn IngestStore>,
    ids: Arc<dyn IdGenerator>,
    tenant: TenantId,
    agent: AgentId,
    batch_id: Uuid,
    received_at: Timestamp,
    heard_at: Timestamp,
    report: ReportInput,
    scrub: Scrub,
}

impl ReportTask {
    /// Scrubs the report, then judges it by the transport checks in its own transaction.
    async fn run(mut self) -> Result<IngestOutcome, RepoError> {
        scrub_report(&self.scrub, &mut self.report);
        let judge = TransportJudge {
            report: &self.report,
        };
        let unit = IngestUnit {
            tenant: self.tenant,
            agent: self.agent,
            batch_id: self.batch_id,
            report: &self.report,
            received_at: self.received_at,
            heard_at: self.heard_at,
        };
        self.store.ingest(unit, &judge, self.ids.as_ref()).await
    }
}

/// Makes a report safe to store, before it is judged (ADR 0015): each record stored as the
/// agent sent it, and the free text the state machine keeps, a failure's detail and a playlist
/// warning, which reach the endpoint's reason, checks and memory. The agent redacts all of it
/// first; this is the server's line behind it, with the values only the server holds.
pub fn scrub_report(scrub: &Scrub, report: &mut ReportInput) {
    if scrub.is_noop() {
        return;
    }
    let warnings = |warnings: &mut Vec<SpecWarning>| {
        for warning in warnings {
            scrub.text(&mut warning.message);
        }
    };
    for poll in &mut report.polls {
        if let Some(ladder) = &mut poll.ladder {
            scrub.record(&mut ladder.stored);
            match &mut ladder.read.outcome {
                LadderOutcome::Ok(snapshot) => warnings(&mut snapshot.spec_warnings),
                LadderOutcome::Failed(failure) => scrub.text(&mut failure.detail),
            }
        }
        for read in &mut poll.renditions {
            scrub.record(&mut read.stored);
            match &mut read.read.outcome {
                ReadOutcome::Ok(snapshot) => warnings(&mut snapshot.spec_warnings),
                ReadOutcome::Failed(failure) => scrub.text(&mut failure.detail),
            }
        }
    }
    for sample in &mut report.samples {
        match scrub {
            // The sample's request record as a whole: its URL, headers and redirects.
            Scrub::Withhold => sample.request = None,
            Scrub::Redact(_) => {
                if let Some(request) = &mut sample.request {
                    scrub.record(request);
                }
            }
        }
        if let SampleOutcome::Failed(failure) = &mut sample.sample.outcome {
            scrub.text(&mut failure.detail);
        }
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
    /// Whether an observation that starts at `start` and is judged at `judged` (a rendition
    /// read when it completes, anything else when it starts) lies within `[oldest, newest]`,
    /// counting it once when it does not: too old when it starts too early, else too new when
    /// it ends too late. The judged time is what moves the endpoint's clock and stamps its
    /// status changes, so a start inside the window is not enough.
    fn count(
        &mut self,
        start: Timestamp,
        judged: Timestamp,
        oldest: Timestamp,
        newest: Timestamp,
    ) -> bool {
        if start.min(judged) < oldest {
            self.too_old += 1;
            false
        } else if start.max(judged) > newest {
            self.too_new += 1;
            false
        } else {
            true
        }
    }
}

/// The report without the observations outside `[oldest, newest]` (server times), and how
/// many were dropped. A rendition read must start and complete inside it. A round left without
/// reads is dropped with them.
fn within(report: ReportInput, oldest: Timestamp, newest: Timestamp) -> (ReportInput, Refused) {
    let mut refused = Refused::default();
    let offset = report.clock_offset;
    let mut keep = |start: Timestamp, judged: Timestamp| {
        refused.count(
            on_server_clock(start, offset),
            on_server_clock(judged, offset),
            oldest,
            newest,
        )
    };
    let polls = report
        .polls
        .into_iter()
        .filter_map(|poll| {
            let ladder = poll
                .ladder
                .filter(|ladder| keep(ladder.read.started_at, ladder.read.started_at));
            let renditions: Vec<_> = poll
                .renditions
                .into_iter()
                .filter(|read| keep(read.read.started_at, read.read.completed_at()))
                .collect();
            (ladder.is_some() || !renditions.is_empty()).then_some(PollInput { ladder, renditions })
        })
        .collect();
    let samples = report
        .samples
        .into_iter()
        .filter(|sample| keep(sample.sample.started_at, sample.sample.started_at))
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

/// Judges a report with the transport checks, the endpoint's probe profile thresholds and its
/// profile's check severities.
struct TransportJudge<'a> {
    report: &'a ReportInput,
}

impl ReportJudge for TransportJudge<'_> {
    fn judge(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        severities: &CheckSeverities,
    ) -> Judgement {
        judge_report(state, self.report, profile, severities)
    }
}

/// The pure step of ingestion: applies the report to the state and describes what to store.
/// The thresholds are the built-in `profile` kind's; `severities` are the endpoint's profile's.
pub fn judge_report(
    state: &mut EndpointState,
    report: &ReportInput,
    profile: ProfileKind,
    severities: &CheckSeverities,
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
    let changes = state.apply(
        &observations,
        &Judging {
            checks: &CheckSet::transport(),
            thresholds: &thresholds,
            severities,
        },
    );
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

//! The uploader: what sessions observe, sent to the control plane in batches.
//!
//! Each endpoint's report is most of what a batch costs ingestion: a transaction of its own,
//! about the same whether it carries two observations or twenty (ADR 0015). So each endpoint's
//! observations gather into one report. A batch goes once the oldest observation waiting has
//! waited 2 s (`flush_after`), or as soon as 4 MiB wait, and reports the endpoints in the order
//! of their oldest observation, each with its window: everything it has waiting that arrived
//! within 2 s of its oldest (about 8 observations for eight renditions at a 2 s target
//! duration), up to the protocol's limit of observations a batch
//! ([`MAX_OBSERVATIONS_PER_BATCH`]) and 4 MiB. Endpoints that do not fit go in the next batch,
//! at once if their oldest has waited as long. A quiet agent is never more than 2 s late, and a
//! busy one sends about one report an endpoint every 2 s, not one for every few reads.
//!
//! In a backlog (after an outage, or while ingestion falls behind) an endpoint has more than its
//! window waiting, and its report runs on past the window, whole observations in order, until it
//! carries 20 (`report_observations`): a batch then drains the oldest observations of about 25
//! endpoints, the endpoints taking turns by the age of what each has waiting, so all of them
//! catch up together. A round with more reads than a batch holds goes as several rounds. One
//! batch is in flight at a time, so each endpoint's observations land in the order observed,
//! and a batch that failed is sent again as it was, under the same batch id, so an answer lost
//! on the way does not store it twice (ADR 0013). A 503 is retried the same way: ingestion
//! answers it when its connections stay taken, when a status change outlives its time bound,
//! and during a rollout for an endpoint whose stored memory has a newer format. Waits between
//! attempts back off with jitter.
//!
//! Through an outage the buffer keeps at most the last 5 minutes: older observations would be
//! refused as too old by ingestion anyway (the staleness window has long passed), so the
//! oldest go first, counted. Caps on the number buffered and on their bytes bound memory on a
//! busy agent the same way, and on a busy agent they are reached first: the defaults hold
//! 100,000 observations, 5 minutes up to about 330 a second (80 busy endpoints) and 80 s of
//! the worst-case 1,250 a second (ADR 0015, "The agent's upload buffer").
//!
//! A 413 is never the end of an observation: the batch goes again as two, a round alone as two
//! rounds, an observation alone without its request record; only one still too large then is
//! dropped, counted and logged.
//!
//! A 400 or 422 refuses the whole batch for what may be one observation (the server validates
//! every report before storing any, and refuses a value it does not know, as in a rolling
//! deploy where the agent reports a new kind of failure). The batch goes again as two, each
//! under a new id, and a round alone as two rounds, until the observation refused is alone; it
//! alone is dropped, counted and logged. A server refusing everything would take about twice a
//! batch's observations in requests per batch that way, so past [`MAX_ISOLATING_REFUSALS`]
//! refusals without a delivery, refused batches are dropped whole until one is delivered.
//! Other refusals (a 404 or 405: the wrong server or a bug) drop the batch whole.
//!
//! A 409 `stale_generation` lists sessions that no longer hold their assignment: the
//! supervisor stops them, their buffered observations are dropped, and the rest of the batch,
//! which was stored, counts as delivered.
//!
//! A batch reports each endpoint once, with one generation and one clock offset: ingestion
//! remembers a batch id per endpoint, so a second report of the endpoint in the same batch
//! would be answered as a duplicate and never stored. Each observation carries the offset
//! measured when it was made; an observation of another generation, or with an offset more
//! than [`OFFSET_AGREEMENT`] away from the report's, ends its endpoint's report, and it and
//! everything after it of that endpoint wait for the next batch, so nothing is reordered and
//! nothing is judged by another moment's clock.
//!
//! Nothing fresh goes ahead of a backlog: ingestion judges each endpoint's observations in the
//! order it receives them, and every endpoint has a backlog after an outage, so fresh
//! observations first would be judged before the older ones of the same endpoint.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jiff::SignedDuration;
use stonefly_protocol::{
    BatchReceipt, EndpointReport, FencedEndpoint, MAX_OBSERVATIONS_PER_BATCH, Poll,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::backoff::Backoff;
use crate::control::ControlError;
use crate::link::Link;
use crate::sink::{Item, ObservationSink, Observed, QueueDrops};
use crate::supervisor::{Event, Fence};

/// The default of `STONEFLY_AGENT_UPLOAD_BUFFER_BYTES`. A rendition read with its request
/// record is about 1 KB of JSON (986 B measured, 1.2 KB of heap), so the 100,000 observations
/// the count allows take about 94 MiB; this keeps them and bounds the buffer when observations
/// are larger than that.
pub const DEFAULT_BUFFER_BYTES: usize = 128 * 1024 * 1024;

/// Refusals as invalid without a delivery after which a refused batch is no longer halved to
/// find what was refused, but dropped whole. Derived from the protocol's limit of observations
/// a batch, which bounds both what is halved: a batch's entries (each at least one
/// observation) and a round alone (cut to a batch's limit, by `fit`). One search for a refused
/// observation is a refusal at each size the entries halve through down to the one entry, and
/// one at each size that entry halves through down to one read: at most twice the halvings
/// of the limit, and one (19 at 500). This allows two searches back to back, as two invalid
/// observations in one batch need. More than that means the server refuses everything this
/// agent sends, and halving would only multiply its requests.
pub const MAX_ISOLATING_REFUSALS: u32 = 2 * (2 * halvings(MAX_OBSERVATIONS_PER_BATCH) + 1);

/// How many halvings bring `count` things down to one: the base-2 logarithm, rounded up.
const fn halvings(count: usize) -> u32 {
    if count <= 1 {
        0
    } else {
        usize::BITS - (count - 1).leading_zeros()
    }
}

/// How far apart two clock offsets may be and still share a report. Offsets measured from
/// successive polls differ by a few milliseconds of network jitter, which must not cut every
/// batch in two; a step of the clock (NTP stepping it, a host waking from sleep) is seconds.
/// A tenth of the probe profile's `clock_offset_max` (1 s) leaves the report's offset within
/// 100 ms of each observation's.
pub const OFFSET_AGREEMENT: SignedDuration = SignedDuration::from_millis(100);

/// The default of [`UploaderSettings::report_observations`]. A report costs ingestion about the
/// same whatever it carries, so a backlog drains about as many times faster as its reports
/// are fuller. Measured with the ingestion benchmark (ADR 0015) on 300 busy endpoints, backlog
/// reports of up to 20 (16 on average, as rounds go whole) were taken at 7.3 to 8.1 times the
/// load and drained a 5-minute backlog in 39 to 42 s of ingestion; reports of up to 8, 6.2
/// times. More per report drains faster still (up to 40: 13.5 times) but makes each batch
/// fewer reports, and ingestion runs a batch's reports side by side, so a batch of a few long
/// reports takes as long as its longest.
pub const BACKLOG_REPORT_OBSERVATIONS: usize = 20;

/// How the uploader batches and buffers. The defaults are plan 4.2's, with each endpoint's
/// observations gathered into one report (ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploaderSettings {
    /// How long observations gather before they go: a batch goes once the oldest waiting has
    /// waited this long, and each endpoint's report takes what arrived within this long of its
    /// oldest (its window) whole.
    pub flush_after: Duration,
    /// The most observations one batch carries; held to the protocol's limit
    /// ([`MAX_OBSERVATIONS_PER_BATCH`]), which is the default.
    pub batch_observations: usize,
    /// While more of an endpoint's observations wait than its window (a backlog), its report
    /// takes more of them, whole and in order, until it carries this many.
    pub report_observations: usize,
    /// Observations older than this are dropped instead of sent: ingestion refuses them.
    pub keep_for: Duration,
    /// The most observations buffered; past it the oldest are dropped.
    pub max_buffered: usize,
    /// The most bytes buffered, counted as the JSON they are sent as; past it the oldest are
    /// dropped. Observations differ in size (a request record can hold kilobytes of URLs and
    /// headers), so a count alone does not bound memory.
    pub max_buffered_bytes: usize,
    /// A batch goes as soon as this many bytes wait; never more in one batch, unless one
    /// observation alone is larger. Half the server's default body limit (8 MiB).
    pub batch_bytes: usize,
    /// The first retry wait; it doubles on each failure up to `retry_max`.
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// How long a stopping agent tries to send what it still holds.
    pub drain_for: Duration,
}

impl Default for UploaderSettings {
    fn default() -> Self {
        Self {
            flush_after: Duration::from_secs(2),
            batch_observations: MAX_OBSERVATIONS_PER_BATCH,
            report_observations: BACKLOG_REPORT_OBSERVATIONS,
            keep_for: Duration::from_secs(5 * 60),
            max_buffered: 100_000,
            max_buffered_bytes: DEFAULT_BUFFER_BYTES,
            batch_bytes: 4 * 1024 * 1024,
            retry_min: Duration::from_secs(1),
            retry_max: Duration::from_secs(10),
            drain_for: Duration::from_secs(5),
        }
    }
}

/// Counts since start, in observations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadStats {
    /// Taken by the control plane (stored, or already stored under the same batch id).
    pub delivered: u64,
    /// Dropped before delivery: too old, the buffer full, refused for good, or lost before
    /// the uploader took them (the queue from the sessions full, or the uploader gone).
    pub dropped: u64,
    /// Dropped because their session was fenced.
    pub fenced: u64,
}

#[derive(Debug, Default)]
struct Counters {
    delivered: AtomicU64,
    dropped: AtomicU64,
    fenced: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct Uploader {
    link: Arc<Link>,
    events: mpsc::UnboundedSender<Event>,
    settings: UploaderSettings,
    counters: Arc<Counters>,
    /// What the sessions' sink dropped before the uploader took it.
    queue: QueueDrops,
}

impl Uploader {
    pub fn new(
        link: Arc<Link>,
        events: mpsc::UnboundedSender<Event>,
        settings: UploaderSettings,
    ) -> Self {
        Self {
            link,
            events,
            settings,
            counters: Arc::new(Counters::default()),
            queue: QueueDrops::default(),
        }
    }

    /// Counts what `sink` drops (its queue full, or this uploader gone) in these stats.
    #[must_use]
    pub fn counting_drops_of(mut self, sink: &ObservationSink) -> Self {
        self.queue = sink.drops();
        self
    }

    pub fn stats(&self) -> UploadStats {
        UploadStats {
            delivered: self.counters.delivered.load(Ordering::SeqCst),
            dropped: self
                .counters
                .dropped
                .load(Ordering::SeqCst)
                .saturating_add(self.queue.get()),
            fenced: self.counters.fenced.load(Ordering::SeqCst),
        }
    }

    /// Sends what arrives on `observations` until `stop` is cancelled or every session has
    /// gone, then tries for a few seconds to send what is left.
    pub async fn run(self, mut observations: mpsc::Receiver<Observed>, stop: CancellationToken) {
        let mut state = State::new(&self.settings);
        let mut sending: Option<JoinHandle<Result<BatchReceipt, ControlError>>> = None;
        let mut open = true;
        while open {
            let wake = match sending {
                Some(_) => None,
                None => state.wake(&self.settings),
            };
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                answered = join(&mut sending) => {
                    sending = None;
                    self.answered(&mut state, answered);
                }
                () = sleep_until(wake), if wake.is_some() => {
                    sending = self.send_next(&mut state);
                }
                received = observations.recv() => match received {
                    Some(observed) => self.push(&mut state, observed),
                    None => open = false,
                },
            }
        }
        self.drain(state, sending, observations).await;
    }

    /// The last attempts of a stopping agent: what is in flight, then what is buffered, for
    /// up to `drain_for`. What is still held after that is lost with the process; counted.
    async fn drain(
        &self,
        mut state: State,
        sending: Option<JoinHandle<Result<BatchReceipt, ControlError>>>,
        mut observations: mpsc::Receiver<Observed>,
    ) {
        let attempts = async {
            if let Some(handle) = sending {
                let answered = handle.await;
                self.answered(&mut state, answered);
            }
            loop {
                while let Ok(observed) = observations.try_recv() {
                    self.push(&mut state, observed);
                }
                if let Some(at) = state.retry_at {
                    tokio::time::sleep_until(at).await;
                }
                let Some(handle) = self.send_next(&mut state) else {
                    return;
                };
                let answered = handle.await;
                self.answered(&mut state, answered);
            }
        };
        let _ = tokio::time::timeout(self.settings.drain_for, attempts).await;
        let left = state.held();
        if left > 0 {
            tracing::warn!(
                observations = left,
                "stopping with observations not delivered"
            );
            self.dropped(left, "stopped");
        }
    }

    fn push(&self, state: &mut State, observed: Observed) {
        if state
            .fenced
            .get(&observed.endpoint_id)
            .is_some_and(|refused| observed.generation <= *refused)
        {
            self.fenced(observed.item.observation_count());
            return;
        }
        let at = Instant::now();
        for observed in fit(observed, batch_limit(&self.settings)) {
            state.hold_new(observed, at);
        }
        self.enforce_cap(state);
        self.prune(state, Instant::now());
    }

    /// Drops the oldest observations past the caps, in count and in bytes. Not while a batch
    /// is in flight: its observations are the oldest, and whether they are delivered is not
    /// known yet, so the caps wait for the answer (the buffer may exceed them by what arrives
    /// meanwhile).
    fn enforce_cap(&self, state: &mut State) {
        if state.in_flight {
            return;
        }
        while state.held.count > self.settings.max_buffered
            || state.held.bytes > self.settings.max_buffered_bytes
        {
            let Some(oldest) = state.pop_oldest() else {
                break;
            };
            self.dropped(oldest.count, "buffer_full");
        }
    }

    /// Drops what is too old to be judged: ingestion would refuse it.
    fn prune(&self, state: &mut State, now: Instant) {
        let old = |entry: &Entry| now.saturating_duration_since(entry.at) >= self.settings.keep_for;
        let mut gone: Vec<Entry> = Vec::new();
        // A batch in flight is left alone: it may be stored, and it is counted when answered.
        if !state.in_flight
            && let Some(pending) = state.pending.as_mut()
        {
            let (expired, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut pending.entries)
                .into_iter()
                .partition(|entry| old(entry));
            pending.entries = kept;
            gone.extend(expired);
        }
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.entries.is_empty())
        {
            state.pending = None;
            state.retry_at = None;
        }
        while state.buffer.oldest().is_some_and(old) {
            if let Some(entry) = state.buffer.pop_oldest() {
                gone.push(entry);
            }
        }
        if !gone.is_empty() {
            state.release(&gone);
            self.dropped(gone.iter().map(|entry| entry.count).sum(), "too_old");
        }
        metrics::gauge!("stonefly_agent_upload_buffered_observations").set(state.held.count as f64);
        metrics::gauge!("stonefly_agent_upload_buffered_bytes").set(state.held.bytes as f64);
    }

    /// Starts sending the pending batch, or a new one from the buffer.
    fn send_next(
        &self,
        state: &mut State,
    ) -> Option<JoinHandle<Result<BatchReceipt, ControlError>>> {
        let now = Instant::now();
        self.prune(state, now);
        if state.pending.is_none() {
            state.pending = state.take_batch(&Cut::of(&self.settings));
        }
        let pending = state.pending.as_ref()?;
        // The link sends it under the agent's id of the moment, so a batch held through a
        // registration goes under the new id, with the batch id it has kept.
        let (batch_id, reports) = (pending.batch_id, reports(&pending.entries));
        state.retry_at = None;
        state.in_flight = true;
        let link = self.link.clone();
        Some(tokio::spawn(async move {
            link.send_batch(batch_id, reports).await
        }))
    }

    fn answered(
        &self,
        state: &mut State,
        answered: Result<Result<BatchReceipt, ControlError>, tokio::task::JoinError>,
    ) {
        let result = match answered {
            Ok(result) => result,
            // The send task cannot panic short of a bug; the batch is tried again.
            Err(error) => Err(ControlError::Unavailable(format!(
                "the send failed: {error}"
            ))),
        };
        state.in_flight = false;
        let Some(pending) = state.pending.take() else {
            return;
        };
        // None of the batch is held any more, unless it is put back below.
        state.release(&pending.entries);
        match result {
            Ok(receipt) => {
                self.receipt(&receipt);
                self.delivered(state, pending.count());
            }
            Err(ControlError::StaleGeneration(stale)) => {
                self.receipt(&stale.receipt);
                let mut fenced_now = 0;
                for fenced in &stale.fenced {
                    self.fence(state, &pending, fenced, &mut fenced_now);
                }
                self.delivered(state, pending.count().saturating_sub(fenced_now));
            }
            Err(ControlError::TooLarge(detail)) => self.too_large(state, pending, &detail),
            Err(ControlError::Refused {
                status: status @ (400 | 422),
                code,
                detail,
            }) => self.invalid(state, pending, status, &code, &detail),
            Err(ControlError::Refused {
                status,
                code,
                detail,
            }) => {
                // Sending it again cannot help: a bug on one side. Dropped, loudly.
                tracing::error!(status, %code, %detail, "the control plane refused a batch: dropped");
                self.dropped(pending.count(), "refused");
                state.backoff.reset();
            }
            Err(
                error @ (ControlError::Unavailable(_)
                | ControlError::Unauthenticated
                | ControlError::UnknownAgent
                | ControlError::TooManyAgents(_)),
            ) => {
                if !state.failing {
                    tracing::warn!(%error, "observations cannot be delivered: buffering them and retrying");
                }
                state.failing = true;
                metrics::counter!("stonefly_agent_upload_failures_total").increment(1);
                let wait = state.backoff.next_wait();
                state.retry_at = Some(Instant::now() + wait);
                state.hold_pending(pending);
            }
        }
        self.enforce_cap(state);
    }

    /// A 413: nothing was stored. A batch of several entries goes again as two, each under a
    /// new id; one round alone goes as two rounds; one observation alone goes again without
    /// its request record, which is where a server's sizes go (URLs, redirects, headers). Only
    /// an observation still too large without it is dropped, counted.
    fn too_large(&self, state: &mut State, pending: Pending, detail: &str) {
        let mut entries = pending.entries;
        if entries.len() > 1 {
            tracing::warn!(%detail, "the batch was too large: splitting it");
            state.halve(entries);
            return;
        }
        let Some(entry) = entries.pop() else {
            return;
        };
        match shrink(entry) {
            Shrunk::Halves(halves) => {
                tracing::warn!(%detail, "one round too large to send: sending it as two");
                metrics::counter!("stonefly_agent_polls_split_total").increment(1);
                state.halves(*halves);
            }
            Shrunk::Trimmed(entry) => {
                tracing::warn!(
                    %detail,
                    "one observation too large to send: sending it without its request record"
                );
                metrics::counter!("stonefly_agent_observations_trimmed_total").increment(1);
                state.hold_pending(Pending::new(vec![entry]));
            }
            Shrunk::Unchanged(entry) => {
                tracing::error!(%detail, "one observation too large to send: dropped");
                self.dropped(entry.count, "too_large");
            }
        }
    }

    /// A 400 or 422: nothing was stored, and the server cannot take something in the batch.
    /// The batch goes again as two, each under a new id, then a round alone as two rounds,
    /// until what was refused is one observation, which is dropped. Past
    /// [`MAX_ISOLATING_REFUSALS`] without a delivery the batch is dropped whole instead.
    fn invalid(&self, state: &mut State, pending: Pending, status: u16, code: &str, detail: &str) {
        state.refusals = state.refusals.saturating_add(1);
        if state.refusals > MAX_ISOLATING_REFUSALS {
            if state.refusals == MAX_ISOLATING_REFUSALS + 1 {
                tracing::error!(
                    status, %code, %detail,
                    "the control plane refuses everything this agent sends: dropping refused \
                     batches whole until one is delivered"
                );
            }
            self.dropped(pending.count(), "refused");
            return;
        }
        let mut entries = pending.entries;
        if entries.len() > 1 {
            tracing::warn!(status, %code, %detail, "the control plane refused a batch: halving it to find what it refused");
            state.halve(entries);
            return;
        }
        let Some(entry) = entries.pop() else {
            return;
        };
        match halve(entry) {
            Ok(halves) => {
                metrics::counter!("stonefly_agent_polls_split_total").increment(1);
                state.halves(*halves);
            }
            Err(entry) => {
                tracing::error!(
                    status, %code, %detail,
                    endpoint_id = %entry.observed.endpoint_id,
                    "the control plane refused an observation: dropped"
                );
                self.dropped(entry.count, "invalid");
            }
        }
    }

    /// Stops a fenced session and drops what it still has buffered: everything of a
    /// generation up to the refused one, since generations only grow. The refused report was
    /// not stored whatever the generation now current: even when it equals the report's, the
    /// server refused it because another agent id holds that generation, a registration of
    /// this process the server has forgotten, so nothing of that generation can be stored.
    fn fence(
        &self,
        state: &mut State,
        pending: &Pending,
        fenced: &FencedEndpoint,
        fenced_now: &mut usize,
    ) {
        // A batch reports an endpoint under one generation (`take_batch`).
        let refused = pending
            .entries
            .iter()
            .filter(|entry| entry.observed.endpoint_id == fenced.endpoint_id)
            .map(|entry| entry.observed.generation)
            .max();
        let Some(refused) = refused else {
            return;
        };
        let stale = |entry: &Entry| {
            entry.observed.endpoint_id == fenced.endpoint_id && entry.observed.generation <= refused
        };
        let in_batch: usize = pending
            .entries
            .iter()
            .filter(|entry| stale(entry))
            .map(|entry| entry.count)
            .sum();
        *fenced_now += in_batch;
        let dropped = state.buffer.remove(fenced.endpoint_id, refused);
        state.release(&dropped);
        let buffered: usize = dropped.iter().map(|entry| entry.count).sum();
        self.fenced(in_batch + buffered);
        let entry = state.fenced.entry(fenced.endpoint_id).or_insert(refused);
        *entry = (*entry).max(refused);
        // The supervisor may be gone when the agent is stopping; nothing to stop then.
        let _ = self.events.send(Event::Fenced(Fence {
            endpoint_id: fenced.endpoint_id,
            refused,
            current_generation: fenced.current_generation,
        }));
    }

    fn delivered(&self, state: &mut State, count: usize) {
        if state.failing {
            tracing::info!("observations are delivered again");
        }
        state.failing = false;
        state.refusals = 0;
        state.backoff.reset();
        self.counters
            .delivered
            .fetch_add(u64::try_from(count).unwrap_or(u64::MAX), Ordering::SeqCst);
        metrics::counter!("stonefly_agent_observations_delivered_total")
            .increment(u64::try_from(count).unwrap_or(u64::MAX));
    }

    fn receipt(&self, receipt: &BatchReceipt) {
        if receipt.refused_too_new > 0 {
            // The agent's clock is ahead of the server's by over 30 s.
            tracing::warn!(
                observations = receipt.refused_too_new,
                "ingestion refused observations from the future: this host's clock is wrong"
            );
        }
        metrics::counter!("stonefly_agent_observations_refused_total", "reason" => "too_old")
            .increment(u64::from(receipt.refused_too_old));
        metrics::counter!("stonefly_agent_observations_refused_total", "reason" => "too_new")
            .increment(u64::from(receipt.refused_too_new));
    }

    fn dropped(&self, count: usize, reason: &'static str) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.counters.dropped.fetch_add(count, Ordering::SeqCst);
        metrics::counter!("stonefly_agent_observations_dropped_total", "reason" => reason)
            .increment(count);
    }

    fn fenced(&self, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.counters.fenced.fetch_add(count, Ordering::SeqCst);
        metrics::counter!("stonefly_agent_observations_dropped_total", "reason" => "fenced")
            .increment(count);
    }
}

/// The most observations one batch carries, and the most one round is cut to: the setting,
/// within the protocol's limit.
fn batch_limit(settings: &UploaderSettings) -> usize {
    settings
        .batch_observations
        .clamp(1, MAX_OBSERVATIONS_PER_BATCH)
}

/// How the next batch is cut: from the settings, within the protocol's limit.
#[derive(Debug, Clone, Copy)]
struct Cut {
    /// The most observations of the batch.
    observations: usize,
    /// The most bytes of the batch.
    bytes: usize,
    /// The most observations a report takes past its window.
    report: usize,
    /// An endpoint's window: what arrived within this long of its oldest goes whole.
    window: Duration,
}

impl Cut {
    fn of(settings: &UploaderSettings) -> Self {
        Self {
            observations: batch_limit(settings),
            bytes: settings.batch_bytes,
            report: settings.report_observations.max(1),
            window: settings.flush_after,
        }
    }
}

/// One observation as the buffer holds it: when it arrived and in which order, and its size
/// in observations and in bytes of JSON.
#[derive(Debug)]
struct Entry {
    at: Instant,
    /// Arrival order: the parts of one observation (a round cut or halved) share it.
    seq: u64,
    count: usize,
    bytes: usize,
    observed: Observed,
}

impl Entry {
    fn new(observed: Observed, at: Instant, seq: u64) -> Self {
        Self {
            at,
            seq,
            count: observed.item.observation_count(),
            bytes: json_size(&observed.item),
            observed,
        }
    }
}

/// The size of an item's JSON, counted without building it.
fn json_size(item: &Item) -> usize {
    let mut counter = Counter(0);
    // Writing to a counter cannot fail, and the protocol's types always serialise.
    let _ = match item {
        Item::Poll(poll) => serde_json::to_writer(&mut counter, poll),
        Item::Sample(sample) => serde_json::to_writer(&mut counter, sample),
    };
    counter.0
}

struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An observation as batches can carry it: a round with more reads than one batch holds goes
/// as several rounds, the ladder read with the first, never dropped for its size. Counted:
/// the server stores a row per round, so it is visible as more rows. The checks judge each
/// read on its own, in time order (ADR 0012), so how a round is cut changes no verdict.
fn fit(observed: Observed, most: usize) -> Vec<Observed> {
    let Item::Poll(poll) = observed.item else {
        return vec![observed];
    };
    let mut parts = Vec::new();
    let mut rest = poll;
    while observation_count(&rest) > most {
        let (first, second) = split_poll(rest, most);
        parts.push(first);
        rest = second;
    }
    parts.push(rest);
    if parts.len() > 1 {
        tracing::warn!(
            endpoint_id = %observed.endpoint_id,
            rounds = parts.len(),
            "a round with more reads than a batch holds: sending it as several"
        );
        metrics::counter!("stonefly_agent_polls_split_total").increment(1);
    }
    parts
        .into_iter()
        .map(|poll| Observed {
            endpoint_id: observed.endpoint_id,
            generation: observed.generation,
            item: Item::Poll(poll),
            clock_offset: observed.clock_offset,
        })
        .collect()
}

fn observation_count(poll: &Poll) -> usize {
    usize::from(poll.ladder.is_some()) + poll.renditions.len()
}

/// Splits a round so the first part holds `first` observations (at least one), the ladder
/// read first when the round had one.
fn split_poll(mut poll: Poll, first: usize) -> (Poll, Poll) {
    let ladder = usize::from(poll.ladder.is_some());
    let take = first
        .max(1)
        .saturating_sub(ladder)
        .min(poll.renditions.len());
    let rest = poll.renditions.split_off(take);
    (
        poll,
        Poll {
            ladder: None,
            renditions: rest,
        },
    )
}

/// What a 413 makes of one entry.
enum Shrunk {
    /// A round of several observations, as two rounds.
    Halves(Box<(Entry, Entry)>),
    /// One observation without its request record.
    Trimmed(Entry),
    /// Nothing left to make smaller.
    Unchanged(Entry),
}

fn shrink(entry: Entry) -> Shrunk {
    match halve(entry) {
        Ok(halves) => Shrunk::Halves(halves),
        Err(entry) => {
            let Entry {
                at, seq, observed, ..
            } = entry;
            let Observed {
                endpoint_id,
                generation,
                mut item,
                clock_offset,
            } = observed;
            let trimmed = trim(&mut item);
            let entry = Entry::new(
                Observed {
                    endpoint_id,
                    generation,
                    item,
                    clock_offset,
                },
                at,
                seq,
            );
            if trimmed {
                Shrunk::Trimmed(entry)
            } else {
                Shrunk::Unchanged(entry)
            }
        }
    }
}

/// A round of several observations as two rounds, the ladder read with the first; anything
/// else back as it was.
#[expect(
    clippy::result_large_err,
    reason = "the error is the entry handed back whole, not a failure"
)]
fn halve(entry: Entry) -> Result<Box<(Entry, Entry)>, Entry> {
    let Entry {
        at, seq, observed, ..
    } = entry;
    let Observed {
        endpoint_id,
        generation,
        item,
        clock_offset,
    } = observed;
    let part = |item: Item| {
        Entry::new(
            Observed {
                endpoint_id,
                generation,
                item,
                clock_offset,
            },
            at,
            seq,
        )
    };
    match item {
        Item::Poll(poll) if observation_count(&poll) > 1 => {
            let half = observation_count(&poll).div_ceil(2);
            let (first, second) = split_poll(poll, half);
            Ok(Box::new((
                part(Item::Poll(first)),
                part(Item::Poll(second)),
            )))
        }
        Item::Poll(_) | Item::Sample(_) => Err(part(item)),
    }
}

/// Takes the request records out of an item; `true` when it had any.
fn trim(item: &mut Item) -> bool {
    match item {
        Item::Sample(sample) => sample.request.take().is_some(),
        Item::Poll(poll) => {
            let mut trimmed = poll
                .ladder
                .as_mut()
                .is_some_and(|ladder| ladder.request.take().is_some());
            for read in &mut poll.renditions {
                trimmed |= read.request.take().is_some();
            }
            trimmed
        }
    }
}

/// The batch being sent: its entries, under the id it keeps until it is delivered.
#[derive(Debug)]
struct Pending {
    batch_id: Uuid,
    entries: Vec<Entry>,
}

impl Pending {
    fn new(entries: Vec<Entry>) -> Self {
        Self {
            batch_id: Uuid::now_v7(),
            entries,
        }
    }

    fn count(&self) -> usize {
        self.entries.iter().map(|entry| entry.count).sum()
    }
}

/// What the buffer and the pending batch hold together.
#[derive(Debug, Default, Clone, Copy)]
struct Held {
    count: usize,
    bytes: usize,
}

/// What waits to be sent: each endpoint's observations in the order they arrived, and the
/// endpoints in the order of the oldest each has waiting. A batch takes each endpoint's from
/// the front of its queue, the endpoints with the oldest first, without scanning what it
/// leaves; the age limit and the caps drop the oldest of all, the front of the first endpoint.
#[derive(Debug, Default)]
struct Buffer {
    queues: HashMap<Uuid, VecDeque<Entry>>,
    /// Every endpoint with observations waiting, keyed by the arrival of its oldest.
    order: BTreeSet<(u64, Uuid)>,
}

impl Buffer {
    fn push_back(&mut self, entry: Entry) {
        let endpoint = entry.observed.endpoint_id;
        let queue = self.queues.entry(endpoint).or_default();
        if queue.is_empty() {
            self.order.insert((entry.seq, endpoint));
        }
        queue.push_back(entry);
    }

    /// Puts an entry taken from the front back there: older than all its endpoint holds.
    fn push_front(&mut self, entry: Entry) {
        let endpoint = entry.observed.endpoint_id;
        let queue = self.queues.entry(endpoint).or_default();
        if let Some(front) = queue.front() {
            self.order.remove(&(front.seq, endpoint));
        }
        self.order.insert((entry.seq, endpoint));
        queue.push_front(entry);
    }

    fn front(&self, endpoint: Uuid) -> Option<&Entry> {
        self.queues.get(&endpoint).and_then(VecDeque::front)
    }

    fn pop_front(&mut self, endpoint: Uuid) -> Option<Entry> {
        let queue = self.queues.get_mut(&endpoint)?;
        let entry = queue.pop_front()?;
        self.order.remove(&(entry.seq, endpoint));
        match queue.front() {
            Some(next) => {
                self.order.insert((next.seq, endpoint));
            }
            None => {
                self.queues.remove(&endpoint);
            }
        }
        Some(entry)
    }

    /// The observation that arrived first of all those waiting.
    fn oldest(&self) -> Option<&Entry> {
        let (_, endpoint) = self.order.first()?;
        self.front(*endpoint)
    }

    fn pop_oldest(&mut self) -> Option<Entry> {
        let (_, endpoint) = *self.order.first()?;
        self.pop_front(endpoint)
    }

    /// The endpoints with observations waiting, the one whose oldest arrived first first.
    fn endpoints(&self) -> Vec<Uuid> {
        self.order.iter().map(|(_, endpoint)| *endpoint).collect()
    }

    /// Takes out everything of `endpoint` of a generation up to `refused`.
    fn remove(&mut self, endpoint: Uuid, refused: i64) -> Vec<Entry> {
        let Some(queue) = self.queues.remove(&endpoint) else {
            return Vec::new();
        };
        if let Some(front) = queue.front() {
            self.order.remove(&(front.seq, endpoint));
        }
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = queue
            .into_iter()
            .partition(|entry| entry.observed.generation <= refused);
        if let Some(front) = kept.first() {
            self.order.insert((front.seq, endpoint));
            self.queues.insert(endpoint, kept.into());
        }
        gone
    }
}

/// The report of one endpoint a batch is taking: what decides whether its next observation
/// goes in it too.
struct Report {
    generation: i64,
    clock_offset: Option<SignedDuration>,
    count: usize,
    /// The end of the endpoint's window: its oldest's arrival and the flush interval.
    window_ends: Instant,
}

impl Report {
    fn open(entry: &Entry, cut: &Cut) -> Self {
        Self {
            generation: entry.observed.generation,
            clock_offset: entry.observed.clock_offset,
            count: entry.count,
            window_ends: entry.at + cut.window,
        }
    }

    /// Whether `next` of the same endpoint goes in this report: the same generation, an offset
    /// that agrees, and inside the window or, past it (a backlog), while the report carries
    /// fewer than the cut's report limit.
    fn takes(&self, next: &Entry, cut: &Cut) -> bool {
        next.observed.generation == self.generation
            && offsets_agree(self.clock_offset, next.observed.clock_offset)
            && (next.at <= self.window_ends || self.count + next.count <= cut.report)
    }
}

#[derive(Debug)]
struct State {
    buffer: Buffer,
    /// The arrival order the next observation takes.
    next_seq: u64,
    pending: Option<Pending>,
    held: Held,
    retry_at: Option<Instant>,
    /// Whether the pending batch is being sent: then nothing is dropped from it.
    in_flight: bool,
    backoff: Backoff,
    failing: bool,
    /// Refusals as invalid since the last delivery.
    refusals: u32,
    /// Endpoints fenced, with the newest generation refused.
    fenced: HashMap<Uuid, i64>,
}

impl State {
    fn new(settings: &UploaderSettings) -> Self {
        Self {
            buffer: Buffer::default(),
            next_seq: 0,
            pending: None,
            held: Held::default(),
            retry_at: None,
            in_flight: false,
            backoff: Backoff::new(settings.retry_min, settings.retry_max),
            failing: false,
            refusals: 0,
            fenced: HashMap::new(),
        }
    }

    fn held(&self) -> usize {
        self.held.count
    }

    fn hold(&mut self, entry: &Entry) {
        self.held.count = self.held.count.saturating_add(entry.count);
        self.held.bytes = self.held.bytes.saturating_add(entry.bytes);
    }

    fn release(&mut self, entries: &[Entry]) {
        for entry in entries {
            self.held.count = self.held.count.saturating_sub(entry.count);
            self.held.bytes = self.held.bytes.saturating_sub(entry.bytes);
        }
    }

    /// Holds an observation that just arrived, after everything waiting.
    fn hold_new(&mut self, observed: Observed, at: Instant) {
        let entry = Entry::new(observed, at, self.next_seq);
        self.next_seq += 1;
        self.hold(&entry);
        self.buffer.push_back(entry);
    }

    fn hold_front(&mut self, entry: Entry) {
        self.hold(&entry);
        self.buffer.push_front(entry);
    }

    /// A refused batch of several entries as two: the first half goes next under a new id,
    /// the second waits at the front of its endpoints' queues.
    fn halve(&mut self, mut entries: Vec<Entry>) {
        let rest = entries.split_off(entries.len() / 2);
        for entry in rest.into_iter().rev() {
            self.hold_front(entry);
        }
        self.hold_pending(Pending::new(entries));
    }

    /// One refused entry as two: the first goes next, the second waits at the front.
    fn halves(&mut self, (first, second): (Entry, Entry)) {
        self.hold_front(second);
        self.hold_pending(Pending::new(vec![first]));
    }

    fn hold_pending(&mut self, pending: Pending) {
        for entry in &pending.entries {
            self.hold(entry);
        }
        self.pending = Some(pending);
    }

    /// When the next batch goes: the retry of the pending one, at once when a full batch's
    /// bytes wait, once the oldest observation has waited `flush_after` (so each endpoint's
    /// window has gathered), or never while nothing waits.
    fn wake(&self, settings: &UploaderSettings) -> Option<Instant> {
        if self.pending.is_some() {
            return Some(self.retry_at.unwrap_or_else(Instant::now));
        }
        if self.held.bytes >= settings.batch_bytes {
            return Some(Instant::now());
        }
        self.buffer
            .oldest()
            .map(|oldest| oldest.at + settings.flush_after)
    }

    /// Takes the next batch: the endpoints whose oldest observation arrived first first, each
    /// one report of its observations from the oldest on, while [`Report::takes`] them, until
    /// the next would take the batch past the cut's observations or bytes (at least one
    /// entry, however large). An endpoint's observations a report leaves stay at the front of
    /// its queue, so its order never changes.
    fn take_batch(&mut self, cut: &Cut) -> Option<Pending> {
        let mut entries = Vec::new();
        let (mut count, mut bytes) = (0_usize, 0_usize);
        'endpoints: for endpoint in self.buffer.endpoints() {
            let mut report: Option<Report> = None;
            while let Some(next) = self.buffer.front(endpoint) {
                if report
                    .as_ref()
                    .is_some_and(|report| !report.takes(next, cut))
                {
                    continue 'endpoints;
                }
                if !entries.is_empty()
                    && (count + next.count > cut.observations
                        || bytes.saturating_add(next.bytes) > cut.bytes)
                {
                    break 'endpoints;
                }
                let Some(entry) = self.buffer.pop_front(endpoint) else {
                    break;
                };
                match report.as_mut() {
                    Some(report) => report.count += entry.count,
                    None => report = Some(Report::open(&entry, cut)),
                }
                count += entry.count;
                bytes = bytes.saturating_add(entry.bytes);
                entries.push(entry);
            }
        }
        (!entries.is_empty()).then(|| Pending::new(entries))
    }

    /// Removes the oldest held observation: the pending batch's first, else the buffer's.
    fn pop_oldest(&mut self) -> Option<Entry> {
        let entry = match &mut self.pending {
            Some(pending) if !pending.entries.is_empty() => Some(pending.entries.remove(0)),
            Some(_) | None => self.buffer.pop_oldest(),
        };
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.entries.is_empty())
        {
            self.pending = None;
            self.retry_at = None;
        }
        if let Some(entry) = &entry {
            self.release(std::slice::from_ref(entry));
        }
        entry
    }
}

/// Whether two observations' clock offsets may share a report: both unmeasured, or both
/// measured within [`OFFSET_AGREEMENT`] of each other.
fn offsets_agree(report: Option<SignedDuration>, observation: Option<SignedDuration>) -> bool {
    match (report, observation) {
        (None, None) => true,
        (Some(report), Some(observation)) => {
            report.saturating_sub(observation).abs() <= OFFSET_AGREEMENT
        }
        (None, Some(_)) | (Some(_), None) => false,
    }
}

/// The batch's reports: one per endpoint (`take_batch` keeps one generation of each), in the
/// order first seen, each with its rounds and samples oldest first, and the clock offset of
/// its first observation, which every other is within [`OFFSET_AGREEMENT`] of.
fn reports(entries: &[Entry]) -> Vec<EndpointReport> {
    let mut reports: Vec<EndpointReport> = Vec::new();
    for entry in entries {
        let observed = &entry.observed;
        let index = match reports.iter().position(|report| {
            report.endpoint_id == observed.endpoint_id && report.generation == observed.generation
        }) {
            Some(index) => index,
            None => {
                reports.push(EndpointReport {
                    endpoint_id: observed.endpoint_id,
                    generation: observed.generation,
                    clock_offset: observed.clock_offset,
                    polls: Vec::new(),
                    samples: Vec::new(),
                });
                reports.len() - 1
            }
        };
        let Some(report) = reports.get_mut(index) else {
            continue;
        };
        match &observed.item {
            Item::Poll(poll) => report.polls.push(poll.clone()),
            Item::Sample(sample) => report.samples.push(sample.clone()),
        }
    }
    reports
}

/// The answer of the send in flight; never ready while none is.
async fn join(
    sending: &mut Option<JoinHandle<Result<BatchReceipt, ControlError>>>,
) -> Result<Result<BatchReceipt, ControlError>, tokio::task::JoinError> {
    match sending {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halvings_round_the_logarithm_up() {
        let cases = [
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 2),
            (65, 7),
            (500, 9),
            (512, 9),
            (513, 10),
        ];
        for (count, expected) in cases {
            assert_eq!(halvings(count), expected, "{count}");
        }
    }
}

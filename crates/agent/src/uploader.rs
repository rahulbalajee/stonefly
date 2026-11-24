//! The uploader: what sessions observe, sent to the control plane in batches.
//!
//! A batch goes when 200 observations are waiting or when the oldest has waited 2 s, so a busy
//! agent sends full batches and a quiet one is never more than 2 s late. One batch is in
//! flight at a time, so batches land in the order observed, and a batch that failed is sent
//! again as it was, under the same batch id, so an answer lost on the way does not store it
//! twice (ADR 0013). Waits between attempts back off with jitter.
//!
//! Through an outage the buffer keeps the last 5 minutes: older observations would be refused
//! as too old by ingestion anyway (the staleness window has long passed), so the oldest go
//! first, counted. A cap on the number buffered bounds memory on a busy agent the same way.
//!
//! A 409 `stale_generation` lists sessions that no longer hold their assignment: the
//! supervisor stops them, their buffered observations are dropped, and the rest of the batch,
//! which was stored, counts as delivered.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use stonefly_protocol::{
    BatchReceipt, EndpointReport, FencedEndpoint, MAX_OBSERVATIONS_PER_BATCH, ObservationBatch,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::backoff::Backoff;
use crate::control::ControlError;
use crate::link::Link;
use crate::sink::{Item, Observed};
use crate::supervisor::Event;

/// How the uploader batches and buffers. The defaults are plan 4.2's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploaderSettings {
    /// The longest an observation waits for company before its batch goes.
    pub flush_after: Duration,
    /// A batch goes as soon as this many observations wait; never more in one batch.
    pub batch_observations: usize,
    /// Observations older than this are dropped instead of sent: ingestion refuses them.
    pub keep_for: Duration,
    /// The most observations buffered; past it the oldest are dropped.
    pub max_buffered: usize,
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
            batch_observations: 200,
            keep_for: Duration::from_secs(5 * 60),
            max_buffered: 100_000,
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
    /// Dropped before delivery: too old, the buffer full, or refused for good.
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
        }
    }

    pub fn stats(&self) -> UploadStats {
        UploadStats {
            delivered: self.counters.delivered.load(Ordering::SeqCst),
            dropped: self.counters.dropped.load(Ordering::SeqCst),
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
        let count = observed.item.observation_count();
        if state
            .fenced
            .get(&observed.endpoint_id)
            .is_some_and(|refused| observed.generation <= *refused)
        {
            self.fenced(count);
            return;
        }
        state.held_count += count;
        state.buffer.push_back(Entry {
            at: Instant::now(),
            count,
            observed,
        });
        self.enforce_cap(state);
        self.prune(state, Instant::now());
    }

    /// Drops the oldest observations past the cap. Not while a batch is in flight: its
    /// observations are the oldest, and whether they are delivered is not known yet, so the
    /// cap waits for the answer (the buffer may exceed it by what arrives meanwhile).
    fn enforce_cap(&self, state: &mut State) {
        if state.in_flight {
            return;
        }
        while state.held_count > self.settings.max_buffered {
            let Some(oldest) = state.pop_oldest() else {
                break;
            };
            self.dropped(oldest.count, "buffer_full");
        }
    }

    /// Drops what is too old to be judged: ingestion would refuse it.
    fn prune(&self, state: &mut State, now: Instant) {
        let old = |entry: &Entry| now.saturating_duration_since(entry.at) >= self.settings.keep_for;
        let mut dropped = 0;
        // A batch in flight is left alone: it may be stored, and it is counted when answered.
        if let Some(pending) = state.pending.as_mut().filter(|_| !state.in_flight) {
            pending.entries.retain(|entry| {
                let keep = !old(entry);
                if !keep {
                    dropped += entry.count;
                }
                keep
            });
            if pending.entries.is_empty() {
                state.pending = None;
                state.retry_at = None;
            }
        }
        while state.buffer.front().is_some_and(old) {
            if let Some(entry) = state.buffer.pop_front() {
                dropped += entry.count;
            }
        }
        if dropped > 0 {
            state.held_count = state.held_count.saturating_sub(dropped);
            self.dropped(dropped, "too_old");
        }
        metrics::gauge!("stonefly_agent_upload_buffered_observations").set(state.held_count as f64);
    }

    /// Starts sending the pending batch, or a new one from the buffer.
    fn send_next(
        &self,
        state: &mut State,
    ) -> Option<JoinHandle<Result<BatchReceipt, ControlError>>> {
        let now = Instant::now();
        self.prune(state, now);
        if state.pending.is_none() {
            state.pending = state.take_batch(self.settings.batch_observations);
        }
        let pending = state.pending.as_ref()?;
        let batch = ObservationBatch {
            agent_id: self.link.agent_id(),
            batch_id: pending.batch_id,
            reports: reports(&pending.entries, self.link.offset().get()),
        };
        state.retry_at = None;
        state.in_flight = true;
        let link = self.link.clone();
        Some(tokio::spawn(async move { link.send_batch(&batch).await }))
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
            Err(ControlError::TooLarge(detail)) => {
                state.held_count = state.held_count.saturating_sub(pending.count());
                if pending.entries.len() > 1 {
                    // Nothing was stored: send it as two batches, each under a new id.
                    tracing::warn!(%detail, "the batch was too large: splitting it");
                    let mut entries = pending.entries;
                    let rest = entries.split_off(entries.len() / 2);
                    for entry in rest.into_iter().rev() {
                        state.held_count += entry.count;
                        state.buffer.push_front(entry);
                    }
                    let pending = Pending::new(entries);
                    state.held_count += pending.count();
                    state.pending = Some(pending);
                } else {
                    tracing::error!(%detail, "one observation too large to send: dropped");
                    self.dropped(pending.count(), "too_large");
                }
            }
            Err(ControlError::Refused {
                status,
                code,
                detail,
            }) => {
                // Sending it again cannot help: a bug on one side. Dropped, loudly.
                tracing::error!(status, %code, %detail, "the control plane refused a batch: dropped");
                state.held_count = state.held_count.saturating_sub(pending.count());
                self.dropped(pending.count(), "refused");
                state.backoff.reset();
            }
            Err(
                error @ (ControlError::Unavailable(_)
                | ControlError::Unauthenticated
                | ControlError::UnknownAgent),
            ) => {
                if !state.failing {
                    tracing::warn!(%error, "observations cannot be delivered: buffering them and retrying");
                }
                state.failing = true;
                metrics::counter!("stonefly_agent_upload_failures_total").increment(1);
                let wait = state.backoff.next_wait();
                state.retry_at = Some(Instant::now() + wait);
                state.pending = Some(pending);
            }
        }
        self.enforce_cap(state);
    }

    /// Stops a fenced session and drops what it still has buffered: everything of a
    /// generation up to the refused one, since generations only grow.
    fn fence(
        &self,
        state: &mut State,
        pending: &Pending,
        fenced: &FencedEndpoint,
        fenced_now: &mut usize,
    ) {
        let refused = pending
            .entries
            .iter()
            .filter(|entry| entry.observed.endpoint_id == fenced.endpoint_id)
            .filter(|entry| fenced.current_generation != Some(entry.observed.generation))
            .map(|entry| entry.observed.generation)
            .max();
        let Some(refused) = refused else {
            return;
        };
        let in_batch: usize = pending
            .entries
            .iter()
            .filter(|entry| {
                entry.observed.endpoint_id == fenced.endpoint_id
                    && entry.observed.generation <= refused
            })
            .map(|entry| entry.count)
            .sum();
        *fenced_now += in_batch;
        let before = state.buffer.len();
        let mut buffered = 0;
        state.buffer.retain(|entry| {
            let stale = entry.observed.endpoint_id == fenced.endpoint_id
                && entry.observed.generation <= refused;
            if stale {
                buffered += entry.count;
            }
            !stale
        });
        debug_assert!(state.buffer.len() <= before);
        state.held_count = state.held_count.saturating_sub(in_batch + buffered);
        self.fenced(in_batch + buffered);
        let entry = state.fenced.entry(fenced.endpoint_id).or_insert(refused);
        *entry = (*entry).max(refused);
        // The supervisor may be gone when the agent is stopping; nothing to stop then.
        let _ = self.events.send(Event::Fenced(fenced.clone()));
    }

    fn delivered(&self, state: &mut State, count: usize) {
        state.held_count = state.held_count.saturating_sub(count);
        if state.failing {
            tracing::info!("observations are delivered again");
        }
        state.failing = false;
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

/// One buffered observation and when it arrived.
#[derive(Debug)]
struct Entry {
    at: Instant,
    count: usize,
    observed: Observed,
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

#[derive(Debug)]
struct State {
    buffer: VecDeque<Entry>,
    pending: Option<Pending>,
    /// Observations held, in the pending batch and the buffer.
    held_count: usize,
    retry_at: Option<Instant>,
    /// Whether the pending batch is being sent: then nothing is dropped from it.
    in_flight: bool,
    backoff: Backoff,
    failing: bool,
    /// Endpoints fenced, with the newest generation refused.
    fenced: HashMap<Uuid, i64>,
}

impl State {
    fn new(settings: &UploaderSettings) -> Self {
        Self {
            buffer: VecDeque::new(),
            pending: None,
            held_count: 0,
            retry_at: None,
            in_flight: false,
            backoff: Backoff::new(settings.retry_min, settings.retry_max),
            failing: false,
            fenced: HashMap::new(),
        }
    }

    fn held(&self) -> usize {
        self.held_count
    }

    /// When the next batch goes: the retry of the pending one, at once when a full batch
    /// waits, when the oldest has waited long enough, or never while nothing waits.
    fn wake(&self, settings: &UploaderSettings) -> Option<Instant> {
        if self.pending.is_some() {
            return Some(self.retry_at.unwrap_or_else(Instant::now));
        }
        let buffered = self.held_count;
        if buffered >= settings.batch_observations {
            return Some(Instant::now());
        }
        self.buffer
            .front()
            .map(|oldest| oldest.at + settings.flush_after)
    }

    /// Takes the oldest observations, up to `most` (at least one entry, however large).
    fn take_batch(&mut self, most: usize) -> Option<Pending> {
        let most = most.clamp(1, MAX_OBSERVATIONS_PER_BATCH);
        let mut entries = Vec::new();
        let mut count = 0;
        while let Some(next) = self.buffer.front() {
            if !entries.is_empty() && count + next.count > most {
                break;
            }
            count += next.count;
            if let Some(entry) = self.buffer.pop_front() {
                entries.push(entry);
            }
        }
        (!entries.is_empty()).then(|| Pending::new(entries))
    }

    /// Removes the oldest held observation: the pending batch's first, else the buffer's.
    fn pop_oldest(&mut self) -> Option<Entry> {
        let entry = match &mut self.pending {
            Some(pending) if !pending.entries.is_empty() => Some(pending.entries.remove(0)),
            Some(_) | None => self.buffer.pop_front(),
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
            self.held_count = self.held_count.saturating_sub(entry.count);
        }
        entry
    }
}

/// The batch's reports: one per endpoint and generation, in the order first seen, each with
/// its rounds and samples oldest first.
fn reports(entries: &[Entry], clock_offset: Option<jiff::SignedDuration>) -> Vec<EndpointReport> {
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
                    clock_offset,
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

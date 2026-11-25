//! The uploader: what sessions observe, sent to the control plane in batches.
//!
//! A batch goes when 200 observations (or 4 MiB of them) are waiting or when the oldest has
//! waited 2 s, so a busy agent sends full batches and a quiet one is never more than 2 s late.
//! When more than 200 wait (a backlog after an outage, or what arrived while the previous
//! batch was in flight), a batch takes up to the protocol's 500: each endpoint's report is
//! most of what a batch costs ingestion (a transaction of its own), so larger batches drain a
//! backlog in fewer of them. Measured against a plane costing what ingestion costs, the first
//! observation made after a 5-minute outage of an agent of 50 busy endpoints was stored 146 s
//! after the plane came back at 200 a batch, 67 s at up to 500. A round with more reads than
//! 200 goes as several rounds. One batch is in flight at a time, so batches land in the order
//! observed, and a batch that failed is sent again as it was, under the same batch id, so an
//! answer lost on the way does not store it twice (ADR 0013). A 503 is retried the same way:
//! ingestion answers it when its connections stay taken, when a status change outlives its
//! time bound, and during a rollout for an endpoint whose stored memory has a newer format.
//! Waits between attempts back off with jitter.
//!
//! Through an outage the buffer keeps the last 5 minutes: older observations would be refused
//! as too old by ingestion anyway (the staleness window has long passed), so the oldest go
//! first, counted. Caps on the number buffered and on their bytes bound memory on a busy agent
//! the same way.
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
//! measured when it was made; an observation whose endpoint is already in the batch under
//! another generation, or with an offset more than [`OFFSET_AGREEMENT`] away from the
//! report's, ends the batch and goes first in the next, so nothing is reordered and nothing is
//! judged by another moment's clock.
//!
//! Nothing fresh goes ahead of a backlog: ingestion judges each endpoint's observations in the
//! order it receives them, and every endpoint has a backlog after an outage, so fresh
//! observations first would be judged before the older ones of the same endpoint.

use std::collections::{HashMap, VecDeque};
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
/// record is about 0.9 KB of JSON, so the 100,000 observations the count allows take about
/// 90 MB; this keeps them and bounds the buffer when observations are larger than that.
pub const DEFAULT_BUFFER_BYTES: usize = 128 * 1024 * 1024;

/// Refusals as invalid without a delivery after which a refused batch is no longer halved to
/// find what was refused, but dropped whole. Isolating one observation in a full batch takes
/// at most one refusal per halving: 9 halvings of 500 observations, then 7 of a round of 65
/// reads (the ladder and 64 renditions), 16 in all; this allows two such searches back to back,
/// as two invalid observations in one batch need. More than that means the server refuses
/// everything this agent sends, and halving would only multiply its requests.
pub const MAX_ISOLATING_REFUSALS: u32 = 32;

/// How far apart two clock offsets may be and still share a report. Offsets measured from
/// successive polls differ by a few milliseconds of network jitter, which must not cut every
/// batch in two; a step of the clock (NTP stepping it, a host waking from sleep) is seconds.
/// A tenth of the probe profile's `clock_offset_max` (1 s) leaves the report's offset within
/// 100 ms of each observation's.
pub const OFFSET_AGREEMENT: SignedDuration = SignedDuration::from_millis(100);

/// How the uploader batches and buffers. The defaults are plan 4.2's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploaderSettings {
    /// The longest an observation waits for company before its batch goes.
    pub flush_after: Duration,
    /// A batch goes as soon as this many observations wait.
    pub batch_observations: usize,
    /// The most one batch takes when more wait (a backlog after an outage, or what arrived
    /// while the previous batch was in flight); within the protocol's limit.
    pub backlog_observations: usize,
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
            batch_observations: 200,
            backlog_observations: MAX_OBSERVATIONS_PER_BATCH,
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
            state.hold_back(Entry::new(observed, at));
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
        while state.buffer.front().is_some_and(old) {
            if let Some(entry) = state.buffer.pop_front() {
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
            state.pending =
                state.take_batch(backlog_limit(&self.settings), self.settings.batch_bytes);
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
        let (dropped, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut state.buffer)
            .into_iter()
            .partition(stale);
        state.buffer = kept.into();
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

/// How many observations waiting send a batch, and the most one round is cut to: the
/// setting, within the protocol's limit.
fn batch_limit(settings: &UploaderSettings) -> usize {
    settings
        .batch_observations
        .clamp(1, MAX_OBSERVATIONS_PER_BATCH)
}

/// The most observations one batch takes: the backlog setting, within the protocol's limit.
fn backlog_limit(settings: &UploaderSettings) -> usize {
    settings
        .backlog_observations
        .clamp(1, MAX_OBSERVATIONS_PER_BATCH)
}

/// One observation as the buffer holds it: when it arrived, and its size in observations and
/// in bytes of JSON.
#[derive(Debug)]
struct Entry {
    at: Instant,
    count: usize,
    bytes: usize,
    observed: Observed,
}

impl Entry {
    fn new(observed: Observed, at: Instant) -> Self {
        Self {
            at,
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
            let Entry { at, observed, .. } = entry;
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
    let Entry { at, observed, .. } = entry;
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

#[derive(Debug)]
struct State {
    buffer: VecDeque<Entry>,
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
            buffer: VecDeque::new(),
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

    fn hold_back(&mut self, entry: Entry) {
        self.hold(&entry);
        self.buffer.push_back(entry);
    }

    fn hold_front(&mut self, entry: Entry) {
        self.hold(&entry);
        self.buffer.push_front(entry);
    }

    /// A refused batch of several entries as two: the first half goes next under a new id,
    /// the second waits at the front of the buffer.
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

    /// When the next batch goes: the retry of the pending one, at once when a full batch
    /// waits (in observations or in bytes), when the oldest has waited long enough, or never
    /// while nothing waits.
    fn wake(&self, settings: &UploaderSettings) -> Option<Instant> {
        if self.pending.is_some() {
            return Some(self.retry_at.unwrap_or_else(Instant::now));
        }
        if self.held.count >= settings.batch_observations || self.held.bytes >= settings.batch_bytes
        {
            return Some(Instant::now());
        }
        self.buffer
            .front()
            .map(|oldest| oldest.at + settings.flush_after)
    }

    /// Takes the oldest observations, up to `most` and `most_bytes` (at least one entry,
    /// however large), stopping before one whose endpoint the batch already reports under
    /// another generation or another clock offset ([`OFFSET_AGREEMENT`]).
    fn take_batch(&mut self, most: usize, most_bytes: usize) -> Option<Pending> {
        let mut entries = Vec::new();
        let (mut count, mut bytes) = (0_usize, 0_usize);
        // Each endpoint the batch reports: its generation and its report's clock offset.
        let mut reported: HashMap<Uuid, (i64, Option<SignedDuration>)> = HashMap::new();
        while let Some(next) = self.buffer.front() {
            if !entries.is_empty()
                && (count + next.count > most || bytes.saturating_add(next.bytes) > most_bytes)
            {
                break;
            }
            let observed = &next.observed;
            if let Some((generation, offset)) = reported.get(&observed.endpoint_id)
                && (*generation != observed.generation
                    || !offsets_agree(*offset, observed.clock_offset))
            {
                break;
            }
            reported
                .entry(observed.endpoint_id)
                .or_insert((observed.generation, observed.clock_offset));
            count += next.count;
            bytes = bytes.saturating_add(next.bytes);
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

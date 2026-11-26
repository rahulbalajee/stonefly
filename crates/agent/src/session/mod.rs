//! A probe session: one endpoint read like a careful player for as long as the agent holds its
//! assignment (ADR 0004, plan 4.2).
//!
//! [`plan`] decides when each playlist is read and what is sampled; this module does the
//! reading through the [`Http`] port, turns each answer into the protocol's facts with the
//! manifest reader of the endpoint's format, and hands them to the uploader tagged with the
//! session's generation. Nothing here judges: the server's state machine does (ADR 0015).
//!
//! **Rounds.** The playlists due at one moment, the ladder among them when it is due, are read
//! together, each in a task of its own, and reported as one round (one row on the server) when
//! the last of them answers or when the round's wait runs out ([`Plan::round_wait`]: half its
//! quickest target duration), whichever comes first. A read that answers after that is
//! reported alone when it answers. So a playlist that trickles its body until its budget runs
//! out delays no other playlist's reads, and no other's report by more than the wait; the
//! checks judge every read on its own, in time order (ADR 0012), and a round of any subset of
//! reads is judged the same. One round is open at a time: a new one first reports what the
//! previous one has read.

mod plan;

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use jiff::SignedDuration;
use stonefly_application::ports::Clock;
use stonefly_domain::probe as domain;
use stonefly_infra_http::{Fetch, Redaction, RequestKind};
use stonefly_infra_media::{LadderView, ManifestReader, ManifestView};
use stonefly_protocol::{Assignment, LadderRead, Poll, RenditionRead, Sample, Source};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use self::plan::{Plan, PlanSettings, Playlist, RoundRead, SampleOrder, Target};
use crate::backoff::Backoff;
use crate::http::{Http, PLAYLIST_FETCHES_PER_SESSION, PlaylistSlots, Requester, record_fetch};
use crate::ladder;
use crate::records::request_record;
use crate::registry::{Registries, Unusable};
use crate::sink::{Item, ObservationSink, Observed};
use crate::supervisor::SessionFactory;

/// How sessions run. The defaults are plan 4.2's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSettings {
    /// How often the ladder is read again while it reads well.
    pub ladder_every: Duration,
    /// The target duration assumed until a playlist states its own.
    pub default_target: Duration,
    /// Segment downloads one session runs at once, raised to one per rendition it reads; a
    /// sample due beyond it is skipped and counted, so a slow CDN cannot pile up downloads.
    /// Each rendition may hold an equal share ([`sample_slot_free`]).
    pub max_samples_in_flight: usize,
    /// The most new segments one read samples under `every new segment`.
    pub max_new_segments: usize,
    /// The most renditions of one ladder a session reads ([`crate::ladder`]).
    pub max_renditions: usize,
    /// Playlist fetches one session runs at once ([`PLAYLIST_FETCHES_PER_SESSION`]).
    pub playlist_fetches_at_once: usize,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            ladder_every: Duration::from_secs(30),
            default_target: Duration::from_secs(6),
            max_samples_in_flight: 8,
            max_new_segments: 4,
            max_renditions: ladder::DEFAULT_MAX_RENDITIONS,
            playlist_fetches_at_once: PLAYLIST_FETCHES_PER_SESSION,
        }
    }
}

/// Starts probe sessions: the supervisor's [`SessionFactory`] in production.
pub struct ProbeSessions {
    registries: Arc<Registries>,
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    sink: ObservationSink,
    settings: SessionSettings,
    slots: PlaylistSlots,
}

impl std::fmt::Debug for ProbeSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeSessions")
            .field("registries", &self.registries)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl ProbeSessions {
    pub fn new(
        registries: Arc<Registries>,
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
        sink: ObservationSink,
        settings: SessionSettings,
    ) -> Self {
        Self {
            registries,
            http,
            clock,
            sink,
            settings,
            slots: PlaylistSlots::default(),
        }
    }

    /// Sessions take their playlist fetches from these slots, shared with the rest of the
    /// agent. Without it the sessions have [`PlaylistSlots::default`] of their own.
    #[must_use]
    pub fn sharing(mut self, slots: PlaylistSlots) -> Self {
        self.slots = slots;
        self
    }
}

impl SessionFactory for ProbeSessions {
    /// Runs the session in a task of its own, inside one that restarts it after a panic or a
    /// failure of its own (a bug in one session must not blind the agent to that stream for
    /// good) and ends when `stop` is cancelled.
    fn start(&self, assignment: Assignment, stop: CancellationToken) -> JoinHandle<()> {
        let parts = Parts {
            registries: self.registries.clone(),
            http: self.http.clone(),
            clock: self.clock.clone(),
            sink: self.sink.clone(),
            settings: self.settings,
            slots: self.slots.clone(),
        };
        tokio::spawn(async move {
            let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
            loop {
                let run = tokio::spawn(run(parts.clone(), assignment.clone(), stop.clone()));
                let failure = match run.await {
                    Ok(None) => return,
                    Ok(Some(failure)) => failure,
                    Err(error) => error.to_string(),
                };
                tracing::error!(
                    endpoint_id = %assignment.endpoint_id,
                    error = %failure,
                    "the probe session failed; restarting it"
                );
                metrics::counter!("stonefly_agent_session_panics_total").increment(1);
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(backoff.next_wait()) => {}
                }
            }
        })
    }
}

#[derive(Clone)]
struct Parts {
    registries: Arc<Registries>,
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    sink: ObservationSink,
    settings: SessionSettings,
    slots: PlaylistSlots,
}

/// The first wait before preparing an unusable assignment again; it doubles on each failure.
const UNUSABLE_RETRY_FIRST: Duration = Duration::from_secs(2);

/// The longest wait between attempts at an unusable assignment. An assignment that can never
/// be probed as it is reports a failed read at each attempt, and 10 s (5 to 10 with jitter)
/// keeps those reports inside the server's 15 s staleness window, so the endpoint shows the
/// reason instead of turning unknown between them. A resolver that is down is asked again
/// within 10 s of coming back, and at most every few seconds per endpoint while it is down.
const UNUSABLE_RETRY_MOST: Duration = Duration::from_secs(10);

/// Runs one session until `stop`; `Some` with why when it failed and must start again.
///
/// An assignment this agent cannot probe is tried again with backoff, and what is reported
/// depends on whether that may pass (ADR 0012, "Down needs evidence"):
///
/// - [`Unusable::Transient`]: the resolver, or the service behind it, is unavailable or too
///   slow. That says nothing about the stream, which may well play, so nothing is reported:
///   the endpoint reads unknown once the server's staleness window passes, never down, and
///   the reason is in this agent's log and `stonefly_agent_sessions_unusable_total`.
/// - [`Unusable::Permanent`]: a format, source kind or credential this agent cannot use, a
///   stored URL that does not parse. It will not pass until the assignment changes, so it is
///   reported as a failed read of the endpoint's URL, kind invalid, saying why, and the
///   endpoint reads down with that reason. The server's validation refuses these when an
///   endpoint is saved, so only one saved before a rule changed, or an agent of another
///   build, gets here.
async fn run(parts: Parts, assignment: Assignment, stop: CancellationToken) -> Option<String> {
    let mut backoff = Backoff::new(UNUSABLE_RETRY_FIRST, UNUSABLE_RETRY_MOST);
    let mut reported: Option<String> = None;
    let session = loop {
        let prepared = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            prepared = Session::prepare(parts.clone(), assignment.clone()) => prepared,
        };
        let unusable = match prepared {
            Ok(session) => break session,
            Err(unusable) => unusable,
        };
        // Logged when the reason first shows or changes, not at every attempt.
        let new = reported.as_deref() != Some(unusable.reason());
        match &unusable {
            Unusable::Transient(_) => {
                if new {
                    tracing::warn!(
                        endpoint_id = %assignment.endpoint_id,
                        reason = %unusable,
                        "this agent cannot probe the assignment for now; nothing is reported, so \
                         the endpoint reads unknown until it can. Trying again"
                    );
                }
            }
            Unusable::Permanent(_) => {
                if new {
                    tracing::error!(
                        endpoint_id = %assignment.endpoint_id,
                        reason = %unusable,
                        "this agent cannot probe the assignment; trying again"
                    );
                }
                report_unusable(&parts, &assignment, &unusable);
            }
        }
        metrics::counter!("stonefly_agent_sessions_unusable_total").increment(1);
        reported = Some(unusable.reason().to_owned());
        tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            () = tokio::time::sleep(backoff.next_wait()) => {}
        }
    };
    if reported.is_some() {
        tracing::info!(
            endpoint_id = %assignment.endpoint_id,
            "the assignment can be probed now"
        );
    }
    session.run(stop).await
}

/// A failed read of the endpoint's URL saying why it can never be probed as it is. Nothing
/// was requested.
fn report_unusable(parts: &Parts, assignment: &Assignment, unusable: &Unusable) {
    let read = domain::LadderRead {
        started_at: parts.clock.now(),
        outcome: domain::LadderOutcome::Failed(domain::FetchFailure::new(
            domain::FailureKind::Invalid,
            format!("not probed: this agent cannot use the assignment: {unusable}"),
        )),
    };
    parts.sink.emit(Observed {
        endpoint_id: assignment.endpoint_id,
        generation: assignment.generation,
        item: Item::Poll(Poll {
            ladder: Some(LadderRead::from_domain(&read, None)),
            renditions: Vec::new(),
        }),
        // Stamped by the sink.
        clock_offset: None,
    });
}

/// A playlist read that answered.
struct Done {
    round: u64,
    playlist: Playlist,
    started: Instant,
    fetch: Fetch,
}

/// The round being read: what it has read so far and how many reads it still waits for.
struct Round {
    id: u64,
    report_by: Instant,
    waiting: usize,
    poll: Poll,
}

struct Session {
    endpoint_id: Uuid,
    generation: i64,
    source: Source,
    url: Url,
    refresh_at: Option<Instant>,
    requester: Arc<Requester>,
    reader: &'static dyn ManifestReader,
    plan: Plan,
    reads: JoinSet<Done>,
    samples: JoinSet<()>,
    /// The rendition of each segment download under way, by task.
    downloads: HashMap<tokio::task::Id, domain::RenditionKey>,
    round: Option<Round>,
    rounds: u64,
    parts: Parts,
}

impl Session {
    async fn prepare(parts: Parts, assignment: Assignment) -> Result<Self, Unusable> {
        let reader = parts.registries.reader(&assignment.format)?;
        let resolved = parts.registries.resolve(&assignment.source).await?;
        // Bound to the endpoint's scheme: an https endpoint's credential never goes over http.
        let scheme = assignment
            .credential
            .as_ref()
            .map(|credential| {
                parts
                    .registries
                    .credential(credential, &assignment.allowed_hosts, &resolved.url)
            })
            .transpose()?;
        let plan = Plan::new(
            assignment.probe.renditions,
            assignment.probe.sampling,
            PlanSettings {
                ladder_every: parts.settings.ladder_every,
                default_target: parts.settings.default_target,
                max_new_segments: parts.settings.max_new_segments,
            },
        );
        Ok(Self {
            endpoint_id: assignment.endpoint_id,
            generation: assignment.generation,
            source: assignment.source,
            url: resolved.url,
            refresh_at: resolved.refresh_after.map(|after| Instant::now() + after),
            requester: Arc::new(Requester::new(
                parts.http.clone(),
                parts.clock.clone(),
                scheme,
                parts.slots.clone(),
                parts.settings.playlist_fetches_at_once,
            )),
            reader,
            plan,
            reads: JoinSet::new(),
            samples: JoinSet::new(),
            downloads: HashMap::new(),
            round: None,
            rounds: 0,
            parts,
        })
    }

    /// Reads until `stop`. `Some` with why when a read's task failed (a bug): the session
    /// starts again rather than wait forever for a read that will never answer.
    async fn run(mut self, stop: CancellationToken) -> Option<String> {
        let failure = loop {
            let wake = self.plan.next_wake(Instant::now());
            let report_by = self.round.as_ref().map(|round| round.report_by);
            tokio::select! {
                biased;
                () = stop.cancelled() => break None,
                Some(joined) = self.reads.join_next(), if !self.reads.is_empty() => {
                    match joined {
                        Ok(done) => self.finished(done),
                        Err(error) => break Some(format!("a playlist read failed: {error}")),
                    }
                }
                () = sleep_until(report_by), if report_by.is_some() => self.report_round(),
                () = sleep_until(wake), if wake.is_some() => self.start_due().await,
            }
        };
        // Reads and downloads under way belong to the stopped assignment; their reports
        // would be fenced.
        self.reads.abort_all();
        self.samples.abort_all();
        failure
    }

    /// Starts reading every playlist that is due, as one round.
    async fn start_due(&mut self) {
        self.refresh_source(Instant::now()).await;
        let now = Instant::now();
        let due = self.plan.due(now, &self.url);
        if due.is_empty() {
            return;
        }
        self.report_round();
        self.rounds += 1;
        let id = self.rounds;
        self.round = Some(Round {
            id,
            report_by: now + self.plan.round_wait(&due),
            waiting: due.len(),
            poll: Poll {
                ladder: None,
                renditions: Vec::new(),
            },
        });
        let mut unresolvable = Vec::new();
        for playlist in due {
            let url = match &playlist {
                Playlist::Ladder => self.url.clone(),
                Playlist::Rendition(target) => target.url.clone(),
                Playlist::Unresolvable(key) => {
                    unresolvable.push(key.clone());
                    continue;
                }
            };
            let pace = self.plan.pace(&playlist);
            let requester = self.requester.clone();
            self.reads.spawn(async move {
                let fetch = requester.fetch(&url, RequestKind::Playlist, pace).await;
                Done {
                    round: id,
                    playlist,
                    started: now,
                    fetch,
                }
            });
        }
        // Nothing to request: each is a failed read of this round at once, after the fetches
        // have started, so the round cannot be reported before they are counted.
        for key in unresolvable {
            let read = self.unresolvable_read(now, key);
            self.report(id, None, Some(read));
        }
    }

    /// The read of a rendition whose URI does not resolve against the ladder's URL: invalid,
    /// nothing requested, saying why without quoting the URI (it may carry a token).
    fn unresolvable_read(&mut self, started: Instant, key: domain::RenditionKey) -> RenditionRead {
        self.plan.unresolvable(started, &key);
        metrics::counter!("stonefly_agent_unresolvable_renditions_total").increment(1);
        let read = domain::RenditionRead {
            rendition: key,
            started_at: self.parts.clock.now(),
            elapsed: SignedDuration::ZERO,
            outcome: domain::ReadOutcome::Failed(domain::FetchFailure::new(
                domain::FailureKind::Invalid,
                "the ladder lists this rendition at a URI that does not resolve against the \
                 ladder's URL, so it cannot be requested",
            )),
        };
        RenditionRead::from_domain(&read, None)
    }

    /// One read answered: what it says goes to the plan and into its round.
    fn finished(&mut self, done: Done) {
        let Done {
            round,
            playlist,
            started,
            fetch,
        } = done;
        let (ladder, rendition) = match playlist {
            Playlist::Ladder => self.ladder_read(started, &fetch),
            Playlist::Rendition(target) => self.rendition_read(started, target, &fetch),
            // Never fetched: reported as it falls due, in `start_due`.
            Playlist::Unresolvable(key) => (None, Some(self.unresolvable_read(started, key))),
        };
        self.report(round, ladder, rendition);
    }

    /// Adds a read to its round, which is reported once it waits for no other; a read whose
    /// round was reported without it is reported alone.
    fn report(&mut self, round: u64, ladder: Option<LadderRead>, rendition: Option<RenditionRead>) {
        match &mut self.round {
            Some(open) if open.id == round => {
                if ladder.is_some() {
                    open.poll.ladder = ladder;
                }
                open.poll.renditions.extend(rendition);
                open.waiting = open.waiting.saturating_sub(1);
                if open.waiting == 0 {
                    self.report_round();
                }
            }
            Some(_) | None => {
                metrics::counter!("stonefly_agent_late_reads_total").increment(1);
                self.emit_poll(Poll {
                    ladder,
                    renditions: rendition.into_iter().collect(),
                });
            }
        }
    }

    /// Reports the open round with what it has read, if anything.
    fn report_round(&mut self) {
        if let Some(round) = self.round.take() {
            self.emit_poll(round.poll);
        }
    }

    fn emit_poll(&self, poll: Poll) {
        if poll.ladder.is_some() || !poll.renditions.is_empty() {
            self.emit(Item::Poll(poll));
        }
    }

    /// The endpoint's URL read: as a ladder, or as the stream's only rendition when that is
    /// what it turned out to be.
    fn ladder_read(
        &mut self,
        started: Instant,
        fetch: &Fetch,
    ) -> (Option<LadderRead>, Option<RenditionRead>) {
        let request = Some(request_record(&fetch.record));
        let failure = match &fetch.outcome {
            Err(failure) => failure.clone(),
            Ok(body) => match self.reader.view(body) {
                Ok(ManifestView::Ladder(view)) => {
                    let view = ladder::within(view, self.parts.settings.max_renditions);
                    // Renditions are relative to where the ladder came from, after redirects.
                    self.plan.ladder_read(started, fetch.final_url(), &view);
                    return (Some(ladder_ok(fetch, &view)), None);
                }
                Ok(ManifestView::Rendition(_)) if self.plan.is_unknown() => {
                    // The endpoint is a rendition's own playlist: one rendition, no ladder.
                    if let Some(key) = direct_key(&self.url) {
                        self.plan.became_direct(key.clone());
                        let target = Target {
                            key,
                            url: self.url.clone(),
                        };
                        return self.rendition_read(started, target, fetch);
                    }
                    domain::FetchFailure::new(
                        domain::FailureKind::Invalid,
                        "a media playlist at a URL that names no file to key it by",
                    )
                }
                Ok(ManifestView::Rendition(_)) => domain::FetchFailure::new(
                    domain::FailureKind::Invalid,
                    "a media playlist where the multivariant playlist was",
                ),
                Err(unreadable) => domain::FetchFailure::from(unreadable),
            },
        };
        let read = domain::LadderRead {
            started_at: fetch.record.started_at,
            outcome: domain::LadderOutcome::Failed(failure),
        };
        self.plan.ladder_failed(started);
        (Some(LadderRead::from_domain(&read, request)), None)
    }

    /// The protocol's read of one rendition; the plan learns of it and its samples start. A
    /// direct playlist's URL that has turned out to be a ladder is read as the ladder from
    /// now on, and the read that showed it is the ladder's ([`Plan::ladder_at_direct_url`]).
    fn rendition_read(
        &mut self,
        started: Instant,
        target: Target,
        fetch: &Fetch,
    ) -> (Option<LadderRead>, Option<RenditionRead>) {
        let mut kept = None;
        let outcome = match &fetch.outcome {
            Err(failure) => domain::ReadOutcome::Failed(failure.clone()),
            Ok(body) => match self.reader.view(body) {
                Ok(ManifestView::Rendition(view)) => {
                    let outcome = domain::ReadOutcome::Ok(view.snapshot.clone());
                    kept = Some((view, digest(body)));
                    outcome
                }
                Ok(ManifestView::Ladder(view)) => {
                    let view = ladder::within(view, self.parts.settings.max_renditions);
                    if self.plan.ladder_at_direct_url(
                        started,
                        &target.key,
                        fetch.final_url(),
                        &view,
                    ) {
                        return (Some(ladder_ok(fetch, &view)), None);
                    }
                    domain::ReadOutcome::Failed(domain::FetchFailure::new(
                        domain::FailureKind::Invalid,
                        "a multivariant playlist where a media playlist was",
                    ))
                }
                Err(unreadable) => domain::ReadOutcome::Failed(unreadable.into()),
            },
        };
        let read = domain::RenditionRead {
            rendition: target.key.clone(),
            started_at: fetch.record.started_at,
            elapsed: fetch.record.elapsed,
            outcome,
        };
        let round_read = RoundRead {
            key: target.key,
            // Its segments are relative to where the playlist came from, after redirects.
            url: fetch.final_url().clone(),
            read: kept,
        };
        self.plan.rendition_read(started, &round_read);
        for order in self.plan.samples(Instant::now(), &round_read) {
            self.sample(order);
        }
        (
            None,
            Some(RenditionRead::from_domain(
                &read,
                Some(request_record(&fetch.record)),
            )),
        )
    }

    /// Downloads one segment in the background and reports it when done, unless its rendition
    /// has used its share of the session's downloads.
    fn sample(&mut self, order: SampleOrder) {
        while let Some(joined) = self.samples.try_join_next_with_id() {
            // A download that panicked frees its slot as one that finished does.
            let id = match joined {
                Ok((id, ())) => id,
                Err(error) => error.id(),
            };
            self.downloads.remove(&id);
        }
        let own = self
            .downloads
            .values()
            .filter(|key| **key == order.key)
            .count();
        let free = sample_slot_free(
            self.samples.len(),
            own,
            self.plan.rendition_count(),
            self.parts.settings.max_samples_in_flight,
        );
        if !free {
            metrics::counter!("stonefly_agent_samples_skipped_total").increment(1);
            return;
        }
        let Ok(url) = order.playlist.join(&order.segment.uri) else {
            return;
        };
        let duration = Duration::try_from(order.segment.duration).unwrap_or(Duration::ZERO);
        let Ok(request) = self.requester.request(&url, RequestKind::Segment, duration) else {
            return;
        };
        let http = self.parts.http.clone();
        let sink = self.parts.sink.clone();
        let (endpoint_id, generation) = (self.endpoint_id, self.generation);
        let key = order.key.clone();
        let download = self.samples.spawn(async move {
            let fetch = http.fetch(&request).await;
            record_fetch(RequestKind::Segment, &fetch);
            let record = &fetch.record;
            let outcome = match &fetch.outcome {
                Ok(_) => domain::SampleOutcome::Downloaded {
                    time_to_first_byte: record
                        .response
                        .as_ref()
                        .map_or(record.elapsed, |response| response.time_to_first_byte),
                    total: record.elapsed,
                    bytes: record
                        .response
                        .as_ref()
                        .map_or(0, |response| response.bytes),
                },
                Err(failure) => domain::SampleOutcome::Failed(failure.clone()),
            };
            let sample = domain::SegmentSample {
                rendition: order.key,
                sequence: order.segment.sequence,
                started_at: record.started_at,
                segment_duration: order.segment.duration,
                outcome,
            };
            sink.emit(Observed {
                endpoint_id,
                generation,
                item: Item::Sample(Sample::from_domain(&sample, Some(request_record(record)))),
                // Stamped by the sink.
                clock_offset: None,
            });
        });
        self.downloads.insert(download.id(), key);
    }

    fn emit(&self, item: Item) {
        self.parts.sink.emit(Observed {
            endpoint_id: self.endpoint_id,
            generation: self.generation,
            item,
            // Stamped by the sink.
            clock_offset: None,
        });
    }

    /// Resolves the source again when its kind asked to (a token about to expire). On failure
    /// the session keeps the URL it has and tries again at its next read.
    async fn refresh_source(&mut self, now: Instant) {
        let Some(at) = self.refresh_at else {
            return;
        };
        if now < at {
            return;
        }
        match self.parts.registries.resolve(&self.source).await {
            Ok(resolved) => {
                if resolved.url != self.url {
                    tracing::info!(
                        endpoint_id = %self.endpoint_id,
                        url = %Redaction::new().url(&resolved.url),
                        "the source gave a new URL"
                    );
                }
                self.url = resolved.url;
                self.refresh_at = resolved.refresh_after.map(|after| now + after);
            }
            Err(unusable) => {
                tracing::warn!(
                    endpoint_id = %self.endpoint_id,
                    reason = %unusable,
                    "the source could not be resolved again; keeping the URL it gave"
                );
            }
        }
    }
}

/// Whether a rendition with `own` downloads under way may start another, while the session has
/// `total` under way, reads `renditions` and is allowed `limit`. The limit is raised to one per
/// rendition, and each rendition may hold an equal share of it, at least one: downloads start
/// as reads complete, which is in ladder order when the CDN is even, so a plain limit would
/// give every slot to the first renditions listed each time and never sample the last ones
/// (the audio and subtitles tracks a ladder lists after its variants).
fn sample_slot_free(total: usize, own: usize, renditions: usize, limit: usize) -> bool {
    let renditions = renditions.max(1);
    let limit = limit.max(renditions);
    let share = (limit / renditions).max(1);
    own < share && total < limit
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The protocol's read of the endpoint's URL that answered with the ladder `view`.
fn ladder_ok(fetch: &Fetch, view: &LadderView) -> LadderRead {
    let read = domain::LadderRead {
        started_at: fetch.record.started_at,
        outcome: domain::LadderOutcome::Ok(view.snapshot.clone()),
    };
    LadderRead::from_domain(&read, Some(request_record(&fetch.record)))
}

/// The key of a rendition read at the endpoint's own URL: the last segment of its path (the
/// file name), made as a listed rendition's key is ([`domain::RenditionKey::from_uri`]), so it
/// never holds the path tokens a CDN puts earlier in it, nor one that is the file name itself;
/// `playlist` for an empty path.
pub(crate) fn direct_key(url: &Url) -> Option<domain::RenditionKey> {
    domain::RenditionKey::from_uri(url.as_str(), 1)
}

pub(crate) fn digest(body: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    #[test]
    fn a_direct_playlist_is_keyed_by_its_file_name_never_its_path() {
        let url = Url::parse("https://cdn.example.com/job/eyJtoken.part/index.m3u8?t=1").unwrap();
        assert_eq!(direct_key(&url).unwrap().as_str(), "index.m3u8");
        let url = Url::parse("https://cdn.example.com/live/stream/").unwrap();
        assert_eq!(direct_key(&url).unwrap().as_str(), "stream");
        let url = Url::parse("https://cdn.example.com/").unwrap();
        assert_eq!(direct_key(&url).unwrap().as_str(), "playlist");
        // A file name that is itself a token, or too long to be a name.
        let jwt = concat!(
            "eyJ",
            "hbGciOiJIUzI1NiJ9",
            ".",
            "eyJ",
            "zdWIiOiJ4In0",
            ".",
            "c2ln"
        );
        let url = Url::parse(&format!("https://cdn.example.com/job/{jwt}.m3u8")).unwrap();
        assert_eq!(direct_key(&url).unwrap().as_str(), "REDACTED.m3u8");
        let long = Url::parse(&format!("https://cdn.example.com/{}", "a".repeat(600))).unwrap();
        assert_eq!(direct_key(&long).unwrap().as_str(), "REDACTED");
    }

    #[test]
    fn each_rendition_has_an_equal_share_of_the_downloads() {
        // Three renditions under the default of eight: two each.
        assert!(sample_slot_free(4, 1, 3, 8));
        assert!(!sample_slot_free(4, 2, 3, 8));
        // Ten renditions: the limit rises to ten, one each.
        assert!(sample_slot_free(9, 0, 10, 8));
        assert!(!sample_slot_free(9, 1, 10, 8));
        assert!(!sample_slot_free(10, 0, 10, 8));
        // Before the ladder is read, or a limit of zero: one at a time.
        assert!(sample_slot_free(0, 0, 0, 0));
        assert!(!sample_slot_free(1, 0, 0, 0));
    }

    #[test]
    fn the_same_body_has_the_same_digest() {
        assert_eq!(digest(b"#EXTM3U\n"), digest(b"#EXTM3U\n"));
        assert_ne!(digest(b"#EXTM3U\n"), digest(b"#EXTM3U\r\n"));
    }
}

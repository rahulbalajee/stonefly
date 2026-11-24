//! A probe session: one endpoint read like a careful player for as long as the agent holds its
//! assignment (ADR 0004, plan 4.2).
//!
//! [`plan`] decides what each round reads and samples; this module does the reading through
//! the [`Http`] port, turns each answer into the protocol's facts with the manifest reader of
//! the endpoint's format, and hands them to the uploader tagged with the session's generation.
//! Nothing here judges: the server's state machine does (ADR 0015).

mod plan;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use jiff::SignedDuration;
use stonefly_application::ports::Clock;
use stonefly_domain::probe as domain;
use stonefly_infra_http::{
    CredentialScheme, Fetch, FetchRecord, FetchRequest, InvalidLimits, Redaction, RequestKind,
};
use stonefly_infra_media::{ManifestReader, ManifestView};
use stonefly_protocol::{Assignment, LadderRead, Poll, RenditionRead, Sample, Source};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use self::plan::{Plan, PlanSettings, RoundRead, SampleOrder, Target};
use crate::backoff::Backoff;
use crate::http::Http;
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
    /// Segment downloads one session runs at once; a sample due beyond it is skipped and
    /// counted, so a slow CDN cannot pile up downloads.
    pub max_samples_in_flight: usize,
    /// The most new segments one read samples under `every new segment`.
    pub max_new_segments: usize,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            ladder_every: Duration::from_secs(30),
            default_target: Duration::from_secs(6),
            max_samples_in_flight: 8,
            max_new_segments: 4,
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
        }
    }
}

impl SessionFactory for ProbeSessions {
    /// Runs the session in a task of its own, inside one that restarts it after a panic (a bug
    /// in one session must not blind the agent to that stream for good) and ends when `stop`
    /// is cancelled.
    fn start(&self, assignment: Assignment, stop: CancellationToken) -> JoinHandle<()> {
        let parts = Parts {
            registries: self.registries.clone(),
            http: self.http.clone(),
            clock: self.clock.clone(),
            sink: self.sink.clone(),
            settings: self.settings,
        };
        tokio::spawn(async move {
            let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
            loop {
                let run = tokio::spawn(run(parts.clone(), assignment.clone(), stop.clone()));
                match run.await {
                    Ok(()) => return,
                    Err(error) => {
                        tracing::error!(
                            endpoint_id = %assignment.endpoint_id,
                            error = %error,
                            "the probe session failed; restarting it"
                        );
                        metrics::counter!("stonefly_agent_session_panics_total").increment(1);
                        tokio::select! {
                            biased;
                            () = stop.cancelled() => return,
                            () = tokio::time::sleep(backoff.next_wait()) => {}
                        }
                    }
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
}

async fn run(parts: Parts, assignment: Assignment, stop: CancellationToken) {
    let endpoint_id = assignment.endpoint_id;
    let session = tokio::select! {
        biased;
        () = stop.cancelled() => return,
        session = Session::prepare(parts, assignment) => session,
    };
    match session {
        Ok(session) => session.run(stop).await,
        Err(unusable) => {
            // The endpoint turns unknown once its reports stop; this says why.
            tracing::error!(
                endpoint_id = %endpoint_id,
                reason = %unusable,
                "this agent cannot probe the assignment"
            );
            metrics::counter!("stonefly_agent_sessions_unusable_total").increment(1);
        }
    }
}

struct Session {
    endpoint_id: Uuid,
    generation: i64,
    source: Source,
    url: Url,
    refresh_at: Option<Instant>,
    scheme: Option<Arc<dyn CredentialScheme>>,
    reader: &'static dyn ManifestReader,
    plan: Plan,
    samples: JoinSet<()>,
    parts: Parts,
}

impl Session {
    async fn prepare(parts: Parts, assignment: Assignment) -> Result<Self, Unusable> {
        let reader = parts.registries.reader(&assignment.format)?;
        let scheme = assignment
            .credential
            .as_ref()
            .map(|credential| {
                parts
                    .registries
                    .credential(credential, &assignment.allowed_hosts)
            })
            .transpose()?;
        let resolved = parts.registries.resolve(&assignment.source).await?;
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
            scheme,
            reader,
            plan,
            samples: JoinSet::new(),
            parts,
        })
    }

    async fn run(mut self, stop: CancellationToken) {
        loop {
            let started = Instant::now();
            let interval = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                interval = self.round(started) => interval,
            };
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                () = tokio::time::sleep_until(started + interval) => {}
            }
        }
        // Downloads under way belong to the stopped assignment; their reports would be fenced.
        self.samples.abort_all();
    }

    /// One round: the ladder when it is due, the selected renditions together, then the
    /// samples. Returns how long after `started` the next round starts.
    async fn round(&mut self, started: Instant) -> Duration {
        while self.samples.try_join_next().is_some() {}
        self.refresh_source(started).await;
        let mut poll = Poll {
            ladder: None,
            renditions: Vec::new(),
        };
        let mut reads: Vec<RoundRead> = Vec::new();
        if self.plan.ladder_due(started) {
            self.read_ladder(started, &mut poll, &mut reads).await;
        }
        let targets: Vec<Target> = self
            .plan
            .targets(&self.url)
            .into_iter()
            .filter(|target| !reads.iter().any(|read| read.key == target.key))
            .collect();
        for (target, fetch) in self.fetch_all(&targets).await {
            let (read, round_read) = self.rendition_read(target, &fetch);
            poll.renditions.push(read);
            reads.push(round_read);
        }
        let changed = self.plan.after_round(&reads);
        if poll.ladder.is_some() || !poll.renditions.is_empty() {
            self.emit(Item::Poll(poll));
        }
        for order in self.plan.samples(Instant::now(), &reads) {
            self.sample(order);
        }
        self.plan.next_interval(changed)
    }

    async fn read_ladder(&mut self, started: Instant, poll: &mut Poll, reads: &mut Vec<RoundRead>) {
        let fetch = self
            .fetch(&self.url, RequestKind::Playlist, self.plan.target())
            .await;
        let request = Some(request_record(&fetch.record));
        let failure = match &fetch.outcome {
            Err(failure) => failure.clone(),
            Ok(body) => match self.reader.view(body) {
                Ok(ManifestView::Ladder(view)) => {
                    let read = domain::LadderRead {
                        started_at: fetch.record.started_at,
                        outcome: domain::LadderOutcome::Ok(view.snapshot.clone()),
                    };
                    poll.ladder = Some(LadderRead::from_domain(&read, request));
                    self.plan.ladder_read(started, &self.url, &view);
                    return;
                }
                Ok(ManifestView::Rendition(_)) if self.plan.is_unknown() => {
                    // The endpoint is a rendition's own playlist: one rendition, no ladder.
                    if let Some(key) = direct_key(&self.url) {
                        self.plan.became_direct(key.clone());
                        let target = Target {
                            key,
                            url: self.url.clone(),
                        };
                        let (read, round_read) = self.rendition_read(target, &fetch);
                        poll.renditions.push(read);
                        reads.push(round_read);
                        return;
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
        poll.ladder = Some(LadderRead::from_domain(&read, request));
        self.plan.ladder_failed(started);
    }

    /// Reads every target at once, as a player switching renditions has them all open.
    async fn fetch_all(&self, targets: &[Target]) -> Vec<(Target, Fetch)> {
        let mut set = JoinSet::new();
        let mut done: Vec<(usize, Fetch)> = Vec::with_capacity(targets.len());
        for (index, target) in targets.iter().enumerate() {
            match self.request(&target.url, RequestKind::Playlist, self.plan.target()) {
                Ok(request) => {
                    let http = self.parts.http.clone();
                    set.spawn(async move { (index, http.fetch(&request).await) });
                }
                Err(invalid) => done.push((
                    index,
                    self.refused(&target.url, RequestKind::Playlist, &invalid),
                )),
            }
        }
        while let Some(joined) = set.join_next().await {
            if let Ok(fetched) = joined {
                done.push(fetched);
            }
        }
        done.sort_by_key(|(index, _)| *index);
        done.into_iter()
            .filter_map(|(index, fetch)| {
                let target = targets.get(index)?.clone();
                record_fetch(RequestKind::Playlist, &fetch);
                Some((target, fetch))
            })
            .collect()
    }

    /// The protocol's read of one rendition, and what the plan needs of it.
    fn rendition_read(&self, target: Target, fetch: &Fetch) -> (RenditionRead, RoundRead) {
        let mut kept = None;
        let outcome = match &fetch.outcome {
            Err(failure) => domain::ReadOutcome::Failed(failure.clone()),
            Ok(body) => match self.reader.view(body) {
                Ok(ManifestView::Rendition(view)) => {
                    let outcome = domain::ReadOutcome::Ok(view.snapshot.clone());
                    kept = Some((view, digest(body)));
                    outcome
                }
                Ok(ManifestView::Ladder(_)) => {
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
        (
            RenditionRead::from_domain(&read, Some(request_record(&fetch.record))),
            RoundRead {
                key: target.key,
                url: target.url,
                read: kept,
            },
        )
    }

    /// Downloads one segment in the background and reports it when done.
    fn sample(&mut self, order: SampleOrder) {
        if self.samples.len() >= self.parts.settings.max_samples_in_flight {
            metrics::counter!("stonefly_agent_samples_skipped_total").increment(1);
            return;
        }
        let Ok(url) = order.playlist.join(&order.segment.uri) else {
            return;
        };
        let duration = Duration::try_from(order.segment.duration).unwrap_or(Duration::ZERO);
        let Ok(request) = self.request(&url, RequestKind::Segment, duration) else {
            return;
        };
        let http = self.parts.http.clone();
        let sink = self.parts.sink.clone();
        let (endpoint_id, generation) = (self.endpoint_id, self.generation);
        self.samples.spawn(async move {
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
            });
        });
    }

    fn emit(&self, item: Item) {
        self.parts.sink.emit(Observed {
            endpoint_id: self.endpoint_id,
            generation: self.generation,
            item,
        });
    }

    async fn fetch(&self, url: &Url, kind: RequestKind, pace: Duration) -> Fetch {
        let fetch = match self.request(url, kind, pace) {
            Ok(request) => self.parts.http.fetch(&request).await,
            Err(invalid) => self.refused(url, kind, &invalid),
        };
        record_fetch(kind, &fetch);
        fetch
    }

    /// A request with its credential and a budget of three of `pace` (a target duration for a
    /// playlist, the segment's own for a segment), capped as the fetcher caps it. The budget
    /// is floored at the fetcher's first-byte limit, which is never zero, so the fetcher's
    /// refusal of a zero budget is answered with a failed fetch rather than assumed away.
    fn request(
        &self,
        url: &Url,
        kind: RequestKind,
        pace: Duration,
    ) -> Result<FetchRequest, InvalidLimits> {
        let budget = self.parts.http.limits().total_budget(pace);
        let request = FetchRequest::new(url.clone(), kind, budget)?;
        Ok(match &self.scheme {
            Some(scheme) => request.credentials(scheme.clone()),
            None => request,
        })
    }

    /// The failed fetch of a request the fetcher refused to build.
    fn refused(&self, url: &Url, kind: RequestKind, invalid: &InvalidLimits) -> Fetch {
        Fetch {
            record: FetchRecord {
                started_at: self.parts.clock.now(),
                kind,
                url: Redaction::new().url(url),
                redirects: Vec::new(),
                elapsed: SignedDuration::ZERO,
                response: None,
            },
            outcome: Err(domain::FetchFailure::new(
                domain::FailureKind::Blocked,
                invalid.to_string(),
            )),
        }
    }

    /// Resolves the source again when its kind asked to (a token about to expire). On failure
    /// the session keeps the URL it has and tries again next round.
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

/// The key of a rendition read at the endpoint's own URL: the last segment of its path (the
/// file name), which never holds the path tokens a CDN may put earlier in it, or `playlist`
/// for an empty path. A URL's path is percent-encoded visible ASCII, so a name too long for a
/// key is the only one refused, after cutting it.
fn direct_key(url: &Url) -> Option<domain::RenditionKey> {
    let name: String = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .unwrap_or("playlist")
        .chars()
        .take(domain::RenditionKey::MAX_LEN)
        .collect();
    domain::RenditionKey::parse(&name).ok()
}

fn digest(body: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

fn record_fetch(kind: RequestKind, fetch: &Fetch) {
    let outcome = match &fetch.outcome {
        Ok(_) => "ok",
        Err(failure) => match failure.kind {
            domain::FailureKind::HttpStatus(_) => "http_status",
            domain::FailureKind::Timeout => "timeout",
            domain::FailureKind::Network => "network",
            domain::FailureKind::Blocked => "blocked",
            domain::FailureKind::TooLarge => "too_large",
            domain::FailureKind::Invalid => "invalid",
        },
    };
    metrics::counter!("stonefly_agent_fetches_total", "kind" => kind.as_str(), "outcome" => outcome)
        .increment(1);
    metrics::histogram!("stonefly_agent_fetch_duration_seconds", "kind" => kind.as_str())
        .record(fetch.record.elapsed.as_secs_f64());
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
        let long = Url::parse(&format!("https://cdn.example.com/{}", "a".repeat(600))).unwrap();
        assert_eq!(direct_key(&long).unwrap().as_str().len(), 512);
    }

    #[test]
    fn the_same_body_has_the_same_digest() {
        assert_eq!(digest(b"#EXTM3U\n"), digest(b"#EXTM3U\n"));
        assert_ne!(digest(b"#EXTM3U\n"), digest(b"#EXTM3U\r\n"));
    }
}

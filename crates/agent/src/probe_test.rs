//! Probe tests: the console's Test button, run here so the API never fetches a URL (plan D2).
//!
//! A test reads the URL once, as a session's first round would: the ladder and every rendition
//! it lists, or the one media playlist. Its result tells an operator what the URL is before they
//! save it: the renditions, the target duration, whether it is live, carries wall-clock times
//! and is encrypted, what breaks the specification, and advice in words. Every request it made
//! goes with it, redacted as observations are. It is posted under the agent's id before the
//! test's deadline, again after a failure, and never after: the server refuses it then.

use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use stonefly_application::ports::Clock;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_http::{Fetch, RequestKind};
use stonefly_infra_media::{LadderView, ManifestReader, ManifestView, RenditionView};
use stonefly_protocol::{
    Failure, ProbeTestFindings, ProbeTestJob, ProbeTestOutcome, ProbeTestResult, RenditionSummary,
    RequestRecord, SpecWarning,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::backoff::Backoff;
use crate::control::ControlError;
use crate::http::{Http, PLAYLIST_FETCHES_PER_SESSION, PlaylistSlots, Requester};
use crate::ladder;
use crate::link::Link;
use crate::records::request_record;
use crate::registry::{Registries, Unusable};
use crate::session::direct_key;
use crate::supervisor::ProbeTestLauncher;

/// The target duration a test paces its requests by before it has read one.
const ASSUMED_TARGET: Duration = Duration::from_secs(6);

/// Runs probe tests in the background, a few at a time.
#[derive(Clone)]
pub struct ProbeTests {
    registries: Arc<Registries>,
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    link: Arc<Link>,
    running: Arc<Semaphore>,
    max_renditions: usize,
    slots: PlaylistSlots,
}

impl std::fmt::Debug for ProbeTests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeTests")
            .field("free", &self.running.available_permits())
            .finish_non_exhaustive()
    }
}

impl ProbeTests {
    /// `at_once` bounds the tests running together; more wait their turn (until their
    /// deadline).
    pub fn new(
        registries: Arc<Registries>,
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
        link: Arc<Link>,
        at_once: usize,
    ) -> Self {
        Self {
            registries,
            http,
            clock,
            link,
            running: Arc::new(Semaphore::new(at_once.max(1))),
            max_renditions: ladder::DEFAULT_MAX_RENDITIONS,
            slots: PlaylistSlots::default(),
        }
    }

    /// Tests take their playlist fetches from these slots, shared with the rest of the agent,
    /// and run at most [`PLAYLIST_FETCHES_PER_SESSION`] each, as a session does. Without it
    /// the tests have [`PlaylistSlots::default`] of their own.
    #[must_use]
    pub fn sharing(mut self, slots: PlaylistSlots) -> Self {
        self.slots = slots;
        self
    }

    /// The most renditions of one ladder a test reads ([`crate::ladder`]), as sessions do.
    #[must_use]
    pub fn max_renditions(mut self, most: usize) -> Self {
        self.max_renditions = most;
        self
    }

    async fn run(self, job: ProbeTestJob) {
        let Some(left) = self.time_left(job.deadline) else {
            tracing::info!(test = %job.id, "the probe test expired before it started");
            return;
        };
        let Ok(Ok(_turn)) = tokio::time::timeout(left, self.running.acquire()).await else {
            tracing::info!(test = %job.id, "the probe test expired waiting its turn");
            return;
        };
        let started_at = self.clock.now();
        let result = match self.time_left(job.deadline) {
            Some(left) => tokio::time::timeout(left, self.probe(&job, started_at))
                .await
                .ok(),
            None => None,
        };
        let Some(result) = result else {
            tracing::info!(test = %job.id, "the probe test ran past its deadline");
            return;
        };
        metrics::counter!("stonefly_agent_probe_tests_total", "outcome" => match result.outcome {
            ProbeTestOutcome::Ok(_) => "ok",
            ProbeTestOutcome::Failed(_) => "failed",
        })
        .increment(1);
        self.post(&job, &result).await;
    }

    /// The time until `deadline` on the server's clock, `None` once it has passed.
    fn time_left(&self, deadline: Timestamp) -> Option<Duration> {
        let offset = self.link.offset().get().unwrap_or(SignedDuration::ZERO);
        let server_now = self.clock.now().checked_sub(offset).ok()?;
        Duration::try_from(deadline.duration_since(server_now))
            .ok()
            .filter(|left| !left.is_zero())
    }

    /// Posts the result, again after a failure while the deadline allows.
    async fn post(&self, job: &ProbeTestJob, result: &ProbeTestResult) {
        let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(5));
        loop {
            let error = match self.link.send_probe_test_result(job.id, result).await {
                Ok(()) => return,
                Err(error) => error,
            };
            match error {
                ControlError::Unavailable(_)
                | ControlError::UnknownAgent
                | ControlError::TooManyAgents(_)
                | ControlError::Unauthenticated => {
                    let wait = backoff.next_wait();
                    if self.time_left(job.deadline).is_none_or(|left| left <= wait) {
                        tracing::warn!(test = %job.id, %error, "the probe test result could not be posted before its deadline");
                        return;
                    }
                    tokio::time::sleep(wait).await;
                }
                ControlError::StaleGeneration(_)
                | ControlError::TooLarge(_)
                | ControlError::Refused { .. } => {
                    // Expired, or claimed by another agent: sending it again cannot help.
                    tracing::warn!(test = %job.id, %error, "the probe test result was refused");
                    return;
                }
            }
        }
    }

    /// Reads the URL once and says what it is.
    async fn probe(&self, job: &ProbeTestJob, started_at: Timestamp) -> ProbeTestResult {
        let mut requests = Vec::new();
        let prepared = self.prepare(job).await;
        let (reader, requester, url) = match prepared {
            Ok(prepared) => prepared,
            Err(unusable) => {
                let failure = FetchFailure::new(FailureKind::Invalid, unusable.reason());
                return failed(started_at, requests, &failure);
            }
        };
        let fetch = requester
            .fetch(&url, RequestKind::Playlist, ASSUMED_TARGET)
            .await;
        requests.push(request_record(&fetch.record));
        let body = match &fetch.outcome {
            Ok(body) => body.clone(),
            Err(failure) => return failed(started_at, requests, failure),
        };
        let mut notes = advice(&url);
        let findings = match reader.view(&body) {
            Err(unreadable) => {
                return failed(started_at, requests, &FetchFailure::from(unreadable));
            }
            Ok(ManifestView::Rendition(view)) => {
                let key = direct_key(&url)
                    .map_or_else(|| "playlist".to_owned(), |key| key.as_str().to_owned());
                let renditions = vec![RenditionSummary {
                    key: key.clone(),
                    bandwidth: None,
                    resolution: None,
                    codecs: None,
                }];
                findings("rendition", renditions, None, &[(key, view)], notes)
            }
            Ok(ManifestView::Ladder(ladder)) => {
                let ladder = ladder::within(ladder, self.max_renditions);
                // Relative to where the ladder came from, after redirects.
                let (views, failures) = read_renditions(
                    &requester,
                    reader,
                    fetch.final_url(),
                    &ladder,
                    &mut requests,
                )
                .await;
                notes.extend(failures);
                let renditions = ladder
                    .renditions
                    .iter()
                    .map(|entry| RenditionSummary {
                        key: entry.key.as_str().to_owned(),
                        bandwidth: entry.bandwidth,
                        resolution: entry.resolution.clone(),
                        codecs: entry.codecs.clone(),
                    })
                    .collect();
                findings("ladder", renditions, Some(&ladder), &views, notes)
            }
        };
        ProbeTestResult {
            started_at,
            requests,
            outcome: ProbeTestOutcome::Ok(findings),
        }
    }

    /// The reader, a requester with the credential bound to its hosts, and the URL.
    async fn prepare(
        &self,
        job: &ProbeTestJob,
    ) -> Result<(&'static dyn ManifestReader, Arc<Requester>, Url), Unusable> {
        let reader = self.registries.reader(&job.format)?;
        let resolved = self.registries.resolve(&job.source).await?;
        // Bound to the endpoint's scheme: an https endpoint's credential never goes over http.
        let scheme = job
            .credential
            .as_ref()
            .map(|credential| {
                self.registries
                    .credential(credential, &job.allowed_hosts, &resolved.url)
            })
            .transpose()?;
        Ok((
            reader,
            Arc::new(Requester::new(
                self.http.clone(),
                self.clock.clone(),
                scheme,
                self.slots.clone(),
                PLAYLIST_FETCHES_PER_SESSION,
            )),
            resolved.url,
        ))
    }
}

/// Reads every rendition of the ladder at once. Returns the views read, by key in ladder
/// order, and a note for each rendition that could not be read.
async fn read_renditions(
    requester: &Arc<Requester>,
    reader: &'static dyn ManifestReader,
    base: &Url,
    ladder: &LadderView,
    requests: &mut Vec<RequestRecord>,
) -> (Vec<(String, RenditionView)>, Vec<String>) {
    let mut set = JoinSet::new();
    let mut notes = Vec::new();
    for (index, entry) in ladder.renditions.iter().enumerate() {
        let key = entry.key.as_str().to_owned();
        let Ok(url) = base.join(&entry.uri) else {
            notes.push(format!(
                "the rendition {key} has a URI that does not resolve"
            ));
            continue;
        };
        let requester = requester.clone();
        set.spawn(async move {
            let fetch = requester
                .fetch(&url, RequestKind::Playlist, ASSUMED_TARGET)
                .await;
            (index, key, fetch)
        });
    }
    let mut fetched: Vec<(usize, String, Fetch)> = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(done) = joined {
            fetched.push(done);
        }
    }
    fetched.sort_by_key(|(index, _, _)| *index);
    let mut views = Vec::new();
    for (_, key, fetch) in fetched {
        requests.push(request_record(&fetch.record));
        let failure = match fetch.outcome {
            Err(failure) => failure,
            Ok(body) => match reader.view(&body) {
                Ok(ManifestView::Rendition(view)) => {
                    views.push((key, view));
                    continue;
                }
                Ok(ManifestView::Ladder(_)) => FetchFailure::new(
                    FailureKind::Invalid,
                    "a multivariant playlist where a media playlist was",
                ),
                Err(unreadable) => FetchFailure::from(unreadable),
            },
        };
        notes.push(format!("the rendition {key} could not be read: {failure}"));
    }
    (views, notes)
}

/// What the reads say about the stream.
fn findings(
    manifest: &str,
    renditions: Vec<RenditionSummary>,
    ladder: Option<&LadderView>,
    views: &[(String, RenditionView)],
    mut notes: Vec<String>,
) -> ProbeTestFindings {
    let target_duration = views
        .iter()
        .map(|(_, view)| view.snapshot.target_duration)
        .max();
    let read = !views.is_empty();
    let live = read.then(|| views.iter().any(|(_, view)| !view.snapshot.ended));
    let program_date_time = read.then(|| views.iter().all(|(_, view)| view.program_date_time));
    if program_date_time == Some(false) {
        notes.push(
            "the segments carry no wall-clock time (EXT-X-PROGRAM-DATE-TIME), so how far the \
             stream runs behind live cannot be checked"
                .to_owned(),
        );
    }
    let encryption = ladder
        .and_then(|ladder| ladder.encryption.clone())
        .or_else(|| views.iter().find_map(|(_, view)| view.encryption.clone()))
        .or_else(|| (read || ladder.is_some()).then(|| "none".to_owned()));
    let mut diagnostics: Vec<SpecWarning> = ladder
        .map(|ladder| {
            ladder
                .snapshot
                .spec_warnings
                .iter()
                .map(SpecWarning::from)
                .collect()
        })
        .unwrap_or_default();
    for (key, view) in views {
        diagnostics.extend(view.snapshot.spec_warnings.iter().map(|warning| {
            let mut warning = SpecWarning::from(warning);
            warning.message = format!("{key}: {}", warning.message);
            warning
        }));
    }
    ProbeTestFindings {
        manifest: manifest.to_owned(),
        renditions,
        target_duration,
        live,
        program_date_time,
        encryption,
        diagnostics,
        notes,
    }
}

/// Advice about the URL itself.
fn advice(url: &Url) -> Vec<String> {
    let mut notes = Vec::new();
    let ssai = url.host_str().is_some_and(|host| {
        host.split('.')
            .any(|label| label.eq_ignore_ascii_case("ssai"))
    });
    if ssai {
        notes.push(
            "this looks like a server-side ad insertion URL: each manifest request opens an ad \
             session, so monitoring it would make ad requests on the account at every reload. \
             Monitor the stream's URL without ad insertion instead."
                .to_owned(),
        );
    }
    notes
}

fn failed(
    started_at: Timestamp,
    requests: Vec<RequestRecord>,
    failure: &FetchFailure,
) -> ProbeTestResult {
    ProbeTestResult {
        started_at,
        requests,
        outcome: ProbeTestOutcome::Failed(Failure::from(failure)),
    }
}

impl ProbeTestLauncher for ProbeTests {
    fn launch(&self, job: ProbeTestJob) {
        tokio::spawn(self.clone().run(job));
    }
}

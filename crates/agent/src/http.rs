//! The HTTP port of a probe session: one fetch at a time through the hardened fetcher of
//! `stonefly-infra-http` (ADR 0016), which every stream request of the agent goes through.
//!
//! A port, so session tests run against the fake origin in process on paused time: real sockets
//! and a paused clock do not mix (tokio advances it while I/O waits and fires every timeout).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use stonefly_application::ports::Clock;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_http::{
    CredentialScheme, Fetch, FetchRecord, FetchRequest, Fetcher, InvalidLimits, Limits, Redaction,
    RequestKind,
};
use tokio::sync::Semaphore;
use url::Url;

#[async_trait]
pub trait Http: Send + Sync {
    /// Fetches one URL. Never fails as a call: a failure is the fetch's outcome, with a record.
    async fn fetch(&self, request: &FetchRequest) -> Fetch;

    /// The limits the fetches run under, from which a session takes each request's budget.
    fn limits(&self) -> Limits;
}

#[async_trait]
impl Http for Fetcher {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        Fetcher::fetch(self, request).await
    }

    fn limits(&self) -> Limits {
        *Fetcher::limits(self)
    }
}

/// The default of `STONEFLY_AGENT_PLAYLIST_FETCHES_AT_ONCE`: playlist fetches the whole agent
/// runs at once. A playlist body is held whole until it is read, up to the fetcher's 5 MiB cap,
/// so this bounds that memory (about 1.25 GiB only if every body were at the cap; real ones
/// are a few kilobytes) and how many requests the agent has open on stream hosts. Healthy
/// reads take tens to a few hundred milliseconds, so it leaves room for well over a thousand
/// playlists reloaded every few seconds; a larger agent raises it.
pub const PLAYLIST_FETCHES_PER_AGENT: usize = 256;

/// Playlist fetches one session or probe test runs at once. A ladder at the limit of 64
/// renditions reads in four waves, and a session whose playlists all hang (each until its
/// budget of three target durations) holds at most this many of the agent's slots, so it
/// cannot starve the other streams.
pub const PLAYLIST_FETCHES_PER_SESSION: usize = 16;

/// Playlist fetches the whole agent runs at once, shared by every session and probe test.
#[derive(Debug, Clone)]
pub struct PlaylistSlots(Arc<Semaphore>);

impl PlaylistSlots {
    pub fn new(at_once: usize) -> Self {
        Self(Arc::new(Semaphore::new(
            at_once.clamp(1, Semaphore::MAX_PERMITS),
        )))
    }
}

impl Default for PlaylistSlots {
    fn default() -> Self {
        Self::new(PLAYLIST_FETCHES_PER_AGENT)
    }
}

/// Makes the requests of one assignment or probe test: its credential on each, a budget paced
/// by the stream, and for playlists a slot of its own and one of the agent's.
pub(crate) struct Requester {
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    scheme: Option<Arc<dyn CredentialScheme>>,
    own: Semaphore,
    agent: PlaylistSlots,
}

impl Requester {
    pub(crate) fn new(
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
        scheme: Option<Arc<dyn CredentialScheme>>,
        agent: PlaylistSlots,
        own_at_once: usize,
    ) -> Self {
        Self {
            http,
            clock,
            scheme,
            own: Semaphore::new(own_at_once.clamp(1, Semaphore::MAX_PERMITS)),
            agent,
        }
    }

    /// Fetches one URL. A playlist waits for a slot of this requester, then one of the
    /// agent's, in that order, so a requester at its own limit holds none of the agent's.
    /// Segments are bounded by the session's samples in flight instead.
    pub(crate) async fn fetch(&self, url: &Url, kind: RequestKind, pace: Duration) -> Fetch {
        let _slots = match kind {
            // Neither semaphore is ever closed, so a permit always comes.
            RequestKind::Playlist => Some((
                self.own.acquire().await.ok(),
                self.agent.0.acquire().await.ok(),
            )),
            RequestKind::Segment => None,
        };
        let fetch = match self.request(url, kind, pace) {
            Ok(request) => self.http.fetch(&request).await,
            Err(invalid) => self.refused(url, kind, &invalid),
        };
        record_fetch(kind, &fetch);
        fetch
    }

    /// A request with its credential and a budget of three of `pace` (a target duration for a
    /// playlist, the segment's own for a segment), capped as the fetcher caps it. The budget
    /// is floored at the fetcher's first-byte limit, which is never zero, so the fetcher's
    /// refusal of a zero budget is answered with a failed fetch rather than assumed away.
    pub(crate) fn request(
        &self,
        url: &Url,
        kind: RequestKind,
        pace: Duration,
    ) -> Result<FetchRequest, InvalidLimits> {
        let budget = self.http.limits().total_budget(pace);
        let request = FetchRequest::new(url.clone(), kind, budget)?;
        Ok(match &self.scheme {
            Some(scheme) => request.credentials(scheme.clone()),
            None => request,
        })
    }

    /// The failed fetch of a request the fetcher refused to build.
    pub(crate) fn refused(&self, url: &Url, kind: RequestKind, invalid: &InvalidLimits) -> Fetch {
        Fetch::new(
            FetchRecord {
                started_at: self.clock.now(),
                kind,
                url: Redaction::new().url(url),
                redirects: Vec::new(),
                elapsed: SignedDuration::ZERO,
                response: None,
            },
            Err(FetchFailure::new(FailureKind::Blocked, invalid.to_string())),
            url.clone(),
        )
    }
}

/// Counts a fetch by kind and outcome, and times it.
pub(crate) fn record_fetch(kind: RequestKind, fetch: &Fetch) {
    let outcome = match &fetch.outcome {
        Ok(_) => "ok",
        Err(failure) => match failure.kind {
            FailureKind::HttpStatus(_) => "http_status",
            FailureKind::Timeout => "timeout",
            FailureKind::Network => "network",
            FailureKind::Blocked => "blocked",
            FailureKind::TooLarge => "too_large",
            FailureKind::Invalid => "invalid",
        },
    };
    metrics::counter!("stonefly_agent_fetches_total", "kind" => kind.as_str(), "outcome" => outcome)
        .increment(1);
    metrics::histogram!("stonefly_agent_fetch_duration_seconds", "kind" => kind.as_str())
        .record(fetch.record.elapsed.as_secs_f64());
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use stonefly_application::system::SystemClock;

    use super::*;

    /// Limits a fetcher would refuse to build with: every budget comes out zero.
    struct Broken;

    #[async_trait]
    impl Http for Broken {
        async fn fetch(&self, _request: &FetchRequest) -> Fetch {
            panic!("a request with a zero budget was sent");
        }

        fn limits(&self) -> Limits {
            Limits {
                first_byte: Duration::ZERO,
                max_total: Duration::ZERO,
                ..Limits::default()
            }
        }
    }

    #[tokio::test]
    async fn a_request_the_fetcher_refuses_is_a_blocked_fetch_not_a_panic() {
        let requester = Requester::new(
            Arc::new(Broken),
            Arc::new(SystemClock),
            None,
            PlaylistSlots::default(),
            1,
        );
        let url = Url::parse("https://cdn.example.com/live/a.m3u8?token=s3cr3t").unwrap();
        let fetch = requester
            .fetch(&url, RequestKind::Playlist, Duration::from_secs(6))
            .await;
        let failure = fetch.outcome.unwrap_err();
        assert_eq!(failure.kind, FailureKind::Blocked);
        assert!(fetch.record.response.is_none());
        assert!(!fetch.record.url.as_str().contains("s3cr3t"));
    }
}

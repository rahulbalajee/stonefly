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

/// Makes the requests of one assignment or probe test: its credential on each, and a budget
/// paced by the stream.
pub(crate) struct Requester {
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    scheme: Option<Arc<dyn CredentialScheme>>,
}

impl Requester {
    pub(crate) fn new(
        http: Arc<dyn Http>,
        clock: Arc<dyn Clock>,
        scheme: Option<Arc<dyn CredentialScheme>>,
    ) -> Self {
        Self {
            http,
            clock,
            scheme,
        }
    }

    pub(crate) async fn fetch(&self, url: &Url, kind: RequestKind, pace: Duration) -> Fetch {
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
        Fetch {
            record: FetchRecord {
                started_at: self.clock.now(),
                kind,
                url: Redaction::new().url(url),
                redirects: Vec::new(),
                elapsed: SignedDuration::ZERO,
                response: None,
            },
            outcome: Err(FetchFailure::new(FailureKind::Blocked, invalid.to_string())),
        }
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

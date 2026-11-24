//! The HTTP port of a probe session: one fetch at a time through the hardened fetcher of
//! `stonefly-infra-http` (ADR 0016), which every stream request of the agent goes through.
//!
//! A port, so session tests run against the fake origin in process on paused time: real sockets
//! and a paused clock do not mix (tokio advances it while I/O waits and fires every timeout).

use async_trait::async_trait;
use stonefly_infra_http::{Fetch, FetchRequest, Fetcher, Limits};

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

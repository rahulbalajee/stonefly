//! The fetcher against local servers that misbehave: every case of plan task 1.2.1 refused or
//! cut with the right failure kind, plus the records, timings and credentials of task 1.2.2,
//! and the client settings (no proxy, no retries) that only show end to end.
//!
//! Servers listen on 127.0.0.1, which the policy allowlists the way kind and CI allowlist the
//! fake origin's address, so loopback cases use 127.0.0.2, which stays refused like every other
//! internal address. Hostnames go through a fake resolver, so DNS answers are scripted.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod credentials;
mod echoes;
mod limits;
mod proxy;
mod records;
mod ssrf;
mod support;
mod tls;

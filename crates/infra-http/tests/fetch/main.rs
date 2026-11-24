//! The fetcher against local servers that misbehave: every case of plan task 1.2.1 refused or
//! cut with the right failure kind, plus the records, timings and credentials of task 1.2.2.
//!
//! Servers listen on 127.0.0.1, which the policy allowlists the way kind and CI allowlist the
//! fake origin. Every other internal address stays refused. Hostnames go through a fake
//! resolver, so DNS answers are scripted.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod credentials;
mod limits;
mod records;
mod ssrf;
mod support;

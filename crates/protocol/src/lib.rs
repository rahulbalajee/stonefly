//! The agent protocol: what the control plane and the probe agents say to each other.
//!
//! Agents reach the control plane only through this protocol, over HTTP on a listener of its
//! own (`/agent/v1`, port 8081), never through the public gateway and never to the database
//! (ADR 0003). The server's handlers and the agent's client both build on these types, so the
//! two cannot drift; ADR 0013 records the rules behind them.
//!
//! | Route | Message in | Message out |
//! |---|---|---|
//! | `POST /agent/v1/register` | [`RegisterRequest`] | [`RegisterResponse`] |
//! | `GET /agent/v1/assignments?agent_id=&version=&clock_offset_ms=` (long poll, the heartbeat) | | [`AssignmentsResponse`] |
//! | `POST /agent/v1/observations` | [`ObservationBatch`] | [`BatchReceipt`], or 409 [`StaleGeneration`] |
//! | `POST /agent/v1/probe-tests/{id}/result?agent_id=` | [`ProbeTestResult`] | 204 |
//! | `POST /agent/v1/deregister` (graceful shutdown, after the last batch) | [`DeregisterRequest`] | 204 |
//!
//! Every request carries `Authorization: Bearer <agent token>`. Every error is a [`Problem`]
//! document. The agent token is `sfa_` followed by 64 lowercase hexadecimal characters; a
//! token of any other form is refused with 401 `unauthenticated`, like an unknown one (ADR
//! 0013).
//!
//! # Compatibility
//!
//! The wire format is JSON. Times are RFC 3339 timestamps and ISO 8601 durations (`PT6.006S`),
//! both exact to the nanosecond. A message may gain fields (with defaults) but never rename or
//! drop one within a [`PROTOCOL_VERSION`]; a receiver ignores fields it does not know, so the
//! side upgraded first keeps working with the other. Frozen payloads of every version are
//! decoded by this crate's tests.
//!
//! # Secrets
//!
//! An assignment carries the opened credential of its endpoint's auth profile, because the
//! agent has to send it. Its values are [`SecretValue`]s: they serialise for the wire and
//! never print. The agent keeps them in memory only and re-checks every request's host against
//! the assignment's `allowed_hosts` before sending.

mod assignments;
mod observations;
mod probe_tests;
mod problem;
mod register;
mod secret;

pub use assignments::{
    Assignment, AssignmentsResponse, Credential, ProbeSettings, RenditionSelection, Sampling,
    Source,
};
pub use observations::{
    BatchReceipt, EndpointReport, Failure, FailureKind, FencedEndpoint, Gaps, Header,
    InvalidReport, LadderOutcome, LadderRead, MAX_CLOCK_OFFSET, MAX_DURATION, MAX_REQUEST_BYTES,
    ObservationBatch, Poll, ReadOutcome, Redirect, RenditionRead, RequestRecord, Sample,
    SampleOutcome, Snapshot, SpecWarning, StaleGeneration, TimelineBreak,
};
pub use probe_tests::{
    ProbeTestFindings, ProbeTestJob, ProbeTestOutcome, ProbeTestResult, RenditionSummary,
};
pub use problem::Problem;
pub use register::{Capabilities, DeregisterRequest, RegisterRequest, RegisterResponse};
pub use secret::SecretValue;

/// The version of this protocol. A server serves the versions it lists in
/// [`SUPPORTED_VERSIONS`]; an agent sends its version on registration and is refused with 400
/// `unsupported_protocol` by a server that does not speak it.
pub const PROTOCOL_VERSION: u32 = 1;

/// The protocol versions this build serves.
pub const SUPPORTED_VERSIONS: [u32; 1] = [PROTOCOL_VERSION];

/// The path every route of this protocol version starts with.
pub const PATH_PREFIX: &str = "/agent/v1";

/// The most observations (ladder reads, rendition reads and segment samples together) one
/// batch may carry. A larger batch is refused with 413.
pub const MAX_OBSERVATIONS_PER_BATCH: usize = 500;

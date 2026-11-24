//! The probe agent: it registers with the control plane, holds one probe session per endpoint
//! assigned to it, uploads what the sessions observe, and runs the console's probe tests.
//!
//! The pieces, each behind a port so tests drive them with fakes and paused time:
//!
//! - [`link`]: the registered connection to the agent listener (`/agent/v1`, ADR 0013), over
//!   the [`control::ControlPlane`] port. It registers again when the server answers
//!   `unknown_agent`, and measures the agent's clock offset from every answer ([`clock`]).
//! - [`supervisor`]: one session per assignment; sessions start, stop and restart as the
//!   assignments long poll ([`assignments`]) changes the set, and stop when ingestion fences
//!   them (409 `stale_generation`).
//!
//! Nothing here logs a credential or the agent token: secrets travel as [`secrecy`] types and
//! [`stonefly_protocol::SecretValue`], which never print.

pub mod assignments;
pub mod clock;
pub mod control;
pub mod health;
pub mod link;
pub mod supervisor;

mod backoff;

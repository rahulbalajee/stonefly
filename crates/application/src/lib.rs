//! Use cases and the ports they depend on.
//!
//! Services here orchestrate the domain: they check permissions, call domain constructors and
//! rules, and talk to the outside world only through the traits in [`ports`]. Adapters in the
//! `infra-*` crates implement those traits; the transport layer (`api`) calls the services.

pub mod agents;
pub mod alerting;
pub mod audit;
pub mod engine;
mod error;
pub mod identity;
pub mod ingest;
pub mod monitoring;
pub mod ports;
pub mod status;
pub mod system;

pub use error::AppError;

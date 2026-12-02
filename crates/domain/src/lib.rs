//! Domain model and rules for Stonefly.
//!
//! This crate is pure: it performs no I/O, has no async code and depends on no framework.
//! Every invariant lives here, encoded in types where possible, so the outer layers cannot
//! construct an invalid value.

pub mod agents;
pub mod alerting;
mod error;
pub mod identity;
pub mod monitoring;
pub mod probe;

pub use error::{ValidationError, ValidationErrors, Validator};

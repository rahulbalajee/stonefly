//! The hardened outbound fetcher: every request a probe agent makes to a stream goes through
//! here. Address policy after DNS resolution, redirects, limits, timings, credentials and
//! redaction (plan 4.6, ADR 0016).

mod policy;

pub use policy::{AddressPolicy, Refused};

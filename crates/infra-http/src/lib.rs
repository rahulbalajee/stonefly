//! The hardened outbound fetcher: every request a probe agent makes to a stream goes through
//! here. Address policy after DNS resolution, redirects, limits, timings, credentials and
//! redaction (plan 4.6, ADR 0016).

mod auth;
mod fetcher;
mod guard;
mod limits;
mod policy;
mod record;
mod redact;
mod resolver;
mod scrub;

pub use auth::{
    CredentialError, CredentialKind, CredentialScheme, CredentialSpec, OutgoingRequest,
    StaticCredentials,
};
pub use fetcher::{BuildError, DEFAULT_USER_AGENT, Fetch, FetchRequest, Fetcher, FetcherBuilder};
pub use guard::MAX_URL_BYTES;
pub use limits::{InvalidLimits, Limits, RequestKind};
pub use policy::{AddressPolicy, InvalidNat64Prefix, Nat64Prefix, Refused};
pub use record::{
    FetchRecord, MAX_HEADER_VALUE, MAX_HEADERS, RECORDED_HEADER_PREFIXES, RECORDED_HEADERS,
    RecordedHeader, Redirect, ResponseRecord,
};
pub use redact::{REDACTED, RedactedUrl, Redaction};
pub use resolver::{HostResolver, SystemResolver};

//! Monitoring configuration: channels, their endpoints, the auth profiles that unlock protected
//! streams, and the probe profiles that set how much of a stream is fetched.
//!
//! A channel is the logical stream an operator thinks about ("Sports 1"); an endpoint is one
//! place to watch it from (an origin, a CDN). Both carry labels instead of a fixed hierarchy,
//! so customer, job id, CDN or tier are filters, not schema.
//!
//! Kinds are registries. Where an endpoint's playback URL comes from ([`SourceKind`]) and what
//! an auth profile adds to each request ([`CredentialKind`]) are enums whose variants carry and
//! validate their own configuration. A later kind (a playback API resolver that mints fresh
//! watermark URLs, a CDN signed-URL generator) is a new variant with its own rules, not a
//! schema rewrite. Exhaustive matches make every place that must learn about it fail to build.

mod allowed_hosts;
mod auth_profile;
mod channel;
mod credential;
mod endpoint;
mod ids;
mod labels;
mod names;
mod playback_url;
mod probe_profile;
mod source;

pub use allowed_hosts::{AllowedHosts, HostPattern};
pub use auth_profile::{AuthProfile, AuthProfileChanges, NewAuthProfile, StoredAuthProfile};
pub use channel::{Channel, ChannelChanges, NewChannel};
pub use credential::{
    Credential, CredentialKind, CredentialSummary, MAX_NAME_LEN, NameError, RESERVED_HEADERS,
    StaticCredential, check_cookie_name, check_header_name, check_query_name,
};
pub use endpoint::{Endpoint, EndpointChanges, NewEndpoint, ProbingChange, StoredEndpoint};
pub use ids::{AuthProfileId, ChannelId, EndpointId, ProbeProfileId};
pub use labels::{LabelKey, LabelSelector, LabelValue, Labels};
pub use names::{AuthProfileName, ChannelName, EndpointName, ProbeProfileName};
pub use playback_url::{PlaybackUrl, UrlDifferences};
pub use probe_profile::{
    NamedProbeProfile, NewProbeProfile, ProbeProfileChanges, ProbeProfileDescription,
    SeverityChange, StoredProbeProfile, parse_check_severities,
};
pub use source::{EndpointSource, SourceKind, StreamFormat};

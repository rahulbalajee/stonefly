//! Monitoring configuration use cases: channels and their endpoints, auth profiles and the
//! probe profiles endpoints choose from.
//!
//! Every service checks the actor's permission first, works inside the actor's tenant only,
//! and writes each change with its audit entry through one repository call, so the adapter can
//! commit both together. Updates carry the version the caller read; a stale one is a
//! [`AppError::VersionConflict`], never a silent overwrite.

mod auth_profiles;
mod channels;
mod credential_codec;
mod details;
mod endpoint_urls;
mod endpoints;
mod probe_profiles;
mod probe_secrets;
mod redaction;

pub use auth_profiles::{AuthProfileService, CreateAuthProfile, UpdateAuthProfile};
pub use channels::{ChannelService, CreateChannel, UpdateChannel};
pub use endpoint_urls::EndpointUrlService;
pub use endpoints::{EndpointService, EndpointSpec, UpdateEndpoint, UpdatedEndpoint};
pub use probe_profiles::ProbeProfileService;
pub use probe_secrets::ProbeSecrets;
pub use redaction::{
    FillRefused, IngestScrubber, MIN_SCRUBBED_CHARS, REDACTED, RETIRED_CREDENTIAL_KEPT,
    RecordScrubber, Redactor, Scrub, UNOPENED_CREDENTIAL_RETRY, fill_url, withhold_record,
};

use stonefly_domain::ValidationError;

use crate::AppError;
use crate::ports::{Reference, WriteOutcome};

/// Where a refused write's reference came from, so the error names the field the caller sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fields {
    /// The endpoint's own body (`auth_profile_id`).
    Endpoint,
    /// An endpoint inside a channel's create request (`endpoints.auth_profile_id`).
    InlineEndpoint,
}

/// `Ok` when the write happened, otherwise the error the refusal means for the caller.
/// `entity` reads as a noun ("auth profile"), `name` is the row's name.
fn written(
    entity: &'static str,
    name: &str,
    outcome: WriteOutcome,
    fields: Fields,
) -> Result<(), AppError> {
    Err(match outcome {
        WriteOutcome::Written => return Ok(()),
        WriteOutcome::NotFound => AppError::NotFound { entity },
        WriteOutcome::VersionConflict { current } => AppError::VersionConflict { entity, current },
        WriteOutcome::NameTaken => AppError::Conflict(match entity {
            "endpoint" => format!("an endpoint named {name:?} already exists in this channel"),
            _ => format!("a {entity} named {name:?} already exists"),
        }),
        // The channel service names the endpoint by its position before it gets here.
        WriteOutcome::EndpointNameTaken { .. } => AppError::Conflict(
            "two endpoints of the channel have the same name, ignoring case".to_owned(),
        ),
        WriteOutcome::MissingReference(reference) => {
            let (field, reason) = match (reference, fields) {
                (Reference::Channel, Fields::Endpoint | Fields::InlineEndpoint) => {
                    ("channel_id", "no such channel")
                }
                (Reference::AuthProfile, Fields::Endpoint) => {
                    ("auth_profile_id", "no such auth profile")
                }
                (Reference::AuthProfile, Fields::InlineEndpoint) => {
                    ("endpoints.auth_profile_id", "no such auth profile")
                }
                (Reference::ProbeProfile, Fields::Endpoint) => {
                    ("probe_profile_id", "no such probe profile")
                }
                (Reference::ProbeProfile, Fields::InlineEndpoint) => {
                    ("endpoints.probe_profile_id", "no such probe profile")
                }
                // Only a channel names a schedule.
                (Reference::Schedule, Fields::Endpoint | Fields::InlineEndpoint) => {
                    ("schedule_id", "no such schedule")
                }
            };
            ValidationError::new(field, reason).into()
        }
        WriteOutcome::InUse { endpoints } => AppError::Conflict(format!(
            "the {entity} is used by {endpoints} endpoint{}; point them elsewhere first (the \
             endpoints list filters by auth_profile_id)",
            if endpoints == 1 { "" } else { "s" }
        )),
        WriteOutcome::HostNotAllowed { .. } => ValidationError::new(
            match fields {
                Fields::Endpoint => "source.url",
                Fields::InlineEndpoint => "endpoints.source.url",
            },
            HOST_NOT_ALLOWED,
        )
        .into(),
        WriteOutcome::HostsInUse { endpoints } => AppError::Conflict(format!(
            "{endpoints} endpoint{} of this {entity} use{} a host the new allowed_hosts leave \
             out; change their URL or profile first (the endpoints list filters by \
             auth_profile_id)",
            if endpoints == 1 { "" } else { "s" },
            if endpoints == 1 { "s" } else { "" }
        )),
        // No monitoring write is limited this way.
        WriteOutcome::LimitReached { limit } => {
            AppError::Conflict(format!("unexpected limit of {limit} reached"))
        }
    })
}

/// Why an endpoint cannot use its auth profile with its URL.
const HOST_NOT_ALLOWED: &str = "the URL's host is not one of the auth profile's allowed_hosts, so its credential would be \
     sent where it is not meant to go; add the host to the profile or use another profile";

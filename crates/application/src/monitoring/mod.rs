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
mod endpoints;
mod probe_profiles;
mod probe_secrets;

pub use auth_profiles::{AuthProfileService, CreateAuthProfile, UpdateAuthProfile};
pub use channels::{ChannelService, CreateChannel, UpdateChannel};
pub use endpoints::{EndpointService, EndpointSpec, UpdateEndpoint};
pub use probe_profiles::ProbeProfileService;
pub use probe_secrets::ProbeSecrets;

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
            };
            ValidationError::new(field, reason).into()
        }
        WriteOutcome::InUse { endpoints } => AppError::Conflict(format!(
            "the {entity} is used by {endpoints} endpoint{}; point them elsewhere first",
            if endpoints == 1 { "" } else { "s" }
        )),
    })
}

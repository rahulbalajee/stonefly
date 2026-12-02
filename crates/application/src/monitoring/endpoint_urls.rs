//! An endpoint's URLs as an operator may see them whole: "Copy full URL" on a row of its
//! request log, filled back from the endpoint's own URL at view time (owner decision 20), and
//! in Phase 3 the sealed URL's reveal ADR 0014 plans. Both are reveals of what the records and
//! the reads keep hidden, so both pass the one gate here.

use std::sync::Arc;

use stonefly_domain::ValidationError;
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::{CredentialSummary, EndpointId, EndpointSource};
use url::Url;

use super::fill_url;
use crate::AppError;
use crate::ports::{AuthProfileRepository, EndpointRepository, UrlRedaction};

/// The field a refusal names: the URL the caller sent.
const FIELD: &str = "url";

pub struct EndpointUrlService {
    endpoints: Arc<dyn EndpointRepository>,
    profiles: Arc<dyn AuthProfileRepository>,
    redaction: Arc<dyn UrlRedaction>,
}

impl std::fmt::Debug for EndpointUrlService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointUrlService").finish_non_exhaustive()
    }
}

impl EndpointUrlService {
    /// `redaction` is the probe agents' (`Redaction::new()` in the fetcher crate): what a fill
    /// must redact back to. It is every endpoint's today; an endpoint that may keep its query
    /// values needs its own here (ADR 0016).
    pub fn new(
        endpoints: Arc<dyn EndpointRepository>,
        profiles: Arc<dyn AuthProfileRepository>,
        redaction: Arc<dyn UrlRedaction>,
    ) -> Self {
        Self {
            endpoints,
            profiles,
            redaction,
        }
    }

    /// `shown`, a URL of the endpoint's records as they show it, with each redacted piece put
    /// back from the endpoint's URL ([`fill_url`]). A URL that cannot be filled exactly is a
    /// validation error on `url` that says which part, never a guess.
    pub async fn full_url(
        &self,
        actor: &Actor,
        id: EndpointId,
        shown: &str,
    ) -> Result<Url, AppError> {
        may_reveal(actor)?;
        let endpoint = self
            .endpoints
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: "endpoint" })?;
        let credential_query_names = match endpoint.auth_profile_id() {
            None => Some(Vec::new()),
            // Names only: the profile's summary is stored in clear beside its sealed values,
            // which are never opened here. A profile named but gone (a delete is refused while
            // an endpoint uses it, so only a race) leaves which names it set unknown.
            Some(profile) => self
                .profiles
                .get(actor.tenant(), profile)
                .await?
                .map(|profile| match profile.summary() {
                    CredentialSummary::Static {
                        query_parameter_names,
                        ..
                    } => query_parameter_names.clone(),
                }),
        };
        let url = match endpoint.source() {
            EndpointSource::Static { url } => url.as_url(),
        };
        // Phase 3 writes the audit entry of each reveal here, once the fill succeeded.
        fill_url(
            shown,
            url,
            credential_query_names.as_deref(),
            self.redaction.as_ref(),
        )
        .map_err(|refused| ValidationError::new(FIELD, refused.to_string()).into())
    }
}

/// Who may see an endpoint's URL whole. In Phase 2 whoever may read the endpoint: its URL is
/// readable there in full (owner decision 9), and a fill holds nothing that URL and the record
/// do not. Phase 3 gives reveals a permission of their own (`endpoint_urls:reveal`), checked
/// here for every kind of reveal.
fn may_reveal(actor: &Actor) -> Result<(), AppError> {
    Ok(actor.require(Permission::ChannelsRead)?)
}

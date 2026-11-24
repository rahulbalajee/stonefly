use std::sync::Arc;

use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, ProbeProfileService,
};

use crate::auth::Authenticator;

/// Shared state for the public API handlers. Cheap to clone: everything is behind an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub identity: Arc<IdentityService>,
    pub auth: Arc<dyn Authenticator>,
    pub channels: Arc<ChannelService>,
    pub endpoints: Arc<EndpointService>,
    pub auth_profiles: Arc<AuthProfileService>,
    pub probe_profiles: Arc<ProbeProfileService>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish_non_exhaustive()
    }
}

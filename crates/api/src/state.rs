use std::sync::Arc;

use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, ProbeProfileService,
};
use stonefly_application::status::StatusService;

use crate::auth::Authenticator;
use crate::events::EventHub;

/// Shared state for the public API handlers. Cheap to clone: everything is behind an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub identity: Arc<IdentityService>,
    pub auth: Arc<dyn Authenticator>,
    pub channels: Arc<ChannelService>,
    pub endpoints: Arc<EndpointService>,
    /// Copy full URL: a request log's URL filled back from its endpoint's.
    pub endpoint_urls: Arc<EndpointUrlService>,
    pub auth_profiles: Arc<AuthProfileService>,
    pub probe_profiles: Arc<ProbeProfileService>,
    pub status: Arc<StatusService>,
    /// The process's one fan-out of live status changes; run it with [`EventHub::run`].
    pub events: EventHub,
    pub agents: Arc<AgentDirectory>,
    pub probe_tests: Arc<ProbeTestService>,
    pub alert_rules: Arc<AlertRuleService>,
    /// Seals notification channel secrets and never opens one: secrets are write-only here.
    pub notification_channels: Arc<NotificationChannelService>,
    pub notification_routes: Arc<RouteService>,
    pub mutes: Arc<MuteService>,
    pub schedules: Arc<ScheduleService>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish_non_exhaustive()
    }
}

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use stonefly_application::AppError;
use stonefly_application::audit::AuditActor;
use stonefly_application::identity::{IdentityService, ProvisionUser};
use stonefly_domain::identity::{Actor, Permission};
use tokio::sync::OnceCell;

use crate::error::ApiError;
use crate::state::AppState;

/// Where the process runs. Only `Local` allows development shortcuts such as
/// [`DevAuthenticator`]. Every deployed environment, including test clusters in the cloud,
/// runs as `Production`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    Local,
    Production,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("authentication required")]
    Unauthenticated,
    #[error("authentication failed")]
    Failed(#[source] AppError),
}

impl From<AuthError> for ApiError {
    fn from(err: AuthError) -> Self {
        match err {
            AuthError::Unauthenticated => Self::Unauthenticated,
            AuthError::Failed(app) => Self::from(app),
        }
    }
}

/// Turns a request into an authenticated [`Actor`].
#[async_trait]
pub trait Authenticator: Send + Sync {
    async fn authenticate(&self, parts: &Parts) -> Result<Actor, AuthError>;
}

/// Extractor for handlers that require a signed-in caller.
#[derive(Debug, Clone)]
pub struct Authenticated(pub Actor);

impl FromRequestParts<AppState> for Authenticated {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        state
            .auth
            .authenticate(parts)
            .await
            .map(Self)
            .map_err(ApiError::from)
    }
}

/// A permission a route needs, as a type, so the extractor that checks it is chosen in the
/// handler's signature.
pub(crate) trait RoutePermission {
    const PERMISSION: Permission;
}

/// `channels:write`: create, change and delete channels and endpoints.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChannelsWrite;

impl RoutePermission for ChannelsWrite {
    const PERMISSION: Permission = Permission::ChannelsWrite;
}

/// `channels:read`: the status of channels and endpoints, their history and live events.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChannelsRead;

impl RoutePermission for ChannelsRead {
    const PERMISSION: Permission = Permission::ChannelsRead;
}

/// `agents:read`: the registered probe agents.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AgentsRead;

impl RoutePermission for AgentsRead {
    const PERMISSION: Permission = Permission::AgentsRead;
}

/// `probe_tests:run`: test a stream before saving it, and read the result.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeTestsRun;

impl RoutePermission for ProbeTestsRun {
    const PERMISSION: Permission = Permission::ProbeTestsRun;
}

/// `auth_profiles:write`: create, change and delete auth profiles.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AuthProfilesWrite;

impl RoutePermission for AuthProfilesWrite {
    const PERMISSION: Permission = Permission::AuthProfilesWrite;
}

/// `alerting:write`: create, change and delete alert rules and mutes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AlertingWrite;

impl RoutePermission for AlertingWrite {
    const PERMISSION: Permission = Permission::AlertingWrite;
}

/// `schedules:write`: create, change and delete schedules.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SchedulesWrite;

impl RoutePermission for SchedulesWrite {
    const PERMISSION: Permission = Permission::SchedulesWrite;
}

/// Extractor for handlers that need a permission: a signed-in caller who holds `P`.
///
/// Placed before the path, query and body extractors, it refuses a caller without the
/// permission before anything they sent is read, so they get 403 and never the 422 field list
/// or a 400 describing their body. The services check the permission again; this only decides
/// which answer comes first.
#[derive(Debug, Clone)]
pub(crate) struct Authorized<P>(pub(crate) Actor, pub(crate) PhantomData<P>);

impl<P: RoutePermission + Send> FromRequestParts<AppState> for Authorized<P> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Authenticated(actor) = Authenticated::from_request_parts(parts, state).await?;
        actor
            .require(P::PERMISSION)
            .map_err(|forbidden| ApiError::Forbidden(forbidden.0))?;
        Ok(Self(actor, PhantomData))
    }
}

/// Refused: the development authenticator only runs with `Environment::Local`.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error(
    "development authentication is not allowed in a production environment; \
     use STONEFLY_ENVIRONMENT=local for local development"
)]
pub struct DevAuthRefused;

/// Signs every request in as one fixed development user, provisioned on first use.
///
/// For local development only: construction fails unless the environment is `Local`, so a
/// misconfigured deployment refuses to start instead of serving an open API.
pub struct DevAuthenticator {
    identity: Arc<IdentityService>,
    profile: ProvisionUser,
    actor: OnceCell<Actor>,
}

impl std::fmt::Debug for DevAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevAuthenticator")
            .field("email", &self.profile.email)
            .finish_non_exhaustive()
    }
}

impl DevAuthenticator {
    pub fn new(
        environment: Environment,
        identity: Arc<IdentityService>,
        profile: ProvisionUser,
    ) -> Result<Self, DevAuthRefused> {
        match environment {
            Environment::Local => Ok(Self {
                identity,
                profile,
                actor: OnceCell::new(),
            }),
            Environment::Production => Err(DevAuthRefused),
        }
    }
}

#[async_trait]
impl Authenticator for DevAuthenticator {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        self.actor
            .get_or_try_init(|| async {
                self.identity
                    .provision(self.profile.clone(), AuditActor::System("dev-auth"))
                    .await
            })
            .await
            .cloned()
            .map_err(AuthError::Failed)
    }
}

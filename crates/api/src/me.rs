use axum::Json;
use axum::extract::State;
use jiff::Timestamp;
use serde::Serialize;
use stonefly_domain::identity::{Permission, Role, User};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Authenticated;
use crate::error::{ApiError, Problem};
use crate::state::AppState;

/// A named set of permissions.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[schema(as = Role)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RoleDto {
    Viewer,
    Operator,
    Admin,
}

impl From<Role> for RoleDto {
    fn from(role: Role) -> Self {
        match role {
            Role::Viewer => Self::Viewer,
            Role::Operator => Self::Operator,
            Role::Admin => Self::Admin,
        }
    }
}

/// One thing a user may do. Checks are always made on permissions, never on role names.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[schema(as = Permission)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionDto {
    ViewMonitoring,
    ManageMonitoring,
    ManageAlerting,
    Administer,
    #[serde(rename = "channels:read")]
    ChannelsRead,
    #[serde(rename = "channels:write")]
    ChannelsWrite,
    #[serde(rename = "auth_profiles:read")]
    AuthProfilesRead,
    #[serde(rename = "auth_profiles:write")]
    AuthProfilesWrite,
    #[serde(rename = "probe_tests:run")]
    ProbeTestsRun,
    #[serde(rename = "agents:read")]
    AgentsRead,
    #[serde(rename = "alerting:read")]
    AlertingRead,
    #[serde(rename = "alerting:write")]
    AlertingWrite,
    #[serde(rename = "schedules:read")]
    SchedulesRead,
    #[serde(rename = "schedules:write")]
    SchedulesWrite,
}

impl From<Permission> for PermissionDto {
    fn from(permission: Permission) -> Self {
        match permission {
            Permission::ViewMonitoring => Self::ViewMonitoring,
            Permission::ManageMonitoring => Self::ManageMonitoring,
            Permission::ManageAlerting => Self::ManageAlerting,
            Permission::Administer => Self::Administer,
            Permission::ChannelsRead => Self::ChannelsRead,
            Permission::ChannelsWrite => Self::ChannelsWrite,
            Permission::AuthProfilesRead => Self::AuthProfilesRead,
            Permission::AuthProfilesWrite => Self::AuthProfilesWrite,
            Permission::ProbeTestsRun => Self::ProbeTestsRun,
            Permission::AgentsRead => Self::AgentsRead,
            Permission::AlertingRead => Self::AlertingRead,
            Permission::AlertingWrite => Self::AlertingWrite,
            Permission::SchedulesRead => Self::SchedulesRead,
            Permission::SchedulesWrite => Self::SchedulesWrite,
        }
    }
}

/// The signed-in user.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[schema(as = Me)]
pub(crate) struct MeResponse {
    id: Uuid,
    tenant_id: Uuid,
    email: String,
    display_name: String,
    role: RoleDto,
    /// What this user may do. The UI uses it to show or hide controls; the API enforces it
    /// regardless.
    permissions: Vec<PermissionDto>,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
}

impl From<User> for MeResponse {
    fn from(user: User) -> Self {
        Self {
            id: user.id().as_uuid(),
            tenant_id: user.tenant_id().as_uuid(),
            email: user.email().as_str().to_owned(),
            display_name: user.display_name().as_str().to_owned(),
            role: user.role().into(),
            permissions: user
                .role()
                .permissions()
                .into_iter()
                .map(PermissionDto::from)
                .collect(),
            created_at: user.created_at(),
        }
    }
}

/// The signed-in user and what they may do.
#[utoipa::path(
    get,
    path = "/me",
    tag = "identity",
    operation_id = "getMe",
    responses(
        (status = 200, description = "The signed-in user", body = MeResponse),
        (status = 401, description = "Not signed in", body = Problem,
            content_type = "application/problem+json"),
        (status = 503, description = "A dependency is unavailable", body = Problem,
            content_type = "application/problem+json"),
    )
)]
pub(crate) async fn get_me(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
) -> Result<Json<MeResponse>, ApiError> {
    let user = state.identity.me(&actor).await?;
    Ok(Json(user.into()))
}

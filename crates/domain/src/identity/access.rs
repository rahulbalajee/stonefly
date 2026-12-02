use std::fmt;
use std::str::FromStr;

use super::{TenantId, UserId};
use crate::ValidationError;

/// What a user may do. Roles are fixed sets of permissions; checks are always made against a
/// permission, never against a role name, so roles can be reshaped without touching callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Read streams, status, incidents and reports.
    ViewMonitoring,
    /// Create, change and delete streams, schedules and probe settings.
    ManageMonitoring,
    /// Change alert rules, notification channels, routing and mutes.
    ManageAlerting,
    /// Manage users, tokens, agents and service settings.
    Administer,
    /// Read channels, endpoints and probe profiles.
    ChannelsRead,
    /// Create, change and delete channels and endpoints.
    ChannelsWrite,
    /// Read auth profiles: names and which headers, parameters or cookies they set, never the
    /// secret values, which no API returns.
    AuthProfilesRead,
    /// Create, change and delete auth profiles, including their secrets.
    AuthProfilesWrite,
    /// Run a probe test: an agent fetches a URL and reports what it found, before the stream
    /// is saved. It sends requests from the agents' addresses, so it is an operator's action.
    ProbeTestsRun,
    /// Read the probe agents: region, last poll, streams assigned, clock offset. Nothing
    /// secret.
    AgentsRead,
    /// Read alert rules, notification channels (never their secrets), routes and mutes.
    AlertingRead,
    /// Create, change and delete alert rules, notification channels, routes and mutes.
    AlertingWrite,
    /// Read schedules: when streams are expected live.
    SchedulesRead,
    /// Create, change and delete schedules.
    SchedulesWrite,
}

impl Permission {
    pub const ALL: [Self; 14] = [
        Self::ViewMonitoring,
        Self::ManageMonitoring,
        Self::ManageAlerting,
        Self::Administer,
        Self::ChannelsRead,
        Self::ChannelsWrite,
        Self::AuthProfilesRead,
        Self::AuthProfilesWrite,
        Self::ProbeTestsRun,
        Self::AgentsRead,
        Self::AlertingRead,
        Self::AlertingWrite,
        Self::SchedulesRead,
        Self::SchedulesWrite,
    ];

    /// The resource permissions of the API plan (`channels:read`) are named resource then
    /// verb, so each new resource adds a pair without renaming the earlier ones.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ViewMonitoring => "view_monitoring",
            Self::ManageMonitoring => "manage_monitoring",
            Self::ManageAlerting => "manage_alerting",
            Self::Administer => "administer",
            Self::ChannelsRead => "channels:read",
            Self::ChannelsWrite => "channels:write",
            Self::AuthProfilesRead => "auth_profiles:read",
            Self::AuthProfilesWrite => "auth_profiles:write",
            Self::ProbeTestsRun => "probe_tests:run",
            Self::AgentsRead => "agents:read",
            Self::AlertingRead => "alerting:read",
            Self::AlertingWrite => "alerting:write",
            Self::SchedulesRead => "schedules:read",
            Self::SchedulesWrite => "schedules:write",
        }
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Sees everything, changes nothing.
    Viewer,
    /// Runs monitoring day to day: streams, schedules and alerting.
    Operator,
    /// Everything, including users and settings.
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    /// Viewers read everything an operator configures, secrets excepted (no role can read
    /// those back). Operators change monitoring configuration; only admins administer.
    pub fn grants(self, permission: Permission) -> bool {
        match permission {
            Permission::ViewMonitoring
            | Permission::ChannelsRead
            | Permission::AuthProfilesRead
            | Permission::AgentsRead
            | Permission::AlertingRead
            | Permission::SchedulesRead => true,
            Permission::ManageMonitoring
            | Permission::ManageAlerting
            | Permission::ChannelsWrite
            | Permission::AuthProfilesWrite
            | Permission::ProbeTestsRun
            | Permission::AlertingWrite
            | Permission::SchedulesWrite => match self {
                Self::Viewer => false,
                Self::Operator | Self::Admin => true,
            },
            Permission::Administer => match self {
                Self::Viewer | Self::Operator => false,
                Self::Admin => true,
            },
        }
    }

    pub fn permissions(self) -> Vec<Permission> {
        Permission::ALL
            .into_iter()
            .filter(|p| self.grants(*p))
            .collect()
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "viewer" => Ok(Self::Viewer),
            "operator" => Ok(Self::Operator),
            "admin" => Ok(Self::Admin),
            other => Err(ValidationError::new(
                "role",
                format!("unknown role {other:?}; expected viewer, operator or admin"),
            )),
        }
    }
}

/// The authenticated principal behind a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    tenant: TenantId,
    user: UserId,
    role: Role,
}

/// The actor lacks a permission the operation needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("missing permission {0}")]
pub struct Forbidden(pub Permission);

impl Actor {
    pub fn new(tenant: TenantId, user: UserId, role: Role) -> Self {
        Self { tenant, user, role }
    }

    pub fn tenant(&self) -> TenantId {
        self.tenant
    }

    pub fn user(&self) -> UserId {
        self.user
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn can(&self, permission: Permission) -> bool {
        self.role.grants(permission)
    }

    pub fn require(&self, permission: Permission) -> Result<(), Forbidden> {
        if self.can(permission) {
            Ok(())
        } else {
            Err(Forbidden(permission))
        }
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn actor(role: Role) -> Actor {
        Actor::new(
            TenantId::from_uuid(Uuid::from_u128(1)),
            UserId::from_uuid(Uuid::from_u128(2)),
            role,
        )
    }

    #[test]
    fn role_permission_matrix() {
        let cases = [
            (
                Role::Viewer,
                vec![
                    Permission::ViewMonitoring,
                    Permission::ChannelsRead,
                    Permission::AuthProfilesRead,
                    Permission::AgentsRead,
                    Permission::AlertingRead,
                    Permission::SchedulesRead,
                ],
            ),
            (
                Role::Operator,
                vec![
                    Permission::ViewMonitoring,
                    Permission::ManageMonitoring,
                    Permission::ManageAlerting,
                    Permission::ChannelsRead,
                    Permission::ChannelsWrite,
                    Permission::AuthProfilesRead,
                    Permission::AuthProfilesWrite,
                    Permission::ProbeTestsRun,
                    Permission::AgentsRead,
                    Permission::AlertingRead,
                    Permission::AlertingWrite,
                    Permission::SchedulesRead,
                    Permission::SchedulesWrite,
                ],
            ),
            (Role::Admin, Permission::ALL.to_vec()),
        ];
        for (role, expected) in cases {
            assert_eq!(role.permissions(), expected, "{role}");
        }
    }

    #[test]
    fn require_reports_the_missing_permission() {
        assert_eq!(
            actor(Role::Viewer).require(Permission::ManageMonitoring),
            Err(Forbidden(Permission::ManageMonitoring))
        );
        assert_eq!(actor(Role::Admin).require(Permission::Administer), Ok(()));
    }

    #[test]
    fn role_round_trips_through_its_name() {
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
        }
        assert!("root".parse::<Role>().is_err());
    }
}

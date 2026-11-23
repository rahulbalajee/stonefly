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
}

impl Permission {
    pub const ALL: [Self; 4] = [
        Self::ViewMonitoring,
        Self::ManageMonitoring,
        Self::ManageAlerting,
        Self::Administer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ViewMonitoring => "view_monitoring",
            Self::ManageMonitoring => "manage_monitoring",
            Self::ManageAlerting => "manage_alerting",
            Self::Administer => "administer",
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

    pub fn grants(self, permission: Permission) -> bool {
        match permission {
            Permission::ViewMonitoring => true,
            Permission::ManageMonitoring | Permission::ManageAlerting => match self {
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
            (Role::Viewer, vec![Permission::ViewMonitoring]),
            (
                Role::Operator,
                vec![
                    Permission::ViewMonitoring,
                    Permission::ManageMonitoring,
                    Permission::ManageAlerting,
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

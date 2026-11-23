//! Audit entries: who changed what, and when.
//!
//! Every mutating repository method takes the entry to write in the same transaction as the
//! change itself, so a change can never be stored without its audit record.

use jiff::Timestamp;
use serde_json::Value;
use stonefly_domain::identity::{Actor, TenantId, UserId};
use uuid::Uuid;

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditActor {
    User(UserId),
    /// The service itself, with a short name for the component (`"dev-auth"`, `"engine"`).
    System(&'static str),
}

impl AuditActor {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::System(_) => "system",
        }
    }

    pub fn user_id(&self) -> Option<UserId> {
        match self {
            Self::User(id) => Some(*id),
            Self::System(_) => None,
        }
    }

    pub fn system_name(&self) -> Option<&'static str> {
        match self {
            Self::User(_) => None,
            Self::System(name) => Some(name),
        }
    }
}

impl From<&Actor> for AuditActor {
    fn from(actor: &Actor) -> Self {
        Self::User(actor.user())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub occurred_at: Timestamp,
    pub actor: AuditActor,
    /// Dotted verb, for example `tenant.created` or `user.created`.
    pub action: &'static str,
    pub target_kind: &'static str,
    pub target_id: Option<Uuid>,
    /// Facts about the change worth keeping. Never secrets.
    pub details: Value,
}

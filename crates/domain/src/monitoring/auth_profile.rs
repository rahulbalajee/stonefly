use jiff::Timestamp;

use super::{AuthProfileId, AuthProfileName, CredentialKind, CredentialSummary};
use crate::identity::TenantId;

/// Everything needed to create an auth profile. The credential itself is sealed by the
/// application's cipher and stored next to the profile; the profile only knows its summary.
#[derive(Debug, Clone)]
pub struct NewAuthProfile {
    pub id: AuthProfileId,
    pub tenant_id: TenantId,
    pub name: AuthProfileName,
    pub summary: CredentialSummary,
    pub now: Timestamp,
}

/// The fields an auth profile update may change. A `summary` means the credential was
/// replaced: always a change, because the values it does not show may differ.
#[derive(Debug, Clone, Default)]
pub struct AuthProfileChanges {
    pub name: Option<AuthProfileName>,
    pub summary: Option<CredentialSummary>,
}

/// A named credential that endpoints refer to, seen without its secret values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProfile {
    id: AuthProfileId,
    tenant_id: TenantId,
    name: AuthProfileName,
    summary: CredentialSummary,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl AuthProfile {
    pub fn new(new: NewAuthProfile) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            summary: new.summary,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored profile. Only repositories call this.
    pub fn restore(
        id: AuthProfileId,
        tenant_id: TenantId,
        name: AuthProfileName,
        summary: CredentialSummary,
        created_at: Timestamp,
        updated_at: Timestamp,
        version: i64,
    ) -> Self {
        Self {
            id,
            tenant_id,
            name,
            summary,
            created_at,
            updated_at,
            version,
        }
    }

    /// The profile after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: AuthProfileChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        let mut changed = false;
        if let Some(name) = changes.name.filter(|name| *name != self.name) {
            next.name = name;
            changed = true;
        }
        if let Some(summary) = changes.summary {
            next.summary = summary;
            changed = true;
        }
        changed.then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    pub fn id(&self) -> AuthProfileId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &AuthProfileName {
        &self.name
    }

    pub fn credential_kind(&self) -> CredentialKind {
        self.summary.kind()
    }

    /// Which names the credential sets, never its values.
    pub fn summary(&self) -> &CredentialSummary {
        &self.summary
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    /// Optimistic concurrency version, incremented on every stored change.
    pub fn version(&self) -> i64 {
        self.version
    }
}

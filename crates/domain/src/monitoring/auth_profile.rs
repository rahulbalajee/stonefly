use jiff::Timestamp;

use super::{AllowedHosts, AuthProfileId, AuthProfileName, CredentialKind, CredentialSummary};
use crate::identity::TenantId;

/// Everything needed to create an auth profile. The credential itself is sealed by the
/// application's cipher and stored next to the profile; the profile only knows its summary.
#[derive(Debug, Clone)]
pub struct NewAuthProfile {
    pub id: AuthProfileId,
    pub tenant_id: TenantId,
    pub name: AuthProfileName,
    pub allowed_hosts: AllowedHosts,
    pub summary: CredentialSummary,
    pub now: Timestamp,
}

/// The fields an auth profile update may change. A `summary` means the credential was
/// replaced: always a change, because the values it does not show may differ.
#[derive(Debug, Clone, Default)]
pub struct AuthProfileChanges {
    pub name: Option<AuthProfileName>,
    pub allowed_hosts: Option<AllowedHosts>,
    pub summary: Option<CredentialSummary>,
}

/// A stored auth profile, field by field. Only repositories build one.
#[derive(Debug, Clone)]
pub struct StoredAuthProfile {
    pub id: AuthProfileId,
    pub tenant_id: TenantId,
    pub name: AuthProfileName,
    pub allowed_hosts: AllowedHosts,
    pub summary: CredentialSummary,
    pub credential_generation: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// A named credential that endpoints refer to, seen without its secret values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProfile {
    id: AuthProfileId,
    tenant_id: TenantId,
    name: AuthProfileName,
    allowed_hosts: AllowedHosts,
    summary: CredentialSummary,
    credential_generation: i64,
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
            allowed_hosts: new.allowed_hosts,
            summary: new.summary,
            credential_generation: 1,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored profile. Only repositories call this.
    pub fn restore(stored: StoredAuthProfile) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            allowed_hosts: stored.allowed_hosts,
            summary: stored.summary,
            credential_generation: stored.credential_generation,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The profile after `changes`, one version later, or `None` when nothing would change. A
    /// replaced credential takes the new version as its generation; a rename keeps it.
    pub fn apply(&self, changes: AuthProfileChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        let mut changed = false;
        let mut replaced = false;
        if let Some(name) = changes.name.filter(|name| *name != self.name) {
            next.name = name;
            changed = true;
        }
        if let Some(hosts) = changes
            .allowed_hosts
            .filter(|hosts| *hosts != self.allowed_hosts)
        {
            next.allowed_hosts = hosts;
            changed = true;
        }
        if let Some(summary) = changes.summary {
            next.summary = summary;
            changed = true;
            replaced = true;
        }
        changed.then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            if replaced {
                next.credential_generation = next.version;
            }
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

    /// The hosts the credential may be sent to. An endpoint uses the profile only with a URL
    /// on one of them.
    pub fn allowed_hosts(&self) -> &AllowedHosts {
        &self.allowed_hosts
    }

    pub fn credential_kind(&self) -> CredentialKind {
        self.summary.kind()
    }

    /// Which names the credential sets, never its values.
    pub fn summary(&self) -> &CredentialSummary {
        &self.summary
    }

    /// The version at which the stored credential was sealed. It is bound into the
    /// ciphertext's context, so an older ciphertext copied over the current one (a revoked
    /// credential put back) does not open.
    pub fn credential_generation(&self) -> i64 {
        self.credential_generation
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

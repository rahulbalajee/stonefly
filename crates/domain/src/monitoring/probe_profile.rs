use super::ProbeProfileId;
use crate::identity::TenantId;
use crate::probe::{ProbeProfile, ProfileKind};

/// A probe profile an endpoint can select: an id and a name over one of the rule profiles.
///
/// Phase 1 has the three built-ins only. They belong to no tenant (every tenant shares them)
/// and are read-only. A tenant's own profiles, a built-in kind plus threshold overrides, are a
/// later addition that keeps this shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedProbeProfile {
    id: ProbeProfileId,
    tenant_id: Option<TenantId>,
    name: String,
    description: String,
    kind: ProfileKind,
    builtin: bool,
}

impl NamedProbeProfile {
    /// The built-in profile of `kind`, with its fixed id.
    pub fn builtin(kind: ProfileKind) -> Self {
        let (id, description) = match kind {
            ProfileKind::Light => (
                ProbeProfileId::LIGHT,
                "Top and bottom rendition, one segment a minute from the lowest. For fleet-wide \
                 coverage at the least CDN egress.",
            ),
            ProfileKind::Standard => (
                ProbeProfileId::STANDARD,
                "Every rendition, one segment per rendition a minute, staggered. The default.",
            ),
            ProfileKind::Full => (
                ProbeProfileId::FULL,
                "Every rendition, every new segment. For premium events.",
            ),
        };
        Self {
            id,
            tenant_id: None,
            name: kind.as_str().to_owned(),
            description: description.to_owned(),
            kind,
            builtin: true,
        }
    }

    /// The three built-ins, lightest first.
    pub fn builtins() -> Vec<Self> {
        ProfileKind::ALL.into_iter().map(Self::builtin).collect()
    }

    /// Rebuilds a stored profile. Only repositories call this.
    pub fn restore(
        id: ProbeProfileId,
        tenant_id: Option<TenantId>,
        name: String,
        description: String,
        kind: ProfileKind,
        builtin: bool,
    ) -> Self {
        Self {
            id,
            tenant_id,
            name,
            description,
            kind,
            builtin,
        }
    }

    pub fn id(&self) -> ProbeProfileId {
        self.id
    }

    /// `None` for a built-in, which every tenant shares.
    pub fn tenant_id(&self) -> Option<TenantId> {
        self.tenant_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn kind(&self) -> ProfileKind {
        self.kind
    }

    pub fn is_builtin(&self) -> bool {
        self.builtin
    }

    /// The rules the agent and the checks run with.
    pub fn profile(&self) -> ProbeProfile {
        ProbeProfile::builtin(self.kind)
    }
}

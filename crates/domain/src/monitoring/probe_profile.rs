use std::collections::BTreeMap;

use super::{ProbeProfileId, ProbeProfileName};
use crate::ValidationError;
use crate::identity::TenantId;
use crate::probe::{CheckKind, CheckSeverities, ProbeProfile, ProfileKind, Severity};

/// What a probe profile is for, in words: 0 to 500 characters after trimming, on one line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeProfileDescription(String);

impl ProbeProfileDescription {
    pub const MAX_LEN: usize = 500;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let description = raw.trim();
        if description.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "description",
                format!("must be at most {} characters long", Self::MAX_LEN),
            ));
        }
        if description.chars().any(char::is_control) {
            return Err(ValidationError::new(
                "description",
                "must not contain control characters such as tabs or line breaks",
            ));
        }
        Ok(Self(description.to_owned()))
    }

    /// A stored description, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Check severities from the names a caller sent, each kind's name to the severity its
/// findings should carry. A name that is no check kind is refused without being quoted back:
/// it is the caller's text.
pub fn parse_check_severities<'a>(
    entries: impl IntoIterator<Item = (&'a str, Severity)>,
) -> Result<CheckSeverities, ValidationError> {
    let mut overrides = BTreeMap::new();
    for (name, severity) in entries {
        let kind = CheckKind::parse(name).ok_or_else(|| {
            ValidationError::new("check_severities", "names a check kind that does not exist")
        })?;
        overrides.insert(kind, severity);
    }
    Ok(CheckSeverities::new(overrides))
}

/// `severities` with only the kinds whose severity differs from the kind's default: what a
/// profile keeps, so two spellings of the same judgement compare and store alike.
fn overrides_only(severities: &CheckSeverities) -> CheckSeverities {
    CheckSeverities::new(
        severities
            .overrides()
            .iter()
            .filter(|(kind, severity)| **severity != kind.default_severity())
            .map(|(kind, severity)| (*kind, *severity))
            .collect(),
    )
}

/// Everything needed to create a tenant's own probe profile.
#[derive(Debug, Clone)]
pub struct NewProbeProfile {
    pub id: ProbeProfileId,
    pub tenant_id: TenantId,
    pub name: ProbeProfileName,
    pub description: ProbeProfileDescription,
    /// Whose probing it uses. Fixed once created.
    pub kind: ProfileKind,
    /// Entries equal to a kind's default are dropped, not refused.
    pub check_severities: CheckSeverities,
}

/// The fields a probe profile update may change: its judgement and how it is named, never
/// its kind. Each is replaced whole when given.
#[derive(Debug, Clone, Default)]
pub struct ProbeProfileChanges {
    pub name: Option<ProbeProfileName>,
    pub description: Option<ProbeProfileDescription>,
    pub check_severities: Option<CheckSeverities>,
}

/// A stored probe profile, field by field. Only repositories build one.
#[derive(Debug, Clone)]
pub struct StoredProbeProfile {
    pub id: ProbeProfileId,
    pub tenant_id: Option<TenantId>,
    pub name: ProbeProfileName,
    pub description: ProbeProfileDescription,
    pub kind: ProfileKind,
    pub builtin: bool,
    pub check_severities: CheckSeverities,
    pub version: i64,
}

/// A kind whose severity an update changed, with the severity in force before and after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeverityChange {
    pub kind: CheckKind,
    pub before: Severity,
    pub after: Severity,
}

/// A probe profile an endpoint can select: an id and a name over one of the rule profiles,
/// with the check severities its endpoints are judged by.
///
/// The three built-ins belong to no tenant (every tenant shares them), judge by the defaults
/// and are read-only. A tenant's own profile uses a built-in kind's probing (what an agent
/// fetches) with severities of its own: only the kinds that differ from their default are
/// kept. Its kind is fixed once created, so changing a profile changes how its endpoints are
/// judged and never what is fetched for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedProbeProfile {
    id: ProbeProfileId,
    tenant_id: Option<TenantId>,
    name: ProbeProfileName,
    description: ProbeProfileDescription,
    kind: ProfileKind,
    builtin: bool,
    check_severities: CheckSeverities,
    version: i64,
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
            name: ProbeProfileName::restore(kind.as_str().to_owned()),
            description: ProbeProfileDescription::restore(description.to_owned()),
            kind,
            builtin: true,
            check_severities: CheckSeverities::default(),
            version: 1,
        }
    }

    /// The three built-ins, lightest first.
    pub fn builtins() -> Vec<Self> {
        ProfileKind::ALL.into_iter().map(Self::builtin).collect()
    }

    /// A tenant's own profile, at its first version.
    pub fn new(new: NewProbeProfile) -> Self {
        Self {
            id: new.id,
            tenant_id: Some(new.tenant_id),
            name: new.name,
            description: new.description,
            kind: new.kind,
            builtin: false,
            check_severities: overrides_only(&new.check_severities),
            version: 1,
        }
    }

    /// Rebuilds a stored profile. Only repositories call this.
    pub fn restore(stored: StoredProbeProfile) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            description: stored.description,
            kind: stored.kind,
            builtin: stored.builtin,
            check_severities: stored.check_severities,
            version: stored.version,
        }
    }

    /// The profile after `changes`, one version later, or `None` when nothing would change.
    /// Severities compare by what they resolve to, so restating a default changes nothing. The
    /// kind is never changed. The built-ins are not changed at all: the service refuses first.
    pub fn apply(&self, changes: ProbeProfileChanges) -> Option<Self> {
        let mut next = self.clone();
        let mut changed = false;
        if let Some(name) = changes.name.filter(|name| *name != self.name) {
            next.name = name;
            changed = true;
        }
        if let Some(description) = changes
            .description
            .filter(|description| *description != self.description)
        {
            next.description = description;
            changed = true;
        }
        if let Some(severities) = changes
            .check_severities
            .map(|severities| overrides_only(&severities))
            .filter(|severities| *severities != self.check_severities)
        {
            next.check_severities = severities;
            changed = true;
        }
        changed.then(|| {
            next.version = self.version + 1;
            next
        })
    }

    /// The kinds whose severity differs between this profile and `next`, in reason order.
    pub fn severity_changes(&self, next: &Self) -> Vec<SeverityChange> {
        CheckKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let before = self.check_severities.of(kind);
                let after = next.check_severities.of(kind);
                (before != after).then_some(SeverityChange {
                    kind,
                    before,
                    after,
                })
            })
            .collect()
    }

    pub fn id(&self) -> ProbeProfileId {
        self.id
    }

    /// `None` for a built-in, which every tenant shares.
    pub fn tenant_id(&self) -> Option<TenantId> {
        self.tenant_id
    }

    pub fn name(&self) -> &ProbeProfileName {
        &self.name
    }

    pub fn description(&self) -> &ProbeProfileDescription {
        &self.description
    }

    pub fn kind(&self) -> ProfileKind {
        self.kind
    }

    pub fn is_builtin(&self) -> bool {
        self.builtin
    }

    /// The severities its endpoints' findings carry: the overrides it keeps, the defaults for
    /// every other kind.
    pub fn check_severities(&self) -> &CheckSeverities {
        &self.check_severities
    }

    /// Optimistic concurrency version, incremented on every stored change.
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The rules the agent fetches by and the checks judge by.
    pub fn profile(&self) -> ProbeProfile {
        ProbeProfile::builtin(self.kind)
    }
}

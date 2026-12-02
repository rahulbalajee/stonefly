//! Alert rules: which channels a rule judges, what it asks of them, how sure it must be before
//! it opens an incident and before it resolves one.

use std::fmt;

use jiff::{SignedDuration, Timestamp};

use super::{AlertRuleId, Condition, StatusCondition};
use crate::identity::TenantId;
use crate::monitoring::{LabelSelector, Labels};
use crate::{ValidationError, ValidationErrors, Validator};

/// How urgent an incident is, which decides where it is routed and how PagerDuty ranks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IncidentSeverity {
    Critical,
    Warning,
}

impl IncidentSeverity {
    pub const ALL: [Self; 2] = [Self::Critical, Self::Warning];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Warning => "warning",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|severity| severity.as_str() == raw.trim())
            .ok_or_else(|| ValidationError::new("severity", "must be one of: critical, warning"))
    }
}

impl fmt::Display for IncidentSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How long a condition must hold before a rule acts on it: true for `open_after` before an
/// incident opens, false for `resolve_after` before it resolves. Both are seen time: a spell of
/// unknown starts the count again (ADR 0018).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
    open_after: SignedDuration,
    resolve_after: SignedDuration,
}

impl Hold {
    /// The longest either hold may be: a day. A rule that waits longer is not an alert.
    pub const MAX_SECONDS: i64 = 86_400;

    /// A hold of whole seconds, each from 0 to [`Self::MAX_SECONDS`]. Zero acts on the reading
    /// that makes the condition true (or false) at once.
    pub fn from_seconds(open_after: i64, resolve_after: i64) -> Result<Self, ValidationErrors> {
        let mut v = Validator::default();
        let open = v.check(seconds("open_after_seconds", open_after));
        let resolve = v.check(seconds("resolve_after_seconds", resolve_after));
        v.finish(|| {
            Some(Self {
                open_after: open?,
                resolve_after: resolve?,
            })
        })
    }

    /// A stored hold, trusted as it passed [`Self::from_seconds`]. Only repositories call this.
    pub fn restore(open_after_seconds: i64, resolve_after_seconds: i64) -> Self {
        Self {
            open_after: SignedDuration::from_secs(open_after_seconds),
            resolve_after: SignedDuration::from_secs(resolve_after_seconds),
        }
    }

    pub fn open_after(&self) -> SignedDuration {
        self.open_after
    }

    pub fn resolve_after(&self) -> SignedDuration {
        self.resolve_after
    }
}

fn seconds(field: &'static str, value: i64) -> Result<SignedDuration, ValidationError> {
    if (0..=Hold::MAX_SECONDS).contains(&value) {
        Ok(SignedDuration::from_secs(value))
    } else {
        Err(ValidationError::new(
            field,
            format!("must be from 0 to {} seconds", Hold::MAX_SECONDS),
        ))
    }
}

/// A rule's name, 1 to 100 characters after trimming. Unique among a tenant's rules, ignoring
/// case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RuleName(String);

impl RuleName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        super::parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Everything needed to create a rule. Ids and timestamps come from the caller so the domain
/// stays deterministic.
#[derive(Debug, Clone)]
pub struct NewAlertRule {
    pub id: AlertRuleId,
    pub tenant_id: TenantId,
    pub name: RuleName,
    pub selector: LabelSelector,
    pub condition: Condition,
    pub severity: IncidentSeverity,
    pub hold: Hold,
    pub enabled: bool,
    pub now: Timestamp,
}

/// The fields a rule update may change. `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct AlertRuleChanges {
    pub name: Option<RuleName>,
    pub selector: Option<LabelSelector>,
    pub condition: Option<Condition>,
    pub severity: Option<IncidentSeverity>,
    pub hold: Option<Hold>,
    pub enabled: Option<bool>,
}

/// A rule as a repository stored it, for [`AlertRule::restore`].
#[derive(Debug, Clone)]
pub struct StoredAlertRule {
    pub id: AlertRuleId,
    pub tenant_id: TenantId,
    pub name: RuleName,
    pub selector: LabelSelector,
    pub condition: Condition,
    pub severity: IncidentSeverity,
    pub hold: Hold,
    pub enabled: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// An alert rule. It judges the channels its selector matches (an empty selector matches every
/// channel), each on its own: an incident is one rule on one channel for one episode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertRule {
    id: AlertRuleId,
    tenant_id: TenantId,
    name: RuleName,
    selector: LabelSelector,
    condition: Condition,
    severity: IncidentSeverity,
    hold: Hold,
    enabled: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl AlertRule {
    /// A rule that has not been stored yet.
    pub fn new(new: NewAlertRule) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            selector: new.selector,
            condition: new.condition,
            severity: new.severity,
            hold: new.hold,
            enabled: new.enabled,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored rule. Only repositories call this.
    pub fn restore(stored: StoredAlertRule) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            selector: stored.selector,
            condition: stored.condition,
            severity: stored.severity,
            hold: stored.hold,
            enabled: stored.enabled,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The rule after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: AlertRuleChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        if let Some(name) = changes.name {
            next.name = name;
        }
        if let Some(selector) = changes.selector {
            next.selector = selector;
        }
        if let Some(condition) = changes.condition {
            next.condition = condition;
        }
        if let Some(severity) = changes.severity {
            next.severity = severity;
        }
        if let Some(hold) = changes.hold {
            next.hold = hold;
        }
        if let Some(enabled) = changes.enabled {
            next.enabled = enabled;
        }
        (next != *self).then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    /// Whether the rule judges a channel with these labels: it is enabled and its selector
    /// matches them.
    pub fn judges(&self, labels: &Labels) -> bool {
        self.enabled && labels.matches(&self.selector)
    }

    pub fn id(&self) -> AlertRuleId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &RuleName {
        &self.name
    }

    pub fn selector(&self) -> &LabelSelector {
        &self.selector
    }

    pub fn condition(&self) -> &Condition {
        &self.condition
    }

    pub fn severity(&self) -> IncidentSeverity {
        self.severity
    }

    pub fn hold(&self) -> Hold {
        self.hold
    }

    pub fn enabled(&self) -> bool {
        self.enabled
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

/// A rule every tenant starts with (plan 4.10): stored rows, editable like any other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRule {
    pub name: &'static str,
    pub condition: Condition,
    pub severity: IncidentSeverity,
    pub hold: Hold,
}

impl DefaultRule {
    /// The rule for a tenant, matching every channel and enabled.
    pub fn for_tenant(&self, id: AlertRuleId, tenant_id: TenantId, now: Timestamp) -> AlertRule {
        AlertRule::new(NewAlertRule {
            id,
            tenant_id,
            name: RuleName(self.name.to_owned()),
            selector: LabelSelector::default(),
            condition: self.condition.clone(),
            severity: self.severity,
            hold: self.hold,
            enabled: true,
            now,
        })
    }
}

/// The two rules every tenant is seeded with (decision D3): "Stream down" pages after 10 s of
/// down and resolves after 60 s of anything else, so a flapping stream stays on one PagerDuty
/// incident; "Stream degraded" warns after 120 s and resolves after 120 s, routed to chat only.
/// Advisories have no condition that selects them, so they never notify.
pub fn default_rules() -> Vec<DefaultRule> {
    vec![
        DefaultRule {
            name: "Stream down",
            condition: Condition::Status(StatusCondition::down()),
            severity: IncidentSeverity::Critical,
            hold: Hold::restore(10, 60),
        },
        DefaultRule {
            name: "Stream degraded",
            condition: Condition::Status(StatusCondition::degraded()),
            severity: IncidentSeverity::Warning,
            hold: Hold::restore(120, 120),
        },
    ]
}

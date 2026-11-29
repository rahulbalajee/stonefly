//! Notification routes: which notification channels hear of which incidents. Every route that
//! matches an incident applies, and the union of their channels receives it.

use std::collections::BTreeSet;

use jiff::Timestamp;

use super::{IncidentSeverity, NotificationChannelId, RouteId};
use crate::identity::TenantId;
use crate::monitoring::{LabelSelector, Labels};
use crate::{ValidationError, ValidationErrors, Validator};

/// A route's name, 1 to 100 characters after trimming. Unique among a tenant's routes, ignoring
/// case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteName(String);

impl RouteName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        super::parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`]. Only repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What a route sends: incidents of these severities on channels its selector matches, to
/// these notification channels. Empty channels are allowed, as the seeded routes start: the
/// route then sends nothing until a channel is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTarget {
    severities: BTreeSet<IncidentSeverity>,
    selector: LabelSelector,
    channels: BTreeSet<NotificationChannelId>,
}

impl RouteTarget {
    /// At most this many notification channels per route.
    pub const MAX_CHANNELS: usize = 32;

    pub fn new(
        severities: impl IntoIterator<Item = IncidentSeverity>,
        selector: LabelSelector,
        channels: impl IntoIterator<Item = NotificationChannelId>,
    ) -> Result<Self, ValidationErrors> {
        let severities: BTreeSet<_> = severities.into_iter().collect();
        let channels: BTreeSet<_> = channels.into_iter().collect();
        let mut v = Validator::default();
        if severities.is_empty() {
            v.push(ValidationError::new(
                "severities",
                "must name at least one severity: critical or warning",
            ));
        }
        if channels.len() > Self::MAX_CHANNELS {
            v.push(ValidationError::new(
                "channel_ids",
                format!(
                    "at most {} notification channels per route",
                    Self::MAX_CHANNELS
                ),
            ));
        }
        v.finish(|| {
            Some(Self {
                severities,
                selector,
                channels,
            })
        })
    }

    /// A stored target, trusted as it passed [`Self::new`]. Only repositories call this.
    pub fn restore(
        severities: impl IntoIterator<Item = IncidentSeverity>,
        selector: LabelSelector,
        channels: impl IntoIterator<Item = NotificationChannelId>,
    ) -> Self {
        Self {
            severities: severities.into_iter().collect(),
            selector,
            channels: channels.into_iter().collect(),
        }
    }

    /// The severities, ordered.
    pub fn severities(&self) -> impl Iterator<Item = IncidentSeverity> + '_ {
        self.severities.iter().copied()
    }

    pub fn selector(&self) -> &LabelSelector {
        &self.selector
    }

    /// The notification channels, ordered by id.
    pub fn channels(&self) -> impl Iterator<Item = NotificationChannelId> + '_ {
        self.channels.iter().copied()
    }

    /// Whether an incident of `severity` on a channel with these labels takes this route.
    pub fn matches(&self, severity: IncidentSeverity, labels: &Labels) -> bool {
        self.severities.contains(&severity) && labels.matches(&self.selector)
    }
}

#[derive(Debug, Clone)]
pub struct NewRoute {
    pub id: RouteId,
    pub tenant_id: TenantId,
    pub name: RouteName,
    pub target: RouteTarget,
    pub now: Timestamp,
}

#[derive(Debug, Clone, Default)]
pub struct RouteChanges {
    pub name: Option<RouteName>,
    pub target: Option<RouteTarget>,
}

#[derive(Debug, Clone)]
pub struct StoredRoute {
    pub id: RouteId,
    pub tenant_id: TenantId,
    pub name: RouteName,
    pub target: RouteTarget,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    id: RouteId,
    tenant_id: TenantId,
    name: RouteName,
    target: RouteTarget,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl Route {
    pub fn new(new: NewRoute) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            target: new.target,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored route. Only repositories call this.
    pub fn restore(stored: StoredRoute) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            target: stored.target,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The route after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: RouteChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        if let Some(name) = changes.name {
            next.name = name;
        }
        if let Some(target) = changes.target {
            next.target = target;
        }
        (next != *self).then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    pub fn id(&self) -> RouteId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &RouteName {
        &self.name
    }

    pub fn target(&self) -> &RouteTarget {
        &self.target
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    pub fn version(&self) -> i64 {
        self.version
    }
}

/// The notification channels an incident of `severity` on a channel with these labels goes
/// to: the union over every route that matches it, each channel once.
pub fn recipients(
    routes: &[Route],
    severity: IncidentSeverity,
    labels: &Labels,
) -> BTreeSet<NotificationChannelId> {
    routes
        .iter()
        .filter(|route| route.target.matches(severity, labels))
        .flat_map(|route| route.target.channels())
        .collect()
}

/// A route every tenant starts with: stored rows, editable, with no channels until an operator
/// adds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoute {
    pub name: &'static str,
    pub severities: &'static [IncidentSeverity],
}

impl DefaultRoute {
    /// The route for a tenant: every channel, no notification channel yet.
    pub fn for_tenant(&self, id: RouteId, tenant_id: TenantId, now: Timestamp) -> Route {
        Route::new(NewRoute {
            id,
            tenant_id,
            name: RouteName(self.name.to_owned()),
            target: RouteTarget::restore(
                self.severities.iter().copied(),
                LabelSelector::default(),
                [],
            ),
            now,
        })
    }
}

/// "Pages" takes critical incidents (PagerDuty goes here); "Chat" takes critical and warning
/// ones (Slack goes here), so a degraded stream reaches chat and never the pager by default.
pub fn default_routes() -> Vec<DefaultRoute> {
    vec![
        DefaultRoute {
            name: "Pages",
            severities: &[IncidentSeverity::Critical],
        },
        DefaultRoute {
            name: "Chat",
            severities: &[IncidentSeverity::Critical, IncidentSeverity::Warning],
        },
    ]
}

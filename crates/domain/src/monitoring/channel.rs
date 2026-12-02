use jiff::Timestamp;

use super::{ChannelId, ChannelName, Labels};
use crate::alerting::ScheduleId;
use crate::identity::TenantId;

/// Everything needed to create a channel. Ids and timestamps come from the caller so the domain
/// stays deterministic.
#[derive(Debug, Clone)]
pub struct NewChannel {
    pub id: ChannelId,
    pub tenant_id: TenantId,
    pub name: ChannelName,
    pub labels: Labels,
    /// The schedule saying when it is expected live; `None`: always (ADR 0020).
    pub schedule_id: Option<ScheduleId>,
    pub now: Timestamp,
}

/// The fields a channel update may change. `None` leaves a field as it is; `schedule_id:
/// Some(None)` takes the schedule away.
#[derive(Debug, Clone, Default)]
pub struct ChannelChanges {
    pub name: Option<ChannelName>,
    pub labels: Option<Labels>,
    pub schedule_id: Option<Option<ScheduleId>>,
}

/// A channel as a repository stored it, for [`Channel::restore`].
#[derive(Debug, Clone)]
pub struct StoredChannel {
    pub id: ChannelId,
    pub tenant_id: TenantId,
    pub name: ChannelName,
    pub labels: Labels,
    pub schedule_id: Option<ScheduleId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// A logical stream as an operator names it. Its endpoints are the places it is watched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    id: ChannelId,
    tenant_id: TenantId,
    name: ChannelName,
    labels: Labels,
    schedule_id: Option<ScheduleId>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl Channel {
    /// A channel that has not been stored yet.
    pub fn new(new: NewChannel) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            labels: new.labels,
            schedule_id: new.schedule_id,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored channel. Only repositories call this.
    pub fn restore(stored: StoredChannel) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            labels: stored.labels,
            schedule_id: stored.schedule_id,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The channel after `changes`, one version later, or `None` when nothing would change, so
    /// a form saved without edits neither bumps the version nor writes an audit entry.
    pub fn apply(&self, changes: ChannelChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        let mut changed = false;
        if let Some(name) = changes.name.filter(|name| *name != self.name) {
            next.name = name;
            changed = true;
        }
        if let Some(labels) = changes.labels.filter(|labels| *labels != self.labels) {
            next.labels = labels;
            changed = true;
        }
        if let Some(schedule_id) = changes
            .schedule_id
            .filter(|schedule_id| *schedule_id != self.schedule_id)
        {
            next.schedule_id = schedule_id;
            changed = true;
        }
        changed.then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    pub fn id(&self) -> ChannelId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &ChannelName {
        &self.name
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    /// The schedule the channel follows, if any.
    pub fn schedule_id(&self) -> Option<ScheduleId> {
        self.schedule_id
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

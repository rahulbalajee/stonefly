use jiff::Timestamp;

use super::{ChannelId, ChannelName, Labels};
use crate::identity::TenantId;

/// Everything needed to create a channel. Ids and timestamps come from the caller so the domain
/// stays deterministic.
#[derive(Debug, Clone)]
pub struct NewChannel {
    pub id: ChannelId,
    pub tenant_id: TenantId,
    pub name: ChannelName,
    pub labels: Labels,
    pub now: Timestamp,
}

/// The fields a channel update may change. `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct ChannelChanges {
    pub name: Option<ChannelName>,
    pub labels: Option<Labels>,
}

/// A logical stream as an operator names it. Its endpoints are the places it is watched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    id: ChannelId,
    tenant_id: TenantId,
    name: ChannelName,
    labels: Labels,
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
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored channel. Only repositories call this.
    pub fn restore(
        id: ChannelId,
        tenant_id: TenantId,
        name: ChannelName,
        labels: Labels,
        created_at: Timestamp,
        updated_at: Timestamp,
        version: i64,
    ) -> Self {
        Self {
            id,
            tenant_id,
            name,
            labels,
            created_at,
            updated_at,
            version,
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

use jiff::Timestamp;

use super::{
    AuthProfileId, ChannelId, EndpointId, EndpointName, EndpointSource, Labels, ProbeProfileId,
    StreamFormat,
};
use crate::identity::TenantId;
use crate::probe::ProfileKind;

/// Everything needed to create an endpoint.
#[derive(Debug, Clone)]
pub struct NewEndpoint {
    pub id: EndpointId,
    pub tenant_id: TenantId,
    pub channel_id: ChannelId,
    pub name: EndpointName,
    pub labels: Labels,
    pub format: StreamFormat,
    pub source: EndpointSource,
    pub auth_profile_id: Option<AuthProfileId>,
    pub probe_profile_id: ProbeProfileId,
    pub enabled: bool,
    pub now: Timestamp,
}

/// A stored endpoint, field by field. Only repositories build one.
#[derive(Debug, Clone)]
pub struct StoredEndpoint {
    pub id: EndpointId,
    pub tenant_id: TenantId,
    pub channel_id: ChannelId,
    pub name: EndpointName,
    pub labels: Labels,
    pub format: StreamFormat,
    pub source: EndpointSource,
    pub auth_profile_id: Option<AuthProfileId>,
    pub probe_profile_id: ProbeProfileId,
    pub enabled: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// The fields an endpoint update may change. `None` leaves a field as it is;
/// `auth_profile_id: Some(None)` removes the profile. An endpoint never moves to another
/// channel: its history belongs to the channel it was created in.
#[derive(Debug, Clone, Default)]
pub struct EndpointChanges {
    pub name: Option<EndpointName>,
    pub labels: Option<Labels>,
    pub source: Option<EndpointSource>,
    pub auth_profile_id: Option<Option<AuthProfileId>>,
    pub probe_profile_id: Option<ProbeProfileId>,
    pub enabled: Option<bool>,
}

/// One place a channel is watched from: a source of playback URLs in one format, the auth
/// profile its requests carry and the probe profile that sets how much of it is fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    id: EndpointId,
    tenant_id: TenantId,
    channel_id: ChannelId,
    name: EndpointName,
    labels: Labels,
    format: StreamFormat,
    source: EndpointSource,
    auth_profile_id: Option<AuthProfileId>,
    probe_profile_id: ProbeProfileId,
    enabled: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl Endpoint {
    /// An endpoint that has not been stored yet.
    pub fn new(new: NewEndpoint) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            channel_id: new.channel_id,
            name: new.name,
            labels: new.labels,
            format: new.format,
            source: new.source,
            auth_profile_id: new.auth_profile_id,
            probe_profile_id: new.probe_profile_id,
            enabled: new.enabled,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    pub fn restore(stored: StoredEndpoint) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            channel_id: stored.channel_id,
            name: stored.name,
            labels: stored.labels,
            format: stored.format,
            source: stored.source,
            auth_profile_id: stored.auth_profile_id,
            probe_profile_id: stored.probe_profile_id,
            enabled: stored.enabled,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The endpoint after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: EndpointChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        let mut changed = false;
        if let Some(name) = changes.name.filter(|v| *v != self.name) {
            next.name = name;
            changed = true;
        }
        if let Some(labels) = changes.labels.filter(|v| *v != self.labels) {
            next.labels = labels;
            changed = true;
        }
        if let Some(source) = changes.source.filter(|v| *v != self.source) {
            next.source = source;
            changed = true;
        }
        if let Some(profile) = changes
            .auth_profile_id
            .filter(|v| *v != self.auth_profile_id)
        {
            next.auth_profile_id = profile;
            changed = true;
        }
        if let Some(profile) = changes
            .probe_profile_id
            .filter(|v| *v != self.probe_profile_id)
        {
            next.probe_profile_id = profile;
            changed = true;
        }
        if let Some(enabled) = changes.enabled.filter(|v| *v != self.enabled) {
            next.enabled = enabled;
            changed = true;
        }
        changed.then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    pub fn id(&self) -> EndpointId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn channel_id(&self) -> ChannelId {
        self.channel_id
    }

    pub fn name(&self) -> &EndpointName {
        &self.name
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    pub fn format(&self) -> StreamFormat {
        self.format
    }

    pub fn source(&self) -> &EndpointSource {
        &self.source
    }

    pub fn auth_profile_id(&self) -> Option<AuthProfileId> {
        self.auth_profile_id
    }

    pub fn probe_profile_id(&self) -> ProbeProfileId {
        self.probe_profile_id
    }

    /// A disabled endpoint keeps its configuration and history but is not probed.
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

    /// What an update to `next` changes of how this endpoint is probed, if anything (ADR 0015):
    /// its source (the URL and how it is resolved) or its format, which decide what is read,
    /// or only its probe profile, which probes differently when it is of another kind
    /// ([`ProbingChange::probes_differently`]). The endpoint's stored measurements describe
    /// what this configuration read, so an update that probes differently starts them afresh
    /// and fences the sessions still running this one. The name, the labels and `enabled`
    /// change neither what is read nor how, and neither does the auth profile: a credential
    /// decides whether the origin answers, not what the stream is, and its measurements stay
    /// true under another one.
    pub fn probing_change(&self, next: &Self) -> Option<ProbingChange> {
        if self.source != next.source || self.format != next.format {
            Some(ProbingChange::Reads)
        } else if self.probe_profile_id != next.probe_profile_id {
            Some(ProbingChange::Profile)
        } else {
            None
        }
    }
}

/// What an endpoint update changes of how the endpoint is probed
/// ([`Endpoint::probing_change`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbingChange {
    /// Another source or format: another stream, or another reader, whatever the profiles.
    Reads,
    /// Another probe profile, and nothing else that probing depends on.
    Profile,
}

impl ProbingChange {
    /// Whether the endpoint is probed differently after the change, leaving a probe profile of
    /// kind `from` for one of kind `to`. Profiles of one kind use that kind's probing (what an
    /// agent fetches and the thresholds the checks use) and differ in check severities only,
    /// so a move between them changes how findings are judged, as editing a profile's
    /// severities does, and every measurement stays true. Another kind fetches other
    /// renditions or segments.
    pub fn probes_differently(self, from: ProfileKind, to: ProfileKind) -> bool {
        match self {
            Self::Reads => true,
            Self::Profile => from != to,
        }
    }
}

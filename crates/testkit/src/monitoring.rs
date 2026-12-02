//! An in-memory monitoring configuration store that behaves like the PostgreSQL adapters:
//! tenant scoping, case-insensitive unique names among live rows, references checked on every
//! write, soft deletes, versions, id-ordered pages and audit entries written with the change.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jiff::Timestamp;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AuthProfileRepository, ChannelRepository, EndpointAudit, EndpointFilter, EndpointRepository,
    EndpointUpdate, MemoryReset, MemoryResetCause, Page, PageRequest, ProbeProfileRepository,
    ProbeRestart, Reference, RepoError, SealedSecret, StoredSecret, WriteOutcome,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AuthProfile, AuthProfileId, Channel, ChannelId, Endpoint, EndpointId, LabelSelector,
    NamedProbeProfile, ProbeProfileId,
};
use stonefly_domain::probe::EndpointState;
use uuid::Uuid;

use crate::{lock, unavailable};

#[derive(Debug, Clone)]
struct Row<T> {
    value: T,
    deleted: bool,
}

#[derive(Debug, Clone)]
struct ProfileRow {
    profile: AuthProfile,
    sealed: Option<SealedSecret>,
    /// The generation the sealed credential was bound to, as the database keeps it apart from
    /// the profile.
    generation: i64,
    deleted: bool,
}

#[derive(Debug, Default)]
struct State {
    channels: BTreeMap<Uuid, Row<Channel>>,
    endpoints: BTreeMap<Uuid, Row<Endpoint>>,
    profiles: BTreeMap<Uuid, ProfileRow>,
    /// Tenants' own probe profiles; the built-ins are [`NamedProbeProfile::builtins`].
    probe_profiles: BTreeMap<Uuid, Row<NamedProbeProfile>>,
    audit: Vec<AuditEntry>,
    /// The endpoints whose probing an update asked to start afresh, in order.
    restarted: Vec<EndpointId>,
    /// The endpoints a test says have a stored probe memory (`mark_measured`).
    measured: BTreeSet<Uuid>,
}

/// See the module documentation. `set_available(false)` makes every call fail as an outage
/// would.
#[derive(Debug)]
pub struct InMemoryMonitoringStore {
    state: Mutex<State>,
    available: AtomicBool,
}

impl Default for InMemoryMonitoringStore {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            available: AtomicBool::new(true),
        }
    }
}

impl InMemoryMonitoringStore {
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    pub fn audit_entries(&self) -> Vec<AuditEntry> {
        lock(&self.state).audit.clone()
    }

    /// The endpoints whose probing a stored update asked to start afresh
    /// ([`EndpointRepository::update`] with a [`ProbeRestart`]), in order.
    pub fn restarted(&self) -> Vec<EndpointId> {
        lock(&self.state).restarted.clone()
    }

    /// Gives `endpoint` a stored probe memory, as its first report would. This store keeps no
    /// probe state, so a restart sets aside only the memory a test gave it here, and reports
    /// it as the database does (cause `ConfigChanged`, this build's format).
    pub fn mark_measured(&self, endpoint: EndpointId) {
        lock(&self.state).measured.insert(endpoint.as_uuid());
    }

    fn ensure_available(&self) -> Result<(), RepoError> {
        if self.available.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

/// Stands in for the unique indexes on `lower(name)`. Rust's folding differs from PostgreSQL's
/// on a few letters ("İ"), which only the repository tests against PostgreSQL can show.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn page<T: Clone>(rows: impl Iterator<Item = (Uuid, T)>, request: PageRequest) -> Page<T> {
    let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
    let mut items: Vec<(Uuid, T)> = rows
        .filter(|(id, _)| request.after.is_none_or(|after| *id > after))
        .take(limit.saturating_add(1))
        .collect();
    let more = items.len() > limit;
    items.truncate(limit);
    let next_after = if more {
        items.last().map(|(id, _)| *id)
    } else {
        None
    };
    Page {
        items: items.into_iter().map(|(_, item)| item).collect(),
        next_after,
    }
}

impl State {
    fn live_channel(&self, tenant: TenantId, id: Uuid) -> Option<&Channel> {
        self.channels
            .get(&id)
            .filter(|row| !row.deleted && row.value.tenant_id() == tenant)
            .map(|row| &row.value)
    }

    fn live_endpoint(&self, tenant: TenantId, id: Uuid) -> Option<&Endpoint> {
        self.endpoints
            .get(&id)
            .filter(|row| !row.deleted && row.value.tenant_id() == tenant)
            .map(|row| &row.value)
    }

    fn live_profile(&self, tenant: TenantId, id: Uuid) -> Option<&ProfileRow> {
        self.profiles
            .get(&id)
            .filter(|row| !row.deleted && row.profile.tenant_id() == tenant)
    }

    /// A built-in, or a live probe profile of the tenant.
    fn visible_probe_profile(&self, tenant: TenantId, id: Uuid) -> Option<NamedProbeProfile> {
        NamedProbeProfile::builtins()
            .into_iter()
            .find(|p| p.id().as_uuid() == id)
            .or_else(|| self.live_probe_profile(tenant, id).cloned())
    }

    fn live_probe_profile(&self, tenant: TenantId, id: Uuid) -> Option<&NamedProbeProfile> {
        self.probe_profiles
            .get(&id)
            .filter(|row| !row.deleted && row.value.tenant_id() == Some(tenant))
            .map(|row| &row.value)
    }

    /// Whether `profile`'s name is a built-in's or another live profile's of its tenant.
    fn probe_profile_name_taken(&self, profile: &NamedProbeProfile) -> bool {
        let name = profile.name().as_str();
        NamedProbeProfile::builtins()
            .iter()
            .any(|builtin| same_name(builtin.name().as_str(), name))
            || self.probe_profiles.values().any(|row| {
                !row.deleted
                    && row.value.id() != profile.id()
                    && row.value.tenant_id() == profile.tenant_id()
                    && same_name(row.value.name().as_str(), name)
            })
    }

    /// Why an endpoint cannot be written as it is, if it cannot: a reference that does not
    /// resolve, or a URL host its auth profile does not allow.
    fn refusal(&self, endpoint: &Endpoint) -> Option<WriteOutcome> {
        let tenant = endpoint.tenant_id();
        if self
            .live_channel(tenant, endpoint.channel_id().as_uuid())
            .is_none()
        {
            return Some(WriteOutcome::MissingReference(Reference::Channel));
        }
        if let Some(profile) = endpoint.auth_profile_id() {
            let Some(row) = self.live_profile(tenant, profile.as_uuid()) else {
                return Some(WriteOutcome::MissingReference(Reference::AuthProfile));
            };
            if !row
                .profile
                .allowed_hosts()
                .permits(endpoint.source().host())
            {
                return Some(WriteOutcome::HostNotAllowed {
                    endpoint: endpoint.id(),
                });
            }
        }
        let probe = endpoint.probe_profile_id();
        if self
            .visible_probe_profile(tenant, probe.as_uuid())
            .is_none()
        {
            return Some(WriteOutcome::MissingReference(Reference::ProbeProfile));
        }
        None
    }

    fn endpoint_name_taken(&self, endpoint: &Endpoint) -> bool {
        self.endpoints.values().any(|row| {
            !row.deleted
                && row.value.id() != endpoint.id()
                && row.value.channel_id() == endpoint.channel_id()
                && same_name(row.value.name().as_str(), endpoint.name().as_str())
        })
    }
}

#[async_trait]
impl ChannelRepository for InMemoryMonitoringStore {
    async fn get(&self, tenant: TenantId, id: ChannelId) -> Result<Option<Channel>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.state)
            .live_channel(tenant, id.as_uuid())
            .cloned())
    }

    async fn list(
        &self,
        tenant: TenantId,
        labels: &LabelSelector,
        request: PageRequest,
    ) -> Result<Page<Channel>, RepoError> {
        self.ensure_available()?;
        let state = lock(&self.state);
        let rows = state
            .channels
            .iter()
            .filter(|(_, row)| {
                !row.deleted
                    && row.value.tenant_id() == tenant
                    && row.value.labels().matches(labels)
            })
            .map(|(id, row)| (*id, row.value.clone()));
        Ok(page(rows, request))
    }

    async fn insert(
        &self,
        channel: &Channel,
        endpoints: &[Endpoint],
        audit: &[AuditEntry],
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        if state.channels.values().any(|row| {
            !row.deleted
                && row.value.tenant_id() == channel.tenant_id()
                && same_name(row.value.name().as_str(), channel.name().as_str())
        }) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.channels.insert(
            channel.id().as_uuid(),
            Row {
                value: channel.clone(),
                deleted: false,
            },
        );
        for (index, endpoint) in endpoints.iter().enumerate() {
            if let Some(refusal) = state.refusal(endpoint) {
                state.channels.remove(&channel.id().as_uuid());
                return Ok(refusal);
            }
            if endpoints[..index]
                .iter()
                .any(|earlier| same_name(earlier.name().as_str(), endpoint.name().as_str()))
            {
                state.channels.remove(&channel.id().as_uuid());
                return Ok(WriteOutcome::EndpointNameTaken {
                    endpoint: endpoint.id(),
                });
            }
        }
        for endpoint in endpoints {
            state.endpoints.insert(
                endpoint.id().as_uuid(),
                Row {
                    value: endpoint.clone(),
                    deleted: false,
                },
            );
        }
        state.audit.extend_from_slice(audit);
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        channel: &Channel,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_channel(channel.tenant_id(), channel.id().as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.version(),
            });
        }
        if state.channels.values().any(|row| {
            !row.deleted
                && row.value.id() != channel.id()
                && row.value.tenant_id() == channel.tenant_id()
                && same_name(row.value.name().as_str(), channel.name().as_str())
        }) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.channels.insert(
            channel.id().as_uuid(),
            Row {
                value: channel.clone(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: ChannelId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
        endpoint_audit: EndpointAudit<'_>,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_channel(tenant, id.as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.version(),
            });
        }
        if let Some(row) = state.channels.get_mut(&id.as_uuid()) {
            row.deleted = true;
        }
        let mut cascaded = Vec::new();
        for row in state.endpoints.values_mut() {
            if !row.deleted && row.value.tenant_id() == tenant && row.value.channel_id() == id {
                row.deleted = true;
                cascaded.push(endpoint_audit(&row.value));
            }
        }
        state.audit.push(audit.clone());
        state.audit.extend(cascaded);
        Ok(WriteOutcome::Written)
    }
}

#[async_trait]
impl EndpointRepository for InMemoryMonitoringStore {
    async fn get(&self, tenant: TenantId, id: EndpointId) -> Result<Option<Endpoint>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.state)
            .live_endpoint(tenant, id.as_uuid())
            .cloned())
    }

    async fn list(
        &self,
        tenant: TenantId,
        filter: &EndpointFilter,
        request: PageRequest,
    ) -> Result<Page<Endpoint>, RepoError> {
        self.ensure_available()?;
        let state = lock(&self.state);
        let rows = state
            .endpoints
            .iter()
            .filter(|(_, row)| {
                !row.deleted
                    && row.value.tenant_id() == tenant
                    && filter.channel.is_none_or(|c| row.value.channel_id() == c)
                    && filter
                        .auth_profile
                        .is_none_or(|p| row.value.auth_profile_id() == Some(p))
                    && row.value.labels().matches(&filter.labels)
            })
            .map(|(id, row)| (*id, row.value.clone()));
        Ok(page(rows, request))
    }

    async fn insert(
        &self,
        endpoint: &Endpoint,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        if let Some(refusal) = state.refusal(endpoint) {
            return Ok(refusal);
        }
        if state.endpoint_name_taken(endpoint) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.endpoints.insert(
            endpoint.id().as_uuid(),
            Row {
                value: endpoint.clone(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        endpoint: &Endpoint,
        expected_version: i64,
        audit: &AuditEntry,
        restart: Option<ProbeRestart<'_>>,
    ) -> Result<EndpointUpdate, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_endpoint(endpoint.tenant_id(), endpoint.id().as_uuid())
        else {
            return Ok(EndpointUpdate::plain(WriteOutcome::NotFound));
        };
        if current.version() != expected_version {
            return Ok(EndpointUpdate::plain(WriteOutcome::VersionConflict {
                current: current.version(),
            }));
        }
        if let Some(refusal) = state.refusal(endpoint) {
            return Ok(EndpointUpdate::plain(refusal));
        }
        if state.endpoint_name_taken(endpoint) {
            return Ok(EndpointUpdate::plain(WriteOutcome::NameTaken));
        }
        // As the database does, by the kinds of the profile left and the one taken.
        let tenant = endpoint.tenant_id();
        let kind = |id: ProbeProfileId| {
            state
                .visible_probe_profile(tenant, id.as_uuid())
                .map(|profile| profile.kind())
        };
        let restart = restart.filter(|restart| {
            kind(current.probe_profile_id())
                .zip(kind(endpoint.probe_profile_id()))
                .is_none_or(|(from, to)| restart.change.probes_differently(from, to))
        });
        state.endpoints.insert(
            endpoint.id().as_uuid(),
            Row {
                value: endpoint.clone(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        if restart.is_none() {
            return Ok(EndpointUpdate::plain(WriteOutcome::Written));
        }
        state.restarted.push(endpoint.id());
        // Set aside once: the fresh memory starts empty, as after the database's restart.
        let memory_reset = state
            .measured
            .remove(&endpoint.id().as_uuid())
            .then(|| MemoryReset {
                endpoint: endpoint.id(),
                stored_format: i64::from(EndpointState::MEMORY_FORMAT),
                cause: MemoryResetCause::ConfigChanged,
            });
        Ok(EndpointUpdate {
            outcome: WriteOutcome::Written,
            memory_reset,
        })
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: EndpointId,
        expected_version: i64,
        _at: Timestamp,
        _change_id: Uuid,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_endpoint(tenant, id.as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.version(),
            });
        }
        if let Some(row) = state.endpoints.get_mut(&id.as_uuid()) {
            row.deleted = true;
        }
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }
}

#[async_trait]
impl AuthProfileRepository for InMemoryMonitoringStore {
    async fn get(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<AuthProfile>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.state)
            .live_profile(tenant, id.as_uuid())
            .map(|row| row.profile.clone()))
    }

    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<AuthProfile>, RepoError> {
        self.ensure_available()?;
        let state = lock(&self.state);
        let rows = state
            .profiles
            .iter()
            .filter(|(_, row)| !row.deleted && row.profile.tenant_id() == tenant)
            .map(|(id, row)| (*id, row.profile.clone()));
        Ok(page(rows, request))
    }

    async fn insert(
        &self,
        profile: &AuthProfile,
        credential: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        if state.profiles.values().any(|row| {
            !row.deleted
                && row.profile.tenant_id() == profile.tenant_id()
                && same_name(row.profile.name().as_str(), profile.name().as_str())
        }) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.profiles.insert(
            profile.id().as_uuid(),
            ProfileRow {
                profile: profile.clone(),
                sealed: Some(credential.clone()),
                generation: profile.credential_generation(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        profile: &AuthProfile,
        credential: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_profile(profile.tenant_id(), profile.id().as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.profile.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.profile.version(),
            });
        }
        if state.profiles.values().any(|row| {
            !row.deleted
                && row.profile.id() != profile.id()
                && row.profile.tenant_id() == profile.tenant_id()
                && same_name(row.profile.name().as_str(), profile.name().as_str())
        }) {
            return Ok(WriteOutcome::NameTaken);
        }
        let left_out = state
            .endpoints
            .values()
            .filter(|row| {
                !row.deleted
                    && row.value.tenant_id() == profile.tenant_id()
                    && row.value.auth_profile_id() == Some(profile.id())
                    && !profile.allowed_hosts().permits(row.value.source().host())
            })
            .count();
        if left_out > 0 {
            return Ok(WriteOutcome::HostsInUse {
                endpoints: i64::try_from(left_out).unwrap_or(i64::MAX),
            });
        }
        if let Some(row) = state.profiles.get_mut(&profile.id().as_uuid()) {
            row.profile = profile.clone();
            if let Some(sealed) = credential {
                row.sealed = Some(sealed.clone());
                row.generation = profile.credential_generation();
            }
        }
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_profile(tenant, id.as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.profile.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.profile.version(),
            });
        }
        let users = state
            .endpoints
            .values()
            .filter(|row| !row.deleted && row.value.auth_profile_id() == Some(id))
            .count();
        if users > 0 {
            return Ok(WriteOutcome::InUse {
                endpoints: i64::try_from(users).unwrap_or(i64::MAX),
            });
        }
        if let Some(row) = state.profiles.get_mut(&id.as_uuid()) {
            row.deleted = true;
            row.sealed = None;
        }
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn sealed_credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<StoredSecret>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.state)
            .live_profile(tenant, id.as_uuid())
            .and_then(|row| {
                row.sealed.clone().map(|sealed| StoredSecret {
                    sealed,
                    generation: row.generation,
                })
            }))
    }
}

#[async_trait]
impl ProbeProfileRepository for InMemoryMonitoringStore {
    /// In the order of the pair (not a built-in, id), as the database pages them: a cursor on a
    /// built-in goes on with the built-ins after it, any other with the tenant's own after it.
    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<NamedProbeProfile>, RepoError> {
        self.ensure_available()?;
        let state = lock(&self.state);
        let builtins = NamedProbeProfile::builtins();
        let after = request.after.map(|id| {
            let builtin = builtins.iter().any(|profile| profile.id().as_uuid() == id);
            (!builtin, id)
        });
        let own = state
            .probe_profiles
            .values()
            .filter(|row| !row.deleted && row.value.tenant_id() == Some(tenant))
            .map(|row| row.value.clone());
        let rows = builtins
            .into_iter()
            .chain(own)
            .map(|profile| ((!profile.is_builtin(), profile.id().as_uuid()), profile))
            .filter(|(key, _)| after.is_none_or(|after| *key > after))
            .map(|((_, id), profile)| (id, profile));
        // The cursor is applied above, by the pair; `page` takes the first `limit` of the rest.
        Ok(page(
            rows,
            PageRequest {
                after: None,
                limit: request.limit,
            },
        ))
    }

    async fn get(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
    ) -> Result<Option<NamedProbeProfile>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.state).visible_probe_profile(tenant, id.as_uuid()))
    }

    async fn insert(
        &self,
        profile: &NamedProbeProfile,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        if state.probe_profile_name_taken(profile) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.probe_profiles.insert(
            profile.id().as_uuid(),
            Row {
                value: profile.clone(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        profile: &NamedProbeProfile,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(tenant) = profile.tenant_id() else {
            return Ok(WriteOutcome::NotFound);
        };
        let Some(current) = state.live_probe_profile(tenant, profile.id().as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.version(),
            });
        }
        if state.probe_profile_name_taken(profile) {
            return Ok(WriteOutcome::NameTaken);
        }
        state.probe_profiles.insert(
            profile.id().as_uuid(),
            Row {
                value: profile.clone(),
                deleted: false,
            },
        );
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.ensure_available()?;
        let mut state = lock(&self.state);
        let Some(current) = state.live_probe_profile(tenant, id.as_uuid()) else {
            return Ok(WriteOutcome::NotFound);
        };
        if current.version() != expected_version {
            return Ok(WriteOutcome::VersionConflict {
                current: current.version(),
            });
        }
        let users = state
            .endpoints
            .values()
            .filter(|row| {
                !row.deleted
                    && row.value.tenant_id() == tenant
                    && row.value.probe_profile_id() == id
            })
            .count();
        if users > 0 {
            return Ok(WriteOutcome::InUse {
                endpoints: i64::try_from(users).unwrap_or(i64::MAX),
            });
        }
        if let Some(row) = state.probe_profiles.get_mut(&id.as_uuid()) {
            row.deleted = true;
        }
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }
}

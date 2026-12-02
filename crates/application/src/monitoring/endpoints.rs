use std::sync::Arc;

use jiff::Timestamp;
use serde_json::Value;
use stonefly_domain::identity::{Actor, Permission, TenantId};
use stonefly_domain::monitoring::{
    AuthProfileId, ChannelId, Endpoint, EndpointChanges, EndpointId, EndpointName, EndpointSource,
    Labels, NewEndpoint, ProbeProfileId, StreamFormat,
};

use super::{Fields, details, written};
use crate::AppError;
use crate::ports::{
    Clock, EndpointFilter, EndpointRepository, IdGenerator, MemoryReset, Page, PageRequest,
    ProbeRestart,
};

/// An endpoint to create, on its own or inside a new channel.
#[derive(Debug, Clone)]
pub struct EndpointSpec {
    pub name: EndpointName,
    pub labels: Labels,
    pub format: StreamFormat,
    pub source: EndpointSource,
    pub auth_profile_id: Option<AuthProfileId>,
    /// `None` picks the standard built-in profile.
    pub probe_profile_id: Option<ProbeProfileId>,
    pub enabled: bool,
}

impl EndpointSpec {
    pub(super) fn into_endpoint(
        self,
        id: EndpointId,
        tenant_id: TenantId,
        channel_id: ChannelId,
        now: Timestamp,
    ) -> Endpoint {
        Endpoint::new(NewEndpoint {
            id,
            tenant_id,
            channel_id,
            name: self.name,
            labels: self.labels,
            format: self.format,
            source: self.source,
            auth_profile_id: self.auth_profile_id,
            probe_profile_id: self.probe_profile_id.unwrap_or(ProbeProfileId::STANDARD),
            enabled: self.enabled,
            now,
        })
    }
}

#[derive(Debug)]
pub struct UpdateEndpoint {
    /// The version the caller read.
    pub version: i64,
    pub changes: EndpointChanges,
}

/// An endpoint as an update left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedEndpoint {
    pub endpoint: Endpoint,
    /// The endpoint's stored probe memory, set aside because the update changed how the
    /// endpoint is probed (ADR 0015): the transport logs and counts it.
    pub memory_reset: Option<MemoryReset>,
}

pub struct EndpointService {
    endpoints: Arc<dyn EndpointRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for EndpointService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointService").finish_non_exhaustive()
    }
}

impl EndpointService {
    pub fn new(
        endpoints: Arc<dyn EndpointRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            endpoints,
            clock,
            ids,
        }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        filter: &EndpointFilter,
        page: PageRequest,
    ) -> Result<Page<Endpoint>, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(self.endpoints.list(actor.tenant(), filter, page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: EndpointId) -> Result<Endpoint, AppError> {
        actor.require(Permission::ChannelsRead)?;
        self.find(actor, id).await
    }

    pub async fn create(
        &self,
        actor: &Actor,
        channel: ChannelId,
        spec: EndpointSpec,
    ) -> Result<Endpoint, AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let now = self.clock.now();
        let endpoint = spec.into_endpoint(
            EndpointId::from_uuid(self.ids.new_id()),
            actor.tenant(),
            channel,
            now,
        );
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "endpoint.created",
            "endpoint",
            endpoint.id().as_uuid(),
            details::endpoint(&endpoint),
        );
        let outcome = self.endpoints.insert(&endpoint, &audit).await?;
        written(
            "endpoint",
            endpoint.name().as_str(),
            outcome,
            Fields::Endpoint,
        )?;
        Ok(endpoint)
    }

    /// Applies `cmd` to the endpoint. An update that changes how the endpoint is probed (its
    /// source or format, or its probe profile for one of another kind,
    /// [`Endpoint::probing_change`]) also starts its probing afresh, in the same transaction:
    /// the measurements of the old configuration are set aside (it reads unknown until the new
    /// one is measured, never down) and the sessions still running it are fenced (ADR 0015).
    /// A move between probe profiles of one kind changes only how it is judged, as a change of
    /// the profile's severities does, and keeps both, as its name, labels, `enabled` or auth
    /// profile do.
    pub async fn update(
        &self,
        actor: &Actor,
        id: EndpointId,
        cmd: UpdateEndpoint,
    ) -> Result<UpdatedEndpoint, AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: "endpoint",
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let Some(next) = current.apply(cmd.changes, now) else {
            return Ok(UpdatedEndpoint {
                endpoint: current,
                memory_reset: None,
            });
        };
        let mut change = details::change(details::endpoint(&current), details::endpoint(&next));
        if let Value::Object(fields) = &mut change {
            fields.insert(
                "source_changes".to_owned(),
                details::source_changes(current.source(), next.source()),
            );
        }
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "endpoint.updated",
            "endpoint",
            id.as_uuid(),
            change,
        );
        // The version the caller read is the one stored (checked again under the row lock),
        // so comparing with what it read judges what the stored configuration becomes. Whether
        // a move between probe profiles probes differently turns on their kinds, which the
        // store reads in the same transaction.
        let restart = current.probing_change(&next).map(|change| ProbeRestart {
            change,
            ids: self.ids.as_ref(),
        });
        let updated = self
            .endpoints
            .update(&next, cmd.version, &audit, restart)
            .await?;
        written(
            "endpoint",
            next.name().as_str(),
            updated.outcome,
            Fields::Endpoint,
        )?;
        Ok(UpdatedEndpoint {
            endpoint: next,
            memory_reset: updated.memory_reset,
        })
    }

    pub async fn delete(
        &self,
        actor: &Actor,
        id: EndpointId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != version {
            return Err(AppError::VersionConflict {
                entity: "endpoint",
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "endpoint.deleted",
            "endpoint",
            id.as_uuid(),
            details::endpoint(&current),
        );
        // The channel change the deletion may cause gets an id of its own, taken like a status
        // change's, so the live events can carry it.
        let change_id = self.ids.new_id();
        let outcome = self
            .endpoints
            .delete(actor.tenant(), id, version, now, change_id, &audit)
            .await?;
        written(
            "endpoint",
            current.name().as_str(),
            outcome,
            Fields::Endpoint,
        )?;
        Ok(())
    }

    async fn find(&self, actor: &Actor, id: EndpointId) -> Result<Endpoint, AppError> {
        self.endpoints
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: "endpoint" })
    }
}

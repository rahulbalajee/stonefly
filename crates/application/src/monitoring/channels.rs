use std::collections::HashSet;
use std::sync::Arc;

use stonefly_domain::ValidationError;
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::{
    Channel, ChannelChanges, ChannelId, ChannelName, Endpoint, EndpointId, LabelSelector, Labels,
    NewChannel,
};

use super::endpoints::EndpointSpec;
use super::{Fields, details, written};
use crate::AppError;
use crate::ports::{ChannelRepository, Clock, IdGenerator, Page, PageRequest};

/// A new channel, optionally with its first endpoints, created together or not at all: the
/// console's "add stream" form is one request.
#[derive(Debug)]
pub struct CreateChannel {
    pub name: ChannelName,
    pub labels: Labels,
    pub endpoints: Vec<EndpointSpec>,
}

#[derive(Debug)]
pub struct UpdateChannel {
    /// The version the caller read.
    pub version: i64,
    pub changes: ChannelChanges,
}

pub struct ChannelService {
    channels: Arc<dyn ChannelRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for ChannelService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelService").finish_non_exhaustive()
    }
}

impl ChannelService {
    pub fn new(
        channels: Arc<dyn ChannelRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            channels,
            clock,
            ids,
        }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        labels: &LabelSelector,
        page: PageRequest,
    ) -> Result<Page<Channel>, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(self.channels.list(actor.tenant(), labels, page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: ChannelId) -> Result<Channel, AppError> {
        actor.require(Permission::ChannelsRead)?;
        self.find(actor, id).await
    }

    pub async fn create(&self, actor: &Actor, cmd: CreateChannel) -> Result<Channel, AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let mut seen = HashSet::new();
        for spec in &cmd.endpoints {
            if !seen.insert(spec.name.as_str().to_lowercase()) {
                return Err(ValidationError::new(
                    "endpoints.name",
                    format!(
                        "two endpoints are named {:?}; names must differ within a channel, \
                         ignoring case",
                        spec.name.as_str()
                    ),
                )
                .into());
            }
        }
        let now = self.clock.now();
        let channel = Channel::new(NewChannel {
            id: ChannelId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            name: cmd.name,
            labels: cmd.labels,
            now,
        });
        let mut audit = vec![details::entry(
            self.ids.new_id(),
            actor,
            now,
            "channel.created",
            "channel",
            channel.id().as_uuid(),
            details::channel(&channel),
        )];
        let endpoints: Vec<_> = cmd
            .endpoints
            .into_iter()
            .map(|spec| {
                spec.into_endpoint(
                    EndpointId::from_uuid(self.ids.new_id()),
                    actor.tenant(),
                    channel.id(),
                    now,
                )
            })
            .collect();
        for endpoint in &endpoints {
            audit.push(details::entry(
                self.ids.new_id(),
                actor,
                now,
                "endpoint.created",
                "endpoint",
                endpoint.id().as_uuid(),
                details::endpoint(endpoint),
            ));
        }
        let outcome = self.channels.insert(&channel, &endpoints, &audit).await?;
        written(
            "channel",
            channel.name().as_str(),
            outcome,
            Fields::InlineEndpoint,
        )?;
        Ok(channel)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: ChannelId,
        cmd: UpdateChannel,
    ) -> Result<Channel, AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: "channel",
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let Some(next) = current.apply(cmd.changes, now) else {
            return Ok(current);
        };
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "channel.updated",
            "channel",
            id.as_uuid(),
            details::change(details::channel(&current), details::channel(&next)),
        );
        let outcome = self.channels.update(&next, cmd.version, &audit).await?;
        written(
            "channel",
            next.name().as_str(),
            outcome,
            Fields::InlineEndpoint,
        )?;
        Ok(next)
    }

    /// Deletes the channel and every endpoint in it, with an audit entry for each.
    pub async fn delete(&self, actor: &Actor, id: ChannelId, version: i64) -> Result<(), AppError> {
        actor.require(Permission::ChannelsWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != version {
            return Err(AppError::VersionConflict {
                entity: "channel",
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "channel.deleted",
            "channel",
            id.as_uuid(),
            details::channel(&current),
        );
        let endpoint_audit = |endpoint: &Endpoint| {
            details::entry(
                self.ids.new_id(),
                actor,
                now,
                "endpoint.deleted",
                "endpoint",
                endpoint.id().as_uuid(),
                details::endpoint(endpoint),
            )
        };
        let outcome = self
            .channels
            .delete(actor.tenant(), id, version, now, &audit, &endpoint_audit)
            .await?;
        written(
            "channel",
            current.name().as_str(),
            outcome,
            Fields::InlineEndpoint,
        )?;
        Ok(())
    }

    async fn find(&self, actor: &Actor, id: ChannelId) -> Result<Channel, AppError> {
        self.channels
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: "channel" })
    }
}

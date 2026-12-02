use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    ChannelRepository, EndpointAudit, Page, PageRequest, RepoError, WriteOutcome,
};
use stonefly_domain::alerting::ScheduleId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    Channel, ChannelId, ChannelName, Endpoint, LabelSelector, StoredChannel,
};
use uuid::Uuid;

use crate::audit;
use crate::endpoints::{EndpointRow, insert_endpoint};
use crate::error::map_sqlx;
use crate::rows::{
    fetch_limit, labels_from_json, labels_to_json, page, refusal, schedule_refusal,
    selector_to_json, violates,
};

const LIVE_NAME: &str = "channels_live_name";

#[derive(Debug, Clone)]
pub struct PgChannelRepository {
    pool: PgPool,
}

impl PgChannelRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct ChannelRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    labels: serde_json::Value,
    schedule_id: Option<Uuid>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<ChannelRow> for Channel {
    type Error = RepoError;

    fn try_from(row: ChannelRow) -> Result<Self, Self::Error> {
        Ok(Channel::restore(StoredChannel {
            id: ChannelId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: ChannelName::restore(row.name),
            labels: labels_from_json(row.labels)?,
            schedule_id: row.schedule_id.map(ScheduleId::from_uuid),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

#[async_trait]
impl ChannelRepository for PgChannelRepository {
    async fn get(&self, tenant: TenantId, id: ChannelId) -> Result<Option<Channel>, RepoError> {
        sqlx::query_as!(
            ChannelRow,
            "select id, tenant_id, name, labels, schedule_id,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from channels
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(Channel::try_from)
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        labels: &LabelSelector,
        request: PageRequest,
    ) -> Result<Page<Channel>, RepoError> {
        let rows = sqlx::query_as!(
            ChannelRow,
            "select id, tenant_id, name, labels, schedule_id,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from channels
              where tenant_id = $1 and deleted_at is null
                and ($2::uuid is null or id > $2)
                and labels @> $3
              order by id
              limit $4",
            tenant.as_uuid(),
            request.after,
            selector_to_json(labels),
            fetch_limit(request.limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let rows = rows
            .into_iter()
            .map(|row| Ok((row.id, Channel::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn insert(
        &self,
        channel: &Channel,
        endpoints: &[Endpoint],
        audit: &[AuditEntry],
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some(refusal) = schedule_refusal(&mut tx, channel).await? {
            return Ok(refusal);
        }
        let inserted = sqlx::query!(
            "insert into channels
                (id, tenant_id, name, labels, schedule_id, created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
            channel.id().as_uuid(),
            channel.tenant_id().as_uuid(),
            channel.name().as_str(),
            labels_to_json(channel.labels()),
            channel.schedule_id().map(|id| id.as_uuid()),
            channel.created_at().to_sqlx() as _,
            channel.updated_at().to_sqlx() as _,
            channel.version(),
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(err) if violates(&err, LIVE_NAME) => return Ok(WriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        for endpoint in endpoints {
            // The channel is this transaction's own new row: only the profiles need checking.
            if let Some(refusal) = refusal(&mut tx, endpoint, false).await? {
                return Ok(refusal);
            }
            // The channel is new, so a clash on the endpoint name index is between two of
            // this request's endpoints: say which, not that the channel's name is taken.
            match insert_endpoint(&mut tx, endpoint).await? {
                None => {}
                Some(WriteOutcome::NameTaken) => {
                    return Ok(WriteOutcome::EndpointNameTaken {
                        endpoint: endpoint.id(),
                    });
                }
                Some(outcome) => return Ok(outcome),
            }
        }
        for entry in audit {
            audit::append(&mut tx, entry).await.map_err(map_sqlx)?;
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        channel: &Channel,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from channels
              where tenant_id = $1 and id = $2 and deleted_at is null
              for update",
            channel.tenant_id().as_uuid(),
            channel.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        match current {
            None => return Ok(WriteOutcome::NotFound),
            Some(current) if current != expected_version => {
                return Ok(WriteOutcome::VersionConflict { current });
            }
            Some(_) => {}
        }
        if let Some(refusal) = schedule_refusal(&mut tx, channel).await? {
            return Ok(refusal);
        }
        // Scoped by tenant again, after the lock that already was: a later change to the lock
        // query alone can then never let a write cross tenants.
        let updated = sqlx::query!(
            "update channels
                set name = $3, labels = $4, schedule_id = $5, updated_at = $6, version = $7
              where tenant_id = $1 and id = $2",
            channel.tenant_id().as_uuid(),
            channel.id().as_uuid(),
            channel.name().as_str(),
            labels_to_json(channel.labels()),
            channel.schedule_id().map(|id| id.as_uuid()),
            channel.updated_at().to_sqlx() as _,
            channel.version(),
        )
        .execute(&mut *tx)
        .await;
        match updated {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return Ok(WriteOutcome::NotFound),
            Err(err) if violates(&err, LIVE_NAME) => return Ok(WriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: ChannelId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
        endpoint_audit: EndpointAudit<'_>,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // The row lock makes an endpoint insert into this channel wait (it locks the channel
        // FOR SHARE) and then find the channel deleted, so no endpoint outlives its channel.
        let current = sqlx::query_scalar!(
            "select version from channels
              where tenant_id = $1 and id = $2 and deleted_at is null
              for update",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        match current {
            None => return Ok(WriteOutcome::NotFound),
            Some(current) if current != expected_version => {
                return Ok(WriteOutcome::VersionConflict { current });
            }
            Some(_) => {}
        }
        // Every endpoint the delete takes comes back, so each gets its own audit entry.
        let cascaded = sqlx::query_as!(
            EndpointRow,
            "update endpoints
                set deleted_at = $3, updated_at = $3, version = version + 1
              where tenant_id = $1 and channel_id = $2 and deleted_at is null
              returning id, tenant_id, channel_id, name, labels, format, source_kind,
                        source_config, auth_profile_id, probe_profile_id, enabled,
                        created_at as \"created_at: Timestamp\",
                        updated_at as \"updated_at: Timestamp\", version",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let deleted = sqlx::query!(
            "update channels
                set deleted_at = $3, updated_at = $3, version = version + 1
              where tenant_id = $1 and id = $2",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if deleted.rows_affected() != 1 {
            return Ok(WriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        for row in cascaded {
            let endpoint = Endpoint::try_from(row)?;
            audit::append(&mut tx, &endpoint_audit(&endpoint))
                .await
                .map_err(map_sqlx)?;
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }
}

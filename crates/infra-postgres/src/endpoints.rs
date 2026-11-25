use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::{PgConnection, PgPool};
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    EndpointFilter, EndpointRepository, Page, PageRequest, RepoError, WriteOutcome,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AuthProfileId, ChannelId, Endpoint, EndpointId, EndpointName, ProbeProfileId, StoredEndpoint,
    StreamFormat,
};
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{
    fetch_limit, labels_from_json, labels_to_json, page, refusal, selector_to_json,
    source_from_columns, source_to_columns, violates,
};
use crate::state;

const LIVE_NAME: &str = "endpoints_live_name";

#[derive(Debug, Clone)]
pub struct PgEndpointRepository {
    pool: PgPool,
    transaction_timeout: std::time::Duration,
}

impl PgEndpointRepository {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            transaction_timeout: state::STATUS_TRANSACTION_TIMEOUT,
        }
    }

    /// Bounds each write that touches the endpoint's state by `timeout` instead of
    /// [`STATUS_TRANSACTION_TIMEOUT`](crate::STATUS_TRANSACTION_TIMEOUT): for tests, which
    /// cannot wait out the real bound.
    pub fn with_transaction_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.transaction_timeout = timeout;
        self
    }
}

/// An endpoint as its columns hold it.
pub(crate) struct EndpointRow {
    pub(crate) id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) channel_id: Uuid,
    pub(crate) name: String,
    pub(crate) labels: serde_json::Value,
    pub(crate) format: String,
    pub(crate) source_kind: String,
    pub(crate) source_config: serde_json::Value,
    pub(crate) auth_profile_id: Option<Uuid>,
    pub(crate) probe_profile_id: Uuid,
    pub(crate) enabled: bool,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
    pub(crate) version: i64,
}

impl TryFrom<EndpointRow> for Endpoint {
    type Error = RepoError;

    fn try_from(row: EndpointRow) -> Result<Self, Self::Error> {
        Ok(Endpoint::restore(StoredEndpoint {
            id: EndpointId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            channel_id: ChannelId::from_uuid(row.channel_id),
            name: EndpointName::restore(row.name),
            labels: labels_from_json(row.labels)?,
            format: StreamFormat::parse(&row.format).map_err(corrupt)?,
            source: source_from_columns(&row.source_kind, &row.source_config)?,
            auth_profile_id: row.auth_profile_id.map(AuthProfileId::from_uuid),
            probe_profile_id: ProbeProfileId::from_uuid(row.probe_profile_id),
            enabled: row.enabled,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

/// Inserts one endpoint inside the caller's transaction. `Some(NameTaken)` when another live
/// endpoint of the channel has the name; the caller then abandons the transaction.
pub(crate) async fn insert_endpoint(
    conn: &mut PgConnection,
    endpoint: &Endpoint,
) -> Result<Option<WriteOutcome>, RepoError> {
    let (source_kind, source_config) = source_to_columns(endpoint.source());
    let inserted = sqlx::query!(
        "insert into endpoints
            (id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
             auth_profile_id, probe_profile_id, enabled, created_at, updated_at, version)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        endpoint.id().as_uuid(),
        endpoint.tenant_id().as_uuid(),
        endpoint.channel_id().as_uuid(),
        endpoint.name().as_str(),
        labels_to_json(endpoint.labels()),
        endpoint.format().as_str(),
        source_kind,
        source_config,
        endpoint.auth_profile_id().map(|id| id.as_uuid()),
        endpoint.probe_profile_id().as_uuid(),
        endpoint.enabled(),
        endpoint.created_at().to_sqlx() as _,
        endpoint.updated_at().to_sqlx() as _,
        endpoint.version(),
    )
    .execute(&mut *conn)
    .await;
    match inserted {
        Ok(_) => Ok(None),
        Err(err) if violates(&err, LIVE_NAME) => Ok(Some(WriteOutcome::NameTaken)),
        Err(err) => Err(map_sqlx(err)),
    }
}

/// Locks a live endpoint for a write and checks the version the writer read.
async fn lock_for_write(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: EndpointId,
    expected_version: i64,
) -> Result<Option<WriteOutcome>, RepoError> {
    let current = sqlx::query_scalar!(
        "select version from endpoints
          where tenant_id = $1 and id = $2 and deleted_at is null
          for update",
        tenant.as_uuid(),
        id.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(match current {
        None => Some(WriteOutcome::NotFound),
        Some(current) if current != expected_version => {
            Some(WriteOutcome::VersionConflict { current })
        }
        Some(_) => None,
    })
}

#[async_trait]
impl EndpointRepository for PgEndpointRepository {
    async fn get(&self, tenant: TenantId, id: EndpointId) -> Result<Option<Endpoint>, RepoError> {
        sqlx::query_as!(
            EndpointRow,
            "select id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
                    auth_profile_id, probe_profile_id, enabled,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from endpoints
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(Endpoint::try_from)
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        filter: &EndpointFilter,
        request: PageRequest,
    ) -> Result<Page<Endpoint>, RepoError> {
        let rows = sqlx::query_as!(
            EndpointRow,
            "select id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
                    auth_profile_id, probe_profile_id, enabled,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from endpoints
              where tenant_id = $1 and deleted_at is null
                and ($2::uuid is null or id > $2)
                and ($3::uuid is null or channel_id = $3)
                and ($4::uuid is null or auth_profile_id = $4)
                and labels @> $5
              order by id
              limit $6",
            tenant.as_uuid(),
            request.after,
            filter.channel.map(|id| id.as_uuid()),
            filter.auth_profile.map(|id| id.as_uuid()),
            selector_to_json(&filter.labels),
            fetch_limit(request.limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let rows = rows
            .into_iter()
            .map(|row| Ok((row.id, Endpoint::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn insert(
        &self,
        endpoint: &Endpoint,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some(refusal) = refusal(&mut tx, endpoint, true).await? {
            return Ok(refusal);
        }
        if let Some(outcome) = insert_endpoint(&mut tx, endpoint).await? {
            return Ok(outcome);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        endpoint: &Endpoint,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some(outcome) = lock_for_write(
            &mut tx,
            endpoint.tenant_id(),
            endpoint.id(),
            expected_version,
        )
        .await?
        {
            return Ok(outcome);
        }
        // A live endpoint's channel is live (deleting a channel deletes its endpoints under
        // the same lock), so only the profiles need checking, and the URL host against the
        // auth profile's allowed hosts again: either may have changed.
        if let Some(refusal) = refusal(&mut tx, endpoint, false).await? {
            return Ok(refusal);
        }
        let (source_kind, source_config) = source_to_columns(endpoint.source());
        // Scoped by tenant again, after the lock that already was.
        let updated = sqlx::query!(
            "update endpoints
                set name = $3, labels = $4, format = $5, source_kind = $6, source_config = $7,
                    auth_profile_id = $8, probe_profile_id = $9, enabled = $10,
                    updated_at = $11, version = $12
              where tenant_id = $1 and id = $2",
            endpoint.tenant_id().as_uuid(),
            endpoint.id().as_uuid(),
            endpoint.name().as_str(),
            labels_to_json(endpoint.labels()),
            endpoint.format().as_str(),
            source_kind,
            source_config,
            endpoint.auth_profile_id().map(|id| id.as_uuid()),
            endpoint.probe_profile_id().as_uuid(),
            endpoint.enabled(),
            endpoint.updated_at().to_sqlx() as _,
            endpoint.version(),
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
        id: EndpointId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        // Bounded as a status change's transaction is: it moves the channel's status, which
        // the event stream announces with the endpoints' changes (ADR 0015).
        let mut tx = state::begin_bounded(&self.pool, self.transaction_timeout).await?;
        if let Some(outcome) = lock_for_write(&mut tx, tenant, id, expected_version).await? {
            return Ok(outcome);
        }
        let channel = sqlx::query_scalar!(
            "update endpoints
                set deleted_at = $3, updated_at = $3, version = version + 1
              where tenant_id = $1 and id = $2
             returning channel_id",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(channel) = channel else {
            return Ok(WriteOutcome::NotFound);
        };
        // The channel's status is the worst of its live endpoints'; without this one it may be
        // another, and nothing else recomputes it until one of the others changes status.
        state::refresh_channel(&mut tx, tenant, ChannelId::from_uuid(channel), at).await?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }
}

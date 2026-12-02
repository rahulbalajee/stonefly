use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::{Value, json};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertingReference, AlertingWriteOutcome, NotificationChannelRepository, Page, PageRequest,
    RepoError, SealedSecret, StoredSecret,
};
use stonefly_domain::ValidationError;
use stonefly_domain::alerting::{
    NotificationChannel, NotificationChannelConfig, NotificationChannelId, NotificationChannelKind,
    NotificationChannelName, SlackConversation, StoredNotificationChannel,
};
use stonefly_domain::identity::TenantId;
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{alerting_version_check, fetch_limit, page, violates};

const LIVE_NAME: &str = "notification_channels_live_name";

/// Notification channels with their sealed secrets, kept as auth profiles keep credentials
/// (ADR 0014): the key id, the ciphertext and the generation it was sealed for, erased on
/// delete.
///
/// Lock order on a channel, as on a schedule: a route write naming it holds it `FOR KEY SHARE`;
/// an edit takes `FOR NO KEY UPDATE`, so it never waits for a route write nor holds one up; a
/// delete takes `FOR UPDATE`, so it waits for a route write in flight and then counts it.
#[derive(Debug, Clone)]
pub struct PgNotificationChannelRepository {
    pool: PgPool,
}

impl PgNotificationChannelRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct ChannelRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    kind: String,
    config: Value,
    secret_summary: String,
    secret_generation: Option<i64>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<ChannelRow> for NotificationChannel {
    type Error = RepoError;

    fn try_from(row: ChannelRow) -> Result<Self, Self::Error> {
        Ok(NotificationChannel::restore(StoredNotificationChannel {
            id: NotificationChannelId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: NotificationChannelName::restore(row.name),
            config: config_from_columns(&row.kind, &row.config)?,
            secret_summary: row.secret_summary,
            secret_generation: row.secret_generation.ok_or_else(|| {
                corrupt(ValidationError::new(
                    "secret",
                    "a live notification channel has no secret generation",
                ))
            })?,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

/// The configuration as its kind and the kind's jsonb: `{}` for PagerDuty and webhooks,
/// `{"slack_channel": ...}` for Slack.
fn config_to_columns(config: &NotificationChannelConfig) -> (&'static str, Value) {
    let kind = config.kind().as_str();
    match config {
        NotificationChannelConfig::Slack { slack_channel } => {
            (kind, json!({ "slack_channel": slack_channel.as_str() }))
        }
        NotificationChannelConfig::PagerDuty | NotificationChannelConfig::Webhook => {
            (kind, json!({}))
        }
    }
}

/// A stored configuration, by its structure only: a rule tightened since it was written must
/// not turn the row into an error.
fn config_from_columns(kind: &str, config: &Value) -> Result<NotificationChannelConfig, RepoError> {
    Ok(
        match NotificationChannelKind::parse(kind).map_err(corrupt)? {
            NotificationChannelKind::PagerDuty => NotificationChannelConfig::PagerDuty,
            NotificationChannelKind::Webhook => NotificationChannelConfig::Webhook,
            NotificationChannelKind::Slack => {
                let slack_channel = config
                    .get("slack_channel")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        corrupt(ValidationError::new(
                            "slack_channel",
                            "a stored Slack channel names no conversation",
                        ))
                    })?;
                NotificationChannelConfig::Slack {
                    slack_channel: SlackConversation::restore(slack_channel.to_owned()),
                }
            }
        },
    )
}

#[async_trait]
impl NotificationChannelRepository for PgNotificationChannelRepository {
    async fn get(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<NotificationChannel>, RepoError> {
        sqlx::query_as!(
            ChannelRow,
            "select id, tenant_id, name, kind, config, secret_summary, secret_generation,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from notification_channels
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(NotificationChannel::try_from)
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<NotificationChannel>, RepoError> {
        let rows = sqlx::query_as!(
            ChannelRow,
            "select id, tenant_id, name, kind, config, secret_summary, secret_generation,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from notification_channels
              where tenant_id = $1 and deleted_at is null
                and ($2::uuid is null or id > $2)
              order by id
              limit $3",
            tenant.as_uuid(),
            request.after,
            fetch_limit(request.limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let rows = rows
            .into_iter()
            .map(|row| Ok((row.id, NotificationChannel::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn insert(
        &self,
        channel: &NotificationChannel,
        secret: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let (kind, config) = config_to_columns(channel.config());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into notification_channels
                (id, tenant_id, name, kind, config, secret_summary,
                 secret_key_id, secret_ciphertext, secret_generation,
                 created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            channel.id().as_uuid(),
            channel.tenant_id().as_uuid(),
            channel.name().as_str(),
            kind,
            config,
            channel.secret_summary(),
            secret.key_id,
            secret.ciphertext,
            channel.secret_generation(),
            channel.created_at().to_sqlx() as _,
            channel.updated_at().to_sqlx() as _,
            channel.version(),
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(err) if violates(&err, LIVE_NAME) => return Ok(AlertingWriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    async fn update(
        &self,
        channel: &NotificationChannel,
        secret: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let (kind, config) = config_to_columns(channel.config());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // NO KEY UPDATE: a route write naming the channel holds it FOR KEY SHARE, and an edit
        // need not wait for one; only a delete must.
        let current = sqlx::query_scalar!(
            "select version from notification_channels
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            channel.tenant_id().as_uuid(),
            channel.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        // Scoped by tenant again, after the lock that already was. The kind is written as it
        // was read: the service refuses a configuration of another kind. The secret columns
        // change only with a new secret, sealed for the generation stored beside it.
        let updated = sqlx::query!(
            "update notification_channels
                set name = $3, kind = $4, config = $5, secret_summary = $6,
                    secret_key_id = coalesce($7, secret_key_id),
                    secret_ciphertext = coalesce($8, secret_ciphertext),
                    secret_generation = coalesce($9, secret_generation),
                    updated_at = $10, version = $11
              where tenant_id = $1 and id = $2 and deleted_at is null",
            channel.tenant_id().as_uuid(),
            channel.id().as_uuid(),
            channel.name().as_str(),
            kind,
            config,
            channel.secret_summary(),
            secret.map(|s| s.key_id.as_str()),
            secret.map(|s| s.ciphertext.as_slice()),
            secret.map(|_| channel.secret_generation()),
            channel.updated_at().to_sqlx() as _,
            channel.version(),
        )
        .execute(&mut *tx)
        .await;
        match updated {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return Ok(AlertingWriteOutcome::NotFound),
            Err(err) if violates(&err, LIVE_NAME) => return Ok(AlertingWriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    /// Refused while a live route sends to the channel. Open incidents and undelivered
    /// notifications hold it too (the port's contract); their tables come with PR 2.3, which
    /// adds their counts here, after the routes'.
    async fn delete(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // FOR UPDATE: a route write naming the channel holds it FOR KEY SHARE, so the count
        // below runs only after such a write has committed, and sees it.
        let current = sqlx::query_scalar!(
            "select version from notification_channels
              where tenant_id = $1 and id = $2 and deleted_at is null
              for update",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        let routes = sqlx::query_scalar!(
            "select count(*) as \"count!\"
               from notification_route_channels link
               join notification_routes route
                 on route.tenant_id = link.tenant_id and route.id = link.route_id
              where link.tenant_id = $1 and link.channel_id = $2 and route.deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if routes > 0 {
            return Ok(AlertingWriteOutcome::InUse {
                by: AlertingReference::Route,
                count: routes,
            });
        }
        let deleted = sqlx::query!(
            "update notification_channels
                set deleted_at = $3, updated_at = $3, version = version + 1,
                    secret_key_id = null, secret_ciphertext = null, secret_generation = null
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if deleted.rows_affected() != 1 {
            return Ok(AlertingWriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    async fn sealed_secret(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<StoredSecret>, RepoError> {
        let row = sqlx::query!(
            "select secret_key_id, secret_ciphertext, secret_generation
               from notification_channels
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        match row {
            None => Ok(None),
            Some(row) => match (
                row.secret_key_id,
                row.secret_ciphertext,
                row.secret_generation,
            ) {
                (Some(key_id), Some(ciphertext), Some(generation)) => Ok(Some(StoredSecret {
                    sealed: SealedSecret { key_id, ciphertext },
                    generation,
                })),
                (None, _, _) | (_, None, _) | (_, _, None) => Err(corrupt(ValidationError::new(
                    "secret",
                    "a live notification channel has no sealed secret",
                ))),
            },
        }
    }
}

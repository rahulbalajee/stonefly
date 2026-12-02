use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::{Value, json};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertRuleRepository, AlertingWriteOutcome, Page, PageRequest, RepoError,
};
use stonefly_domain::ValidationError;
use stonefly_domain::alerting::{
    AlertRule, AlertRuleId, Condition, ConditionKind, Hold, IncidentSeverity, RuleName,
    StoredAlertRule,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::probe::Status;
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{
    alerting_version_check, fetch_limit, page, selector_from_json, selector_to_json, violates,
};

const LIVE_NAME: &str = "alert_rules_live_name";

#[derive(Debug, Clone)]
pub struct PgAlertRuleRepository {
    pool: PgPool,
}

impl PgAlertRuleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct RuleRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    selector: Value,
    condition_kind: String,
    condition_config: Value,
    severity: String,
    open_after_seconds: i32,
    resolve_after_seconds: i32,
    enabled: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<RuleRow> for AlertRule {
    type Error = RepoError;

    fn try_from(row: RuleRow) -> Result<Self, Self::Error> {
        Ok(AlertRule::restore(StoredAlertRule {
            id: AlertRuleId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: RuleName::restore(row.name),
            selector: selector_from_json(row.selector)?,
            condition: condition_from_columns(&row.condition_kind, &row.condition_config)?,
            severity: IncidentSeverity::parse(&row.severity).map_err(corrupt)?,
            hold: Hold::restore(
                i64::from(row.open_after_seconds),
                i64::from(row.resolve_after_seconds),
            ),
            enabled: row.enabled,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

/// The condition as its kind and the kind's jsonb configuration.
fn condition_to_columns(condition: &Condition) -> (&'static str, Value) {
    match condition {
        Condition::Status(status) => (
            ConditionKind::Status.as_str(),
            json!({
                "statuses": status.statuses().iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            }),
        ),
    }
}

/// A stored condition, by its structure: the kind, then that kind's configuration.
fn condition_from_columns(kind: &str, config: &Value) -> Result<Condition, RepoError> {
    match ConditionKind::parse(kind).map_err(corrupt)? {
        ConditionKind::Status => {
            let refused = || {
                corrupt(ValidationError::new(
                    "condition.statuses",
                    "is not a list of statuses",
                ))
            };
            let names = config
                .get("statuses")
                .and_then(Value::as_array)
                .ok_or_else(refused)?;
            let statuses = names
                .iter()
                .map(|name| {
                    name.as_str()
                        .and_then(|name| Status::ALL.into_iter().find(|s| s.as_str() == name))
                        .ok_or_else(refused)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Condition::restore_status(statuses))
        }
    }
}

/// A hold as the column stores it. Holds are at most a day, far inside the column's range.
fn seconds(duration: jiff::SignedDuration) -> i32 {
    i32::try_from(duration.as_secs()).unwrap_or(i32::MAX)
}

#[async_trait]
impl AlertRuleRepository for PgAlertRuleRepository {
    async fn get(&self, tenant: TenantId, id: AlertRuleId) -> Result<Option<AlertRule>, RepoError> {
        sqlx::query_as!(
            RuleRow,
            "select id, tenant_id, name, selector, condition_kind, condition_config, severity,
                    open_after_seconds, resolve_after_seconds, enabled,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from alert_rules
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(AlertRule::try_from)
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<AlertRule>, RepoError> {
        let rows = sqlx::query_as!(
            RuleRow,
            "select id, tenant_id, name, selector, condition_kind, condition_config, severity,
                    open_after_seconds, resolve_after_seconds, enabled,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from alert_rules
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
            .map(|row| Ok((row.id, AlertRule::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn enabled(&self, tenant: TenantId) -> Result<Vec<AlertRule>, RepoError> {
        sqlx::query_as!(
            RuleRow,
            "select id, tenant_id, name, selector, condition_kind, condition_config, severity,
                    open_after_seconds, resolve_after_seconds, enabled,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from alert_rules
              where tenant_id = $1 and deleted_at is null and enabled
              order by id",
            tenant.as_uuid(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .map(AlertRule::try_from)
        .collect()
    }

    async fn insert(
        &self,
        rule: &AlertRule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let (kind, config) = condition_to_columns(rule.condition());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into alert_rules
                (id, tenant_id, name, selector, condition_kind, condition_config, severity,
                 open_after_seconds, resolve_after_seconds, enabled, created_at, updated_at,
                 version)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
            rule.id().as_uuid(),
            rule.tenant_id().as_uuid(),
            rule.name().as_str(),
            selector_to_json(rule.selector()),
            kind,
            config,
            rule.severity().as_str(),
            seconds(rule.hold().open_after()),
            seconds(rule.hold().resolve_after()),
            rule.enabled(),
            rule.created_at().to_sqlx() as _,
            rule.updated_at().to_sqlx() as _,
            rule.version(),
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
        rule: &AlertRule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let (kind, config) = condition_to_columns(rule.condition());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // NO KEY UPDATE: rows that will name a rule (alert states, incidents) hold it FOR KEY
        // SHARE, and an edit need not wait for them; only a delete must.
        let current = sqlx::query_scalar!(
            "select version from alert_rules
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            rule.tenant_id().as_uuid(),
            rule.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        // Scoped by tenant again, after the lock that already was: a later change to the lock
        // query alone can then never let a write cross tenants.
        let updated = sqlx::query!(
            "update alert_rules
                set name = $3, selector = $4, condition_kind = $5, condition_config = $6,
                    severity = $7, open_after_seconds = $8, resolve_after_seconds = $9,
                    enabled = $10, updated_at = $11, version = $12
              where tenant_id = $1 and id = $2 and deleted_at is null",
            rule.tenant_id().as_uuid(),
            rule.id().as_uuid(),
            rule.name().as_str(),
            selector_to_json(rule.selector()),
            kind,
            config,
            rule.severity().as_str(),
            seconds(rule.hold().open_after()),
            seconds(rule.hold().resolve_after()),
            rule.enabled(),
            rule.updated_at().to_sqlx() as _,
            rule.version(),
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

    async fn delete(
        &self,
        tenant: TenantId,
        id: AlertRuleId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from alert_rules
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
        let deleted = sqlx::query!(
            "update alert_rules
                set deleted_at = $3, updated_at = $3, version = version + 1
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
}

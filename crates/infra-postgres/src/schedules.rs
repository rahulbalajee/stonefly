use async_trait::async_trait;
use jiff::civil::Time;
use jiff::tz::TimeZoneDatabase;
use jiff::{SignedDuration, Timestamp as JiffTimestamp};
use jiff_sqlx::{Timestamp, ToSqlx};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertingReference, AlertingWriteOutcome, Page, PageRequest, RepoError, ScheduleRepository,
};
use stonefly_domain::ValidationError;
use stonefly_domain::alerting::{
    Schedule, ScheduleId, ScheduleName, ScheduleSpec, ScheduleZone, StoredSchedule, Weekdays,
    Window,
};
use stonefly_domain::identity::TenantId;
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{alerting_version_check, fetch_limit, page, violates};

const LIVE_NAME: &str = "schedules_live_name";

/// Schedules. Reads look each stored zone up in the zone database again
/// ([`ScheduleZone::restore`]), so a newer database's rules apply to old schedules, and none of
/// the checks a new schedule passes runs on a stored one.
#[derive(Debug, Clone)]
pub struct PgScheduleRepository {
    pool: PgPool,
    zones: TimeZoneDatabase,
}

impl PgScheduleRepository {
    /// Over the zone database jiff finds on this system.
    pub fn new(pool: PgPool) -> Self {
        Self::with_zones(pool, jiff::tz::db().clone())
    }

    pub fn with_zones(pool: PgPool, zones: TimeZoneDatabase) -> Self {
        Self { pool, zones }
    }
}

/// A window as the `windows` column keeps it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredWindow {
    Once {
        start: JiffTimestamp,
        end: JiffTimestamp,
    },
    Weekly {
        days: Vec<String>,
        start: Time,
        duration: SignedDuration,
    },
}

fn windows_to_json(windows: &[Window]) -> Value {
    let stored: Vec<StoredWindow> = windows
        .iter()
        .map(|window| match window {
            Window::Once { start, end } => StoredWindow::Once {
                start: *start,
                end: *end,
            },
            Window::Weekly {
                days,
                start,
                duration,
            } => StoredWindow::Weekly {
                days: days
                    .iter()
                    .map(|day| Weekdays::name(day).to_owned())
                    .collect(),
                start: *start,
                duration: *duration,
            },
        })
        .collect();
    serde_json::to_value(stored).unwrap_or(Value::Null)
}

/// Stored windows, by their structure only: none of [`Window`]'s checks runs again.
fn windows_from_json(value: Value) -> Result<Vec<Window>, RepoError> {
    let stored: Vec<StoredWindow> =
        serde_json::from_value(value).map_err(|err| RepoError::Corrupt(Box::new(err)))?;
    stored
        .into_iter()
        .map(|window| match window {
            StoredWindow::Once { start, end } => Ok(Window::Once { start, end }),
            StoredWindow::Weekly {
                days,
                start,
                duration,
            } => {
                let days = days
                    .iter()
                    .map(|name| {
                        Weekdays::day(name).ok_or_else(|| {
                            corrupt(ValidationError::new("windows.days", "is not a weekday"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Window::Weekly {
                    days: Weekdays::new(days),
                    start,
                    duration,
                })
            }
        })
        .collect()
}

/// A grace as the column stores it. Graces are at most an hour.
fn seconds(duration: SignedDuration) -> i32 {
    i32::try_from(duration.as_secs()).unwrap_or(i32::MAX)
}

struct ScheduleRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    time_zone: String,
    windows: Value,
    start_grace_seconds: i32,
    end_grace_seconds: i32,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl PgScheduleRepository {
    fn restore(&self, row: ScheduleRow) -> Result<Schedule, RepoError> {
        let zone = ScheduleZone::restore(row.time_zone, &self.zones).map_err(corrupt)?;
        Ok(Schedule::restore(StoredSchedule {
            id: ScheduleId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: ScheduleName::restore(row.name),
            spec: ScheduleSpec::restore(
                zone,
                windows_from_json(row.windows)?,
                SignedDuration::from_secs(i64::from(row.start_grace_seconds)),
                SignedDuration::from_secs(i64::from(row.end_grace_seconds)),
            ),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

#[async_trait]
impl ScheduleRepository for PgScheduleRepository {
    async fn get(&self, tenant: TenantId, id: ScheduleId) -> Result<Option<Schedule>, RepoError> {
        sqlx::query_as!(
            ScheduleRow,
            "select id, tenant_id, name, time_zone, windows, start_grace_seconds,
                    end_grace_seconds,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from schedules
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(|row| self.restore(row))
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<Schedule>, RepoError> {
        let rows = sqlx::query_as!(
            ScheduleRow,
            "select id, tenant_id, name, time_zone, windows, start_grace_seconds,
                    end_grace_seconds,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from schedules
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
            .map(|row| Ok((row.id, self.restore(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn insert(
        &self,
        schedule: &Schedule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let spec = schedule.spec();
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into schedules
                (id, tenant_id, name, time_zone, windows, start_grace_seconds, end_grace_seconds,
                 created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            schedule.id().as_uuid(),
            schedule.tenant_id().as_uuid(),
            schedule.name().as_str(),
            spec.zone().name(),
            windows_to_json(spec.windows()),
            seconds(spec.start_grace()),
            seconds(spec.end_grace()),
            schedule.created_at().to_sqlx() as _,
            schedule.updated_at().to_sqlx() as _,
            schedule.version(),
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
        schedule: &Schedule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let spec = schedule.spec();
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // NO KEY UPDATE: channel writes that name the schedule hold it FOR KEY SHARE, and an
        // edit of its windows need not wait for them, nor they for it. Only a delete must.
        let current = sqlx::query_scalar!(
            "select version from schedules
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            schedule.tenant_id().as_uuid(),
            schedule.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        // Scoped by tenant again, after the lock that already was.
        let updated = sqlx::query!(
            "update schedules
                set name = $3, time_zone = $4, windows = $5, start_grace_seconds = $6,
                    end_grace_seconds = $7, updated_at = $8, version = $9
              where tenant_id = $1 and id = $2 and deleted_at is null",
            schedule.tenant_id().as_uuid(),
            schedule.id().as_uuid(),
            schedule.name().as_str(),
            spec.zone().name(),
            windows_to_json(spec.windows()),
            seconds(spec.start_grace()),
            seconds(spec.end_grace()),
            schedule.updated_at().to_sqlx() as _,
            schedule.version(),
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
        id: ScheduleId,
        expected_version: i64,
        at: JiffTimestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // Locked first, FOR UPDATE: a channel write naming this schedule holds it FOR KEY
        // SHARE, so the count below runs only after such a write has committed and sees its
        // channel, and none can join until this commits.
        let current = sqlx::query_scalar!(
            "select version from schedules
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
        let followers = sqlx::query_scalar!(
            "select count(*) as \"count!\" from channels
              where tenant_id = $1 and schedule_id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if followers > 0 {
            return Ok(AlertingWriteOutcome::InUse {
                by: AlertingReference::Channel,
                count: followers,
            });
        }
        let deleted = sqlx::query!(
            "update schedules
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

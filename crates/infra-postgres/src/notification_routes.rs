use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertingReference, AlertingWriteOutcome, Page, PageRequest, RepoError, RouteRepository,
};
use stonefly_domain::alerting::{
    IncidentSeverity, NotificationChannelId, Route, RouteId, RouteName, RouteTarget, StoredRoute,
};
use stonefly_domain::identity::TenantId;
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{
    alerting_version_check, fetch_limit, page, selector_from_json, selector_to_json, violates,
};

const LIVE_NAME: &str = "notification_routes_live_name";

/// Notification routes, each with a row per notification channel it sends to.
///
/// A write naming channels holds each of them `FOR KEY SHARE` until it commits, after checking
/// it is a live channel of the route's tenant: a channel delete (`FOR UPDATE`) waits for the
/// write and then counts the route, and a write that waited for a delete finds the channel gone
/// (`MissingReference(NotificationChannel)`). Channel edits (`FOR NO KEY UPDATE`) never wait.
#[derive(Debug, Clone)]
pub struct PgRouteRepository {
    pool: PgPool,
}

impl PgRouteRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct RouteRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    severities: Vec<String>,
    selector: Value,
    channel_ids: Vec<Uuid>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<RouteRow> for Route {
    type Error = RepoError;

    fn try_from(row: RouteRow) -> Result<Self, Self::Error> {
        let severities = row
            .severities
            .iter()
            .map(|severity| IncidentSeverity::parse(severity).map_err(corrupt))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Route::restore(StoredRoute {
            id: RouteId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: RouteName::restore(row.name),
            target: RouteTarget::restore(
                severities,
                selector_from_json(row.selector)?,
                row.channel_ids
                    .into_iter()
                    .map(NotificationChannelId::from_uuid),
            ),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

fn severities(target: &RouteTarget) -> Vec<String> {
    target
        .severities()
        .map(|severity| severity.as_str().to_owned())
        .collect()
}

fn channel_uuids(target: &RouteTarget) -> Vec<Uuid> {
    target.channels().map(|id| id.as_uuid()).collect()
}

/// `MissingReference(NotificationChannel)` unless every channel `route` names is a live one of
/// its tenant. Those found stay locked `FOR KEY SHARE` until the transaction ends, taken in id
/// order so two writes naming the same channels cannot deadlock.
async fn channel_refusal(
    conn: &mut PgConnection,
    route: &Route,
) -> Result<Option<AlertingWriteOutcome>, RepoError> {
    let wanted = channel_uuids(route.target());
    if wanted.is_empty() {
        return Ok(None);
    }
    let found = sqlx::query_scalar!(
        "select id from notification_channels
          where tenant_id = $1 and id = any($2) and deleted_at is null
          order by id
          for key share",
        route.tenant_id().as_uuid(),
        &wanted,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(
        (found.len() != wanted.len()).then_some(AlertingWriteOutcome::MissingReference(
            AlertingReference::NotificationChannel,
        )),
    )
}

/// Replaces the route's channel rows with those `route` names.
async fn write_channels(conn: &mut PgConnection, route: &Route) -> Result<(), RepoError> {
    sqlx::query!(
        "delete from notification_route_channels where tenant_id = $1 and route_id = $2",
        route.tenant_id().as_uuid(),
        route.id().as_uuid(),
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    sqlx::query!(
        "insert into notification_route_channels (tenant_id, route_id, channel_id)
         select $1, $2, channel from unnest($3::uuid[]) as channel",
        route.tenant_id().as_uuid(),
        route.id().as_uuid(),
        &channel_uuids(route.target()),
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

#[async_trait]
impl RouteRepository for PgRouteRepository {
    async fn get(&self, tenant: TenantId, id: RouteId) -> Result<Option<Route>, RepoError> {
        sqlx::query_as!(
            RouteRow,
            "select route.id, route.tenant_id, route.name, route.severities, route.selector,
                    array(select link.channel_id from notification_route_channels link
                           where link.tenant_id = route.tenant_id and link.route_id = route.id
                           order by link.channel_id) as \"channel_ids!\",
                    route.created_at as \"created_at: Timestamp\",
                    route.updated_at as \"updated_at: Timestamp\", route.version
               from notification_routes route
              where route.tenant_id = $1 and route.id = $2 and route.deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(Route::try_from)
        .transpose()
    }

    async fn list(&self, tenant: TenantId, request: PageRequest) -> Result<Page<Route>, RepoError> {
        let rows = sqlx::query_as!(
            RouteRow,
            "select route.id, route.tenant_id, route.name, route.severities, route.selector,
                    array(select link.channel_id from notification_route_channels link
                           where link.tenant_id = route.tenant_id and link.route_id = route.id
                           order by link.channel_id) as \"channel_ids!\",
                    route.created_at as \"created_at: Timestamp\",
                    route.updated_at as \"updated_at: Timestamp\", route.version
               from notification_routes route
              where route.tenant_id = $1 and route.deleted_at is null
                and ($2::uuid is null or route.id > $2)
              order by route.id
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
            .map(|row| Ok((row.id, Route::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn all(&self, tenant: TenantId) -> Result<Vec<Route>, RepoError> {
        sqlx::query_as!(
            RouteRow,
            "select route.id, route.tenant_id, route.name, route.severities, route.selector,
                    array(select link.channel_id from notification_route_channels link
                           where link.tenant_id = route.tenant_id and link.route_id = route.id
                           order by link.channel_id) as \"channel_ids!\",
                    route.created_at as \"created_at: Timestamp\",
                    route.updated_at as \"updated_at: Timestamp\", route.version
               from notification_routes route
              where route.tenant_id = $1 and route.deleted_at is null
              order by route.id",
            tenant.as_uuid(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .map(Route::try_from)
        .collect()
    }

    async fn insert(
        &self,
        route: &Route,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some(outcome) = channel_refusal(&mut tx, route).await? {
            return Ok(outcome);
        }
        let inserted = sqlx::query!(
            "insert into notification_routes
                (id, tenant_id, name, severities, selector, created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
            route.id().as_uuid(),
            route.tenant_id().as_uuid(),
            route.name().as_str(),
            &severities(route.target()),
            selector_to_json(route.target().selector()),
            route.created_at().to_sqlx() as _,
            route.updated_at().to_sqlx() as _,
            route.version(),
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(err) if violates(&err, LIVE_NAME) => return Ok(AlertingWriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        write_channels(&mut tx, route).await?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    async fn update(
        &self,
        route: &Route,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from notification_routes
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            route.tenant_id().as_uuid(),
            route.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        if let Some(outcome) = channel_refusal(&mut tx, route).await? {
            return Ok(outcome);
        }
        // Scoped by tenant again, after the lock that already was.
        let updated = sqlx::query!(
            "update notification_routes
                set name = $3, severities = $4, selector = $5, updated_at = $6, version = $7
              where tenant_id = $1 and id = $2 and deleted_at is null",
            route.tenant_id().as_uuid(),
            route.id().as_uuid(),
            route.name().as_str(),
            &severities(route.target()),
            selector_to_json(route.target().selector()),
            route.updated_at().to_sqlx() as _,
            route.version(),
        )
        .execute(&mut *tx)
        .await;
        match updated {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return Ok(AlertingWriteOutcome::NotFound),
            Err(err) if violates(&err, LIVE_NAME) => return Ok(AlertingWriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        write_channels(&mut tx, route).await?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    /// A deleted route keeps its row and loses its channel rows, so it holds none of them.
    async fn delete(
        &self,
        tenant: TenantId,
        id: RouteId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from notification_routes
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
            "update notification_routes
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
        sqlx::query!(
            "delete from notification_route_channels where tenant_id = $1 and route_id = $2",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }
}

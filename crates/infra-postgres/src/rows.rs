//! Mapping between domain values and the jsonb and text columns of the monitoring tables, and
//! the transaction steps the monitoring repositories share.
//!
//! Reads check structure only (a jsonb document of the right shape, a known kind) and trust
//! the values: they passed the domain rules when they were written, and a rule tightened later
//! must not turn older rows into errors.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use stonefly_application::ports::{AlertingWriteOutcome, Page, Reference, RepoError, WriteOutcome};
use stonefly_domain::ValidationError;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AllowedHosts, Channel, CredentialKind, CredentialSummary, Endpoint, EndpointSource,
    LabelSelector, Labels, PlaybackUrl, SourceKind,
};
use uuid::Uuid;

use crate::error::{corrupt, map_sqlx};

/// Whether `err` is a violation of the named constraint or unique index.
pub(crate) fn violates(err: &sqlx::Error, constraint: &str) -> bool {
    err.as_database_error()
        .is_some_and(|db| db.constraint() == Some(constraint))
}

pub(crate) fn labels_to_json(labels: &Labels) -> Value {
    Value::Object(
        labels
            .iter()
            .map(|(k, v)| (k.to_owned(), Value::from(v)))
            .collect::<Map<_, _>>(),
    )
}

/// A selector as the jsonb document a containment query (`labels @> $n`) needs. The empty
/// selector becomes `{}`, which every row contains.
pub(crate) fn selector_to_json(selector: &LabelSelector) -> Value {
    Value::Object(
        selector
            .terms()
            .map(|(k, v)| (k.to_owned(), Value::from(v)))
            .collect::<Map<_, _>>(),
    )
}

pub(crate) fn labels_from_json(value: Value) -> Result<Labels, RepoError> {
    string_pairs(value, "labels").map(Labels::restore)
}

/// A stored selector: the jsonb object `selector_to_json` wrote.
pub(crate) fn selector_from_json(value: Value) -> Result<LabelSelector, RepoError> {
    string_pairs(value, "selector").map(LabelSelector::restore)
}

/// The entries of a jsonb object of strings, by structure only.
fn string_pairs(value: Value, field: &'static str) -> Result<Vec<(String, String)>, RepoError> {
    let Value::Object(map) = value else {
        return Err(corrupt(ValidationError::new(field, "is not an object")));
    };
    let mut pairs = Vec::with_capacity(map.len());
    for (key, value) in map {
        let Value::String(value) = value else {
            return Err(corrupt(ValidationError::new(
                field,
                "a value is not a string",
            )));
        };
        pairs.push((key, value));
    }
    Ok(pairs)
}

pub(crate) fn source_to_columns(source: &EndpointSource) -> (&'static str, Value) {
    match source {
        EndpointSource::Static { url } => {
            (SourceKind::Static.as_str(), json!({ "url": url.as_str() }))
        }
    }
}

pub(crate) fn source_from_columns(kind: &str, config: &Value) -> Result<EndpointSource, RepoError> {
    match SourceKind::parse(kind).map_err(corrupt)? {
        SourceKind::Static => {
            let url = config
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| corrupt(ValidationError::new("source.url", "is missing")))?;
            Ok(EndpointSource::Static {
                url: PlaybackUrl::restore(url).map_err(corrupt)?,
            })
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StaticSummary {
    header_names: Vec<String>,
    query_parameter_names: Vec<String>,
    cookie_names: Vec<String>,
    bearer_token_set: bool,
}

pub(crate) fn summary_to_columns(summary: &CredentialSummary) -> (&'static str, Value) {
    match summary {
        CredentialSummary::Static {
            header_names,
            query_parameter_names,
            cookie_names,
            bearer_token_set,
        } => (
            CredentialKind::Static.as_str(),
            json!({
                "header_names": header_names,
                "query_parameter_names": query_parameter_names,
                "cookie_names": cookie_names,
                "bearer_token_set": bearer_token_set,
            }),
        ),
    }
}

pub(crate) fn summary_from_columns(
    kind: &str,
    summary: Value,
) -> Result<CredentialSummary, RepoError> {
    match CredentialKind::parse(kind).map_err(corrupt)? {
        CredentialKind::Static => {
            let s: StaticSummary =
                serde_json::from_value(summary).map_err(|err| RepoError::Corrupt(Box::new(err)))?;
            Ok(CredentialSummary::Static {
                header_names: s.header_names,
                query_parameter_names: s.query_parameter_names,
                cookie_names: s.cookie_names,
                bearer_token_set: s.bearer_token_set,
            })
        }
    }
}

/// What a guarded alerting write must answer instead of writing, given the version its lock
/// found (`None`: no live row in the tenant).
pub(crate) fn alerting_version_check(
    current: Option<i64>,
    expected: i64,
) -> Option<AlertingWriteOutcome> {
    match current {
        None => Some(AlertingWriteOutcome::NotFound),
        Some(current) if current != expected => {
            Some(AlertingWriteOutcome::VersionConflict { current })
        }
        Some(_) => None,
    }
}

/// `limit + 1` rows were asked for; the extra one only says another page follows.
pub(crate) fn page<T>(mut rows: Vec<(Uuid, T)>, limit: u32) -> Page<T> {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next_after = if more {
        rows.last().map(|(id, _)| *id)
    } else {
        None
    };
    Page {
        items: rows.into_iter().map(|(_, item)| item).collect(),
        next_after,
    }
}

pub(crate) fn fetch_limit(limit: u32) -> i64 {
    i64::from(limit) + 1
}

/// Why `endpoint` cannot be written, if it cannot: a reference that does not resolve in its
/// tenant, or a URL host its auth profile does not allow. Found rows stay locked `FOR SHARE`
/// until the transaction ends, so a concurrent delete of the channel or the auth profile, or a
/// change of the profile's allowed hosts, waits for this write and then sees the endpoint. The
/// hosts are read by the statement that takes the lock, so they are the ones this write is
/// checked against.
pub(crate) async fn refusal(
    conn: &mut PgConnection,
    endpoint: &Endpoint,
    check_channel: bool,
) -> Result<Option<WriteOutcome>, RepoError> {
    let tenant = endpoint.tenant_id().as_uuid();
    if check_channel {
        let channel = sqlx::query_scalar!(
            "select id from channels
              where tenant_id = $1 and id = $2 and deleted_at is null
              for share",
            tenant,
            endpoint.channel_id().as_uuid(),
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx)?;
        if channel.is_none() {
            return Ok(Some(WriteOutcome::MissingReference(Reference::Channel)));
        }
    }
    if let Some(profile) = endpoint.auth_profile_id() {
        let hosts = sqlx::query_scalar!(
            "select allowed_hosts from auth_profiles
              where tenant_id = $1 and id = $2 and deleted_at is null
              for share",
            tenant,
            profile.as_uuid(),
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx)?;
        let Some(hosts) = hosts else {
            return Ok(Some(WriteOutcome::MissingReference(Reference::AuthProfile)));
        };
        if !AllowedHosts::restore(hosts).permits(endpoint.source().host()) {
            return Ok(Some(WriteOutcome::HostNotAllowed {
                endpoint: endpoint.id(),
            }));
        }
    }
    if !probe_profile_visible(
        conn,
        endpoint.tenant_id(),
        endpoint.probe_profile_id().as_uuid(),
    )
    .await?
    {
        return Ok(Some(WriteOutcome::MissingReference(
            Reference::ProbeProfile,
        )));
    }
    Ok(None)
}

/// `MissingReference(Schedule)` when `channel` follows a schedule that is not a live one of
/// its tenant. The schedule found stays locked `FOR KEY SHARE` until the transaction ends: a
/// delete of it (`FOR UPDATE`) waits for this write and then counts the channel, while an edit
/// of its windows (`FOR NO KEY UPDATE`) neither waits for a channel write nor holds one up.
pub(crate) async fn schedule_refusal(
    conn: &mut PgConnection,
    channel: &Channel,
) -> Result<Option<WriteOutcome>, RepoError> {
    let Some(schedule) = channel.schedule_id() else {
        return Ok(None);
    };
    let found = sqlx::query_scalar!(
        "select id from schedules
          where tenant_id = $1 and id = $2 and deleted_at is null
          for key share",
        channel.tenant_id().as_uuid(),
        schedule.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(found
        .is_none()
        .then_some(WriteOutcome::MissingReference(Reference::Schedule)))
}

async fn probe_profile_visible(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: Uuid,
) -> Result<bool, RepoError> {
    let found = sqlx::query_scalar!(
        "select id from probe_profiles
          where id = $2 and (tenant_id is null or tenant_id = $1)",
        tenant.as_uuid(),
        id,
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(found.is_some())
}

//! Mapping between domain values and the jsonb and text columns of the monitoring tables, and
//! the transaction steps the monitoring repositories share.
//!
//! Reads check structure only (a jsonb document of the right shape, a known kind) and trust
//! the values: they passed the domain rules when they were written, and a rule tightened later
//! must not turn older rows into errors.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use stonefly_application::ports::{Page, Reference, RepoError, WriteOutcome};
use stonefly_domain::ValidationError;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AllowedHosts, CredentialKind, CredentialSummary, Endpoint, EndpointSource, LabelSelector,
    Labels, PlaybackUrl, SourceKind,
};
use stonefly_domain::probe::{CheckKind, CheckSeverities, Severity};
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
    let Value::Object(map) = value else {
        return Err(corrupt(ValidationError::new("labels", "is not an object")));
    };
    let mut pairs = Vec::with_capacity(map.len());
    for (key, value) in map {
        let Value::String(value) = value else {
            return Err(corrupt(ValidationError::new(
                "labels",
                "a value is not a string",
            )));
        };
        pairs.push((key, value));
    }
    Ok(Labels::restore(pairs))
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

/// A profile's check severities as the jsonb object `probe_profiles.check_severities` keeps:
/// each overridden kind's name to its severity's name.
pub(crate) fn severities_to_json(severities: &CheckSeverities) -> Value {
    Value::Object(
        severities
            .overrides()
            .iter()
            .map(|(kind, severity)| (kind.as_str().to_owned(), Value::from(severity.as_str())))
            .collect::<Map<_, _>>(),
    )
}

/// Check severities from their stored object, by structure: an object, or the row is damaged
/// (the table's own check refuses anything else). An entry this build cannot read (a kind or a
/// severity it does not know, as a newer build may write during a rollout, or a value that is
/// not a string) is skipped, so that kind keeps its default here instead of every read of the
/// tenant's profiles and every report of the profile's endpoints failing on one entry.
pub(crate) fn severities_from_json(value: &Value) -> Result<CheckSeverities, RepoError> {
    let Value::Object(map) = value else {
        return Err(corrupt(ValidationError::new(
            "check_severities",
            "is not an object",
        )));
    };
    let overrides = map
        .iter()
        .filter_map(|(kind, severity)| {
            Some((
                CheckKind::parse(kind)?,
                Severity::parse(severity.as_str()?)?,
            ))
        })
        .collect::<BTreeMap<_, _>>();
    Ok(CheckSeverities::new(overrides))
}

/// What an update writes to `check_severities` over the `stored` object: nothing when `next`
/// is what the stored object reads as, so a new name or description leaves the column as
/// written; otherwise `next`'s overrides with every stored entry of a kind this build does not
/// know kept as written, so a newer build's overrides survive an edit by this one, and this
/// build's survive a rollback's. An entry of a kind this build knows is the caller's to
/// replace, unreadable value or not: the caller sent every override it wants.
pub(crate) fn severities_written(
    stored: &Value,
    next: &CheckSeverities,
) -> Result<Option<Value>, RepoError> {
    if severities_from_json(stored)? == *next {
        return Ok(None);
    }
    let mut written: Map<String, Value> = stored
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(kind, _)| CheckKind::parse(kind).is_none())
        .map(|(kind, value)| (kind.clone(), value.clone()))
        .collect();
    written.extend(
        next.overrides()
            .iter()
            .map(|(kind, severity)| (kind.as_str().to_owned(), Value::from(severity.as_str()))),
    );
    Ok(Some(Value::Object(written)))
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

/// Whether the endpoint's tenant may use the probe profile: a built-in, or a live profile of its
/// own. A found row stays locked FOR KEY SHARE until the transaction ends, so a delete of the
/// profile (FOR UPDATE) waits for this write and then counts its endpoint, while a change of the
/// profile's judgement (FOR NO KEY UPDATE) waits for nothing.
async fn probe_profile_visible(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: Uuid,
) -> Result<bool, RepoError> {
    let found = sqlx::query_scalar!(
        "select id from probe_profiles
          where id = $2 and (tenant_id is null or tenant_id = $1) and deleted_at is null
          for key share",
        tenant.as_uuid(),
        id,
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(found.is_some())
}

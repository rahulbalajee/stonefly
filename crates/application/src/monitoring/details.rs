//! What audit entries record about monitoring configuration.
//!
//! Names, labels, kinds, ids and the host of a playback URL. Never the path or query of a URL
//! (tokenized URLs carry their credential there) and never a secret value: auth profiles are
//! recorded by the names they set. A URL change is recorded by which parts changed, as
//! booleans, so a new token in the path still shows up as a change.

use jiff::Timestamp;
use serde_json::{Map, Value, json};
use stonefly_domain::identity::Actor;
use stonefly_domain::monitoring::{
    AuthProfile, Channel, CredentialSummary, Endpoint, EndpointSource, Labels, NamedProbeProfile,
    SeverityChange,
};
use uuid::Uuid;

use crate::audit::{AuditActor, AuditEntry};

pub(super) fn entry(
    id: Uuid,
    actor: &Actor,
    at: Timestamp,
    action: &'static str,
    target_kind: &'static str,
    target_id: Uuid,
    details: Value,
) -> AuditEntry {
    AuditEntry {
        id,
        tenant_id: actor.tenant(),
        occurred_at: at,
        actor: AuditActor::from(actor),
        action,
        target_kind,
        target_id: Some(target_id),
        details,
    }
}

pub(super) fn change(before: Value, after: Value) -> Value {
    let mut fields = Map::new();
    fields.insert("before".to_owned(), before);
    fields.insert("after".to_owned(), after);
    Value::Object(fields)
}

fn labels(labels: &Labels) -> Value {
    Value::Object(
        labels
            .iter()
            .map(|(k, v)| (k.to_owned(), Value::from(v)))
            .collect::<Map<_, _>>(),
    )
}

pub(super) fn channel(channel: &Channel) -> Value {
    json!({ "name": channel.name().as_str(), "labels": labels(channel.labels()) })
}

fn source(source: &EndpointSource) -> Value {
    match source {
        EndpointSource::Static { url } => json!({ "kind": "static", "host": url.host() }),
    }
}

/// Which parts of the source an endpoint update changed. Every entry of `endpoint.updated`
/// carries it, all false when the source was left alone.
pub(super) fn source_changes(before: &EndpointSource, after: &EndpointSource) -> Value {
    match (before, after) {
        (EndpointSource::Static { url: a }, EndpointSource::Static { url: b }) => {
            let d = a.differences(b);
            json!({
                "kind": false,
                "scheme": d.scheme,
                "host": d.host,
                "port": d.port,
                "path": d.path,
                "query": d.query,
            })
        }
    }
}

pub(super) fn endpoint(endpoint: &Endpoint) -> Value {
    json!({
        "channel_id": endpoint.channel_id().as_uuid(),
        "name": endpoint.name().as_str(),
        "labels": labels(endpoint.labels()),
        "format": endpoint.format().as_str(),
        "source": source(endpoint.source()),
        "auth_profile_id": endpoint.auth_profile_id().map(|id| id.as_uuid()),
        "probe_profile_id": endpoint.probe_profile_id().as_uuid(),
        "enabled": endpoint.enabled(),
    })
}

fn summary(summary: &CredentialSummary) -> Value {
    match summary {
        CredentialSummary::Static {
            header_names,
            query_parameter_names,
            cookie_names,
            bearer_token_set,
        } => json!({
            "kind": "static",
            "header_names": header_names,
            "query_parameter_names": query_parameter_names,
            "cookie_names": cookie_names,
            "bearer_token_set": bearer_token_set,
        }),
    }
}

pub(super) fn auth_profile(profile: &AuthProfile) -> Value {
    json!({
        "name": profile.name().as_str(),
        "allowed_hosts": profile.allowed_hosts().to_strings(),
        "credential": summary(profile.summary()),
    })
}

/// A probe profile as its endpoints are judged by it: its overrides only, every other kind at
/// its default.
pub(super) fn probe_profile(profile: &NamedProbeProfile) -> Value {
    let overrides: Map<String, Value> = profile
        .check_severities()
        .overrides()
        .iter()
        .map(|(kind, severity)| (kind.as_str().to_owned(), Value::from(severity.as_str())))
        .collect();
    json!({
        "name": profile.name().as_str(),
        "description": profile.description().as_str(),
        "kind": profile.kind().as_str(),
        "check_severities": overrides,
    })
}

/// Each severity an update changed, with the one in force before and after, so a demoted
/// check that made streams down stands out in the record.
pub(super) fn severity_changes(changes: &[SeverityChange]) -> Value {
    Value::Array(
        changes
            .iter()
            .map(|change| {
                json!({
                    "kind": change.kind.as_str(),
                    "before": change.before.as_str(),
                    "after": change.after.as_str(),
                })
            })
            .collect(),
    )
}

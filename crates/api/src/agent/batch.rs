//! The observation batch as a request body. A batch of the wrong shape is refused like a report
//! that breaks a domain rule (422 `invalid_report`), naming the observation in the words the
//! report's own refusals use ("report 1, poll 2, rendition read 1") and the field within it,
//! so the agent's log says which value a rolling deploy or a bug got wrong: a `server_ip` that
//! is not an address, say. The public API's extractor cannot name these places, because it
//! echoes only property names of the public schemas.
//!
//! Nothing of the value is echoed: a path holds only the protocol's field names (no protocol
//! message has a map with caller-chosen keys, and unknown fields are ignored, never refused),
//! and serde's message is read only to tell a missing field from a value of the wrong kind.

use axum::extract::{FromRequest, Request};
use serde_json::error::Category;
use serde_path_to_error::Segment;
use stonefly_protocol as protocol;

use super::AgentError;
use crate::extract::{json_body, quoted, rejection};

/// `POST /agent/v1/observations`' body.
#[derive(Debug)]
pub(super) struct BatchJson(pub(super) protocol::ObservationBatch);

impl<S: Send + Sync> FromRequest<S> for BatchJson {
    type Rejection = AgentError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = json_body(request, state).await?;
        parse(&bytes).map(Self)
    }
}

fn parse(bytes: &[u8]) -> Result<protocol::ObservationBatch, AgentError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let batch = serde_path_to_error::deserialize(&mut deserializer).map_err(|err| {
        let path: Vec<Segment> = err.path().iter().cloned().collect();
        match err.inner().classify() {
            Category::Data => AgentError::InvalidReport(refusal(&path, &err.inner().to_string())),
            Category::Syntax | Category::Eof | Category::Io => rejection(&[], err.inner()).into(),
        }
    })?;
    deserializer
        .end()
        .map_err(|err| AgentError::from(rejection(&[], &err)))?;
    Ok(batch)
}

/// Where a value of the wrong shape is, and what is wrong with it: `report 1, poll 2,
/// rendition read 1: request.server_ip has the wrong type or form`.
fn refusal(path: &[Segment], message: &str) -> String {
    let (place, mut field) = place(path);
    let reason = if message.starts_with("missing field") {
        match quoted(message, "missing field") {
            Some(name) => {
                field.push(name.to_owned());
                "is missing"
            }
            None => "is missing a required field",
        }
    } else if message.starts_with("unknown variant") {
        "is not one of the accepted values"
    } else {
        "has the wrong type or form"
    };
    let field = match (field.is_empty(), place.is_empty()) {
        (false, _) => field.join("."),
        (true, true) => "the batch".to_owned(),
        (true, false) => "the value".to_owned(),
    };
    if place.is_empty() {
        format!("{field} {reason}")
    } else {
        format!("{}: {field} {reason}", place.join(", "))
    }
}

/// The observation a path leads to, in the report's words, and the fields within it. Indices
/// inside a value (a header) are given as `[n]`, counted from 1.
fn place(path: &[Segment]) -> (Vec<String>, Vec<String>) {
    let mut place = Vec::new();
    let mut field: Vec<String> = Vec::new();
    let mut segments = path.iter().peekable();
    while let Some(segment) = segments.next() {
        match segment {
            Segment::Map { key } if !is_field_name(key) => break,
            Segment::Map { key } => {
                let observation = match (field.is_empty(), place.len(), key.as_str()) {
                    (true, 0, "reports") => Some("report"),
                    (true, 1, "polls") => Some("poll"),
                    (true, 1, "samples") => Some("sample"),
                    (true, 2, "renditions") => Some("rendition read"),
                    (true, 2, "ladder") => {
                        place.push("ladder read".to_owned());
                        None
                    }
                    _ => {
                        field.push(key.clone());
                        None
                    }
                };
                if let Some(observation) = observation {
                    match segments.peek() {
                        Some(Segment::Seq { index }) => {
                            place.push(format!("{observation} {}", index + 1));
                            segments.next();
                        }
                        // The list itself is of the wrong kind.
                        Some(_) | None => field.push(key.clone()),
                    }
                }
            }
            Segment::Seq { index } => match field.last_mut() {
                Some(last) => last.push_str(&format!("[{}]", index + 1)),
                None => field.push(format!("[{}]", index + 1)),
            },
            // A variant's name says which kind of outcome, not where: left out.
            Segment::Enum { .. } => {}
            Segment::Unknown => break,
        }
    }
    (place, field)
}

/// A protocol field name: lower case, digits and underscores. Anything else is not one of
/// ours and is never echoed.
fn is_field_name(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use super::*;

    fn refused(body: &serde_json::Value) -> String {
        match parse(body.to_string().as_bytes()) {
            Err(AgentError::InvalidReport(detail)) => detail,
            other => panic!("not refused as an invalid report: {other:?}"),
        }
    }

    fn batch(report: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "agent_id": "00000000-0000-0000-0000-0000000000a1",
            "batch_id": "00000000-0000-0000-0000-000000000001",
            "reports": [
                { "endpoint_id": "00000000-0000-0000-0000-000000000020", "generation": 1 },
                report
            ]
        })
    }

    fn request(server_ip: &str) -> serde_json::Value {
        serde_json::json!({ "url": "https://cdn.example.com/a.m3u8", "elapsed": "PT0.1S",
                            "server_ip": server_ip })
    }

    #[test]
    fn a_value_of_the_wrong_shape_is_placed_in_the_reports_words() {
        let read = serde_json::json!({
            "rendition": "v.m3u8", "started_at": "2027-01-15T08:00:00Z", "elapsed": "PT0.1S",
            "outcome": { "failed": { "kind": "timeout", "detail": "" } },
            "request": request("edge.cdn.example.com")
        });
        let report = serde_json::json!({
            "endpoint_id": "00000000-0000-0000-0000-000000000021", "generation": 1,
            "polls": [ { "renditions": [] }, { "renditions": [ read ] } ]
        });
        assert_eq!(
            refused(&batch(&report)),
            "report 2, poll 2, rendition read 1: request.server_ip has the wrong type or form"
        );

        let ladder = serde_json::json!({
            "endpoint_id": "00000000-0000-0000-0000-000000000021", "generation": 1,
            "polls": [ { "ladder": {
                "started_at": "2027-01-15T08:00:00Z",
                "outcome": { "failed": { "kind": "timeout", "detail": "" } },
                "request": request("192.0.2.10:443") } } ]
        });
        assert_eq!(
            refused(&batch(&ladder)),
            "report 2, poll 1, ladder read: request.server_ip has the wrong type or form"
        );

        let mut sample = serde_json::json!({
            "rendition": "v.m3u8", "sequence": 7, "started_at": "2027-01-15T08:00:00Z",
            "segment_duration": "PT6S",
            "outcome": { "downloaded": {
                "time_to_first_byte": "PT0.01S", "total": "PT0.1S", "bytes": 1000 } },
            "request": request("fe80::1%eth0")
        });
        sample["request"]["headers"] = serde_json::json!([{ "name": "age", "value": 3 }]);
        sample["request"]["server_ip"] = serde_json::json!("192.0.2.10");
        let samples = serde_json::json!({
            "endpoint_id": "00000000-0000-0000-0000-000000000021", "generation": 1,
            "samples": [ sample ]
        });
        assert_eq!(
            refused(&batch(&samples)),
            "report 2, sample 1: request.headers[1].value has the wrong type or form"
        );
    }

    #[test]
    fn a_missing_field_or_an_unknown_value_says_so_without_echoing_it() {
        let report = serde_json::json!({ "endpoint_id": "00000000-0000-0000-0000-000000000021" });
        assert_eq!(refused(&batch(&report)), "report 2: generation is missing");
        let report = serde_json::json!({
            "endpoint_id": "00000000-0000-0000-0000-000000000021", "generation": 1,
            "samples": [ {
                "rendition": "v.m3u8", "sequence": 7, "started_at": "2027-01-15T08:00:00Z",
                "segment_duration": "PT6S",
                "outcome": { "failed": { "kind": "secret-sauce", "detail": "" } } } ]
        });
        let detail = refused(&batch(&report));
        assert_eq!(
            detail,
            "report 2, sample 1: outcome.kind is not one of the accepted values"
        );
        assert!(!detail.contains("secret-sauce"));
        let mut whole = batch(&serde_json::json!({}));
        whole["reports"] = serde_json::json!("none");
        assert_eq!(refused(&whole), "reports has the wrong type or form");
        let mut whole = batch(&serde_json::json!({}));
        whole["batch_id"] = serde_json::json!(7);
        assert_eq!(refused(&whole), "batch_id has the wrong type or form");
    }

    #[test]
    fn a_body_that_is_not_json_is_still_a_400() {
        let Err(AgentError::Api(err)) = parse(b"{\"agent_id\":") else {
            panic!("not a 400");
        };
        assert_eq!(err.problem().status, 400);
    }

    #[test]
    fn only_protocol_field_names_are_echoed() {
        let path = [
            Segment::Map {
                key: "reports".to_owned(),
            },
            Segment::Seq { index: 0 },
            Segment::Map {
                key: "X-Token: sfa_secret".to_owned(),
            },
            Segment::Map {
                key: "after".to_owned(),
            },
        ];
        assert_eq!(
            refusal(&path, "invalid type"),
            "report 1: the value has the wrong type or form"
        );
        assert!(is_field_name("server_ip"));
        assert!(!is_field_name("Server-IP"));
        assert!(!is_field_name(""));
        assert!(!is_field_name(&"a".repeat(65)));
    }
}

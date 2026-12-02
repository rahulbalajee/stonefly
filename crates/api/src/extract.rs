//! Extractors whose rejections are problem documents like every other error, instead of
//! axum's plain-text defaults.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::error::Category;
use serde_path_to_error::Segment;
use stonefly_domain::ValidationError;

use crate::error::ApiError;

/// A JSON body. Malformed JSON is 400, a body of the wrong shape (a missing or unknown field, a
/// wrong type) is 422 naming the field, and a request that is not `application/json` is 415.
///
/// A 422 for a body of the wrong shape names the field by its path and says only what kind of
/// problem it is: serde's own message quotes the offending value (`invalid type: string
/// "X-Token: ...", expected a map`), and a value in the wrong place may well be a secret. A path
/// stops before the first key the caller chose (a header name, a label key): only property
/// names of the API's own schemas are ever echoed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ApiJson<T>(pub(crate) T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = json_body(request, state).await?;
        parse_json(&bytes).map(Self)
    }
}

/// The bytes of a JSON body: 415 when the request is not `application/json`, 413 past the
/// body limit.
pub(crate) async fn json_body<S: Send + Sync>(
    request: Request,
    state: &S,
) -> Result<Bytes, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::UnsupportedMediaType);
    }
    Bytes::from_request(request, state)
        .await
        .map_err(|rejection| {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::BodyTooLarge
            } else {
                ApiError::BadRequest("the request body could not be read".to_owned())
            }
        })
}

/// `application/json` or any `application/*+json`, parameters ignored.
fn is_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.split_once('/') {
        Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
        Some(_) | None => false,
    }
}

pub(crate) fn parse_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = serde_path_to_error::deserialize(&mut deserializer).map_err(|err| {
        let path: Vec<Segment> = err.path().iter().cloned().collect();
        rejection(&path, err.inner())
    })?;
    deserializer.end().map_err(|err| rejection(&[], &err))?;
    Ok(value)
}

/// What a body that does not deserialize means for the caller, without serde's text.
pub(crate) fn rejection(path: &[Segment], err: &serde_json::Error) -> ApiError {
    match err.classify() {
        Category::Syntax | Category::Eof => ApiError::BadRequest(format!(
            "the body is not valid JSON (line {}, column {})",
            err.line(),
            err.column()
        )),
        Category::Io => ApiError::BadRequest("the request body could not be read".to_owned()),
        Category::Data => {
            let (field, reason) = data_error(path, &err.to_string());
            ApiError::Validation(ValidationError::new(field, reason).into())
        }
    }
}

/// The field and the reason for a body of the wrong shape. `message` is serde's, read only to
/// tell a missing field from an unknown one from a wrong type; nothing of it is returned except
/// a missing field's name, and only when it is one of the API's own property names.
fn data_error(path: &[Segment], message: &str) -> (String, String) {
    let known = known_fields();
    let mut fields: Vec<&str> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut truncated = false;
    for (index, segment) in path.iter().enumerate() {
        match segment {
            // An unknown field is reported with the caller's key as the last segment; the
            // error belongs to the object that holds it.
            Segment::Map { key }
                if index + 1 == path.len() && quoted(message, "unknown field") == Some(key) =>
            {
                break;
            }
            Segment::Map { key } if known.contains(key.as_str()) => fields.push(key),
            Segment::Map { .. } | Segment::Unknown => {
                truncated = true;
                break;
            }
            Segment::Seq { index } => positions.push(index + 1),
            Segment::Enum { .. } => {}
        }
    }
    let mut reason = if message.starts_with("missing field") {
        match quoted(message, "missing field").filter(|name| known.contains(*name)) {
            Some(name) => {
                fields.push(name);
                "is missing".to_owned()
            }
            None => "is missing a required field".to_owned(),
        }
    } else if message.starts_with("unknown field") {
        "has a field this request does not accept".to_owned()
    } else if message.starts_with("unknown variant") {
        "is not one of the accepted values".to_owned()
    } else if truncated {
        "has an entry of the wrong type".to_owned()
    } else {
        "has the wrong type".to_owned()
    };
    if !positions.is_empty() {
        let at: Vec<String> = positions
            .iter()
            .map(|position| format!("entry {position}"))
            .collect();
        reason = format!("{}: {reason}", at.join(", "));
    }
    let field = if fields.is_empty() {
        "body".to_owned()
    } else {
        fields.join(".")
    };
    (field, reason)
}

/// The text between the backticks after `prefix` in a serde message (`missing field `name``).
pub(crate) fn quoted<'a>(message: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = message
        .strip_prefix(prefix)?
        .trim_start()
        .strip_prefix('`')?;
    rest.split_once('`').map(|(name, _)| name)
}

/// Every property name in the API's schemas: the only path segments safe to echo, because the
/// API chose them. Read once from the OpenAPI document, so a new field needs no list kept here.
fn known_fields() -> &'static BTreeSet<String> {
    static KNOWN: OnceLock<BTreeSet<String>> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let mut names = BTreeSet::new();
        if let Ok(document) = serde_json::to_value(crate::openapi::openapi()) {
            collect_properties(&document["components"]["schemas"], &mut names);
        }
        names
    })
}

fn collect_properties(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if key == "properties"
                    && let Value::Object(properties) = child
                {
                    names.extend(properties.keys().cloned());
                }
                collect_properties(child, names);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_properties(item, names);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Path parameters. A value that does not parse (an id that is not a UUID) cannot name a
/// resource, so it is the same 404 as an unknown id.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ApiPath<T>(pub(crate) T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(Self(value)),
            Err(_) => Err(ApiError::NotFound(format!(
                "no resource at {}",
                parts.uri.path()
            ))),
        }
    }
}

/// Query parameters. A query string that does not parse (a missing `version`, a limit that is
/// not a number) is 400; values that parse but break a rule are checked by the handler (422).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ApiQuery<T>(pub(crate) T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(|rejection| ApiError::BadRequest(rejection.body_text()))
    }
}

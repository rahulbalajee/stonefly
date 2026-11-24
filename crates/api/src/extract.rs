//! Extractors whose rejections are problem documents like every other error, instead of
//! axum's plain-text defaults.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use serde::de::DeserializeOwned;
use stonefly_domain::ValidationError;

use crate::error::ApiError;

/// A JSON body. Malformed JSON is 400, a body of the wrong shape (a missing or unknown field, a
/// wrong type) is 422 on the field `body`, and a request that is not `application/json` is 415.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ApiJson<T>(pub(crate) T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(json_rejection)
    }
}

fn json_rejection(rejection: JsonRejection) -> ApiError {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "JsonRejection is non_exhaustive; the rest are body read failures, mapped by status"
    )]
    match rejection {
        JsonRejection::JsonDataError(err) => {
            ApiError::Validation(ValidationError::new("body", err.body_text()).into())
        }
        JsonRejection::JsonSyntaxError(err) => ApiError::BadRequest(err.body_text()),
        JsonRejection::MissingJsonContentType(_) => ApiError::UnsupportedMediaType,
        other if other.status() == StatusCode::PAYLOAD_TOO_LARGE => ApiError::BodyTooLarge,
        other => ApiError::BadRequest(other.body_text()),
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

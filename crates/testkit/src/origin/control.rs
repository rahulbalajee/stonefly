//! The control API, on its own listener: inject faults, clear them, read a stream's state.
//!
//! - `GET /control/streams`: every stream's [`StreamStatus`].
//! - `GET /control/streams/{name}/faults`: one stream's status.
//! - `POST /control/streams/{name}/faults`: apply a [`Fault`] (JSON); a fault in the same
//!   slot as one in force replaces it. Answers the new status.
//! - `DELETE /control/streams/{name}/faults`: clear every fault. Answers the new status.
//! - `DELETE /control/streams/{name}/faults/{kind}`: clear the faults of one kind, for
//!   example `stall`, and leave the others. Answers the new status, also when no fault of that
//!   kind was in force.
//!
//! Errors are `{"error": "..."}`: 400 for malformed JSON, 415 without a JSON content type,
//! 422 for a fault that cannot apply, 404 for an unknown stream or fault kind.
//!
//! [`StreamStatus`]: super::StreamStatus

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde_json::json;

use super::Origin;
use super::faults::{Fault, FaultError};

pub(crate) fn control_router(origin: Origin) -> Router {
    Router::new()
        .route("/control/streams", get(list))
        .route(
            "/control/streams/{stream}/faults",
            get(status).post(apply).delete(clear),
        )
        .route(
            "/control/streams/{stream}/faults/{kind}",
            delete(clear_kind),
        )
        .fallback(not_found)
        .with_state(origin)
}

async fn list(State(origin): State<Origin>) -> Response {
    Json(origin.statuses()).into_response()
}

async fn status(State(origin): State<Origin>, Path(stream): Path<String>) -> Response {
    match origin.status(&stream) {
        Ok(status) => Json(status).into_response(),
        Err(err) => fault_error(&err),
    }
}

async fn apply(
    State(origin): State<Origin>,
    Path(stream): Path<String>,
    body: Result<Json<Fault>, JsonRejection>,
) -> Response {
    let fault = match body {
        Ok(Json(fault)) => fault,
        Err(rejection) => return error(rejection.status(), &rejection.body_text()),
    };
    match origin.apply_fault(&stream, fault) {
        Ok(status) => Json(status).into_response(),
        Err(err) => fault_error(&err),
    }
}

async fn clear(State(origin): State<Origin>, Path(stream): Path<String>) -> Response {
    match origin.clear_faults(&stream) {
        Ok(status) => Json(status).into_response(),
        Err(err) => fault_error(&err),
    }
}

async fn clear_kind(
    State(origin): State<Origin>,
    Path((stream, kind)): Path<(String, String)>,
) -> Response {
    match origin.clear_fault_kind(&stream, &kind) {
        Ok(status) => Json(status).into_response(),
        Err(err) => fault_error(&err),
    }
}

async fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not found")
}

fn fault_error(err: &FaultError) -> Response {
    let status = match err {
        FaultError::UnknownStream(_) | FaultError::UnknownKind(_) => StatusCode::NOT_FOUND,
        FaultError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
    };
    error(status, &err.to_string())
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

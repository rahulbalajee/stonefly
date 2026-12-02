//! The problem responses an operation can give, described once per kind of operation.

use std::collections::BTreeMap;

use utoipa::IntoResponses;
use utoipa::openapi::{ContentBuilder, Ref, RefOr, Response, ResponseBuilder};

const PROBLEM: &str = "application/problem+json";

const UNAUTHENTICATED: (u16, &str) = (401, "Not signed in");
const FORBIDDEN: (u16, &str) = (403, "The caller lacks the permission");
const NOT_FOUND: (u16, &str) = (404, "No such resource in the caller's tenant");
const UNAVAILABLE: (u16, &str) = (
    503,
    "A dependency is unavailable (`unavailable`), or, for auth profiles, the server has no \
     secrets key (`secrets_unavailable`)",
);
const MALFORMED: (u16, &str) = (
    400,
    "The body is not JSON, or a query parameter does not parse",
);
const NOT_JSON: (u16, &str) = (415, "The body is not `application/json`");
const INVALID: (u16, &str) = (
    422,
    "One or more inputs break a rule; `errors` lists each field with its reason. For an \
     endpoint this includes a URL whose host its auth profile does not allow (`source.url`)",
);

fn problems(list: &[(u16, &str)]) -> BTreeMap<String, RefOr<Response>> {
    list.iter()
        .map(|(status, description)| {
            let response = ResponseBuilder::new()
                .description(*description)
                .content(
                    PROBLEM,
                    ContentBuilder::new()
                        .schema(Some(Ref::from_schema_name("Problem")))
                        .build(),
                )
                .build();
            (status.to_string(), RefOr::T(response))
        })
        .collect()
}

/// A list: a bad selector, limit or cursor is 422.
pub(crate) struct ListProblems;

impl IntoResponses for ListProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[MALFORMED, UNAUTHENTICATED, FORBIDDEN, INVALID, UNAVAILABLE])
    }
}

/// Reading one resource by id.
pub(crate) struct GetProblems;

impl IntoResponses for GetProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[UNAUTHENTICATED, FORBIDDEN, NOT_FOUND, UNAVAILABLE])
    }
}

/// Creating a resource: 409 when the name is taken.
pub(crate) struct CreateProblems;

impl IntoResponses for CreateProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            MALFORMED,
            UNAUTHENTICATED,
            FORBIDDEN,
            (409, "The name is taken (`conflict`)"),
            NOT_JSON,
            INVALID,
            UNAVAILABLE,
        ])
    }
}

/// Changing a resource: 409 `version_conflict` when the version sent is no longer current.
pub(crate) struct UpdateProblems;

impl IntoResponses for UpdateProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            MALFORMED,
            UNAUTHENTICATED,
            FORBIDDEN,
            NOT_FOUND,
            (
                409,
                "The version sent is not current (`version_conflict`: reload and retry), the new \
                 name is taken, or new allowed hosts would leave out an endpoint's host \
                 (`conflict`)",
            ),
            NOT_JSON,
            INVALID,
            UNAVAILABLE,
        ])
    }
}

/// Deleting a resource: the `version` query parameter is required.
pub(crate) struct DeleteProblems;

impl IntoResponses for DeleteProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            (
                400,
                "The `version` query parameter is missing or not a number",
            ),
            UNAUTHENTICATED,
            FORBIDDEN,
            NOT_FOUND,
            (
                409,
                "The version sent is not current (`version_conflict`), or the resource is still \
                 in use (`conflict`)",
            ),
            UNAVAILABLE,
        ])
    }
}

/// An endpoint's history: a bad range, limit or cursor is 422; an unknown endpoint 404.
pub(crate) struct HistoryProblems;

impl IntoResponses for HistoryProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            MALFORMED,
            UNAUTHENTICATED,
            FORBIDDEN,
            NOT_FOUND,
            INVALID,
            UNAVAILABLE,
        ])
    }
}

/// Filling a request log's URL back from its endpoint's URL.
pub(crate) struct FullUrlProblems;

impl IntoResponses for FullUrlProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            MALFORMED,
            UNAUTHENTICATED,
            FORBIDDEN,
            NOT_FOUND,
            NOT_JSON,
            (
                422,
                "The URL cannot be filled exactly from the endpoint's URL (`validation_failed` \
                 on `url`, naming the part by position): another host, a redacted piece the \
                 endpoint's URL does not hold at that place, or a value the auth profile sets",
            ),
            UNAVAILABLE,
        ])
    }
}

/// Starting a probe test.
pub(crate) struct ProbeTestProblems;

impl IntoResponses for ProbeTestProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            MALFORMED,
            UNAUTHENTICATED,
            FORBIDDEN,
            NOT_JSON,
            INVALID,
            (
                429,
                "The tenant already has 10 probe tests waiting for or running on an agent \
                 (`too_many_probe_tests`): retry when one finishes, within 30 seconds",
            ),
            UNAVAILABLE,
        ])
    }
}

/// Opening the event stream. Once it is open, failures arrive as events.
pub(crate) struct EventProblems;

impl IntoResponses for EventProblems {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        problems(&[
            (
                400,
                "A query parameter does not parse (`last_event_id` sent twice, for example)",
            ),
            UNAUTHENTICATED,
            FORBIDDEN,
            (
                429,
                "The user or the tenant already has as many streams open on this server as it \
                 may (`too_many_streams`), or resumes them faster than the server allows \
                 (`too_many_resumes`): close a stream, or retry later",
            ),
            (
                503,
                "The server is shutting down, already serves as many streams as it can, or \
                 has not heard the status changes for a while (`unavailable`): retry, another \
                 replica may answer",
            ),
        ])
    }
}

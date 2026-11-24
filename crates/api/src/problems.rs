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

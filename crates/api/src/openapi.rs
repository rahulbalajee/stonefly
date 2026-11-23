use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::me;
use crate::state::AppState;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Stonefly API",
        description = "Control-plane API for Stonefly, the live stream monitor.\n\nEvery error \
                       response, including 404 for an unknown path and 405 for a method a path \
                       does not support, is an RFC 9457 problem document (`Problem`) served as \
                       `application/problem+json`.",
        license(name = "Proprietary")
    ),
    tags((name = "identity", description = "Who is signed in and what they may do"))
)]
struct ApiDoc;

/// Every public route together with its OpenAPI description, so the two cannot drift.
pub(crate) fn api_router() -> (axum::Router<AppState>, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/api/v1", OpenApiRouter::new().routes(routes!(me::get_me)))
        .split_for_parts()
}

/// The OpenAPI document for the public API.
pub fn openapi() -> utoipa::openapi::OpenApi {
    api_router().1
}

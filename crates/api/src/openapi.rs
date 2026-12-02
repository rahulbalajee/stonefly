use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::error::{FieldError, Problem};
use crate::events::{
    ChannelChangeEvent, StatusChangeEvent, StreamClosedEvent, StreamHeartbeatEvent,
    StreamReadyEvent, StreamResyncEvent,
};
use crate::state::AppState;
use crate::{
    agents, alert_rules, auth_profiles, channels, endpoints, events, me, mutes,
    notification_channels, notification_routes, probe_profiles, probe_tests, schedules, status,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Stonefly API",
        description = "Control-plane API for Stonefly, the live stream monitor.\n\nEvery error \
                       response, including 404 for an unknown path and 405 for a method a path \
                       does not support, is an RFC 9457 problem document (`Problem`) served as \
                       `application/problem+json`. A 422 lists every rejected field in \
                       `errors`.\n\nLists are pages in creation order: pass `next_cursor` back \
                       as `cursor`. Updates and deletes carry the `version` you read; a stale \
                       one is 409 `version_conflict`.",
        license(name = "Proprietary")
    ),
    components(schemas(
        Problem,
        FieldError,
        StatusChangeEvent,
        ChannelChangeEvent,
        StreamReadyEvent,
        StreamResyncEvent,
        StreamHeartbeatEvent,
        StreamClosedEvent
    )),
    tags(
        (name = "identity", description = "Who is signed in and what they may do"),
        (name = "channels", description = "Logical streams, as operators name them"),
        (name = "endpoints", description = "The places a channel is watched from"),
        (name = "auth_profiles", description = "Credentials for protected streams; secrets are write-only"),
        (name = "probe_profiles", description = "How much of a stream is fetched"),
        (name = "status", description = "What the probes found: status, history and the request log"),
        (name = "events", description = "Status changes as they happen, as Server-Sent Events"),
        (name = "agents", description = "The probe agents"),
        (name = "probe_tests", description = "Test a stream before saving it"),
        (name = "alerting", description = "Alert rules, notification channels, routes and mutes: when an incident opens, who hears of it, and when it notifies nobody"),
        (name = "schedules", description = "When streams are expected live")
    )
)]
struct ApiDoc;

/// Every public route together with its OpenAPI description, so the two cannot drift.
pub(crate) fn api_router() -> (axum::Router<AppState>, utoipa::openapi::OpenApi) {
    let v1 = OpenApiRouter::new()
        .routes(routes!(me::get_me))
        .routes(routes!(channels::list_channels, channels::create_channel))
        .routes(routes!(
            channels::get_channel,
            channels::update_channel,
            channels::delete_channel
        ))
        .routes(routes!(
            endpoints::list_endpoints,
            endpoints::create_endpoint
        ))
        .routes(routes!(
            endpoints::get_endpoint,
            endpoints::update_endpoint,
            endpoints::delete_endpoint
        ))
        .routes(routes!(endpoints::full_url))
        .routes(routes!(
            auth_profiles::list_auth_profiles,
            auth_profiles::create_auth_profile
        ))
        .routes(routes!(
            auth_profiles::get_auth_profile,
            auth_profiles::update_auth_profile,
            auth_profiles::delete_auth_profile
        ))
        .routes(routes!(probe_profiles::list_probe_profiles))
        .routes(routes!(probe_profiles::get_probe_profile))
        .routes(routes!(status::overview))
        .routes(routes!(status::channel_status))
        .routes(routes!(status::endpoint_status))
        .routes(routes!(status::timeline))
        .routes(routes!(status::status_changes))
        .routes(routes!(status::polls))
        .routes(routes!(status::samples))
        .routes(routes!(events::stream_events))
        .routes(routes!(agents::list_agents))
        .routes(routes!(probe_tests::create_probe_test))
        .routes(routes!(probe_tests::get_probe_test))
        .routes(routes!(
            alert_rules::list_alert_rules,
            alert_rules::create_alert_rule
        ))
        .routes(routes!(
            alert_rules::get_alert_rule,
            alert_rules::update_alert_rule,
            alert_rules::delete_alert_rule
        ))
        .routes(routes!(
            notification_channels::list_notification_channels,
            notification_channels::create_notification_channel
        ))
        .routes(routes!(
            notification_channels::get_notification_channel,
            notification_channels::update_notification_channel,
            notification_channels::delete_notification_channel
        ))
        .routes(routes!(
            notification_routes::list_notification_routes,
            notification_routes::create_notification_route
        ))
        .routes(routes!(
            notification_routes::get_notification_route,
            notification_routes::update_notification_route,
            notification_routes::delete_notification_route
        ))
        .routes(routes!(mutes::list_mutes, mutes::create_mute))
        .routes(routes!(
            mutes::get_mute,
            mutes::update_mute,
            mutes::delete_mute
        ))
        .routes(routes!(
            schedules::list_schedules,
            schedules::create_schedule
        ))
        .routes(routes!(
            schedules::get_schedule,
            schedules::update_schedule,
            schedules::delete_schedule
        ));
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/api/v1", v1)
        .split_for_parts()
}

/// The OpenAPI document for the public API.
pub fn openapi() -> utoipa::openapi::OpenApi {
    api_router().1
}

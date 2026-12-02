//! `/api/v1/schedules`: when stream channels are expected live, as windows in a time zone (ADR
//! 0020). A channel follows at most one (`schedule_id`); one without is always expected live.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::civil::Time;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use stonefly_application::alerting::{CreateSchedule, UpdateSchedule};
use stonefly_application::ports::Page;
use stonefly_domain::alerting::{
    Schedule, ScheduleId, ScheduleName, ScheduleSpec, ScheduleZone, Weekdays, Window,
};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authenticated, Authorized, SchedulesWrite};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{PageParams, VersionParam, next_cursor};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// A day of the week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WeekdayDto {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl From<WeekdayDto> for jiff::civil::Weekday {
    fn from(day: WeekdayDto) -> Self {
        match day {
            WeekdayDto::Monday => Self::Monday,
            WeekdayDto::Tuesday => Self::Tuesday,
            WeekdayDto::Wednesday => Self::Wednesday,
            WeekdayDto::Thursday => Self::Thursday,
            WeekdayDto::Friday => Self::Friday,
            WeekdayDto::Saturday => Self::Saturday,
            WeekdayDto::Sunday => Self::Sunday,
        }
    }
}

impl From<jiff::civil::Weekday> for WeekdayDto {
    fn from(day: jiff::civil::Weekday) -> Self {
        match day {
            jiff::civil::Weekday::Monday => Self::Monday,
            jiff::civil::Weekday::Tuesday => Self::Tuesday,
            jiff::civil::Weekday::Wednesday => Self::Wednesday,
            jiff::civil::Weekday::Thursday => Self::Thursday,
            jiff::civil::Weekday::Friday => Self::Friday,
            jiff::civil::Weekday::Saturday => Self::Saturday,
            jiff::civil::Weekday::Sunday => Self::Sunday,
        }
    }
}

/// When a channel is expected live. `kind` picks one-off or weekly; each has its own fields.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = ScheduleWindow)]
pub(crate) enum WindowDto {
    /// From `start` to `end`, at most 31 days.
    Once {
        /// RFC 3339.
        #[schema(value_type = String, format = DateTime)]
        start: Timestamp,
        /// RFC 3339, after `start`.
        #[schema(value_type = String, format = DateTime)]
        end: Timestamp,
    },
    /// On each of `days`, from `start` local time in the schedule's time zone, for
    /// `duration` of local time: across a daylight saving change the window ends at its local
    /// end time, so it is an hour shorter or longer in real time.
    Weekly {
        /// At least one.
        #[schema(inline)]
        days: Vec<WeekdayDto>,
        /// Local time of day, 24-hour `HH:MM`, to the minute.
        #[schema(value_type = String, example = "20:00", pattern = "^([01][0-9]|2[0-3]):[0-5][0-9]$")]
        start: TimeOfDay,
        /// ISO 8601 duration, more than zero and at most 7 days (`PT2H`).
        #[schema(value_type = String, format = "duration", example = "PT2H")]
        duration: SignedDuration,
    },
}

impl WindowDto {
    /// Errors name the window by its place (`windows[0].end`), as the spec's own do.
    fn into_domain(self, index: usize) -> Result<Window, ValidationError> {
        let window = match self {
            Self::Once { start, end } => Window::once(start, end),
            Self::Weekly {
                days,
                start,
                duration,
            } => Window::weekly(
                Weekdays::new(days.into_iter().map(jiff::civil::Weekday::from)),
                start.0,
                duration,
            ),
        };
        window.map_err(|error| {
            ValidationError::new(format!("windows[{index}].{}", error.field), error.reason)
        })
    }
}

impl From<&Window> for WindowDto {
    fn from(window: &Window) -> Self {
        match window {
            Window::Once { start, end } => Self::Once {
                start: *start,
                end: *end,
            },
            Window::Weekly {
                days,
                start,
                duration,
            } => Self::Weekly {
                days: days.iter().map(WeekdayDto::from).collect(),
                start: TimeOfDay(*start),
                duration: *duration,
            },
        }
    }
}

/// A local time of day to the minute, `HH:MM` on the wire both ways: two digits each, 24-hour,
/// nothing else. Seconds are never sent or accepted, so what a client reads back is what it
/// wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimeOfDay(Time);

impl TimeOfDay {
    fn parse(text: &str) -> Option<Self> {
        let [h1, h2, b':', m1, m2] = *text.as_bytes() else {
            return None;
        };
        let pair = |tens: u8, ones: u8| -> Option<i8> {
            (tens.is_ascii_digit() && ones.is_ascii_digit())
                .then(|| (tens - b'0') * 10 + (ones - b'0'))
                .and_then(|value| i8::try_from(value).ok())
        };
        Time::new(pair(h1, h2)?, pair(m1, m2)?, 0, 0).ok().map(Self)
    }
}

impl Serialize for TimeOfDay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:02}:{:02}", self.0.hour(), self.0.minute()))
    }
}

impl<'de> Deserialize<'de> for TimeOfDay {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom("expected a time of day as HH:MM"))
    }
}

fn windows_from(v: &mut Validator, raw: Vec<WindowDto>) -> Option<Vec<Window>> {
    let mut windows = Vec::with_capacity(raw.len().min(ScheduleSpec::MAX_WINDOWS + 1));
    let mut refused = false;
    for (index, window) in raw.into_iter().enumerate() {
        match v.check(window.into_domain(index)) {
            Some(window) => windows.push(window),
            None => refused = true,
        }
    }
    (!refused).then_some(windows)
}

fn zone_from(raw: &str) -> Result<ScheduleZone, ValidationError> {
    ScheduleZone::parse(raw, jiff::tz::db())
}

/// A named schedule.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Schedule)]
pub(crate) struct ScheduleResponse {
    id: Uuid,
    name: String,
    /// IANA time zone name (`Europe/London`) the weekly windows follow.
    time_zone: String,
    windows: Vec<WindowDto>,
    /// How long after a window starts the stream may take to come up before it is judged.
    start_grace_seconds: i64,
    /// How long before a window ends the stream may stop without being judged.
    end_grace_seconds: i64,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<Schedule> for ScheduleResponse {
    fn from(schedule: Schedule) -> Self {
        let spec = schedule.spec();
        Self {
            id: schedule.id().as_uuid(),
            name: schedule.name().as_str().to_owned(),
            time_zone: spec.zone().name().to_owned(),
            windows: spec.windows().iter().map(WindowDto::from).collect(),
            start_grace_seconds: spec.start_grace().as_secs(),
            end_grace_seconds: spec.end_grace().as_secs(),
            version: schedule.version(),
            created_at: schedule.created_at(),
            updated_at: schedule.updated_at(),
        }
    }
}

/// One page of schedules, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SchedulePage {
    items: Vec<ScheduleResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<Schedule>> for SchedulePage {
    fn from(page: Page<Schedule>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page.items.into_iter().map(ScheduleResponse::from).collect(),
        }
    }
}

fn default_start_grace() -> i64 {
    ScheduleSpec::DEFAULT_START_GRACE.as_secs()
}

fn default_end_grace() -> i64 {
    ScheduleSpec::DEFAULT_END_GRACE.as_secs()
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateSchedule)]
pub(crate) struct CreateScheduleRequest {
    /// 1 to 100 characters, unique in the tenant ignoring case.
    name: String,
    /// IANA time zone name, for example `Europe/London`; never a fixed offset.
    time_zone: String,
    /// 1 to 64 windows. Windows that overlap or touch count as one.
    windows: Vec<WindowDto>,
    /// 0 to 3600. Default 60.
    #[serde(default = "default_start_grace")]
    start_grace_seconds: i64,
    /// 0 to 3600. Default 0. Both graces together must be shorter than every window.
    #[serde(default = "default_end_grace")]
    end_grace_seconds: i64,
}

impl CreateScheduleRequest {
    fn into_command(self) -> Result<CreateSchedule, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(ScheduleName::parse(&self.name));
        let zone = v.check(zone_from(&self.time_zone));
        let windows = windows_from(&mut v, self.windows);
        let spec = match (zone, windows) {
            (Some(zone), Some(windows)) => v.check_all(ScheduleSpec::new(
                zone,
                windows,
                SignedDuration::from_secs(self.start_grace_seconds),
                SignedDuration::from_secs(self.end_grace_seconds),
            )),
            (_, _) => None,
        };
        v.finish(|| {
            Some(CreateSchedule {
                name: name?,
                spec: spec?,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is. The schedule's zone, windows and
/// graces are checked together, those sent with those stored.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateSchedule)]
pub(crate) struct UpdateScheduleRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    time_zone: Option<String>,
    /// Replaces every window.
    windows: Option<Vec<WindowDto>>,
    start_grace_seconds: Option<i64>,
    end_grace_seconds: Option<i64>,
}

impl UpdateScheduleRequest {
    fn into_command(self) -> Result<UpdateSchedule, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(ScheduleName::parse(&raw)));
        let zone = self.time_zone.map(|raw| v.check(zone_from(&raw)));
        let windows = self.windows.map(|raw| windows_from(&mut v, raw));
        let version = self.version;
        let start_grace = self.start_grace_seconds.map(SignedDuration::from_secs);
        let end_grace = self.end_grace_seconds.map(SignedDuration::from_secs);
        v.finish(|| {
            Some(UpdateSchedule {
                version,
                name: match name {
                    Some(name) => Some(name?),
                    None => None,
                },
                zone: match zone {
                    Some(zone) => Some(zone?),
                    None => None,
                },
                windows: match windows {
                    Some(windows) => Some(windows?),
                    None => None,
                },
                start_grace,
                end_grace,
            })
        })
    }
}

/// List schedules, oldest first.
#[utoipa::path(
    get,
    path = "/schedules",
    tag = "schedules",
    operation_id = "listSchedules",
    params(PageParams),
    responses((status = 200, description = "One page of schedules", body = SchedulePage), ListProblems)
)]
pub(crate) async fn list_schedules(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<PageParams>,
) -> Result<Json<SchedulePage>, ApiError> {
    let page = state.schedules.list(&actor, params.page()?).await?;
    Ok(Json(page.into()))
}

/// Create a schedule.
#[utoipa::path(
    post,
    path = "/schedules",
    tag = "schedules",
    operation_id = "createSchedule",
    request_body = CreateScheduleRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = ScheduleResponse,
            headers(("Location" = String, description = "The schedule's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_schedule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<SchedulesWrite>,
    ApiJson(body): ApiJson<CreateScheduleRequest>,
) -> Result<Response, ApiError> {
    let schedule = state.schedules.create(&actor, body.into_command()?).await?;
    let location = format!("/api/v1/schedules/{}", schedule.id());
    Ok(created(&location, ScheduleResponse::from(schedule)))
}

/// One schedule.
#[utoipa::path(
    get,
    path = "/schedules/{id}",
    tag = "schedules",
    operation_id = "getSchedule",
    params(("id" = Uuid, Path, description = "Schedule id")),
    responses((status = 200, description = "The schedule", body = ScheduleResponse), GetProblems)
)]
pub(crate) async fn get_schedule(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    let schedule = state
        .schedules
        .get(&actor, ScheduleId::from_uuid(id))
        .await?;
    Ok(Json(schedule.into()))
}

/// Change a schedule. Send the version you read.
#[utoipa::path(
    patch,
    path = "/schedules/{id}",
    tag = "schedules",
    operation_id = "updateSchedule",
    params(("id" = Uuid, Path, description = "Schedule id")),
    request_body = UpdateScheduleRequest,
    responses((status = 200, description = "The schedule as stored", body = ScheduleResponse), UpdateProblems)
)]
pub(crate) async fn update_schedule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<SchedulesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateScheduleRequest>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    let schedule = state
        .schedules
        .update(&actor, ScheduleId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(schedule.into()))
}

/// Delete a schedule. Refused while a channel follows it.
#[utoipa::path(
    delete,
    path = "/schedules/{id}",
    tag = "schedules",
    operation_id = "deleteSchedule",
    params(("id" = Uuid, Path, description = "Schedule id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_schedule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<SchedulesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .schedules
        .delete(&actor, ScheduleId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

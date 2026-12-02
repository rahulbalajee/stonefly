//! `/api/v1/alert-rules`: which channels a rule judges, what it asks of them, and how long the
//! answer must hold before an incident opens or resolves (ADR 0018).

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::alerting::{CreateAlertRule, UpdateAlertRule};
use stonefly_application::ports::Page;
use stonefly_domain::alerting::{
    AlertRule, AlertRuleId, Condition, Hold, IncidentSeverity, RuleName,
};
use stonefly_domain::probe::Status;
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{AlertingWrite, Authenticated, Authorized};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{PageParams, VersionParam, next_cursor, selector_from, selector_to};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// How urgent an incident is: where it is routed and how PagerDuty ranks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SeverityDto {
    Critical,
    Warning,
}

impl From<SeverityDto> for IncidentSeverity {
    fn from(severity: SeverityDto) -> Self {
        match severity {
            SeverityDto::Critical => Self::Critical,
            SeverityDto::Warning => Self::Warning,
        }
    }
}

impl From<IncidentSeverity> for SeverityDto {
    fn from(severity: IncidentSeverity) -> Self {
        match severity {
            IncidentSeverity::Critical => Self::Critical,
            IncidentSeverity::Warning => Self::Warning,
        }
    }
}

/// A status a rule can ask for. `up` would page a healthy stream, and `unknown` is the
/// monitor's blindness, never the stream's fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConditionStatusDto {
    Degraded,
    Down,
}

impl From<ConditionStatusDto> for Status {
    fn from(status: ConditionStatusDto) -> Self {
        match status {
            ConditionStatusDto::Degraded => Self::Degraded,
            ConditionStatusDto::Down => Self::Down,
        }
    }
}

/// What a rule asks of a channel. `kind` picks the condition; each kind has its own fields.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = AlertCondition)]
pub(crate) enum ConditionDto {
    /// True while the channel is at one of `statuses`, false at any other status it can be
    /// seen at. While the channel is unknown the rule neither opens nor resolves.
    Status {
        /// At least one of `down` and `degraded`.
        #[schema(inline)]
        statuses: Vec<ConditionStatusDto>,
    },
}

impl ConditionDto {
    fn into_domain(self) -> Result<Condition, ValidationError> {
        match self {
            Self::Status { statuses } => Condition::status(statuses.into_iter().map(Status::from)),
        }
    }
}

impl From<&Condition> for ConditionDto {
    fn from(condition: &Condition) -> Self {
        match condition {
            Condition::Status(status) => Self::Status {
                // A stored condition holds only these two; anything else it could hold was
                // refused when it was written.
                statuses: status
                    .statuses()
                    .iter()
                    .filter_map(|status| match status {
                        Status::Degraded => Some(ConditionStatusDto::Degraded),
                        Status::Down => Some(ConditionStatusDto::Down),
                        Status::Up | Status::Unknown => None,
                    })
                    .collect(),
            },
        }
    }
}

/// An alert rule. It judges each channel its selector matches on its own: an incident is one
/// rule on one channel for one episode.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = AlertRule)]
pub(crate) struct AlertRuleResponse {
    id: Uuid,
    name: String,
    /// The channel labels the rule judges: every entry must match. `{}` judges every channel.
    selector: BTreeMap<String, String>,
    condition: ConditionDto,
    #[schema(inline)]
    severity: SeverityDto,
    /// How long the condition must hold, seen, before an incident opens.
    open_after_seconds: i64,
    /// How long it must stay false, seen, before the incident resolves.
    resolve_after_seconds: i64,
    /// A disabled rule judges nothing; its open incidents resolve.
    enabled: bool,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<AlertRule> for AlertRuleResponse {
    fn from(rule: AlertRule) -> Self {
        Self {
            id: rule.id().as_uuid(),
            name: rule.name().as_str().to_owned(),
            selector: selector_to(rule.selector()),
            condition: rule.condition().into(),
            severity: rule.severity().into(),
            open_after_seconds: rule.hold().open_after().as_secs(),
            resolve_after_seconds: rule.hold().resolve_after().as_secs(),
            enabled: rule.enabled(),
            version: rule.version(),
            created_at: rule.created_at(),
            updated_at: rule.updated_at(),
        }
    }
}

/// One page of alert rules, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AlertRulePage {
    items: Vec<AlertRuleResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<AlertRule>> for AlertRulePage {
    fn from(page: Page<AlertRule>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page
                .items
                .into_iter()
                .map(AlertRuleResponse::from)
                .collect(),
        }
    }
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateAlertRule)]
pub(crate) struct CreateAlertRuleRequest {
    /// 1 to 100 characters, unique in the tenant ignoring case.
    name: String,
    /// Label keys to values a channel must all have. Default `{}`: every channel.
    #[serde(default)]
    selector: BTreeMap<String, String>,
    condition: ConditionDto,
    #[schema(inline)]
    severity: SeverityDto,
    /// 0 to 86400.
    open_after_seconds: i64,
    /// 0 to 86400.
    resolve_after_seconds: i64,
    /// Default true.
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

impl CreateAlertRuleRequest {
    fn into_command(self) -> Result<CreateAlertRule, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(RuleName::parse(&self.name));
        let selector = v.check(selector_from(self.selector));
        let condition = v.check(self.condition.into_domain());
        let hold = v.check_all(Hold::from_seconds(
            self.open_after_seconds,
            self.resolve_after_seconds,
        ));
        let severity = self.severity.into();
        let enabled = self.enabled;
        v.finish(|| {
            Some(CreateAlertRule {
                name: name?,
                selector: selector?,
                condition: condition?,
                severity,
                hold: hold?,
                enabled,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateAlertRule)]
pub(crate) struct UpdateAlertRuleRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    /// Replaces the whole selector.
    selector: Option<BTreeMap<String, String>>,
    condition: Option<ConditionDto>,
    #[schema(inline)]
    severity: Option<SeverityDto>,
    open_after_seconds: Option<i64>,
    resolve_after_seconds: Option<i64>,
    enabled: Option<bool>,
}

impl UpdateAlertRuleRequest {
    fn into_command(self) -> Result<UpdateAlertRule, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(RuleName::parse(&raw)));
        let selector = self.selector.map(|raw| v.check(selector_from(raw)));
        let condition = self.condition.map(|raw| v.check(raw.into_domain()));
        let (version, severity, enabled) = (self.version, self.severity, self.enabled);
        let (open_after_seconds, resolve_after_seconds) =
            (self.open_after_seconds, self.resolve_after_seconds);
        v.finish(|| {
            Some(UpdateAlertRule {
                version,
                name: match name {
                    Some(name) => Some(name?),
                    None => None,
                },
                selector: match selector {
                    Some(selector) => Some(selector?),
                    None => None,
                },
                condition: match condition {
                    Some(condition) => Some(condition?),
                    None => None,
                },
                severity: severity.map(IncidentSeverity::from),
                open_after_seconds,
                resolve_after_seconds,
                enabled,
            })
        })
    }
}

/// List alert rules, oldest first.
#[utoipa::path(
    get,
    path = "/alert-rules",
    tag = "alerting",
    operation_id = "listAlertRules",
    params(PageParams),
    responses((status = 200, description = "One page of alert rules", body = AlertRulePage), ListProblems)
)]
pub(crate) async fn list_alert_rules(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<PageParams>,
) -> Result<Json<AlertRulePage>, ApiError> {
    let page = state.alert_rules.list(&actor, params.page()?).await?;
    Ok(Json(page.into()))
}

/// Create an alert rule.
#[utoipa::path(
    post,
    path = "/alert-rules",
    tag = "alerting",
    operation_id = "createAlertRule",
    request_body = CreateAlertRuleRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = AlertRuleResponse,
            headers(("Location" = String, description = "The alert rule's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_alert_rule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiJson(body): ApiJson<CreateAlertRuleRequest>,
) -> Result<Response, ApiError> {
    let rule = state
        .alert_rules
        .create(&actor, body.into_command()?)
        .await?;
    let location = format!("/api/v1/alert-rules/{}", rule.id());
    Ok(created(&location, AlertRuleResponse::from(rule)))
}

/// One alert rule.
#[utoipa::path(
    get,
    path = "/alert-rules/{id}",
    tag = "alerting",
    operation_id = "getAlertRule",
    params(("id" = Uuid, Path, description = "Alert rule id")),
    responses((status = 200, description = "The alert rule", body = AlertRuleResponse), GetProblems)
)]
pub(crate) async fn get_alert_rule(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AlertRuleResponse>, ApiError> {
    let rule = state
        .alert_rules
        .get(&actor, AlertRuleId::from_uuid(id))
        .await?;
    Ok(Json(rule.into()))
}

/// Change an alert rule. Send the version you read.
#[utoipa::path(
    patch,
    path = "/alert-rules/{id}",
    tag = "alerting",
    operation_id = "updateAlertRule",
    params(("id" = Uuid, Path, description = "Alert rule id")),
    request_body = UpdateAlertRuleRequest,
    responses((status = 200, description = "The alert rule as stored", body = AlertRuleResponse), UpdateProblems)
)]
pub(crate) async fn update_alert_rule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateAlertRuleRequest>,
) -> Result<Json<AlertRuleResponse>, ApiError> {
    let rule = state
        .alert_rules
        .update(&actor, AlertRuleId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(rule.into()))
}

/// Delete an alert rule. Its open incidents resolve.
#[utoipa::path(
    delete,
    path = "/alert-rules/{id}",
    tag = "alerting",
    operation_id = "deleteAlertRule",
    params(("id" = Uuid, Path, description = "Alert rule id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_alert_rule(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .alert_rules
        .delete(&actor, AlertRuleId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

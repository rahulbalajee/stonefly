//! Alerting configuration use cases (PR 2.2; ADR 0018, ADR 0020): alert rules, notification
//! channels and routes, mutes and schedules.
//!
//! As the monitoring services: every one checks the actor's permission first, works inside the
//! actor's tenant only, and writes each change with its audit entry through one repository
//! call, so the adapter commits both together. Updates and deletes carry the version the
//! caller read; a stale one is an [`AppError::VersionConflict`], never a silent overwrite.
//! Rules, mutes and notification configuration need `alerting:read` and `alerting:write`;
//! schedules, which say when streams are live rather than who hears of them,
//! `schedules:read` and `schedules:write`. Notification channel secrets are sealed as auth
//! profile credentials are (ADR 0014, purpose `notification_channel`) and opened only by
//! [`NotificationSecrets`], which no handler holds.

mod channel_codec;
mod channels;
mod details;
mod mutes;
mod notification_secrets;
mod routes;
mod rules;
mod schedules;

pub use channels::{
    ChannelSettings, CreateNotificationChannel, NotificationChannelService,
    SavedNotificationChannel, UpdateNotificationChannel, not_a_setting_of, required_by,
};
pub use mutes::{CreateMute, MuteService, UpdateMute};
pub use notification_secrets::NotificationSecrets;
pub use routes::{CreateRoute, RouteService, UpdateRoute};
pub use rules::{AlertRuleService, CreateAlertRule, UpdateAlertRule};
pub use schedules::{CreateSchedule, ScheduleService, UpdateSchedule};

use stonefly_domain::ValidationError;

use crate::AppError;
use crate::ports::{AlertingReference, AlertingWriteOutcome};

/// `Ok` when the write happened, otherwise the error the refusal means for the caller.
/// `entity` reads as a noun ("alert rule"); `name` is the row's name, for the rows that have
/// one.
fn written(
    entity: &'static str,
    name: Option<&str>,
    outcome: AlertingWriteOutcome,
) -> Result<(), AppError> {
    Err(match outcome {
        AlertingWriteOutcome::Written => return Ok(()),
        AlertingWriteOutcome::NotFound => AppError::NotFound { entity },
        AlertingWriteOutcome::VersionConflict { current } => {
            AppError::VersionConflict { entity, current }
        }
        AlertingWriteOutcome::NameTaken => AppError::Conflict(match name {
            Some(name) => format!("a {entity} named {name:?} already exists"),
            None => format!("another {entity} has this name"),
        }),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel) => {
            ValidationError::new("channel_ids", "no such notification channel").into()
        }
        AlertingWriteOutcome::MissingReference(
            AlertingReference::Route
            | AlertingReference::Channel
            | AlertingReference::Incident
            | AlertingReference::Delivery,
        ) => AppError::Conflict(format!(
            "the {entity} names something that no longer exists; reload and retry"
        )),
        AlertingWriteOutcome::InUse { by, count } => {
            let (what, hint) = match by {
                AlertingReference::Channel => (
                    "stream channel",
                    "set their schedule_id to another schedule or to null first",
                ),
                AlertingReference::Route => (
                    "notification route",
                    "take it out of their channel_ids first",
                ),
                AlertingReference::Incident => {
                    ("open incident", "it can be deleted once they resolve")
                }
                AlertingReference::Delivery => (
                    "undelivered notification",
                    "it can be deleted once they are sent",
                ),
                AlertingReference::NotificationChannel => {
                    ("notification channel", "change them first")
                }
            };
            AppError::Conflict(format!(
                "the {entity} is in use by {count} {what}{}; {hint}",
                if count == 1 { "" } else { "s" }
            ))
        }
        AlertingWriteOutcome::Outdated => AppError::Conflict(format!(
            "the {entity} can no longer be changed this way; reload it"
        )),
    })
}

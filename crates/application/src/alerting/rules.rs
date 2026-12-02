use std::sync::Arc;

use stonefly_domain::alerting::{
    AlertRule, AlertRuleChanges, AlertRuleId, Condition, Hold, IncidentSeverity, NewAlertRule,
    RuleName,
};
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::LabelSelector;

use super::{details, written};
use crate::AppError;
use crate::ports::{AlertRuleRepository, Clock, IdGenerator, Page, PageRequest};

const ENTITY: &str = "alert rule";

/// A new alert rule.
#[derive(Debug, Clone)]
pub struct CreateAlertRule {
    pub name: RuleName,
    pub selector: LabelSelector,
    pub condition: Condition,
    pub severity: IncidentSeverity,
    pub hold: Hold,
    pub enabled: bool,
}

/// The fields to change; `None` leaves a field as it is. The two holds are checked together
/// with what is stored, so either may be sent alone.
#[derive(Debug, Clone)]
pub struct UpdateAlertRule {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<RuleName>,
    pub selector: Option<LabelSelector>,
    pub condition: Option<Condition>,
    pub severity: Option<IncidentSeverity>,
    pub open_after_seconds: Option<i64>,
    pub resolve_after_seconds: Option<i64>,
    pub enabled: Option<bool>,
}

/// Alert rules. A change never touches incidents itself: the alerts loop reconciles them
/// (ADR 0018), resolving those of a rule that no longer judges their channel.
pub struct AlertRuleService {
    rules: Arc<dyn AlertRuleRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for AlertRuleService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertRuleService").finish_non_exhaustive()
    }
}

impl AlertRuleService {
    pub fn new(
        rules: Arc<dyn AlertRuleRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self { rules, clock, ids }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        page: PageRequest,
    ) -> Result<Page<AlertRule>, AppError> {
        actor.require(Permission::AlertingRead)?;
        Ok(self.rules.list(actor.tenant(), page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: AlertRuleId) -> Result<AlertRule, AppError> {
        actor.require(Permission::AlertingRead)?;
        self.find(actor, id).await
    }

    pub async fn create(&self, actor: &Actor, cmd: CreateAlertRule) -> Result<AlertRule, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let now = self.clock.now();
        let rule = AlertRule::new(NewAlertRule {
            id: AlertRuleId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            name: cmd.name,
            selector: cmd.selector,
            condition: cmd.condition,
            severity: cmd.severity,
            hold: cmd.hold,
            enabled: cmd.enabled,
            now,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "alert_rule.created",
            "alert_rule",
            rule.id().as_uuid(),
            details::alert_rule(&rule),
        );
        let outcome = self.rules.insert(&rule, &audit).await?;
        written(ENTITY, Some(rule.name().as_str()), outcome)?;
        Ok(rule)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: AlertRuleId,
        cmd: UpdateAlertRule,
    ) -> Result<AlertRule, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let hold = match (cmd.open_after_seconds, cmd.resolve_after_seconds) {
            (None, None) => None,
            (open, resolve) => {
                let stored = current.hold();
                Some(Hold::from_seconds(
                    open.unwrap_or(stored.open_after().as_secs()),
                    resolve.unwrap_or(stored.resolve_after().as_secs()),
                )?)
            }
        };
        let now = self.clock.now();
        let changes = AlertRuleChanges {
            name: cmd.name,
            selector: cmd.selector,
            condition: cmd.condition,
            severity: cmd.severity,
            hold,
            enabled: cmd.enabled,
        };
        let Some(next) = current.apply(changes, now) else {
            return Ok(current);
        };
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "alert_rule.updated",
            "alert_rule",
            id.as_uuid(),
            details::change(details::alert_rule(&current), details::alert_rule(&next)),
        );
        let outcome = self.rules.update(&next, cmd.version, &audit).await?;
        written(ENTITY, Some(next.name().as_str()), outcome)?;
        Ok(next)
    }

    pub async fn delete(
        &self,
        actor: &Actor,
        id: AlertRuleId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "alert_rule.deleted",
            "alert_rule",
            id.as_uuid(),
            details::alert_rule(&current),
        );
        let outcome = self
            .rules
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, Some(current.name().as_str()), outcome)
    }

    async fn find(&self, actor: &Actor, id: AlertRuleId) -> Result<AlertRule, AppError> {
        self.rules
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}

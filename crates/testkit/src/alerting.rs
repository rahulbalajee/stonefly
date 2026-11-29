//! In-memory alerting stores, a scripted notifier and fixed expectations (PR 2.1), behaving as
//! the adapters of PRs 2.2 to 2.5 must: tenant scoping, case-insensitive unique names among live
//! rows, ids never reused, references checked on every write, soft deletes, versions and audit
//! entries written with the change; one decision per alert state version, refused whole when
//! its ids disagree on the tenant or name what the tenant does not have; and the outbox's claim
//! of only the oldest undelivered notification of each incident and channel pair, with leases
//! that fence a deliverer whose lease another took over, a resolve that supersedes a PagerDuty
//! trigger that never arrived, and "Retry now" refusing a notification whose moment passed.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertDecision, AlertRuleRepository, AlertStore, AlertingReference, AlertingWriteOutcome,
    AttemptOutcome, ClaimedNotification, DecideOutcome, DeliveryAnchor, DeliveryError, DeliveryRow,
    ExpectationSource, IncidentEvent, IncidentFilter, IncidentStore, MuteRepository, Notification,
    NotificationChannelRepository, Notifier, OpenedChannel, Outbox, OutboxEntry, Page, PageRequest,
    RecordOutcome, RepoError, RouteRepository, ScheduleRepository, SealedSecret, StoredAlertState,
    StoredSecret,
};
use stonefly_domain::alerting::{
    AlertRule, AlertRuleId, DeliveryState, Expectation, ExpectationKind, Incident,
    IncidentEventKind, IncidentId, Mute, MuteId, NotificationAction, NotificationChannel,
    NotificationChannelId, NotificationChannelKind, Recipients, Route, RouteId, Schedule,
    ScheduleId,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::ChannelId;
use uuid::Uuid;

use crate::{lock, unavailable};

/// What the configuration tables have in common.
trait ConfigRow: Clone {
    fn uuid(&self) -> Uuid;
    fn tenant(&self) -> TenantId;
    fn row_version(&self) -> i64;
    /// `None` for rows without a unique name (mutes).
    fn unique_name(&self) -> Option<String>;
}

impl ConfigRow for AlertRule {
    fn uuid(&self) -> Uuid {
        self.id().as_uuid()
    }
    fn tenant(&self) -> TenantId {
        self.tenant_id()
    }
    fn row_version(&self) -> i64 {
        self.version()
    }
    fn unique_name(&self) -> Option<String> {
        Some(self.name().as_str().to_owned())
    }
}

impl ConfigRow for NotificationChannel {
    fn uuid(&self) -> Uuid {
        self.id().as_uuid()
    }
    fn tenant(&self) -> TenantId {
        self.tenant_id()
    }
    fn row_version(&self) -> i64 {
        self.version()
    }
    fn unique_name(&self) -> Option<String> {
        Some(self.name().as_str().to_owned())
    }
}

impl ConfigRow for Route {
    fn uuid(&self) -> Uuid {
        self.id().as_uuid()
    }
    fn tenant(&self) -> TenantId {
        self.tenant_id()
    }
    fn row_version(&self) -> i64 {
        self.version()
    }
    fn unique_name(&self) -> Option<String> {
        Some(self.name().as_str().to_owned())
    }
}

impl ConfigRow for Mute {
    fn uuid(&self) -> Uuid {
        self.id().as_uuid()
    }
    fn tenant(&self) -> TenantId {
        self.tenant_id()
    }
    fn row_version(&self) -> i64 {
        self.version()
    }
    fn unique_name(&self) -> Option<String> {
        None
    }
}

impl ConfigRow for Schedule {
    fn uuid(&self) -> Uuid {
        self.id().as_uuid()
    }
    fn tenant(&self) -> TenantId {
        self.tenant_id()
    }
    fn row_version(&self) -> i64 {
        self.version()
    }
    fn unique_name(&self) -> Option<String> {
        Some(self.name().as_str().to_owned())
    }
}

#[derive(Debug, Clone)]
struct Row<T> {
    value: T,
    deleted: bool,
}

#[derive(Debug)]
struct Table<T>(BTreeMap<Uuid, Row<T>>);

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<T: ConfigRow> Table<T> {
    fn live(&self, tenant: TenantId) -> impl Iterator<Item = &T> {
        self.0
            .values()
            .filter(move |row| !row.deleted && row.value.tenant() == tenant)
            .map(|row| &row.value)
    }

    fn get(&self, tenant: TenantId, id: Uuid) -> Option<T> {
        self.live(tenant).find(|value| value.uuid() == id).cloned()
    }

    fn page(&self, tenant: TenantId, request: PageRequest) -> Page<T> {
        let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
        let mut items: Vec<T> = self
            .live(tenant)
            .filter(|value| request.after.is_none_or(|after| value.uuid() > after))
            .take(limit.saturating_add(1))
            .cloned()
            .collect();
        let more = items.len() > limit;
        items.truncate(limit);
        Page {
            next_after: if more {
                items.last().map(ConfigRow::uuid)
            } else {
                None
            },
            items,
        }
    }

    /// Stands in for the unique index on `lower(name)` among live rows.
    fn name_taken(&self, value: &T) -> bool {
        let Some(name) = value.unique_name() else {
            return false;
        };
        self.live(value.tenant()).any(|other| {
            other.uuid() != value.uuid()
                && other
                    .unique_name()
                    .is_some_and(|other| other.to_lowercase() == name.to_lowercase())
        })
    }

    /// Stands in for the primary key: an id already used, by any tenant and even by a deleted
    /// row, is refused rather than overwriting that row.
    fn insert(&mut self, value: &T) -> Result<AlertingWriteOutcome, RepoError> {
        if self.0.contains_key(&value.uuid()) {
            return Err(RepoError::Conflict("a row with this id exists".to_owned()));
        }
        if self.name_taken(value) {
            return Ok(AlertingWriteOutcome::NameTaken);
        }
        self.0.insert(
            value.uuid(),
            Row {
                value: value.clone(),
                deleted: false,
            },
        );
        Ok(AlertingWriteOutcome::Written)
    }

    /// The outcome of guarding a write of the live row `id` at `expected`, `None` to go ahead.
    fn guard(&self, tenant: TenantId, id: Uuid, expected: i64) -> Option<AlertingWriteOutcome> {
        match self.get(tenant, id) {
            None => Some(AlertingWriteOutcome::NotFound),
            Some(stored) if stored.row_version() != expected => {
                Some(AlertingWriteOutcome::VersionConflict {
                    current: stored.row_version(),
                })
            }
            Some(_) => None,
        }
    }

    fn update(&mut self, value: &T, expected: i64) -> AlertingWriteOutcome {
        if let Some(refused) = self.guard(value.tenant(), value.uuid(), expected) {
            return refused;
        }
        if self.name_taken(value) {
            return AlertingWriteOutcome::NameTaken;
        }
        self.0.insert(
            value.uuid(),
            Row {
                value: value.clone(),
                deleted: false,
            },
        );
        AlertingWriteOutcome::Written
    }

    fn delete(&mut self, tenant: TenantId, id: Uuid, expected: i64) -> AlertingWriteOutcome {
        if let Some(refused) = self.guard(tenant, id, expected) {
            return refused;
        }
        if let Some(row) = self.0.get_mut(&id) {
            row.deleted = true;
        }
        AlertingWriteOutcome::Written
    }
}

/// One outbox row.
#[derive(Debug, Clone)]
struct OutboxRow {
    entry: OutboxEntry,
    state: DeliveryState,
    attempts: u32,
    /// Whether any attempt may have reached the receiver, one whose lease ran out included: a
    /// supersedable trigger has none.
    may_have_arrived: bool,
    lease: Option<(Uuid, Timestamp)>,
    next_attempt_at: Option<Timestamp>,
    delivered_at: Option<Timestamp>,
    last_error: Option<String>,
}

impl OutboxRow {
    /// The pair whose notifications go out in order: the incident's (or, for a test, the
    /// notification's own) and the channel.
    fn pair(&self) -> (Uuid, Uuid) {
        (
            self.entry
                .incident
                .map_or(self.entry.notification.id, |incident| incident.as_uuid()),
            self.entry.channel.as_uuid(),
        )
    }

    fn undelivered(&self) -> bool {
        matches!(
            self.state,
            DeliveryState::Pending | DeliveryState::Delivering | DeliveryState::Retrying
        )
    }

    fn claimable(&self, now: Timestamp) -> bool {
        let lease_free = self.lease.is_none_or(|(_, until)| until <= now);
        let due = self.next_attempt_at.is_none_or(|at| at <= now);
        lease_free && due
    }

    /// Whether the receiver has it, or may have it while an attempt holds its lease.
    fn reached_or_reaching(&self) -> bool {
        matches!(
            self.state,
            DeliveryState::Delivered | DeliveryState::Delivering
        )
    }
}

#[derive(Debug, Default)]
struct State {
    rules: Table<AlertRule>,
    channels: Table<NotificationChannel>,
    secrets: BTreeMap<Uuid, StoredSecret>,
    routes: Table<Route>,
    mutes: Table<Mute>,
    schedules: Table<Schedule>,
    /// Live stream channels following each schedule, as a test declares them.
    followers: BTreeMap<Uuid, i64>,
    audit: Vec<AuditEntry>,
    states: BTreeMap<(Uuid, Uuid, Uuid), StoredAlertState>,
    incidents: BTreeMap<Uuid, Incident>,
    recipients: BTreeMap<Uuid, Recipients>,
    events: Vec<IncidentEvent>,
    outbox: Vec<OutboxRow>,
    anchors: BTreeMap<(Uuid, Uuid), DeliveryAnchor>,
    leases: u128,
}

impl State {
    fn audited(
        &mut self,
        outcome: AlertingWriteOutcome,
        audit: &AuditEntry,
    ) -> AlertingWriteOutcome {
        if outcome == AlertingWriteOutcome::Written {
            self.audit.push(audit.clone());
        }
        outcome
    }

    fn routes_naming(&self, tenant: TenantId, channel: NotificationChannelId) -> i64 {
        let count = self
            .routes
            .live(tenant)
            .filter(|route| route.target().channels().any(|named| named == channel))
            .count();
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    /// The tenant's open incidents whose recipients name `channel`.
    fn open_incidents_naming(&self, tenant: TenantId, channel: NotificationChannelId) -> i64 {
        let count = self
            .incidents
            .values()
            .filter(|incident| incident.tenant_id == tenant && incident.resolved_at.is_none())
            .filter(|incident| {
                self.recipients
                    .get(&incident.id.as_uuid())
                    .is_some_and(|recipients| {
                        recipients
                            .as_slice()
                            .iter()
                            .any(|recipient| recipient.channel == channel)
                    })
            })
            .count();
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    /// The tenant's incident notifications to `channel` still to be sent: a channel test has
    /// nothing to close, so it does not count.
    fn deliveries_to(&self, tenant: TenantId, channel: NotificationChannelId) -> i64 {
        let count = self
            .outbox
            .iter()
            .filter(|row| {
                row.entry.channel == channel
                    && row.entry.notification.tenant_id == tenant
                    && row.entry.incident.is_some()
                    && row.undelivered()
            })
            .count();
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    fn route_references_missing(&self, route: &Route) -> bool {
        route.target().channels().any(|channel| {
            self.channels
                .get(route.tenant_id(), channel.as_uuid())
                .is_none()
        })
    }

    fn apply_event(&mut self, event: &IncidentEvent) {
        if let Some(incident) = self.incidents.get_mut(&event.incident_id.as_uuid()) {
            match event.kind {
                IncidentEventKind::Resolved => {
                    incident.resolved_at = Some(event.at);
                    incident.resolution = event.resolution;
                }
                IncidentEventKind::Muted => incident.muted = true,
                IncidentEventKind::Unmuted => incident.muted = false,
                IncidentEventKind::Opened
                | IncidentEventKind::StatusChanged
                | IncidentEventKind::Blind => {}
            }
        }
        self.events.push(event.clone());
    }

    /// Why `decision` cannot be written as it stands, if it cannot: ids that disagree on the
    /// tenant, an incident the tenant does not have (unless the decision opens it), a
    /// notification channel that is not a live one of the tenant, or an incident opening
    /// under an id already used.
    fn inconsistency(&self, decision: &AlertDecision) -> Option<&'static str> {
        let tenant = decision.state.tenant_id;
        let opened = decision.opened.as_ref().map(|opened| &opened.incident);
        if let Some(incident) = opened {
            if incident.tenant_id != tenant {
                return Some("the incident opens in another tenant");
            }
            if self.incidents.contains_key(&incident.id.as_uuid()) {
                return Some("an incident with this id exists");
            }
        }
        let known = |id: IncidentId| {
            opened.is_some_and(|incident| incident.id == id)
                || self
                    .incidents
                    .get(&id.as_uuid())
                    .is_some_and(|incident| incident.tenant_id == tenant)
        };
        if decision
            .events
            .iter()
            .any(|event| !known(event.incident_id))
        {
            return Some("an event names an incident the tenant does not have");
        }
        if decision
            .recipients
            .as_ref()
            .is_some_and(|(incident, _)| !known(*incident))
        {
            return Some("recipients of an incident the tenant does not have");
        }
        for entry in &decision.outbox {
            let notification = &entry.notification;
            let snapshot_elsewhere = notification
                .incident
                .as_ref()
                .is_some_and(|snapshot| snapshot.incident.tenant_id != tenant);
            if notification.tenant_id != tenant || snapshot_elsewhere {
                return Some("a notification belongs to another tenant");
            }
            if entry.incident.is_some_and(|incident| !known(incident)) {
                return Some("a notification names an incident the tenant does not have");
            }
            if self.channels.get(tenant, entry.channel.as_uuid()).is_none() {
                return Some("a notification goes to a channel the tenant does not have");
            }
        }
        None
    }

    /// Whether "Retry now" must refuse the outbox row at `index`: a failed trigger or update
    /// whose incident resolved, or that a later row of its pair has reached or is reaching.
    fn outdated(&self, index: usize) -> bool {
        let row = &self.outbox[index];
        let trigger_or_update = matches!(
            row.entry.notification.action,
            NotificationAction::Trigger | NotificationAction::Update
        );
        if row.state != DeliveryState::Failed || !trigger_or_update {
            return false;
        }
        let resolved = row.entry.incident.is_some_and(|incident| {
            self.incidents
                .get(&incident.as_uuid())
                .is_some_and(|incident| incident.resolved_at.is_some())
        });
        let pair = row.pair();
        let overtaken = self.outbox[index + 1..]
            .iter()
            .any(|later| later.pair() == pair && later.reached_or_reaching());
        resolved || overtaken
    }

    /// `Outbox::claim`'s rule for the pair whose oldest undelivered row is at `head`: a trigger
    /// no attempt may have delivered, to a kind that supersedes unsent triggers, with the
    /// incident's resolve written behind it, ends superseded with everything unsent behind it.
    /// True when it did.
    fn supersede(&mut self, head: usize) -> bool {
        let row = &self.outbox[head];
        let unsent_trigger = row.entry.notification.action == NotificationAction::Trigger
            && matches!(row.state, DeliveryState::Pending | DeliveryState::Retrying)
            && !row.may_have_arrived;
        let kind_supersedes = self
            .channels
            .get(
                row.entry.notification.tenant_id,
                row.entry.channel.as_uuid(),
            )
            .is_some_and(|channel| channel.kind().supersedes_unsent_trigger());
        let pair = row.pair();
        let unsent = |other: &OutboxRow| {
            other.pair() == pair
                && matches!(
                    other.state,
                    DeliveryState::Pending | DeliveryState::Retrying
                )
        };
        let resolve_behind = self.outbox[head + 1..].iter().any(|later| {
            unsent(later) && later.entry.notification.action == NotificationAction::Resolve
        });
        if !(unsent_trigger && kind_supersedes && resolve_behind) {
            return false;
        }
        for later in &mut self.outbox[head..] {
            if unsent(later) {
                later.state = DeliveryState::Superseded;
                later.next_attempt_at = None;
            }
        }
        true
    }
}

/// See the module documentation. `set_available(false)` makes every call fail as an outage
/// would.
#[derive(Debug)]
pub struct InMemoryAlertingStore {
    state: Mutex<State>,
    available: AtomicBool,
}

impl Default for InMemoryAlertingStore {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            available: AtomicBool::new(true),
        }
    }
}

impl InMemoryAlertingStore {
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    pub fn audit_entries(&self) -> Vec<AuditEntry> {
        lock(&self.state).audit.clone()
    }

    /// Declares how many live stream channels follow `schedule`, which this store cannot see.
    pub fn set_followers(&self, schedule: ScheduleId, channels: i64) {
        lock(&self.state)
            .followers
            .insert(schedule.as_uuid(), channels);
    }

    /// Stores an incident directly, as an earlier decision would have.
    pub fn seed_incident(&self, incident: Incident) {
        lock(&self.state)
            .incidents
            .insert(incident.id.as_uuid(), incident);
    }

    fn check(&self) -> Result<(), RepoError> {
        if self.available.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

#[async_trait]
impl AlertRuleRepository for InMemoryAlertingStore {
    async fn get(&self, tenant: TenantId, id: AlertRuleId) -> Result<Option<AlertRule>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).rules.get(tenant, id.as_uuid()))
    }

    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<AlertRule>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).rules.page(tenant, page))
    }

    async fn enabled(&self, tenant: TenantId) -> Result<Vec<AlertRule>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .rules
            .live(tenant)
            .filter(|rule| rule.enabled())
            .cloned()
            .collect())
    }

    async fn insert(
        &self,
        rule: &AlertRule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.rules.insert(rule)?;
        Ok(state.audited(outcome, audit))
    }

    async fn update(
        &self,
        rule: &AlertRule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.rules.update(rule, expected_version);
        Ok(state.audited(outcome, audit))
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: AlertRuleId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.rules.delete(tenant, id.as_uuid(), expected_version);
        Ok(state.audited(outcome, audit))
    }
}

#[async_trait]
impl NotificationChannelRepository for InMemoryAlertingStore {
    async fn get(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<NotificationChannel>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).channels.get(tenant, id.as_uuid()))
    }

    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<NotificationChannel>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).channels.page(tenant, page))
    }

    async fn insert(
        &self,
        channel: &NotificationChannel,
        secret: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.channels.insert(channel)?;
        if outcome == AlertingWriteOutcome::Written {
            state.secrets.insert(
                channel.id().as_uuid(),
                StoredSecret {
                    sealed: secret.clone(),
                    generation: channel.secret_generation(),
                },
            );
        }
        Ok(state.audited(outcome, audit))
    }

    async fn update(
        &self,
        channel: &NotificationChannel,
        secret: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.channels.update(channel, expected_version);
        if let (AlertingWriteOutcome::Written, Some(secret)) = (outcome, secret) {
            state.secrets.insert(
                channel.id().as_uuid(),
                StoredSecret {
                    sealed: secret.clone(),
                    generation: channel.secret_generation(),
                },
            );
        }
        Ok(state.audited(outcome, audit))
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        if let Some(refused) = state.channels.guard(tenant, id.as_uuid(), expected_version) {
            return Ok(refused);
        }
        for (by, count) in [
            (AlertingReference::Route, state.routes_naming(tenant, id)),
            (
                AlertingReference::Incident,
                state.open_incidents_naming(tenant, id),
            ),
            (AlertingReference::Delivery, state.deliveries_to(tenant, id)),
        ] {
            if count > 0 {
                return Ok(AlertingWriteOutcome::InUse { by, count });
            }
        }
        let outcome = state
            .channels
            .delete(tenant, id.as_uuid(), expected_version);
        state.secrets.remove(&id.as_uuid());
        Ok(state.audited(outcome, audit))
    }

    async fn sealed_secret(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<StoredSecret>, RepoError> {
        self.check()?;
        let state = lock(&self.state);
        Ok(state
            .channels
            .get(tenant, id.as_uuid())
            .and_then(|_| state.secrets.get(&id.as_uuid()).cloned()))
    }
}

#[async_trait]
impl RouteRepository for InMemoryAlertingStore {
    async fn get(&self, tenant: TenantId, id: RouteId) -> Result<Option<Route>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).routes.get(tenant, id.as_uuid()))
    }

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Route>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).routes.page(tenant, page))
    }

    async fn all(&self, tenant: TenantId) -> Result<Vec<Route>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).routes.live(tenant).cloned().collect())
    }

    async fn insert(
        &self,
        route: &Route,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        if state.route_references_missing(route) {
            return Ok(AlertingWriteOutcome::MissingReference(
                AlertingReference::NotificationChannel,
            ));
        }
        let outcome = state.routes.insert(route)?;
        Ok(state.audited(outcome, audit))
    }

    async fn update(
        &self,
        route: &Route,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        if let Some(refused) =
            state
                .routes
                .guard(route.tenant_id(), route.id().as_uuid(), expected_version)
        {
            return Ok(refused);
        }
        if state.route_references_missing(route) {
            return Ok(AlertingWriteOutcome::MissingReference(
                AlertingReference::NotificationChannel,
            ));
        }
        let outcome = state.routes.update(route, expected_version);
        Ok(state.audited(outcome, audit))
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: RouteId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.routes.delete(tenant, id.as_uuid(), expected_version);
        Ok(state.audited(outcome, audit))
    }
}

#[async_trait]
impl MuteRepository for InMemoryAlertingStore {
    async fn get(&self, tenant: TenantId, id: MuteId) -> Result<Option<Mute>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).mutes.get(tenant, id.as_uuid()))
    }

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Mute>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).mutes.page(tenant, page))
    }

    async fn current(&self, tenant: TenantId, at: Timestamp) -> Result<Vec<Mute>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .mutes
            .live(tenant)
            .filter(|mute| mute.span().ends_at() > at)
            .cloned()
            .collect())
    }

    async fn insert(
        &self,
        mute: &Mute,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.mutes.insert(mute)?;
        Ok(state.audited(outcome, audit))
    }

    async fn update(
        &self,
        mute: &Mute,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.mutes.update(mute, expected_version);
        Ok(state.audited(outcome, audit))
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: MuteId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.mutes.delete(tenant, id.as_uuid(), expected_version);
        Ok(state.audited(outcome, audit))
    }
}

#[async_trait]
impl ScheduleRepository for InMemoryAlertingStore {
    async fn get(&self, tenant: TenantId, id: ScheduleId) -> Result<Option<Schedule>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).schedules.get(tenant, id.as_uuid()))
    }

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Schedule>, RepoError> {
        self.check()?;
        Ok(lock(&self.state).schedules.page(tenant, page))
    }

    async fn insert(
        &self,
        schedule: &Schedule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.schedules.insert(schedule)?;
        Ok(state.audited(outcome, audit))
    }

    async fn update(
        &self,
        schedule: &Schedule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let outcome = state.schedules.update(schedule, expected_version);
        Ok(state.audited(outcome, audit))
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: ScheduleId,
        expected_version: i64,
        _at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        if let Some(refused) = state
            .schedules
            .guard(tenant, id.as_uuid(), expected_version)
        {
            return Ok(refused);
        }
        let count = state.followers.get(&id.as_uuid()).copied().unwrap_or(0);
        if count > 0 {
            return Ok(AlertingWriteOutcome::InUse {
                by: AlertingReference::Channel,
                count,
            });
        }
        let outcome = state
            .schedules
            .delete(tenant, id.as_uuid(), expected_version);
        Ok(state.audited(outcome, audit))
    }
}

#[async_trait]
impl AlertStore for InMemoryAlertingStore {
    async fn state(
        &self,
        tenant: TenantId,
        rule: AlertRuleId,
        channel: ChannelId,
    ) -> Result<Option<StoredAlertState>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .states
            .get(&(tenant.as_uuid(), rule.as_uuid(), channel.as_uuid()))
            .copied())
    }

    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<StoredAlertState>, RepoError> {
        self.check()?;
        let mut due: Vec<StoredAlertState> = lock(&self.state)
            .states
            .values()
            .filter(|state| state.due_at.is_some_and(|at| at <= now))
            .copied()
            .collect();
        due.sort_by_key(|state| state.due_at);
        due.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(due)
    }

    async fn decide(&self, decision: &AlertDecision) -> Result<DecideOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let stored = decision.state;
        let key = (
            stored.tenant_id.as_uuid(),
            stored.rule_id.as_uuid(),
            stored.channel_id.as_uuid(),
        );
        let current = state.states.get(&key).map_or(0, |state| state.version);
        if current != decision.expected_version {
            return Ok(DecideOutcome::VersionConflict { current });
        }
        if let Some(why) = state.inconsistency(decision) {
            return Err(RepoError::Conflict(why.to_owned()));
        }
        // The store owns the version: a caller that forgot to move it must not let the next
        // decider through on the same one.
        let stored = StoredAlertState {
            version: current + 1,
            ..stored
        };
        if let Some(opened) = &decision.opened {
            let incident = &opened.incident;
            // Stands in for the partial unique index: one open incident per rule and channel.
            let open_already = state.incidents.values().any(|other| {
                other.rule_id == incident.rule_id
                    && other.channel_id == incident.channel_id
                    && other.resolved_at.is_none()
            });
            if open_already {
                return Err(RepoError::Conflict(
                    "an incident is already open for this rule and channel".to_owned(),
                ));
            }
            state
                .incidents
                .insert(incident.id.as_uuid(), incident.clone());
            state
                .recipients
                .insert(incident.id.as_uuid(), opened.recipients.clone());
        }
        state.states.insert(key, stored);
        for event in &decision.events {
            state.apply_event(event);
        }
        if let Some((incident, recipients)) = &decision.recipients {
            state
                .recipients
                .insert(incident.as_uuid(), recipients.clone());
        }
        for entry in &decision.outbox {
            state.outbox.push(OutboxRow {
                entry: entry.clone(),
                state: entry.state,
                attempts: 0,
                may_have_arrived: false,
                lease: None,
                next_attempt_at: None,
                delivered_at: None,
                last_error: None,
            });
        }
        Ok(DecideOutcome::Written)
    }
}

#[async_trait]
impl IncidentStore for InMemoryAlertingStore {
    async fn list(
        &self,
        tenant: TenantId,
        filter: IncidentFilter,
        page: PageRequest,
    ) -> Result<Page<Incident>, RepoError> {
        self.check()?;
        let limit = usize::try_from(page.limit).unwrap_or(usize::MAX);
        let state = lock(&self.state);
        let mut items: Vec<Incident> = state
            .incidents
            .values()
            .rev()
            .filter(|incident| incident.tenant_id == tenant)
            .filter(|incident| {
                filter
                    .status
                    .is_none_or(|status| incident.status() == status)
            })
            .filter(|incident| {
                filter
                    .severity
                    .is_none_or(|severity| incident.severity == severity)
            })
            .filter(|incident| {
                filter
                    .channel
                    .is_none_or(|channel| incident.channel_id == channel)
            })
            .filter(|incident| page.after.is_none_or(|after| incident.id.as_uuid() < after))
            .take(limit.saturating_add(1))
            .cloned()
            .collect();
        let more = items.len() > limit;
        items.truncate(limit);
        Ok(Page {
            next_after: if more {
                items.last().map(|incident| incident.id.as_uuid())
            } else {
                None
            },
            items,
        })
    }

    async fn get(&self, tenant: TenantId, id: IncidentId) -> Result<Option<Incident>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .incidents
            .get(&id.as_uuid())
            .filter(|incident| incident.tenant_id == tenant)
            .cloned())
    }

    async fn events(
        &self,
        tenant: TenantId,
        id: IncidentId,
    ) -> Result<Vec<IncidentEvent>, RepoError> {
        self.check()?;
        let state = lock(&self.state);
        if state
            .incidents
            .get(&id.as_uuid())
            .is_none_or(|incident| incident.tenant_id != tenant)
        {
            return Ok(Vec::new());
        }
        Ok(state
            .events
            .iter()
            .filter(|event| event.incident_id == id)
            .cloned()
            .collect())
    }

    async fn deliveries(
        &self,
        tenant: TenantId,
        id: IncidentId,
    ) -> Result<Vec<DeliveryRow>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .outbox
            .iter()
            .filter(|row| {
                row.entry.incident == Some(id) && row.entry.notification.tenant_id == tenant
            })
            .map(|row| DeliveryRow {
                id: row.entry.notification.id,
                channel: row.entry.channel,
                action: row.entry.notification.action,
                state: row.state,
                attempts: row.attempts,
                last_error: row.last_error.clone(),
                next_attempt_at: row.next_attempt_at,
                delivered_at: row.delivered_at,
            })
            .collect())
    }
}

#[async_trait]
impl Outbox for InMemoryAlertingStore {
    async fn claim(
        &self,
        now: Timestamp,
        lease: SignedDuration,
        limit: u32,
    ) -> Result<Vec<ClaimedNotification>, RepoError> {
        self.check()?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut state = lock(&self.state);
        let until = now.saturating_add(lease).unwrap_or(Timestamp::MAX);
        // The oldest undelivered row of each pair, in the order they were written.
        let mut heads: Vec<usize> = Vec::new();
        let mut seen: Vec<(Uuid, Uuid)> = Vec::new();
        for (index, row) in state.outbox.iter().enumerate() {
            if row.undelivered() && !seen.contains(&row.pair()) {
                seen.push(row.pair());
                heads.push(index);
            }
        }
        let mut claimed = Vec::new();
        for index in heads {
            if claimed.len() == limit {
                break;
            }
            if state.supersede(index) || !state.outbox[index].claimable(now) {
                continue;
            }
            state.leases += 1;
            let token = Uuid::from_u128(state.leases);
            let pair = state.outbox[index].pair();
            let anchor = state.anchors.get(&pair).cloned();
            let row = &mut state.outbox[index];
            // A row still delivering lost its deliverer, which may have sent it before dying.
            if row.state == DeliveryState::Delivering {
                row.may_have_arrived = true;
            }
            row.lease = Some((token, until));
            row.state = DeliveryState::Delivering;
            claimed.push(ClaimedNotification {
                lease: token,
                lease_until: until,
                channel: row.entry.channel,
                attempts: row.attempts,
                notification: row.entry.notification.clone(),
                anchor,
            });
        }
        Ok(claimed)
    }

    async fn record(
        &self,
        lease: Uuid,
        outcome: &AttemptOutcome,
    ) -> Result<RecordOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let Some(index) = state
            .outbox
            .iter()
            .position(|row| row.lease.is_some_and(|(token, _)| token == lease))
        else {
            return Ok(RecordOutcome::LeaseLost);
        };
        let pair = state.outbox[index].pair();
        let row = &mut state.outbox[index];
        row.lease = None;
        row.attempts = row.attempts.saturating_add(1);
        let mut anchor = None;
        match outcome {
            AttemptOutcome::Delivered { at, anchor: kept } => {
                row.state = DeliveryState::Delivered;
                row.delivered_at = Some(*at);
                row.next_attempt_at = None;
                anchor.clone_from(kept);
            }
            AttemptOutcome::Retrying {
                next_attempt_at,
                error,
                may_have_arrived,
                ..
            } => {
                row.state = DeliveryState::Retrying;
                row.next_attempt_at = Some(*next_attempt_at);
                row.last_error = Some(error.clone());
                row.may_have_arrived |= *may_have_arrived;
            }
            AttemptOutcome::Failed {
                error,
                may_have_arrived,
                ..
            } => {
                row.state = DeliveryState::Failed;
                row.next_attempt_at = None;
                row.last_error = Some(error.clone());
                row.may_have_arrived |= *may_have_arrived;
            }
        }
        if let Some(anchor) = anchor {
            state.anchors.insert(pair, anchor);
        }
        Ok(RecordOutcome::Recorded)
    }

    async fn retry_now(
        &self,
        tenant: TenantId,
        incident: IncidentId,
        delivery: Uuid,
        now: Timestamp,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let Some(index) = state.outbox.iter().position(|row| {
            row.entry.notification.id == delivery
                && row.entry.incident == Some(incident)
                && row.entry.notification.tenant_id == tenant
                && matches!(row.state, DeliveryState::Failed | DeliveryState::Retrying)
        }) else {
            return Ok(AlertingWriteOutcome::NotFound);
        };
        if state.outdated(index) {
            return Ok(AlertingWriteOutcome::Outdated);
        }
        let row = &mut state.outbox[index];
        row.state = DeliveryState::Retrying;
        row.next_attempt_at = Some(now);
        Ok(AlertingWriteOutcome::Written)
    }
}

/// A notifier that answers as scripted, in order, and delivers once the script runs out.
#[derive(Debug)]
pub struct FakeNotifier {
    kind: NotificationChannelKind,
    answers: Mutex<VecDeque<Result<Option<DeliveryAnchor>, DeliveryError>>>,
    attempts: Mutex<Vec<(NotificationChannelId, Uuid)>>,
}

impl FakeNotifier {
    pub fn new(kind: NotificationChannelKind) -> Self {
        Self {
            kind,
            answers: Mutex::default(),
            attempts: Mutex::default(),
        }
    }

    /// Queues the answer of a later delivery.
    pub fn answer(&self, answer: Result<Option<DeliveryAnchor>, DeliveryError>) {
        lock(&self.answers).push_back(answer);
    }

    /// Every delivery attempted, as (notification channel, notification), in order.
    pub fn attempts(&self) -> Vec<(NotificationChannelId, Uuid)> {
        lock(&self.attempts).clone()
    }
}

#[async_trait]
impl Notifier for FakeNotifier {
    fn kind(&self) -> NotificationChannelKind {
        self.kind
    }

    async fn deliver(
        &self,
        channel: &OpenedChannel,
        notification: &Notification,
        _anchor: Option<&DeliveryAnchor>,
    ) -> Result<Option<DeliveryAnchor>, DeliveryError> {
        lock(&self.attempts).push((channel.id, notification.id));
        lock(&self.answers).pop_front().unwrap_or(Ok(None))
    }
}

/// An expectation source that governs the channels given an expectation, and says the same
/// thing at every instant.
#[derive(Debug, Default)]
pub struct FixedExpectations(Mutex<BTreeMap<Uuid, Expectation>>);

impl FixedExpectations {
    pub fn set(&self, channel: ChannelId, expectation: Expectation) {
        lock(&self.0).insert(channel.as_uuid(), expectation);
    }
}

#[async_trait]
impl ExpectationSource for FixedExpectations {
    fn kind(&self) -> ExpectationKind {
        ExpectationKind::Schedule
    }

    async fn expectations(
        &self,
        _tenant: TenantId,
        channels: &[ChannelId],
        _at: Timestamp,
    ) -> Result<Vec<(ChannelId, Expectation)>, RepoError> {
        let known = lock(&self.0);
        Ok(channels
            .iter()
            .filter_map(|channel| known.get(&channel.as_uuid()).map(|e| (*channel, *e)))
            .collect())
    }
}

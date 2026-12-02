//! Ports for alerting (PR 2.1; ADR 0018, ADR 0020): the configuration stores, the stores the
//! alerts loop, the incident reads and delivery need, the [`Notifier`] adapters deliver
//! through, the [`NotifierRegistry`] that picks one per kind, and the [`ExpectationSource`]
//! that says when a channel is expected live.
//!
//! Shapes only. The PostgreSQL adapters come in PR 2.2 (configuration) and PR 2.3 (alert
//! states, incidents, the outbox), the notifiers in PR 2.4 and delivery in PR 2.5. Nothing here
//! assumes which process runs which part (D6): whoever decides writes the outbox through
//! [`AlertStore::decide`], and whichever process delivers claims it through [`Outbox`] with a
//! [`NotifierRegistry`] of its own.
//!
//! Re-exported from [`crate::ports`]. Every read and write takes the tenant and filters on it.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::Value;
use stonefly_domain::alerting::{
    AlertRule, AlertRuleId, AlertState, DeliveryState, EVIDENCE_MAX_BYTES, Expectation,
    ExpectationKind, Incident, IncidentEventKind, IncidentId, IncidentSeverity, IncidentStatus,
    Mute, MuteId, NotificationAction, NotificationChannel, NotificationChannelConfig,
    NotificationChannelId, NotificationChannelKind, Recipients, Resolution, Route, RouteId,
    Schedule, ScheduleId,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::ChannelId;
use stonefly_domain::probe::Status;
use uuid::Uuid;

use super::{Page, PageRequest, RepoError, SealedSecret, StoredSecret};
use crate::audit::AuditEntry;

// --- configuration ----------------------------------------------------------------------------

/// A row an alerting write names, or that names the row a delete would take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertingReference {
    /// A notification channel a route sends to.
    NotificationChannel,
    /// A route that sends to the notification channel being deleted.
    Route,
    /// A stream channel that follows the schedule being deleted.
    Channel,
    /// An open incident whose recipients name the notification channel being deleted.
    Incident,
    /// A notification of an incident not yet delivered, failed or superseded, to the
    /// notification channel being deleted.
    Delivery,
}

/// What a guarded alerting configuration write did. As [`super::WriteOutcome`]: refusals the
/// caller expects are values, and nothing is written unless the outcome is `Written`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertingWriteOutcome {
    Written,
    /// No live row with this id in the tenant.
    NotFound,
    /// The row changed since the caller read it.
    VersionConflict {
        current: i64,
    },
    /// Another live row of the tenant already has this name, as the store's `lower()` folds it.
    NameTaken,
    /// The row names one that does not exist, belongs to another tenant, or was deleted.
    MissingReference(AlertingReference),
    /// The row is still named by `count` live rows of `by` and cannot be deleted: a
    /// notification channel by routes, open incidents or undelivered notifications, a schedule
    /// by stream channels.
    InUse {
        by: AlertingReference,
        count: i64,
    },
    /// A notification whose moment has passed, which "Retry now" refuses: see
    /// [`Outbox::retry_now`].
    Outdated,
}

/// Alert rules. Every write stores its audit entry in the same transaction; deletes are soft.
/// A write never touches incidents: the alerts loop reconciles them, resolving those of a rule
/// that no longer judges their channel as `rule_changed` (ADR 0018).
#[async_trait]
pub trait AlertRuleRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: AlertRuleId) -> Result<Option<AlertRule>, RepoError>;

    async fn list(&self, tenant: TenantId, page: PageRequest)
    -> Result<Page<AlertRule>, RepoError>;

    /// Every live, enabled rule of the tenant, which the evaluation hook and the alerts loop
    /// judge each channel by.
    async fn enabled(&self, tenant: TenantId) -> Result<Vec<AlertRule>, RepoError>;

    async fn insert(
        &self,
        rule: &AlertRule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    /// Stores `rule`, whose version the caller already advanced, if the stored version is
    /// still `expected_version`.
    async fn update(
        &self,
        rule: &AlertRule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn delete(
        &self,
        tenant: TenantId,
        id: AlertRuleId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;
}

/// Notification channels and their sealed secrets, kept as auth profiles keep credentials
/// (ADR 0014, purpose `notification_channel`). Reads return the channel without its secret;
/// only [`NotificationChannelRepository::sealed_secret`] hands out the ciphertext.
#[async_trait]
pub trait NotificationChannelRepository: Send + Sync {
    async fn get(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<NotificationChannel>, RepoError>;

    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<NotificationChannel>, RepoError>;

    /// Stores the channel with its secret, sealed for the channel's secret generation.
    async fn insert(
        &self,
        channel: &NotificationChannel,
        secret: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    /// `secret: None` keeps the stored ciphertext and its generation; `Some` replaces both, the
    /// generation being the channel's [`NotificationChannel::secret_generation`].
    async fn update(
        &self,
        channel: &NotificationChannel,
        secret: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    /// Refused with `InUse` while anything could still send to the channel, checked in this
    /// order: a live route sends to it (`by: Route`); an open incident's recipients name it
    /// (`Incident`), so its resolve, or the trigger a mute's end releases, can still go
    /// out; or a notification of an incident to it is pending, being delivered or retrying
    /// (`Delivery`), such as the resolve of an incident that has just closed. Without this the
    /// channel's secret would be gone and a PagerDuty incident it opened could never be
    /// resolved. A channel test waiting to be sent does not hold the delete: it has nothing to
    /// close, and fails once the secret is gone. The check and the delete hold the channel's
    /// row, and [`AlertStore::decide`] holds the channels its rows name, so no notification is
    /// written to a channel being deleted. A deleted channel's ciphertext is erased.
    async fn delete(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn sealed_secret(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<StoredSecret>, RepoError>;
}

/// Notification routes. A write naming notification channels holds them for the length of its
/// transaction, so a concurrent delete cannot leave a route sending to a deleted channel
/// (`MissingReference(NotificationChannel)`).
#[async_trait]
pub trait RouteRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: RouteId) -> Result<Option<Route>, RepoError>;

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Route>, RepoError>;

    /// Every live route of the tenant: an opening incident goes to the union of the channels
    /// of all that match it.
    async fn all(&self, tenant: TenantId) -> Result<Vec<Route>, RepoError>;

    async fn insert(
        &self,
        route: &Route,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn update(
        &self,
        route: &Route,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn delete(
        &self,
        tenant: TenantId,
        id: RouteId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;
}

/// Mutes. Mutes have no names, so `NameTaken` never comes back.
#[async_trait]
pub trait MuteRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: MuteId) -> Result<Option<Mute>, RepoError>;

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Mute>, RepoError>;

    /// The live mutes that have not ended by `at`: those in force, and those still to start,
    /// whose start is the alerts loop's next boundary for the channels they cover.
    async fn current(&self, tenant: TenantId, at: Timestamp) -> Result<Vec<Mute>, RepoError>;

    async fn insert(
        &self,
        mute: &Mute,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn update(
        &self,
        mute: &Mute,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn delete(
        &self,
        tenant: TenantId,
        id: MuteId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;
}

/// Schedules (ADR 0020).
#[async_trait]
pub trait ScheduleRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: ScheduleId) -> Result<Option<Schedule>, RepoError>;

    async fn list(&self, tenant: TenantId, page: PageRequest) -> Result<Page<Schedule>, RepoError>;

    async fn insert(
        &self,
        schedule: &Schedule,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    async fn update(
        &self,
        schedule: &Schedule,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;

    /// Refused with `InUse { by: Channel, .. }` while a live stream channel follows it.
    async fn delete(
        &self,
        tenant: TenantId,
        id: ScheduleId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError>;
}

// --- expected state ---------------------------------------------------------------------------

/// Says when channels are expected live (ADR 0020). Phase 2 has one, `schedule`, over the
/// stored schedules; Brightcove job state (Phase 8) is another. A channel follows at most one
/// source; one with none is always expected live.
#[async_trait]
pub trait ExpectationSource: Send + Sync {
    fn kind(&self) -> ExpectationKind;

    /// The expectation at `at` of each of these channels that this source governs. A channel
    /// it does not govern is left out: as far as it goes, the channel is always expected live.
    async fn expectations(
        &self,
        tenant: TenantId,
        channels: &[ChannelId],
        at: Timestamp,
    ) -> Result<Vec<(ChannelId, Expectation)>, RepoError>;
}

// --- alert states, incidents and the outbox -----------------------------------------------------

/// What an incident's events and its notifications carry about the channel, gathered from
/// what is already stored and already scrubbed at ingestion (ADR 0018). JSON, at most
/// [`EVIDENCE_MAX_BYTES`] serialized.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence(Value);

/// Evidence over its cap. The gatherer trims what it takes (fewer changes, fewer records)
/// rather than cut JSON apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("evidence of {bytes} bytes is over the cap")]
pub struct EvidenceTooLarge {
    pub bytes: usize,
}

impl Evidence {
    pub fn new(value: Value) -> Result<Self, EvidenceTooLarge> {
        let bytes = serde_json::to_vec(&value).map_or(usize::MAX, |bytes| bytes.len());
        if bytes > EVIDENCE_MAX_BYTES {
            Err(EvidenceTooLarge { bytes })
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

/// One rule's state on one channel, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredAlertState {
    pub tenant_id: TenantId,
    pub rule_id: AlertRuleId,
    pub channel_id: ChannelId,
    pub state: AlertState,
    /// When the alerts loop must look again with no status change: the earliest of the end
    /// of the rule's hold, the channel's next schedule boundary and its next mute change.
    pub due_at: Option<Timestamp>,
    /// Owned by the store: every write moves it by one (the adapter sets `version = version +
    /// 1` under its version guard), whatever a decision's state says. 0 for a state never
    /// stored.
    pub version: i64,
}

/// An incident that opens, with what it opened on and where its notifications go.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedIncident {
    pub incident: Incident,
    pub evidence: Evidence,
    pub recipients: Recipients,
}

/// One event on an incident's timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct IncidentEvent {
    /// A UUIDv7, also the event id of the live `incident` event (PR 2.3).
    pub id: Uuid,
    pub incident_id: IncidentId,
    pub kind: IncidentEventKind,
    pub at: Timestamp,
    /// With `resolved`, and only then.
    pub resolution: Option<Resolution>,
    /// With `opened` and `status_changed`.
    pub evidence: Option<Evidence>,
}

/// What an incident's notification carries about it, fixed when the notification is decided
/// so a retry sends the same content. Rendered per kind only at delivery.
#[derive(Debug, Clone, PartialEq)]
pub struct IncidentSnapshot {
    pub incident: Incident,
    /// The stream channel's name (PagerDuty's `source`).
    pub channel_name: String,
    pub rule_name: String,
    /// The channel's status when decided.
    pub status: Status,
    /// The worst endpoint's name (PagerDuty's `component`), when there is one.
    pub endpoint_name: Option<String>,
    /// The failing check's kind (PagerDuty's `class`), when there is one.
    pub failing_check: Option<String>,
    /// The subset of the evidence sent out, well under any receiver's size limit.
    pub evidence: Evidence,
}

/// One notification, as the outbox keeps it and a [`Notifier`] renders it.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// The outbox row's id: a webhook's `Stonefly-Event-Id` and `Idempotency-Key`.
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub action: NotificationAction,
    /// The incident as it stood when decided; `None` for a channel test.
    pub incident: Option<IncidentSnapshot>,
    pub decided_at: Timestamp,
}

/// A notification to write to the outbox, to one notification channel.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxEntry {
    /// The incident it belongs to, which orders it after the incident's earlier notifications
    /// to the same channel; `None` for a channel test.
    pub incident: Option<IncidentId>,
    pub channel: NotificationChannelId,
    /// `Pending` to send, or `Suppressed` (a mute held it back, shown as "not sent: muted").
    pub state: DeliveryState,
    pub notification: Notification,
}

/// Everything one decision of the alerts loop (or of the evaluation hook) writes, all or
/// nothing: the state, an incident that opens, timeline events, changed recipients (a mute
/// ending queues held-back triggers) and the outbox rows. A rollback leaves no row; a commit
/// leaves exactly these.
#[derive(Debug, Clone, PartialEq)]
pub struct AlertDecision {
    /// The state to store. Its `version` is ignored: the store writes `expected_version + 1`.
    pub state: StoredAlertState,
    /// The version the decision read: refused if the stored state moved since, so two engines
    /// deciding the same state write one decision.
    pub expected_version: i64,
    pub opened: Option<OpenedIncident>,
    pub events: Vec<IncidentEvent>,
    pub recipients: Option<(IncidentId, Recipients)>,
    pub outbox: Vec<OutboxEntry>,
}

/// What [`AlertStore::decide`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecideOutcome {
    Written,
    /// Another decision was written first; read the state again.
    VersionConflict {
        current: i64,
    },
}

/// The alert states the alerts loop drives with time, and the decisions it writes.
#[async_trait]
pub trait AlertStore: Send + Sync {
    /// The state of a rule on a channel; `None` when never stored (idle).
    async fn state(
        &self,
        tenant: TenantId,
        rule: AlertRuleId,
        channel: ChannelId,
    ) -> Result<Option<StoredAlertState>, RepoError>;

    /// States whose due time is at or before `now`, earliest first, at most `limit`, of every
    /// tenant: the alerts loop's work.
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<StoredAlertState>, RepoError>;

    /// Writes `decision` all or nothing if the stored version is still `expected_version`,
    /// storing the state at `expected_version + 1`.
    ///
    /// Refused with [`RepoError::Conflict`], writing nothing, when the decision's tenant ids
    /// disagree (the state's, the opened incident's, each notification's and its snapshot's);
    /// when an event, the recipients or a notification names an incident the tenant does not
    /// have and the decision does not open; when a notification goes to a notification channel
    /// that is not a live channel of the tenant (the adapter holds the channel rows it names
    /// until it commits, so a concurrent delete waits and then sees them); or when an incident
    /// opens under an id already used, or while one is open for its rule and channel. The
    /// deliverer opens a secret by the notification's tenant and channel, so a decision that
    /// mixed tenants would send one tenant's incident to another's receiver.
    async fn decide(&self, decision: &AlertDecision) -> Result<DecideOutcome, RepoError>;
}

/// Which incidents a list returns. Every part given must match.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncidentFilter {
    pub status: Option<IncidentStatus>,
    pub severity: Option<IncidentSeverity>,
    pub channel: Option<ChannelId>,
}

/// One notification of an incident to one channel, with its delivery so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRow {
    pub id: Uuid,
    pub channel: NotificationChannelId,
    pub action: NotificationAction,
    pub state: DeliveryState,
    pub attempts: u32,
    /// The newest failure, scrubbed of secrets by the adapter that met it.
    pub last_error: Option<String>,
    pub next_attempt_at: Option<Timestamp>,
    pub delivered_at: Option<Timestamp>,
}

/// Reads of incidents, for the API and the console.
#[async_trait]
pub trait IncidentStore: Send + Sync {
    /// Newest first: `page.after` continues with the incidents older than that one.
    async fn list(
        &self,
        tenant: TenantId,
        filter: IncidentFilter,
        page: PageRequest,
    ) -> Result<Page<Incident>, RepoError>;

    async fn get(&self, tenant: TenantId, id: IncidentId) -> Result<Option<Incident>, RepoError>;

    /// The incident's timeline, oldest first.
    async fn events(
        &self,
        tenant: TenantId,
        id: IncidentId,
    ) -> Result<Vec<IncidentEvent>, RepoError>;

    /// The incident's notifications, oldest first.
    async fn deliveries(
        &self,
        tenant: TenantId,
        id: IncidentId,
    ) -> Result<Vec<DeliveryRow>, RepoError>;
}

/// What a channel's adapter keeps between an incident's notifications to it: Slack's message
/// timestamp, which the thread replies and the resolve's `chat.update` address. Not secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeliveryAnchor(pub String);

/// A claimed notification: the caller holds its lease until `lease_until`, then anyone may
/// claim it again, so delivery is at least once.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedNotification {
    pub lease: Uuid,
    pub lease_until: Timestamp,
    pub channel: NotificationChannelId,
    /// Attempts before this one.
    pub attempts: u32,
    pub notification: Notification,
    /// What an earlier delivery to the same channel for the same incident left.
    pub anchor: Option<DeliveryAnchor>,
}

/// How an attempt ended, to record. `may_have_arrived` describes this attempt only; the store
/// keeps what every attempt said (see [`Outbox::record`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    Delivered {
        at: Timestamp,
        anchor: Option<DeliveryAnchor>,
    },
    /// `may_have_arrived` as [`DeliveryError::Retryable`] says it.
    Retrying {
        at: Timestamp,
        next_attempt_at: Timestamp,
        error: String,
        may_have_arrived: bool,
    },
    /// After a permanent refusal, `may_have_arrived` is false; after a day of retrying, it is
    /// what the last attempt's [`DeliveryError::Retryable`] said.
    Failed {
        at: Timestamp,
        error: String,
        may_have_arrived: bool,
    },
}

/// What recording an attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    Recorded,
    /// The lease ran out and another claim took the row: this attempt's outcome is not stored
    /// (its delivery may still have happened, which the idempotency keys absorb).
    LeaseLost,
}

/// The transactional outbox, as delivery sees it.
#[async_trait]
pub trait Outbox: Send + Sync {
    /// Claims up to `limit` notifications due at `now`, only the oldest undelivered one of each
    /// incident and channel pair, so a resolve never overtakes its trigger. Each is leased for
    /// `lease`.
    ///
    /// A row still delivering whose lease ran out is claimed again, and the attempt it was
    /// left in counts as one that may have arrived: its deliverer may have sent it and died
    /// before recording, so whatever the next attempts say, the row is never superseded.
    ///
    /// A pair's oldest undelivered row that is a trigger no attempt may have delivered (pending,
    /// or retrying with every attempt's `may_have_arrived` false), to a channel whose kind
    /// [supersedes an unsent trigger](NotificationChannelKind::supersedes_unsent_trigger)
    /// (PagerDuty), with the incident's resolve already written behind it, is not handed out:
    /// it, the resolve and anything between end `superseded`, in the same transaction, and
    /// nothing of the pair is sent. Paging on-call after the stream has recovered is a false
    /// page, and PagerDuty has nothing to close. A trigger that may have arrived (being
    /// delivered, left by a deliverer whose lease ran out, or after a timeout) is sent and its
    /// resolve follows. Slack and webhook channels get both, late but informative.
    async fn claim(
        &self,
        now: Timestamp,
        lease: SignedDuration,
        limit: u32,
    ) -> Result<Vec<ClaimedNotification>, RepoError>;

    /// Records how the attempt holding `lease` ended. The store keeps, per notification,
    /// whether any attempt may have arrived: the OR of every recorded `may_have_arrived` and of
    /// every abandoned lease (see [`Self::claim`]). A later attempt the receiver refused never
    /// clears it, because the receiver may still hold what an earlier one sent.
    async fn record(
        &self,
        lease: Uuid,
        outcome: &AttemptOutcome,
    ) -> Result<RecordOutcome, RepoError>;

    /// "Retry now": a failed or retrying notification becomes due at `now`. `NotFound` when the
    /// incident has no such delivery or it is not failed or retrying.
    ///
    /// A failed trigger or update is refused with `Outdated`, and left failed, once its
    /// incident has resolved or once a later notification of the same incident to the same
    /// channel was delivered or is being delivered. Sent then, a trigger would open a PagerDuty
    /// incident that no resolve follows, and an update would land after newer news. A failed
    /// resolve can always go again: closing what is not open is harmless.
    async fn retry_now(
        &self,
        tenant: TenantId,
        incident: IncidentId,
        delivery: Uuid,
        now: Timestamp,
    ) -> Result<AlertingWriteOutcome, RepoError>;
}

// --- delivery ---------------------------------------------------------------------------------

/// How a webhook's signing secret is written: this prefix and [`SIGNING_SECRET_HEX_DIGITS`]
/// lowercase hexadecimal characters, 256 random bits. The prefix is there for secret scanners,
/// as the agent token's `sfa_` is (ADR 0013): a leaked signing secret matches
/// `sfws_[0-9a-f]{64}`.
pub const SIGNING_SECRET_PREFIX: &str = "sfws_";

/// Hexadecimal characters after [`SIGNING_SECRET_PREFIX`]: 32 bytes.
pub const SIGNING_SECRET_HEX_DIGITS: usize = 64;

/// Makes the signing secrets of webhook channels: an adapter, because it needs the operating
/// system's random number generator. Stonefly generates them, so every one is strong, and shows
/// each once, when it is made.
pub trait SigningSecretGenerator: Send + Sync {
    /// [`SIGNING_SECRET_PREFIX`] and 256 random bits as [`SIGNING_SECRET_HEX_DIGITS`] lowercase
    /// hexadecimal characters.
    fn generate(&self) -> Result<SecretString, super::EntropyUnavailable>;
}

/// A notification channel's secret, opened for one delivery. Never printed: `Debug` shows the
/// kind only.
pub enum ChannelSecret {
    PagerDuty {
        routing_key: SecretString,
    },
    Slack {
        bot_token: SecretString,
    },
    Webhook {
        url: SecretString,
        signing_secret: SecretString,
    },
}

impl fmt::Debug for ChannelSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChannelSecret({}, redacted)", self.kind())
    }
}

impl ChannelSecret {
    pub fn kind(&self) -> NotificationChannelKind {
        match self {
            Self::PagerDuty { .. } => NotificationChannelKind::PagerDuty,
            Self::Slack { .. } => NotificationChannelKind::Slack,
            Self::Webhook { .. } => NotificationChannelKind::Webhook,
        }
    }
}

/// A notification channel's configuration with its opened secret: what a [`Notifier`] sends
/// with. `Debug` shows the id and kind only.
pub struct OpenedChannel {
    pub id: NotificationChannelId,
    pub tenant_id: TenantId,
    pub config: NotificationChannelConfig,
    pub secret: ChannelSecret,
}

impl fmt::Debug for OpenedChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedChannel")
            .field("id", &self.id)
            .field("tenant_id", &self.tenant_id)
            .field("kind", &self.config.kind())
            .finish_non_exhaustive()
    }
}

/// Why a delivery failed. `detail` is built by the adapter from what it may show (a status
/// code, a receiver's error code): never a routing key, token, webhook URL or signing secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    /// May pass on a later attempt: 429, 5xx, a timeout, a network error. `after` is the
    /// receiver's `Retry-After`, when it gave one. `may_have_arrived` is false only when the
    /// receiver said it did not take the notification (429, 503) or the request never left
    /// (no connection): after a timeout, a connection lost once the request was sent, or any
    /// other 5xx (a 500, 502 or 504 can come from a proxy that gave up after the receiver took
    /// it), the receiver may have it. Only a trigger no attempt may have delivered can be
    /// superseded (see [`Outbox::claim`]); [`Self::retryable_answer`] applies the rule to a
    /// status code.
    #[error("delivery failed, will retry: {detail}")]
    Retryable {
        after: Option<SignedDuration>,
        detail: String,
        may_have_arrived: bool,
    },
    /// Will not pass as it is: 400, 401, 403, 404, 413, 422, a refused address.
    #[error("delivery failed: {detail}")]
    Permanent { detail: String },
}

impl DeliveryError {
    /// A retryable answer with HTTP `status` (429 or 5xx), which may have arrived unless it
    /// is a 429 or a 503. Guessing wrong one way sends a trigger and its resolve late, a brief
    /// page; the other way supersedes a trigger PagerDuty took, an incident nothing closes.
    pub fn retryable_answer(status: u16, after: Option<SignedDuration>, detail: String) -> Self {
        Self::Retryable {
            after,
            detail,
            may_have_arrived: !matches!(status, 429 | 503),
        }
    }
}

/// Delivers notifications to one kind of channel. Adapters live in `crates/infra-http` and
/// send through the hardened fetcher (ADR 0016).
#[async_trait]
pub trait Notifier: Send + Sync {
    fn kind(&self) -> NotificationChannelKind;

    /// Sends `notification` to `channel`. `anchor` is what an earlier delivery of the same
    /// incident to the same channel returned. `Ok` returns what to keep for the next one, or
    /// `None` to keep what there was.
    async fn deliver(
        &self,
        channel: &OpenedChannel,
        notification: &Notification,
        anchor: Option<&DeliveryAnchor>,
    ) -> Result<Option<DeliveryAnchor>, DeliveryError>;
}

/// Two notifiers for one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("more than one notifier for {0}")]
pub struct DuplicateNotifier(pub NotificationChannelKind);

/// The notifier of each kind, built once at start by the process that delivers.
#[derive(Clone, Default)]
pub struct NotifierRegistry {
    notifiers: Vec<Arc<dyn Notifier>>,
}

impl fmt::Debug for NotifierRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.notifiers.iter().map(|notifier| notifier.kind()))
            .finish()
    }
}

impl NotifierRegistry {
    pub fn new(
        notifiers: impl IntoIterator<Item = Arc<dyn Notifier>>,
    ) -> Result<Self, DuplicateNotifier> {
        let mut registry = Self::default();
        for notifier in notifiers {
            let kind = notifier.kind();
            if registry.get(kind).is_some() {
                return Err(DuplicateNotifier(kind));
            }
            registry.notifiers.push(notifier);
        }
        Ok(registry)
    }

    pub fn get(&self, kind: NotificationChannelKind) -> Option<&dyn Notifier> {
        self.notifiers
            .iter()
            .find(|notifier| notifier.kind() == kind)
            .map(|notifier| notifier.as_ref())
    }

    /// The kinds without a notifier: a channel of one of them cannot be delivered to.
    pub fn missing(&self) -> Vec<NotificationChannelKind> {
        NotificationChannelKind::ALL
            .into_iter()
            .filter(|kind| self.get(*kind).is_none())
            .collect()
    }
}

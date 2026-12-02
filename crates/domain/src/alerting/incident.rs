//! Incidents: one rule on one channel for one episode, with the events of its timeline.
//!
//! Types only. Storage, evidence gathering and the events' payloads are the adapters' (PR 2.3);
//! the evidence an event carries is already scrubbed at ingestion and capped at
//! [`EVIDENCE_MAX_BYTES`].

use std::fmt;

use jiff::Timestamp;

use super::{AlertRuleId, DedupKey, IncidentId, IncidentSeverity};
use crate::identity::TenantId;
use crate::monitoring::ChannelId;

/// The most evidence one incident event stores, as serialized bytes.
pub const EVIDENCE_MAX_BYTES: usize = 64 * 1024;

/// Whether an incident is still open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncidentStatus {
    Open,
    Resolved,
}

impl IncidentStatus {
    pub const ALL: [Self; 2] = [Self::Open, Self::Resolved];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == raw)
    }
}

impl fmt::Display for IncidentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why an incident closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolution {
    /// The condition stayed false for the rule's `resolve_after`.
    Recovered,
    /// The channel's schedule says it is no longer expected live.
    ScheduleEnded,
    /// The channel was deleted.
    StreamDeleted,
    /// Every endpoint of the channel was disabled.
    StreamPaused,
    /// The rule was disabled or edited so that it no longer judges the channel.
    RuleChanged,
}

impl Resolution {
    pub const ALL: [Self; 5] = [
        Self::Recovered,
        Self::ScheduleEnded,
        Self::StreamDeleted,
        Self::StreamPaused,
        Self::RuleChanged,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => "recovered",
            Self::ScheduleEnded => "schedule_ended",
            Self::StreamDeleted => "stream_deleted",
            Self::StreamPaused => "stream_paused",
            Self::RuleChanged => "rule_changed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|resolution| resolution.as_str() == raw)
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The kinds of event on an incident's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncidentEventKind {
    Opened,
    /// The channel's status moved while the incident was open.
    StatusChanged,
    Muted,
    Unmuted,
    /// The monitor lost sight of the channel while the incident was open. The incident stays
    /// open: a blind monitor never resolves one.
    Blind,
    Resolved,
}

impl IncidentEventKind {
    pub const ALL: [Self; 6] = [
        Self::Opened,
        Self::StatusChanged,
        Self::Muted,
        Self::Unmuted,
        Self::Blind,
        Self::Resolved,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::StatusChanged => "status_changed",
            Self::Muted => "muted",
            Self::Unmuted => "unmuted",
            Self::Blind => "blind",
            Self::Resolved => "resolved",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

impl fmt::Display for IncidentEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An incident as stored. Its severity is the rule's when it opened, so editing the rule later
/// does not rewrite what was paged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incident {
    pub id: IncidentId,
    pub tenant_id: TenantId,
    pub rule_id: AlertRuleId,
    pub channel_id: ChannelId,
    pub severity: IncidentSeverity,
    /// What an operator reads first, built from the evidence when it opened.
    pub summary: String,
    pub opened_at: Timestamp,
    /// Both set when it resolves, and only then.
    pub resolved_at: Option<Timestamp>,
    pub resolution: Option<Resolution>,
    /// A mute covered the channel when this was last judged: notifications are held back.
    pub muted: bool,
}

impl Incident {
    pub fn status(&self) -> IncidentStatus {
        if self.resolved_at.is_some() {
            IncidentStatus::Resolved
        } else {
            IncidentStatus::Open
        }
    }

    /// The key PagerDuty correlates the incident's trigger and resolve by.
    pub fn dedup_key(&self) -> DedupKey {
        DedupKey::for_incident(self.id)
    }
}

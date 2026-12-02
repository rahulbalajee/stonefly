//! What a channel is expected to be doing: live inside its schedule's windows, off outside
//! them, or always live without a schedule (D7 option 1).
//!
//! The expectation sits beside the status and never changes it: the status stays what the
//! probe sees, so an off-schedule stream that is actually up still says so. Alerting reads
//! both. Where expectations come from is a registry of kinds ([`ExpectationKind`]): manual
//! schedules in Phase 2, Brightcove job state in Phase 8.

use std::fmt;

use jiff::{SignedDuration, Timestamp};

use super::{Reading, Truth, Unjudged};

/// The registry of expectation sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExpectationKind {
    /// Windows an operator entered: one-off and weekly, in a time zone.
    Schedule,
}

impl ExpectationKind {
    pub const ALL: [Self; 1] = [Self::Schedule];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
        }
    }
}

impl fmt::Display for ExpectationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a channel is expected to be doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpectedState {
    /// Inside a window of its schedule.
    Live,
    /// Outside every window of its schedule.
    Off,
    /// It has no schedule: always expected live.
    Always,
}

impl ExpectedState {
    pub const ALL: [Self; 3] = [Self::Live, Self::Off, Self::Always];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Off => "off",
            Self::Always => "always",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == raw)
    }
}

impl fmt::Display for ExpectedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How far ahead an expectation looks for its next change. A change further away reads as
/// none (`None`), and whoever keeps the expectation looks again within this.
pub const LOOKAHEAD: SignedDuration = SignedDuration::from_hours(14 * 24);

/// How far back an expectation looks for the span it is in, or for the one that ended last: a
/// weekly window lasts at most a week, so a span that began earlier is reported from here.
pub const LOOKBACK: SignedDuration = SignedDuration::from_hours(8 * 24);

/// A channel's expectation at an instant, and when it next changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expectation {
    state: ExpectedState,
    since: Option<Timestamp>,
    until: Option<Timestamp>,
    judged: bool,
    next_boundary: Option<Timestamp>,
}

impl Expectation {
    /// No schedule: always live, always judged, never changing.
    pub const ALWAYS: Self = Self {
        state: ExpectedState::Always,
        since: None,
        until: None,
        judged: true,
        next_boundary: None,
    };

    /// Inside a window that began at `since` (as far back as the source looked) and ends at
    /// `until` (if within [`LOOKAHEAD`]). `judged` is false inside the window's start or end
    /// grace; `next_boundary` is when the state or `judged` next changes.
    pub const fn live(
        since: Option<Timestamp>,
        until: Option<Timestamp>,
        judged: bool,
        next_boundary: Option<Timestamp>,
    ) -> Self {
        Self {
            state: ExpectedState::Live,
            since,
            until,
            judged,
            next_boundary,
        }
    }

    /// Outside every window: since the last one ended, until the next one starts. Never judged.
    pub const fn off(since: Option<Timestamp>, until: Option<Timestamp>) -> Self {
        Self {
            state: ExpectedState::Off,
            since,
            until,
            judged: false,
            next_boundary: until,
        }
    }

    pub fn state(&self) -> ExpectedState {
        self.state
    }

    /// When the current state began, if the source knows.
    pub fn since(&self) -> Option<Timestamp> {
        self.since
    }

    /// When the state next changes, if within [`LOOKAHEAD`]: what the console shows as "Off
    /// schedule until".
    pub fn until(&self) -> Option<Timestamp> {
        self.until
    }

    /// Whether alert rules judge the channel now. False off schedule and inside a window's
    /// start and end graces: a stream may start up to the start grace late, and stop up to
    /// the end grace early, without paging.
    pub fn judged(&self) -> bool {
        self.judged
    }

    /// When the state or [`Self::judged`] next changes, if within [`LOOKAHEAD`]: the alerts
    /// loop's due time for the channel, so a window's start pages a stream that missed it
    /// without waiting for a status change.
    pub fn next_boundary(&self) -> Option<Timestamp> {
        self.next_boundary
    }

    /// What a rule reads of its condition's `truth` under this expectation: the truth itself
    /// while judged, otherwise that the channel is off schedule.
    pub fn reading(&self, truth: Truth) -> Reading {
        if self.judged {
            truth.into()
        } else {
            Reading::Unjudged(Unjudged::OffSchedule)
        }
    }
}

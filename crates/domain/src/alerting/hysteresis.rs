//! The hysteresis state machine of one rule on one channel.
//!
//! Four phases (ADR 0018): idle; pending, while the condition has been true for less than the
//! rule's `open_after`; firing, with an open incident; recovering, while it has been false for
//! less than `resolve_after`. Pure: the caller passes every reading with the instant it was
//! made, and moves the state forward in time with [`AlertState::advance`], so the transitions
//! are a function of the readings and their timestamps, not of when anyone looked.

use jiff::{SignedDuration, Timestamp};

use super::{Hold, IncidentId, Resolution, Truth};

/// What a rule sees of its channel at an instant: its condition's truth, or that it does not
/// judge the channel at all right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    True,
    False,
    /// The monitor cannot tell. It holds the state: nothing opens or resolves on it.
    Unknown,
    /// The rule does not judge the channel now. A hold in progress ends, and an open incident
    /// resolves at once, with the resolution this names.
    Unjudged(Unjudged),
}

impl From<Truth> for Reading {
    fn from(truth: Truth) -> Self {
        match truth {
            Truth::True => Self::True,
            Truth::False => Self::False,
            Truth::Unknown => Self::Unknown,
        }
    }
}

/// Why a rule does not judge a channel at an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unjudged {
    /// Outside the channel's schedule, or inside a window's start or end grace.
    OffSchedule,
    StreamDeleted,
    StreamPaused,
    /// The rule was disabled, or no longer selects the channel.
    RuleChanged,
}

impl Unjudged {
    /// The resolution an incident open when this arrives closes with.
    pub fn resolution(self) -> Resolution {
        match self {
            Self::OffSchedule => Resolution::ScheduleEnded,
            Self::StreamDeleted => Resolution::StreamDeleted,
            Self::StreamPaused => Resolution::StreamPaused,
            Self::RuleChanged => Resolution::RuleChanged,
        }
    }
}

/// The incident a firing or recovering state holds open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenIncident {
    pub id: IncidentId,
    pub opened_at: Timestamp,
}

/// Where a rule stands on a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No incident, and the condition is not counting towards one.
    Idle,
    /// The condition has been seen true since `since`, without a break; an incident opens at
    /// `since + open_after` if nothing breaks it first.
    Pending { since: Timestamp },
    /// An incident is open and the condition is not counting towards resolving it.
    /// `blind_since` is set while the monitor cannot see the channel.
    Firing {
        incident: OpenIncident,
        blind_since: Option<Timestamp>,
    },
    /// An incident is open and the condition has been seen false since `since`; it resolves at
    /// `since + resolve_after` if nothing breaks that first.
    Recovering {
        incident: OpenIncident,
        since: Timestamp,
    },
}

/// What a move of the state did that someone outside must act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Opened {
        incident: IncidentId,
        at: Timestamp,
    },
    /// The monitor lost sight of the channel while the incident was open.
    Blind {
        incident: IncidentId,
        at: Timestamp,
    },
    Resolved {
        incident: IncidentId,
        at: Timestamp,
        resolution: Resolution,
    },
}

/// One rule's state on one channel, and the newest instant it has judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlertState {
    phase: Phase,
    /// The newest instant a reading or an advance has brought the state to. A reading older
    /// than this is applied at this instant: it cannot rewrite what the state already did.
    as_of: Option<Timestamp>,
}

impl Default for AlertState {
    fn default() -> Self {
        Self::new()
    }
}

impl AlertState {
    /// Idle, having judged nothing yet.
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            as_of: None,
        }
    }

    /// Rebuilds a stored state. Only repositories call this.
    pub const fn restore(phase: Phase, as_of: Option<Timestamp>) -> Self {
        Self { phase, as_of }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn as_of(&self) -> Option<Timestamp> {
        self.as_of
    }

    /// The incident this state holds open, if any.
    pub fn open_incident(&self) -> Option<OpenIncident> {
        match self.phase {
            Phase::Firing { incident, .. } | Phase::Recovering { incident, .. } => Some(incident),
            Phase::Idle | Phase::Pending { .. } => None,
        }
    }

    /// When [`Self::advance`] would next move the state if no reading arrives first: the end of
    /// a pending or recovering hold. What the alerts loop keeps as the state's due time.
    pub fn due(&self, hold: Hold) -> Option<Timestamp> {
        match self.phase {
            Phase::Pending { since } => Some(after(since, hold.open_after())),
            Phase::Recovering { since, .. } => Some(after(since, hold.resolve_after())),
            Phase::Idle | Phase::Firing { .. } => None,
        }
    }

    /// Moves the state to `to` with no new reading: a hold that ends at or before `to` takes
    /// effect at its end (never before [`Self::as_of`]). Opening an incident takes an id from
    /// `mint`.
    pub fn advance(
        &mut self,
        to: Timestamp,
        hold: Hold,
        mint: &mut impl FnMut() -> IncidentId,
    ) -> Option<Transition> {
        let transition = match (self.phase, self.due(hold)) {
            (Phase::Pending { .. }, Some(due)) if due <= to => {
                let at = self.no_earlier(due);
                let incident = OpenIncident {
                    id: mint(),
                    opened_at: at,
                };
                self.phase = Phase::Firing {
                    incident,
                    blind_since: None,
                };
                Some(Transition::Opened {
                    incident: incident.id,
                    at,
                })
            }
            (Phase::Recovering { incident, .. }, Some(due)) if due <= to => {
                let at = self.no_earlier(due);
                self.phase = Phase::Idle;
                Some(Transition::Resolved {
                    incident: incident.id,
                    at,
                    resolution: Resolution::Recovered,
                })
            }
            (
                Phase::Idle
                | Phase::Pending { .. }
                | Phase::Firing { .. }
                | Phase::Recovering { .. },
                _,
            ) => None,
        };
        self.reach(to);
        transition
    }

    /// Applies a reading made at `at`: first the state is advanced to `at`, then the reading
    /// moves it, then a hold of zero takes effect at once. A reading older than
    /// [`Self::as_of`] is applied at that instant.
    pub fn read(
        &mut self,
        at: Timestamp,
        reading: Reading,
        hold: Hold,
        mint: &mut impl FnMut() -> IncidentId,
    ) -> Vec<Transition> {
        let mut out = Vec::new();
        out.extend(self.advance(at, hold, mint));
        let at = self.no_earlier(at);
        out.extend(self.apply(at, reading));
        out.extend(self.advance(at, hold, mint));
        out
    }

    /// What `reading` does to the phase at `at`, the state already advanced there.
    fn apply(&mut self, at: Timestamp, reading: Reading) -> Option<Transition> {
        let (phase, transition) = match (self.phase, reading) {
            (Phase::Idle, Reading::True) => (Phase::Pending { since: at }, None),
            (Phase::Pending { .. }, Reading::True) => (self.phase, None),
            // A hold counts seen time without a break: unknown ends it as falsity does, and
            // the next true reading starts it again.
            (
                Phase::Idle | Phase::Pending { .. },
                Reading::False | Reading::Unknown | Reading::Unjudged(_),
            ) => (Phase::Idle, None),
            (
                Phase::Firing { incident, .. } | Phase::Recovering { incident, .. },
                Reading::True,
            ) => (
                Phase::Firing {
                    incident,
                    blind_since: None,
                },
                None,
            ),
            (Phase::Firing { incident, .. }, Reading::False) => (
                Phase::Recovering {
                    incident,
                    since: at,
                },
                None,
            ),
            (Phase::Recovering { .. }, Reading::False) => (self.phase, None),
            (
                Phase::Firing {
                    blind_since: Some(_),
                    ..
                },
                Reading::Unknown,
            ) => (self.phase, None),
            // Blind while open: the incident stays open, and a resolve in progress is void,
            // since nobody saw the stream stay healthy through the spell.
            (
                Phase::Firing {
                    incident,
                    blind_since: None,
                }
                | Phase::Recovering { incident, .. },
                Reading::Unknown,
            ) => (
                Phase::Firing {
                    incident,
                    blind_since: Some(at),
                },
                Some(Transition::Blind {
                    incident: incident.id,
                    at,
                }),
            ),
            (
                Phase::Firing { incident, .. } | Phase::Recovering { incident, .. },
                Reading::Unjudged(why),
            ) => (
                Phase::Idle,
                Some(Transition::Resolved {
                    incident: incident.id,
                    at,
                    resolution: why.resolution(),
                }),
            ),
        };
        self.phase = phase;
        self.reach(at);
        transition
    }

    /// `at`, or the newest instant judged when that is later.
    fn no_earlier(&self, at: Timestamp) -> Timestamp {
        self.as_of.map_or(at, |as_of| as_of.max(at))
    }

    fn reach(&mut self, at: Timestamp) {
        self.as_of = Some(self.no_earlier(at));
    }
}

/// `at + by`, saturating at the end of time.
fn after(at: Timestamp, by: SignedDuration) -> Timestamp {
    at.saturating_add(by).unwrap_or(Timestamp::MAX)
}

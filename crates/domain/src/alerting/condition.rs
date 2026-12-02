//! Alert conditions: what a rule asks of a channel.
//!
//! Conditions are a registry of kinds, as sources and credentials are ([`crate::monitoring`]):
//! [`ConditionKind`] names them and each variant of [`Condition`] carries and validates its own
//! configuration. Phase 2 has one kind, `status`. A later kind (a check at a level, an advisory
//! a rule promotes, a platform signal) is a new variant with its own rules; the exhaustive
//! matches make every place that must learn about it fail to build.
//!
//! Every condition answers in three values ([`Truth`]): a monitor that cannot see is neither a
//! fault nor its absence, so the hysteresis never opens or resolves an incident on what it did
//! not see.

use std::fmt;

use crate::ValidationError;
use crate::probe::Status;

/// The registry of condition kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConditionKind {
    /// The channel is at one of the named statuses.
    Status,
}

impl ConditionKind {
    pub const ALL: [Self; 1] = [Self::Status];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw.trim())
            .ok_or_else(|| ValidationError::new("condition.kind", "must be one of: status"))
    }
}

impl fmt::Display for ConditionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a condition says of a channel at an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Truth {
    True,
    False,
    /// The monitor cannot tell: it holds whatever state the rule is in.
    Unknown,
}

/// What a condition can look at. Conditions on single checks or platform signals will add
/// fields here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelFacts {
    /// The channel's status: the worst of its endpoints', unknown when every one is.
    pub status: Status,
}

/// A rule's condition with its kind's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    Status(StatusCondition),
}

impl Condition {
    /// A `status` condition on these statuses.
    pub fn status(statuses: impl IntoIterator<Item = Status>) -> Result<Self, ValidationError> {
        StatusCondition::new(statuses).map(Self::Status)
    }

    /// Rebuilds a stored `status` condition, by its structure only (see
    /// [`StatusCondition::restore`]). Only repositories call this. Each kind has its own, as
    /// each has its own constructor, so a repository first reads the stored kind
    /// ([`ConditionKind::parse`]) and then that kind's configuration.
    pub fn restore_status(statuses: impl IntoIterator<Item = Status>) -> Self {
        Self::Status(StatusCondition::restore(statuses))
    }

    pub fn kind(&self) -> ConditionKind {
        match self {
            Self::Status(_) => ConditionKind::Status,
        }
    }

    pub fn judge(&self, facts: &ChannelFacts) -> Truth {
        match self {
            Self::Status(condition) => condition.judge(facts.status),
        }
    }
}

/// True while the channel is at one of `statuses`, false at any other known status, and
/// unknown while the channel is unknown.
///
/// The statuses are `down` and `degraded` only: `unknown` is never true or false (a blind
/// monitor is the blindness alert's business), and a rule on `up` would page a healthy stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusCondition {
    /// In [`Status::ALL`] order, each once.
    statuses: Vec<Status>,
}

impl StatusCondition {
    const FIELD: &'static str = "condition.statuses";

    pub fn new(statuses: impl IntoIterator<Item = Status>) -> Result<Self, ValidationError> {
        let given: Vec<Status> = statuses.into_iter().collect();
        for status in &given {
            match status {
                Status::Up => {
                    return Err(ValidationError::new(
                        Self::FIELD,
                        "cannot include up: a rule pages on a stream's trouble, not its health",
                    ));
                }
                Status::Unknown => {
                    return Err(ValidationError::new(
                        Self::FIELD,
                        "cannot include unknown: an unknown channel never opens or resolves an \
                         incident, and the monitor blind alert covers blindness",
                    ));
                }
                Status::Degraded | Status::Down => {}
            }
        }
        let statuses: Vec<Status> = Status::ALL
            .into_iter()
            .filter(|status| given.contains(status))
            .collect();
        if statuses.is_empty() {
            return Err(ValidationError::new(
                Self::FIELD,
                "must name at least one status: down or degraded",
            ));
        }
        Ok(Self { statuses })
    }

    /// A stored condition, rebuilt by its structure only: each status once, in
    /// [`Status::ALL`] order, and none refused, so tightening [`Self::new`] later never turns a
    /// stored rule into an error. Only repositories call this.
    pub fn restore(statuses: impl IntoIterator<Item = Status>) -> Self {
        let stored: Vec<Status> = statuses.into_iter().collect();
        Self {
            statuses: Status::ALL
                .into_iter()
                .filter(|status| stored.contains(status))
                .collect(),
        }
    }

    /// True while the channel is down.
    pub fn down() -> Self {
        Self {
            statuses: vec![Status::Down],
        }
    }

    /// True while the channel is degraded.
    pub fn degraded() -> Self {
        Self {
            statuses: vec![Status::Degraded],
        }
    }

    /// The statuses, in [`Status::ALL`] order.
    pub fn statuses(&self) -> &[Status] {
        &self.statuses
    }

    pub fn judge(&self, status: Status) -> Truth {
        match status {
            Status::Unknown => Truth::Unknown,
            Status::Up | Status::Degraded | Status::Down => {
                if self.statuses.contains(&status) {
                    Truth::True
                } else {
                    Truth::False
                }
            }
        }
    }
}

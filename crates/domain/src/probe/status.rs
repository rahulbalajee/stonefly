//! The status of an endpoint and of a channel.

use serde::{Deserialize, Serialize};
use std::fmt;

use jiff::Timestamp;

/// What an endpoint's checks add up to, for viewers. Each check's [`super::Severity`] decides
/// which of these a warning or a failure of its kind can cause; an advisory causes none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No check that affects viewers finds anything: every one that can judge passes, though
    /// advisories may stand.
    Up,
    /// Viewers can watch, but some are affected now or soon: a check of severity `down` warns,
    /// or one of severity `degraded` warns or fails.
    Degraded,
    /// Viewers cannot watch: a check of severity `down` fails.
    Down,
    /// Nothing to judge by: no successful read yet, or observations stopped arriving. Never
    /// treated as down: a blind monitor is its own problem, not the stream's.
    Unknown,
}

impl Status {
    pub const ALL: [Self; 4] = [Self::Up, Self::Degraded, Self::Down, Self::Unknown];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Degraded => "degraded",
            Self::Down => "down",
            Self::Unknown => "unknown",
        }
    }

    /// Order for "worst of": down, then degraded, then up. Unknown ranks lowest because it says
    /// nothing about the stream.
    fn severity(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Up => 1,
            Self::Degraded => 2,
            Self::Down => 3,
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A channel's status from its endpoints' (origin and each CDN): the worst known status, and
/// unknown only when every endpoint is unknown or there are none.
pub fn channel_status(endpoints: impl IntoIterator<Item = Status>) -> Status {
    endpoints
        .into_iter()
        .max_by_key(|status| status.severity())
        .unwrap_or(Status::Unknown)
}

/// A transition of an endpoint's status, with the reason an operator reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChange {
    pub from: Status,
    pub to: Status,
    pub at: Timestamp,
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_takes_the_worst_known_endpoint() {
        use Status::{Degraded, Down, Unknown, Up};
        assert_eq!(channel_status([]), Unknown);
        assert_eq!(channel_status([Unknown, Unknown]), Unknown);
        assert_eq!(channel_status([Up, Unknown]), Up);
        assert_eq!(channel_status([Up, Degraded, Unknown]), Degraded);
        assert_eq!(channel_status([Degraded, Down, Up]), Down);
    }

    #[test]
    fn statuses_have_stable_names() {
        let names: Vec<_> = Status::ALL.iter().map(ToString::to_string).collect();
        assert_eq!(names, ["up", "degraded", "down", "unknown"]);
    }
}

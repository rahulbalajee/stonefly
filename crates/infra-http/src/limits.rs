//! How long each phase of a request may take and how large a body may be.
//!
//! The budgets nest. DNS has its own limit inside the connect limit, because reqwest's connect
//! timeout covers resolution, TCP and TLS together. The first-byte limit runs from sending the
//! request to the response headers, connecting included when no pooled connection is free. The
//! caller's total limit covers everything, redirects and the body included.

use std::fmt;
use std::time::Duration;

/// What a request fetches. It decides the body cap and whether the body is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestKind {
    /// A playlist or manifest. The body is kept, because the agent parses it.
    Playlist,
    /// A media segment. The body is counted and timed, then dropped: Phase 1 never decodes.
    Segment,
}

impl RequestKind {
    pub const ALL: [Self; 2] = [Self::Playlist, Self::Segment];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Segment => "segment",
        }
    }

    /// Whether the fetcher hands the body back or only counts it.
    pub fn keeps_body(self) -> bool {
        match self {
            Self::Playlist => true,
            Self::Segment => false,
        }
    }
}

impl fmt::Display for RequestKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The fetcher's limits. The defaults are the production values of plan 4.6; tests use short
/// ones. Every value must be positive: a zero timeout would fail every request, and a zero cap
/// every body, which would read as an outage of every stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// One DNS lookup.
    pub dns: Duration,
    /// DNS, TCP and TLS together, for a new connection.
    pub connect: Duration,
    /// From sending the request to the response headers.
    pub first_byte: Duration,
    /// The most a caller may give one request in total, redirects and body included.
    pub max_total: Duration,
    /// Largest playlist body, counted after decompression.
    pub playlist_bytes: u64,
    /// Largest segment body, counted after decompression.
    pub segment_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            dns: Duration::from_secs(2),
            connect: Duration::from_secs(3),
            first_byte: Duration::from_secs(5),
            max_total: Duration::from_secs(30),
            playlist_bytes: 5 * MIB,
            segment_bytes: 50 * MIB,
        }
    }
}

const MIB: u64 = 1024 * 1024;

/// A limit that would make the fetcher fail everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the fetch limit {field} must be greater than zero")]
pub struct InvalidLimits {
    pub field: &'static str,
}

impl Limits {
    pub fn validate(&self) -> Result<(), InvalidLimits> {
        let durations = [
            ("dns", self.dns),
            ("connect", self.connect),
            ("first_byte", self.first_byte),
            ("max_total", self.max_total),
        ];
        let sizes = [
            ("playlist_bytes", self.playlist_bytes),
            ("segment_bytes", self.segment_bytes),
        ];
        let zero_duration = durations.iter().find(|(_, value)| value.is_zero());
        let zero_size = sizes.iter().find(|(_, value)| *value == 0);
        match zero_duration
            .map(|(field, _)| field)
            .or(zero_size.map(|(field, _)| field))
        {
            Some(field) => Err(InvalidLimits { field }),
            None => Ok(()),
        }
    }

    /// The body cap for a kind of request.
    pub fn body_cap(&self, kind: RequestKind) -> u64 {
        match kind {
            RequestKind::Playlist => self.playlist_bytes,
            RequestKind::Segment => self.segment_bytes,
        }
    }

    /// The total budget for one request of a stream whose segments last `segment`: three
    /// segment durations, at most `max_total`. A player that needs longer than three segments
    /// for one request has already stalled, and a short budget keeps a hung request from
    /// blinding the session for long. It is never less than `first_byte`: a zero or tiny
    /// segment duration (a broken playlist, a unit slip) would otherwise fail every request
    /// as a timeout before its server had the time it is allowed to answer.
    pub fn total_budget(&self, segment: Duration) -> Duration {
        segment
            .saturating_mul(3)
            .min(self.max_total)
            .max(self.first_byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_defaults_are_those_of_the_plan() {
        let limits = Limits::default();
        assert_eq!(limits.dns, Duration::from_secs(2));
        assert_eq!(limits.connect, Duration::from_secs(3));
        assert_eq!(limits.first_byte, Duration::from_secs(5));
        assert_eq!(limits.max_total, Duration::from_secs(30));
        assert_eq!(limits.body_cap(RequestKind::Playlist), 5 * 1024 * 1024);
        assert_eq!(limits.body_cap(RequestKind::Segment), 50 * 1024 * 1024);
        assert_eq!(limits.validate(), Ok(()));
    }

    /// Sets one limit to zero.
    type Zeroing = fn(&mut Limits);

    #[test]
    fn a_zero_limit_is_refused_by_name() {
        let cases: [(&str, Zeroing); 6] = [
            ("dns", |l| l.dns = Duration::ZERO),
            ("connect", |l| l.connect = Duration::ZERO),
            ("first_byte", |l| l.first_byte = Duration::ZERO),
            ("max_total", |l| l.max_total = Duration::ZERO),
            ("playlist_bytes", |l| l.playlist_bytes = 0),
            ("segment_bytes", |l| l.segment_bytes = 0),
        ];
        for (field, zero) in cases {
            let mut limits = Limits::default();
            zero(&mut limits);
            assert_eq!(limits.validate(), Err(InvalidLimits { field }), "{field}");
        }
        // One nanosecond is short but not zero: the value is the operator's to choose.
        let tiny = Limits {
            dns: Duration::from_nanos(1),
            ..Limits::default()
        };
        assert_eq!(tiny.validate(), Ok(()));
        assert_eq!(
            InvalidLimits { field: "dns" }.to_string(),
            "the fetch limit dns must be greater than zero"
        );
    }

    #[test]
    fn the_total_budget_is_three_segments_capped_at_the_maximum() {
        let limits = Limits::default();
        assert_eq!(
            limits.total_budget(Duration::from_secs(2)),
            Duration::from_secs(6)
        );
        assert_eq!(
            limits.total_budget(Duration::from_millis(3840)),
            Duration::from_millis(11_520)
        );
        assert_eq!(
            limits.total_budget(Duration::from_secs(10)),
            Duration::from_secs(30)
        );
        assert_eq!(limits.total_budget(Duration::MAX), Duration::from_secs(30));
    }

    #[test]
    fn the_total_budget_is_never_shorter_than_the_first_byte_limit() {
        // A zero or tiny segment duration (a bad playlist, a unit slip) would otherwise fail
        // every request as a timeout before the server had its chance to answer.
        let limits = Limits::default();
        for segment in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_secs(1),
        ] {
            assert_eq!(
                limits.total_budget(segment),
                limits.first_byte,
                "{segment:?}"
            );
        }
        assert_eq!(
            limits.total_budget(Duration::from_secs(2)),
            Duration::from_secs(6)
        );
    }

    #[test]
    fn kinds_have_stable_names_and_body_handling() {
        assert_eq!(
            RequestKind::ALL.map(RequestKind::as_str),
            ["playlist", "segment"]
        );
        assert_eq!(RequestKind::Segment.to_string(), "segment");
        assert!(RequestKind::Playlist.keeps_body());
        assert!(!RequestKind::Segment.keeps_body());
    }
}

//! What a check is, and what it says.

use serde::{Deserialize, Serialize};
use std::fmt;

use jiff::Timestamp;

use super::{EndpointHistory, RenditionKey, Thresholds};

/// One rule over an endpoint's observation history.
///
/// Checks are pure: the same history and thresholds always give the same verdict. A new kind
/// of check (content, DRM signaling, platform signals) is a new implementation plus a
/// [`CheckKind`] variant; the state machine and the status rules do not change.
pub trait Check: fmt::Debug + Send + Sync {
    fn kind(&self) -> CheckKind;

    fn evaluate(&self, history: &EndpointHistory, thresholds: &Thresholds) -> Verdict;
}

/// Identifies a check in storage, the API and the console. The names are stable: renaming
/// one is a data migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    ManifestUnreachable,
    ManifestInvalid,
    StreamEnded,
    PlaylistStalled,
    ProductionRate,
    LiveEdge,
    SegmentMissing,
    SegmentSlow,
    RenditionMissing,
    CadenceIrregular,
}

impl CheckKind {
    /// In the order a status reason is chosen: the first failing (or warning) kind in this
    /// list explains the status.
    pub const ALL: [Self; 10] = [
        Self::ManifestUnreachable,
        Self::ManifestInvalid,
        Self::StreamEnded,
        Self::PlaylistStalled,
        Self::ProductionRate,
        Self::LiveEdge,
        Self::SegmentMissing,
        Self::SegmentSlow,
        Self::RenditionMissing,
        Self::CadenceIrregular,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManifestUnreachable => "manifest_unreachable",
            Self::ManifestInvalid => "manifest_invalid",
            Self::StreamEnded => "stream_ended",
            Self::PlaylistStalled => "playlist_stalled",
            Self::ProductionRate => "production_rate",
            Self::LiveEdge => "live_edge",
            Self::SegmentMissing => "segment_missing",
            Self::SegmentSlow => "segment_slow",
            Self::RenditionMissing => "rendition_missing",
            Self::CadenceIrregular => "cadence_irregular",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

impl fmt::Display for CheckKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a check judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    /// Nothing to judge by yet: too few reads, no timestamps, an untrusted clock.
    Unknown,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unknown => "unknown",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    /// Order for "worst of": a judged ok outranks unknown, so one rendition that cannot be
    /// judged yet does not hide others that can.
    pub fn severity(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Ok => 1,
            Self::Warn => 2,
            Self::Fail => 3,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A check's judgement, with the evidence in words and the rendition it is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub level: Level,
    pub summary: String,
    pub rendition: Option<RenditionKey>,
}

impl Verdict {
    pub fn new(level: Level, summary: impl Into<String>) -> Self {
        Self {
            level,
            summary: summary.into(),
            rendition: None,
        }
    }

    pub fn ok(summary: impl Into<String>) -> Self {
        Self::new(Level::Ok, summary)
    }

    pub fn unknown(summary: impl Into<String>) -> Self {
        Self::new(Level::Unknown, summary)
    }

    pub fn warn(summary: impl Into<String>) -> Self {
        Self::new(Level::Warn, summary)
    }

    pub fn fail(summary: impl Into<String>) -> Self {
        Self::new(Level::Fail, summary)
    }

    #[must_use]
    pub fn on(mut self, rendition: &RenditionKey) -> Self {
        self.rendition = Some(rendition.clone());
        self
    }

    /// The worst of several verdicts; the first one wins a tie, so the result is deterministic
    /// for a deterministic input order. `None` for no verdicts.
    pub fn worst(verdicts: impl IntoIterator<Item = Self>) -> Option<Self> {
        verdicts
            .into_iter()
            .fold(None, |worst, verdict| match worst {
                Some(current) if current.level.severity() >= verdict.level.severity() => {
                    Some(current)
                }
                Some(_) | None => Some(verdict),
            })
    }
}

/// A check's current verdict and since when it has held at this level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub kind: CheckKind,
    pub verdict: Verdict,
    pub since: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_their_names() {
        for kind in CheckKind::ALL {
            assert_eq!(CheckKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(CheckKind::parse("black_frame"), None);
    }

    #[test]
    fn worst_prefers_fail_then_warn_then_ok_then_unknown_and_keeps_the_first_tie() {
        let key = RenditionKey::parse("a.m3u8").unwrap();
        let verdicts = vec![
            Verdict::unknown("u"),
            Verdict::ok("ok 1"),
            Verdict::warn("warn 1").on(&key),
            Verdict::ok("ok 2"),
            Verdict::warn("warn 2"),
        ];
        let worst = Verdict::worst(verdicts).unwrap();
        assert_eq!(worst.summary, "warn 1");
        assert_eq!(worst.rendition, Some(key));
        assert_eq!(
            Verdict::worst([Verdict::unknown("u"), Verdict::ok("ok")])
                .unwrap()
                .summary,
            "ok"
        );
        assert_eq!(
            Verdict::worst([Verdict::fail("f"), Verdict::warn("w")])
                .unwrap()
                .level,
            Level::Fail
        );
        assert_eq!(Verdict::worst(Vec::new()), None);
    }

    #[test]
    fn levels_have_stable_names() {
        let names: Vec<_> = [Level::Ok, Level::Unknown, Level::Warn, Level::Fail]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(names, ["ok", "unknown", "warn", "fail"]);
    }
}

//! What a check is, and what it says.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

use jiff::Timestamp;

use super::{EndpointHistory, RenditionKey, Status, Thresholds};

/// One rule over an endpoint's observation history.
///
/// Checks are pure: the same history and thresholds always give the same verdict. A new kind
/// of check (content, DRM signaling, platform signals) is a new implementation plus a
/// [`CheckKind`] variant with its default [`Severity`]; the state machine and the status rules
/// do not change. A check measures and never decides what its finding does to the status: its
/// severity does, so a probe profile can promote or demote a kind without the check knowing.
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
    TimestampsAhead,
    LatencyHigh,
    WindowShort,
    TargetDurationInflated,
    SegmentExceedsTarget,
    SpecBreach,
}

impl CheckKind {
    /// In the order a status reason is chosen: the first kind in this list whose result causes
    /// the status explains it. A new kind goes at the end, so no existing reason changes order.
    pub const ALL: [Self; 16] = [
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
        Self::TimestampsAhead,
        Self::LatencyHigh,
        Self::WindowShort,
        Self::TargetDurationInflated,
        Self::SegmentExceedsTarget,
        Self::SpecBreach,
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
            Self::TimestampsAhead => "timestamps_ahead",
            Self::LatencyHigh => "latency_high",
            Self::WindowShort => "window_short",
            Self::TargetDurationInflated => "target_duration_inflated",
            Self::SegmentExceedsTarget => "segment_exceeds_target",
            Self::SpecBreach => "spec_breach",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }

    /// The worst its findings may do when no probe profile says otherwise (ADR 0012,
    /// "Severity"). `down` for what stops viewers watching, `degraded` for checks that only
    /// warn of viewers affected now or soon, `advisory` for facts that do not hurt playback
    /// today: an irregular cadence (ad cue splits cut segments on healthy streams), timestamps
    /// ahead of the clock, a steady high latency, a short window, an inflated target duration,
    /// and the breaches of the specification players tolerate.
    pub fn default_severity(self) -> Severity {
        match self {
            Self::ManifestUnreachable
            | Self::ManifestInvalid
            | Self::StreamEnded
            | Self::PlaylistStalled
            | Self::LiveEdge
            | Self::SegmentMissing
            | Self::SegmentSlow => Severity::Down,
            Self::ProductionRate | Self::RenditionMissing => Severity::Degraded,
            Self::CadenceIrregular
            | Self::TimestampsAhead
            | Self::LatencyHigh
            | Self::WindowShort
            | Self::TargetDurationInflated
            | Self::SegmentExceedsTarget
            | Self::SpecBreach => Severity::Advisory,
        }
    }
}

impl fmt::Display for CheckKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The worst status a check's findings may cause: what a warning or a failure of its kind does
/// to the endpoint. The names are stable: they reach storage, the API and probe profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Viewers cannot watch: a failure makes the endpoint down, a warning degraded.
    Down,
    /// Viewers can watch, but some are affected now or soon: a failure or a warning makes the
    /// endpoint degraded, never down.
    Degraded,
    /// Worth knowing, harmless to playback today (a specification breach, a wall-clock offset,
    /// an inflated target duration): a warning or a failure is shown as an advisory, and never
    /// changes the status, its reason or its transitions.
    Advisory,
}

impl Severity {
    pub const ALL: [Self; 3] = [Self::Down, Self::Degraded, Self::Advisory];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Degraded => "degraded",
            Self::Advisory => "advisory",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|severity| severity.as_str() == raw)
    }

    /// The status a result at `level` causes under this severity; `None` for none. Ok and
    /// unknown cause nothing, and an advisory never does.
    pub fn status_for(self, level: Level) -> Option<Status> {
        match (self, level) {
            (Self::Down, Level::Fail) => Some(Status::Down),
            (Self::Down | Self::Degraded, Level::Warn) | (Self::Degraded, Level::Fail) => {
                Some(Status::Degraded)
            }
            (Self::Down | Self::Degraded | Self::Advisory, Level::Ok | Level::Unknown)
            | (Self::Advisory, Level::Warn | Level::Fail) => None,
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The severity each kind's findings carry: the kind's default unless overridden. The one
/// place a severity is resolved, so a probe profile's overrides feed in here and the checks and
/// the state machine never see where a severity came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckSeverities {
    overrides: BTreeMap<CheckKind, Severity>,
}

/// [`CheckSeverities::defaults`]: no overrides.
static DEFAULT_SEVERITIES: CheckSeverities = CheckSeverities {
    overrides: BTreeMap::new(),
};

impl CheckSeverities {
    /// The defaults with `overrides` in their place. An override equal to the default is
    /// kept as given: it changes nothing.
    pub fn new(overrides: BTreeMap<CheckKind, Severity>) -> Self {
        Self { overrides }
    }

    /// Every kind at its default.
    pub fn defaults() -> &'static Self {
        &DEFAULT_SEVERITIES
    }

    pub fn of(&self, kind: CheckKind) -> Severity {
        self.overrides
            .get(&kind)
            .copied()
            .unwrap_or_else(|| kind.default_severity())
    }

    /// The overrides as given, by kind: what a probe profile stores.
    pub fn overrides(&self) -> &BTreeMap<CheckKind, Severity> {
        &self.overrides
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

/// A check's current verdict, since when it has held at this level, and the severity it was
/// judged with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredCheckResult")]
pub struct CheckResult {
    pub kind: CheckKind,
    pub verdict: Verdict,
    pub since: Timestamp,
    /// What the verdict does to the status: kept with the result, so the status, its reason
    /// and the console read the same severity the judgement used.
    pub severity: Severity,
}

impl CheckResult {
    /// The status this result causes; `None` for none (ok, unknown, or an advisory).
    pub fn causes(&self) -> Option<Status> {
        self.severity.status_for(self.verdict.level)
    }

    /// Whether it is an active advisory: a warning or a failure of a kind judged as an
    /// advisory.
    pub fn is_advisory(&self) -> bool {
        self.severity == Severity::Advisory
            && matches!(self.verdict.level, Level::Warn | Level::Fail)
    }
}

/// A check result as stored. Results written before severities existed (the state row's
/// `checks` until format 5) have none, and read with their kind's default: reads trust stored
/// rows and decode structure only.
#[derive(Deserialize)]
struct StoredCheckResult {
    kind: CheckKind,
    verdict: Verdict,
    since: Timestamp,
    #[serde(default)]
    severity: Option<Severity>,
}

impl From<StoredCheckResult> for CheckResult {
    fn from(stored: StoredCheckResult) -> Self {
        Self {
            kind: stored.kind,
            verdict: stored.verdict,
            since: stored.since,
            severity: stored
                .severity
                .unwrap_or_else(|| stored.kind.default_severity()),
        }
    }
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
    fn severities_have_stable_names() {
        let names: Vec<_> = Severity::ALL.iter().map(ToString::to_string).collect();
        assert_eq!(names, ["down", "degraded", "advisory"]);
        for severity in Severity::ALL {
            assert_eq!(Severity::parse(severity.as_str()), Some(severity));
        }
        assert_eq!(Severity::parse("info"), None);
    }

    /// Each severity against each level: down is today's rule (fail down, warn degraded),
    /// degraded caps both at degraded, and an advisory never causes a status. Ok and unknown
    /// cause nothing whatever the severity.
    #[test]
    fn a_severity_is_the_worst_status_a_result_may_cause() {
        use Level::{Fail, Ok, Unknown, Warn};
        let cases = [
            (Severity::Down, Fail, Some(Status::Down)),
            (Severity::Down, Warn, Some(Status::Degraded)),
            (Severity::Down, Ok, None),
            (Severity::Down, Unknown, None),
            (Severity::Degraded, Fail, Some(Status::Degraded)),
            (Severity::Degraded, Warn, Some(Status::Degraded)),
            (Severity::Degraded, Ok, None),
            (Severity::Degraded, Unknown, None),
            (Severity::Advisory, Fail, None),
            (Severity::Advisory, Warn, None),
            (Severity::Advisory, Ok, None),
            (Severity::Advisory, Unknown, None),
        ];
        for (severity, level, status) in cases {
            assert_eq!(severity.status_for(level), status, "{severity} at {level}");
        }
    }

    #[test]
    fn every_kind_has_a_default_severity() {
        let degraded = [CheckKind::ProductionRate, CheckKind::RenditionMissing];
        let advisory = [
            CheckKind::CadenceIrregular,
            CheckKind::TimestampsAhead,
            CheckKind::LatencyHigh,
            CheckKind::WindowShort,
            CheckKind::TargetDurationInflated,
            CheckKind::SegmentExceedsTarget,
            CheckKind::SpecBreach,
        ];
        for kind in CheckKind::ALL {
            let expected = if degraded.contains(&kind) {
                Severity::Degraded
            } else if advisory.contains(&kind) {
                Severity::Advisory
            } else {
                Severity::Down
            };
            assert_eq!(kind.default_severity(), expected, "{kind}");
        }
    }

    #[test]
    fn new_kinds_follow_every_existing_one_in_reason_order() {
        // Stored names and the order a reason is chosen in never change for existing kinds.
        let names: Vec<_> = CheckKind::ALL.iter().map(|kind| kind.as_str()).collect();
        assert_eq!(
            names,
            [
                "manifest_unreachable",
                "manifest_invalid",
                "stream_ended",
                "playlist_stalled",
                "production_rate",
                "live_edge",
                "segment_missing",
                "segment_slow",
                "rendition_missing",
                "cadence_irregular",
                "timestamps_ahead",
                "latency_high",
                "window_short",
                "target_duration_inflated",
                "segment_exceeds_target",
                "spec_breach",
            ]
        );
    }

    #[test]
    fn severities_are_the_defaults_unless_overridden() {
        let defaults = CheckSeverities::default();
        for kind in CheckKind::ALL {
            assert_eq!(defaults.of(kind), kind.default_severity());
        }
        assert_eq!(CheckSeverities::defaults(), &defaults);
        let promoted = CheckSeverities::new(BTreeMap::from([
            (CheckKind::ProductionRate, Severity::Down),
            (CheckKind::ManifestUnreachable, Severity::Advisory),
        ]));
        assert_eq!(promoted.of(CheckKind::ProductionRate), Severity::Down);
        assert_eq!(
            promoted.of(CheckKind::ManifestUnreachable),
            Severity::Advisory
        );
        assert_eq!(promoted.of(CheckKind::StreamEnded), Severity::Down);
    }

    fn result(kind: CheckKind, level: Level, severity: Severity) -> CheckResult {
        CheckResult {
            kind,
            verdict: Verdict::new(level, "s"),
            since: Timestamp::UNIX_EPOCH,
            severity,
        }
    }

    #[test]
    fn a_result_is_an_advisory_only_when_an_advisory_kind_warns_or_fails() {
        let kind = CheckKind::CadenceIrregular;
        for (level, severity, advisory) in [
            (Level::Warn, Severity::Advisory, true),
            (Level::Fail, Severity::Advisory, true),
            (Level::Ok, Severity::Advisory, false),
            (Level::Unknown, Severity::Advisory, false),
            (Level::Warn, Severity::Degraded, false),
            (Level::Fail, Severity::Down, false),
        ] {
            let result = result(kind, level, severity);
            assert_eq!(result.is_advisory(), advisory, "{level} {severity}");
            assert_eq!(result.causes(), severity.status_for(level));
        }
    }

    /// Results stored before severities existed (the state row's `checks` of format 4) read
    /// back with their kind's default; a stored severity is kept as written.
    #[test]
    fn a_stored_result_without_a_severity_reads_with_its_kinds_default() {
        let old = serde_json::json!({
            "kind": "production_rate",
            "verdict": {"level": "warn", "summary": "slow", "rendition": null},
            "since": "2026-11-23T10:00:00Z",
        });
        let read: CheckResult = serde_json::from_value(old).unwrap();
        assert_eq!(read.severity, Severity::Degraded);
        let kept = result(CheckKind::ProductionRate, Level::Warn, Severity::Advisory);
        let stored = serde_json::to_value(&kept).unwrap();
        assert_eq!(stored["severity"], "advisory");
        let back: CheckResult = serde_json::from_value(stored).unwrap();
        assert_eq!(back, kept);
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

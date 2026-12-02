//! What an agent reports. These are facts with timestamps from the agent's clock; judging them
//! is the job of the checks.

use serde::{Deserialize, Serialize};
use std::fmt;

use jiff::{SignedDuration, Timestamp};

use super::{CheckKind, RenditionKey};

/// Everything an agent observed for one endpoint since its previous report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observations {
    pub ladder_reads: Vec<LadderRead>,
    pub rendition_reads: Vec<RenditionRead>,
    pub segment_samples: Vec<SegmentSample>,
    /// The agent's clock minus the server's, measured on the agent's latest poll. `None` until
    /// it has been measured. Live-edge lag is only judged when this is small.
    pub clock_offset: Option<SignedDuration>,
}

impl Observations {
    pub fn is_empty(&self) -> bool {
        self.ladder_reads.is_empty()
            && self.rendition_reads.is_empty()
            && self.segment_samples.is_empty()
    }

    /// The time of the newest observation in the report, or `None` for an empty report.
    pub fn latest_at(&self) -> Option<Timestamp> {
        let ladder = self.ladder_reads.iter().map(|read| read.started_at);
        let renditions = self.rendition_reads.iter().map(RenditionRead::completed_at);
        let samples = self.segment_samples.iter().map(|sample| sample.started_at);
        ladder.chain(renditions).chain(samples).max()
    }
}

/// One read of the ladder: the HLS multivariant playlist (later the DASH MPD's representations).
#[derive(Debug, Clone, PartialEq)]
pub struct LadderRead {
    pub started_at: Timestamp,
    pub outcome: LadderOutcome,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LadderOutcome {
    Ok(LadderSnapshot),
    Failed(FetchFailure),
}

/// What one successful read of the ladder showed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LadderSnapshot {
    /// The renditions the ladder lists.
    pub renditions: Vec<RenditionKey>,
    /// Breaches of the format's specification that players tolerate.
    pub spec_warnings: Vec<SpecWarning>,
}

/// One reload of one rendition's segment list.
#[derive(Debug, Clone, PartialEq)]
pub struct RenditionRead {
    pub rendition: RenditionKey,
    pub started_at: Timestamp,
    /// From the start of the request to the end of the body.
    pub elapsed: SignedDuration,
    pub outcome: ReadOutcome,
}

impl RenditionRead {
    pub fn completed_at(&self) -> Timestamp {
        self.started_at
            .saturating_add(self.elapsed)
            .unwrap_or(self.started_at)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReadOutcome {
    Ok(RenditionSnapshot),
    Failed(FetchFailure),
}

/// What one successful read of a rendition showed, reduced to what the checks need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenditionSnapshot {
    /// HLS `EXT-X-TARGETDURATION`: the longest a segment may be, which paces reloads.
    pub target_duration: SignedDuration,
    /// Sequence number of the newest segment listed.
    pub newest_sequence: u64,
    /// How many segments the read listed with their own details. An HLS delta update counts
    /// the segments it skips in the sequence numbers but lists only the rest.
    pub segment_count: u32,
    pub newest_segment_duration: SignedDuration,
    /// Wall-clock start of the newest segment, from `EXT-X-PROGRAM-DATE-TIME`. `None` when the
    /// playlist carries no usable timestamps.
    pub newest_segment_start: Option<Timestamp>,
    pub mean_segment_duration: SignedDuration,
    /// Longest minus shortest duration among the segments the read lists, leaving out those
    /// next to a discontinuity (ad breaks and restarts legitimately shorten them). `None` with
    /// fewer than two.
    pub cadence_spread: Option<SignedDuration>,
    /// HLS `EXT-X-ENDLIST`: the server says no more segments will be added.
    pub ended: bool,
    /// Segments the read lists that the playlist declares as having no media (HLS
    /// `EXT-X-GAP`): the packager published a hole in the stream, which players skip. `None`
    /// when there are none.
    pub gaps: Option<SegmentGaps>,
    /// Where the playlist says its presentation timeline breaks, oldest first. Empty when it
    /// signals none, or when the reader's format cannot say. Complete only from
    /// [`Self::timeline_breaks_known_from`] on.
    pub timeline_breaks: Vec<TimelineBreak>,
    /// The oldest segment from which `timeline_breaks` says all this read can know: for it and
    /// every later segment, whether the timeline breaks just before it and, when the playlist
    /// timestamps both sides, by how much. A read sees nothing of the segments before the
    /// oldest one it lists (they left the playlist's window, or an HLS delta update skipped
    /// them with their tags), nor how far the timestamps jump into that oldest one when a
    /// break precedes it, so then it is the segment after. For an older segment that no
    /// earlier read listed either, a break is unknown, not absent.
    pub timeline_breaks_known_from: u64,
    /// Breaches of the format's specification that players tolerate.
    pub spec_warnings: Vec<SpecWarning>,
    /// The longest duration among the segments the read lists (HLS `EXTINF`). `None` when the
    /// agent did not report it (an older agent) or the read listed none: the checks that need
    /// it read unknown then, never a finding the read cannot back.
    pub longest_segment_duration: Option<SignedDuration>,
    /// How many segments an HLS delta update left out before the first one it lists
    /// (`EXT-X-SKIP` `SKIPPED-SEGMENTS`), 0 for a whole playlist. `None` when the agent did not
    /// report it: the playlist's window is then unknown, since a delta update lists only part
    /// of it.
    pub skipped_segments: Option<u64>,
}

/// A point where a playlist says its presentation timeline breaks (HLS `EXT-X-DISCONTINUITY`,
/// a new DASH period): the media on either side need not be continuous, and neither need its
/// wall-clock timestamps. Encoders signal one when they restart, fail over or step their clock,
/// and so do ad splices and media that loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineBreak {
    /// Sequence number of the first segment after the break, which names the break: it is
    /// first listed when that segment is.
    pub sequence: u64,
    /// How far the wall-clock timestamps jump across the break: the start of the first
    /// segment after it, minus the end of the segment before it (that segment's start plus
    /// its duration). Negative when the clock steps back, positive when it steps ahead, and
    /// about zero when it runs on across the break, as it does over a loop of the same media
    /// or a well-made splice. `None` when the playlist does not timestamp both sides.
    pub timestamp_jump: Option<SignedDuration>,
}

/// The declared gaps of one playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentGaps {
    /// Sequence number of the newest segment declared as a gap.
    pub newest_sequence: u64,
    /// How many segments the playlist declares as gaps.
    pub count: u32,
}

impl RenditionSnapshot {
    /// The typical segment duration in seconds: the mean, or the target duration when the
    /// mean is not usable.
    pub fn segment_seconds(&self) -> f64 {
        let mean = self.mean_segment_duration.as_secs_f64();
        if mean > 0.0 {
            mean
        } else {
            self.target_duration.as_secs_f64()
        }
    }

    /// The end of the newest segment on the wall clock: the live edge a player can reach.
    pub fn live_edge(&self) -> Option<Timestamp> {
        let start = self.newest_segment_start?;
        start.checked_add(self.newest_segment_duration).ok()
    }
}

/// A specification breach in a playlist that still parsed, with the line it is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecWarning {
    pub line: Option<u32>,
    pub message: String,
    /// What kind of breach it is, a stable name: the parser's code for its findings
    /// (`segment_exceeds_target`, `duplicate_tag` and so on), or the agent's
    /// [`Self::LADDER_TRUNCATED`]. It decides which check judges the warning. `None` from an
    /// agent that sends none (see [`Self::judged_by`]).
    pub code: Option<String>,
}

/// Which playlist a warning was read on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistKind {
    /// The ladder: the HLS multivariant playlist.
    Ladder,
    /// A rendition's segment list.
    Rendition,
}

impl SpecWarning {
    /// The agent's code for a ladder listing more renditions than it reads: not a breach of
    /// the specification but a limit of the probe, which keeps the endpoint degraded while it
    /// holds (`manifest_invalid`).
    pub const LADDER_TRUNCATED: &'static str = "ladder_truncated";

    /// The one check that judges this warning, read on a playlist of kind `on`, so no warning
    /// is reported twice: `segment_exceeds_target` by the check of that name, the agent's
    /// [`Self::LADDER_TRUNCATED`] by `manifest_invalid`, and anything else by `spec_breach`,
    /// a rendition's warning without a code included. A ladder's warning without a code is
    /// `manifest_invalid`'s, as every ladder warning was before the codes: an agent older than
    /// them sends its truncation warning that way, and read as a harmless breach a ladder it
    /// only partly reads would no longer keep the endpoint degraded.
    pub fn judged_by(&self, on: PlaylistKind) -> CheckKind {
        match (self.code.as_deref(), on) {
            (Some("segment_exceeds_target"), _) => CheckKind::SegmentExceedsTarget,
            (Some(Self::LADDER_TRUNCATED), _) | (None, PlaylistKind::Ladder) => {
                CheckKind::ManifestInvalid
            }
            (Some(_), _) | (None, PlaylistKind::Rendition) => CheckKind::SpecBreach,
        }
    }
}

impl fmt::Display for SpecWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// One timed download of a segment.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentSample {
    pub rendition: RenditionKey,
    pub sequence: u64,
    pub started_at: Timestamp,
    /// The segment's duration as its playlist declares it.
    pub segment_duration: SignedDuration,
    pub outcome: SampleOutcome,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SampleOutcome {
    Downloaded {
        time_to_first_byte: SignedDuration,
        total: SignedDuration,
        bytes: u64,
    },
    Failed(FetchFailure),
}

impl SegmentSample {
    /// Download time divided by segment duration. At 1.0 or more a player downloading this
    /// rendition cannot keep up with real time. `None` when the download failed or the declared
    /// duration is zero.
    pub fn speed_ratio(&self) -> Option<f64> {
        let duration = self.segment_duration.as_secs_f64();
        match &self.outcome {
            SampleOutcome::Downloaded { total, .. } if duration > 0.0 => {
                Some(total.as_secs_f64() / duration)
            }
            SampleOutcome::Downloaded { .. } | SampleOutcome::Failed(_) => None,
        }
    }
}

/// Why a request did not produce a usable response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchFailure {
    pub kind: FailureKind,
    /// Operator-facing detail, already free of secrets.
    pub detail: String,
}

impl FetchFailure {
    pub fn new(kind: FailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            write!(f, "{}", self.kind)
        } else {
            write!(f, "{}: {}", self.kind, self.detail)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The server answered with a status that is not success.
    HttpStatus(u16),
    /// A phase of the request ran out of time.
    Timeout,
    /// DNS, connection or TLS failed.
    Network,
    /// The outbound fetch policy refused the address.
    Blocked,
    /// The body exceeded its size limit.
    TooLarge,
    /// The body arrived but is not a usable playlist.
    Invalid,
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpStatus(status) => write!(f, "HTTP {status}"),
            Self::Timeout => f.write_str("timed out"),
            Self::Network => f.write_str("network error"),
            Self::Blocked => f.write_str("blocked by the fetch policy"),
            Self::TooLarge => f.write_str("response too large"),
            Self::Invalid => f.write_str("invalid playlist"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn key() -> RenditionKey {
        RenditionKey::parse("v.m3u8").unwrap()
    }

    #[test]
    fn latest_at_is_the_newest_of_every_kind_of_observation() {
        let mut obs = Observations::default();
        assert!(obs.is_empty());
        assert_eq!(obs.latest_at(), None);
        obs.ladder_reads.push(LadderRead {
            started_at: at("2026-11-23T10:00:00Z"),
            outcome: LadderOutcome::Ok(LadderSnapshot {
                renditions: vec![key()],
                spec_warnings: Vec::new(),
            }),
        });
        obs.rendition_reads.push(RenditionRead {
            rendition: key(),
            started_at: at("2026-11-23T10:00:01Z"),
            elapsed: SignedDuration::from_millis(1500),
            outcome: ReadOutcome::Failed(FetchFailure::new(FailureKind::Timeout, "")),
        });
        obs.segment_samples.push(SegmentSample {
            rendition: key(),
            sequence: 1,
            started_at: at("2026-11-23T10:00:02Z"),
            segment_duration: SignedDuration::from_secs(6),
            outcome: SampleOutcome::Failed(FetchFailure::new(FailureKind::HttpStatus(404), "")),
        });
        assert!(!obs.is_empty());
        // The read completes at 10:00:02.5, after the sample started at 10:00:02.
        assert_eq!(obs.latest_at(), Some(at("2026-11-23T10:00:02.5Z")));
    }

    #[test]
    fn speed_ratio_needs_a_download_and_a_duration() {
        let mut sample = SegmentSample {
            rendition: key(),
            sequence: 7,
            started_at: at("2026-11-23T10:00:00Z"),
            segment_duration: SignedDuration::from_secs(4),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(100),
                total: SignedDuration::from_secs(2),
                bytes: 1_000_000,
            },
        };
        assert_eq!(sample.speed_ratio(), Some(0.5));
        sample.segment_duration = SignedDuration::ZERO;
        assert_eq!(sample.speed_ratio(), None);
        sample.outcome = SampleOutcome::Failed(FetchFailure::new(FailureKind::Network, "reset"));
        assert_eq!(sample.speed_ratio(), None);
    }

    #[test]
    fn failures_read_like_an_operator_would_say_them() {
        let cases = [
            (FailureKind::HttpStatus(503), "", "HTTP 503"),
            (
                FailureKind::Timeout,
                "no first byte in 5 s",
                "timed out: no first byte in 5 s",
            ),
            (FailureKind::Network, "", "network error"),
            (FailureKind::Blocked, "", "blocked by the fetch policy"),
            (FailureKind::TooLarge, "", "response too large"),
            (FailureKind::Invalid, "line 1", "invalid playlist: line 1"),
        ];
        for (kind, detail, text) in cases {
            assert_eq!(FetchFailure::new(kind, detail).to_string(), text);
        }
        let warning = SpecWarning {
            line: Some(4),
            message: "EXTINF 6.6 rounds above the target duration 6".to_owned(),
            code: Some("segment_exceeds_target".to_owned()),
        };
        assert_eq!(
            warning.to_string(),
            "line 4: EXTINF 6.6 rounds above the target duration 6"
        );
        let whole = SpecWarning {
            line: None,
            message: "no EXT-X-VERSION".to_owned(),
            code: None,
        };
        assert_eq!(whole.to_string(), "no EXT-X-VERSION");
    }

    #[test]
    fn live_edge_is_the_end_of_the_newest_segment() {
        let mut snapshot = RenditionSnapshot {
            target_duration: SignedDuration::from_secs(6),
            newest_sequence: 10,
            segment_count: 5,
            newest_segment_duration: SignedDuration::from_secs(6),
            newest_segment_start: Some(at("2026-11-23T10:00:00Z")),
            mean_segment_duration: SignedDuration::from_secs(6),
            cadence_spread: None,
            ended: false,
            gaps: None,
            timeline_breaks: Vec::new(),
            timeline_breaks_known_from: 6,
            spec_warnings: Vec::new(),
            longest_segment_duration: Some(SignedDuration::from_secs(6)),
            skipped_segments: Some(0),
        };
        assert_eq!(snapshot.live_edge(), Some(at("2026-11-23T10:00:06Z")));
        snapshot.newest_segment_start = None;
        assert_eq!(snapshot.live_edge(), None);
    }
}

//! Observation batches: what the agents saw, and the server's receipt.
//!
//! Facts only (master plan principle 1): the agent reports what each request returned; the
//! server's state machine decides what it means. Each read and sample may carry the
//! [`RequestRecord`] behind it, already redacted by the agent's fetcher, for the request log.

use std::fmt;
use std::net::IpAddr;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use stonefly_domain::ValidationError;
use stonefly_domain::probe as domain;
use uuid::Uuid;

use crate::problem::Problem;

/// `POST /agent/v1/observations`: up to [`MAX_OBSERVATIONS_PER_BATCH`] observations from one
/// agent, grouped by endpoint.
///
/// [`MAX_OBSERVATIONS_PER_BATCH`]: crate::MAX_OBSERVATIONS_PER_BATCH
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationBatch {
    pub agent_id: Uuid,
    /// Chosen by the agent for this batch and kept when it is sent again, so a retry after an
    /// answer that was lost is recognised and not stored twice.
    pub batch_id: Uuid,
    pub reports: Vec<EndpointReport>,
}

impl ObservationBatch {
    /// Ladder reads, rendition reads and segment samples together.
    pub fn observation_count(&self) -> usize {
        self.reports
            .iter()
            .map(EndpointReport::observation_count)
            .sum()
    }

    /// Refuses a batch that reports one endpoint twice, naming both places. The server
    /// recognises a retried batch per endpoint by its batch id, so a second report of the same
    /// endpoint in the batch would be taken for a retry of the first and dropped without a
    /// word; a session sends one report per batch.
    pub fn check_endpoints(&self) -> Result<(), InvalidReport> {
        let mut seen = std::collections::HashMap::with_capacity(self.reports.len());
        for (n, report) in self.reports.iter().enumerate() {
            if let Some(first) = seen.insert(report.endpoint_id, n) {
                return Err(InvalidReport {
                    place: format!("report {}", n + 1),
                    reason: format!(
                        "endpoint {} is already reported in report {}; send one report per \
                         endpoint in a batch",
                        report.endpoint_id,
                        first + 1
                    ),
                });
            }
        }
        Ok(())
    }
}

/// The largest clock offset a report may carry, either way: a day. An agent measures its
/// offset against this server's answers, so anything larger is not a measurement, and it would
/// only feed arithmetic that can overflow.
pub const MAX_CLOCK_OFFSET: SignedDuration = SignedDuration::from_hours(24);

/// The longest duration an observation may state (a read, a download, a segment, a target
/// duration, a cadence spread): a day, far beyond any live stream, so the checks' arithmetic on
/// them (a target duration times 150, say) stays far inside a duration's range. Durations are
/// never negative.
pub const MAX_DURATION: SignedDuration = SignedDuration::from_hours(24);

/// The most bytes one request may report: 1 GiB, far above any playlist or segment the
/// agent's fetcher reads (it caps bodies), and small enough that a batch's sums and the
/// rollups' sums of them stay far inside a signed 64-bit integer.
pub const MAX_REQUEST_BYTES: u64 = 1 << 30;

/// A duration within `[0, MAX_DURATION]`, or why not.
fn bounded(name: &str, value: SignedDuration) -> Result<(), Unplaced> {
    if value.is_negative() || value > MAX_DURATION {
        Err(Unplaced(format!(
            "{name} must be between 0 and {} hours",
            MAX_DURATION.as_hours()
        )))
    } else {
        Ok(())
    }
}

/// A byte count of at most `MAX_REQUEST_BYTES`, or why not.
fn bounded_bytes(name: &str, value: u64) -> Result<(), Unplaced> {
    if value > MAX_REQUEST_BYTES {
        Err(Unplaced(format!(
            "{name} must be at most {MAX_REQUEST_BYTES}"
        )))
    } else {
        Ok(())
    }
}

impl RequestRecord {
    /// The record's numbers within their bounds: what the server sums and stores.
    fn check(&self) -> Result<(), Unplaced> {
        bounded("request elapsed", self.elapsed)?;
        if let Some(first_byte) = self.time_to_first_byte {
            bounded("request time_to_first_byte", first_byte)?;
        }
        bounded_bytes("request bytes", self.bytes)
    }
}

fn check_request(request: Option<&RequestRecord>) -> Result<(), Unplaced> {
    request.map_or(Ok(()), RequestRecord::check)
}

/// What one probe session observed since its previous report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointReport {
    pub endpoint_id: Uuid,
    /// The generation of the assignment the session runs under.
    pub generation: i64,
    /// The agent's clock minus the server's, as last measured; `None` until measured. The
    /// server places the report's observations on its own clock with it (ADR 0013).
    #[serde(default)]
    pub clock_offset: Option<SignedDuration>,
    /// Reload rounds, oldest first: the ladder read (when the round had one) and the rendition
    /// reads made together. The server stores one row per round.
    #[serde(default)]
    pub polls: Vec<Poll>,
    #[serde(default)]
    pub samples: Vec<Sample>,
}

impl EndpointReport {
    pub fn observation_count(&self) -> usize {
        let polls: usize = self
            .polls
            .iter()
            .map(|poll| usize::from(poll.ladder.is_some()) + poll.renditions.len())
            .sum();
        polls + self.samples.len()
    }

    /// The report as the domain's observations, refused with the place named when a value
    /// breaks a domain rule (a rendition key, a failure without its status). Rendition keys
    /// are taken in the form an agent makes them, so one that holds a URL or a token is
    /// stored without it ([`domain::RenditionKey::reported`]).
    pub fn observations(&self) -> Result<domain::Observations, InvalidReport> {
        if self
            .clock_offset
            .is_some_and(|offset| offset.unsigned_abs() > MAX_CLOCK_OFFSET.unsigned_abs())
        {
            return Err(InvalidReport {
                place: "clock_offset".to_owned(),
                reason: format!(
                    "must be within {} hours of the server's clock either way",
                    MAX_CLOCK_OFFSET.as_hours()
                ),
            });
        }
        let mut observations = domain::Observations {
            clock_offset: self.clock_offset,
            ..domain::Observations::default()
        };
        for (p, poll) in self.polls.iter().enumerate() {
            if let Some(ladder) = &poll.ladder {
                observations.ladder_reads.push(
                    ladder
                        .convert()
                        .map_err(|e| e.at(format!("poll {}, ladder read", p + 1)))?,
                );
            }
            for (r, read) in poll.renditions.iter().enumerate() {
                observations.rendition_reads.push(
                    read.to_domain()
                        .map_err(|e| e.at(format!("poll {}, rendition read {}", p + 1, r + 1)))?,
                );
            }
        }
        for (s, sample) in self.samples.iter().enumerate() {
            observations.segment_samples.push(
                sample
                    .to_domain()
                    .map_err(|e| e.at(format!("sample {}", s + 1)))?,
            );
        }
        Ok(observations)
    }
}

/// A report value that breaks a domain rule, with where it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{place}: {reason}")]
pub struct InvalidReport {
    pub place: String,
    pub reason: String,
}

struct Unplaced(String);

impl Unplaced {
    fn at(self, place: String) -> InvalidReport {
        InvalidReport {
            place,
            reason: self.0,
        }
    }
}

impl From<ValidationError> for Unplaced {
    fn from(err: ValidationError) -> Self {
        Self(format!("{} {}", err.field, err.reason))
    }
}

/// One reload round of an endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Poll {
    #[serde(default)]
    pub ladder: Option<LadderRead>,
    #[serde(default)]
    pub renditions: Vec<RenditionRead>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LadderRead {
    pub started_at: Timestamp,
    pub outcome: LadderOutcome,
    #[serde(default)]
    pub request: Option<RequestRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LadderOutcome {
    Ok {
        /// The rendition keys the ladder lists.
        renditions: Vec<String>,
        #[serde(default)]
        spec_warnings: Vec<SpecWarning>,
    },
    Failed(Failure),
}

impl LadderRead {
    pub fn from_domain(read: &domain::LadderRead, request: Option<RequestRecord>) -> Self {
        Self {
            started_at: read.started_at,
            outcome: match &read.outcome {
                domain::LadderOutcome::Ok(snapshot) => LadderOutcome::Ok {
                    renditions: snapshot
                        .renditions
                        .iter()
                        .map(|key| key.as_str().to_owned())
                        .collect(),
                    spec_warnings: snapshot
                        .spec_warnings
                        .iter()
                        .map(SpecWarning::from)
                        .collect(),
                },
                domain::LadderOutcome::Failed(failure) => {
                    LadderOutcome::Failed(Failure::from(failure))
                }
            },
            request,
        }
    }

    pub fn to_domain(&self) -> Result<domain::LadderRead, InvalidReport> {
        self.convert().map_err(|e| e.at("ladder read".to_owned()))
    }

    fn convert(&self) -> Result<domain::LadderRead, Unplaced> {
        check_request(self.request.as_ref())?;
        Ok(domain::LadderRead {
            started_at: self.started_at,
            outcome: match &self.outcome {
                LadderOutcome::Ok {
                    renditions,
                    spec_warnings,
                } => domain::LadderOutcome::Ok(domain::LadderSnapshot {
                    renditions: renditions
                        .iter()
                        .map(|key| domain::RenditionKey::reported(key))
                        .collect::<Result<_, _>>()?,
                    spec_warnings: spec_warnings.iter().map(SpecWarning::to_domain).collect(),
                }),
                LadderOutcome::Failed(failure) => {
                    domain::LadderOutcome::Failed(failure.to_domain()?)
                }
            },
        })
    }
}

/// One reload of one rendition's segment list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenditionRead {
    /// The rendition's key: the last two segments of its URI's path, with any that may carry
    /// a credential replaced (`RenditionKey::from_uri`). The server stores a key that holds a
    /// URL or a token without it (`RenditionKey::reported`).
    pub rendition: String,
    pub started_at: Timestamp,
    pub elapsed: SignedDuration,
    pub outcome: ReadOutcome,
    #[serde(default)]
    pub request: Option<RequestRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOutcome {
    Ok(Snapshot),
    Failed(Failure),
}

impl RenditionRead {
    pub fn from_domain(read: &domain::RenditionRead, request: Option<RequestRecord>) -> Self {
        Self {
            rendition: read.rendition.as_str().to_owned(),
            started_at: read.started_at,
            elapsed: read.elapsed,
            outcome: match &read.outcome {
                domain::ReadOutcome::Ok(snapshot) => ReadOutcome::Ok(Snapshot::from(snapshot)),
                domain::ReadOutcome::Failed(failure) => ReadOutcome::Failed(Failure::from(failure)),
            },
            request,
        }
    }

    fn to_domain(&self) -> Result<domain::RenditionRead, Unplaced> {
        bounded("elapsed", self.elapsed)?;
        if let ReadOutcome::Ok(snapshot) = &self.outcome {
            snapshot.check()?;
        }
        check_request(self.request.as_ref())?;
        Ok(domain::RenditionRead {
            rendition: domain::RenditionKey::reported(&self.rendition)?,
            started_at: self.started_at,
            elapsed: self.elapsed,
            outcome: match &self.outcome {
                ReadOutcome::Ok(snapshot) => domain::ReadOutcome::Ok(snapshot.to_domain()),
                ReadOutcome::Failed(failure) => domain::ReadOutcome::Failed(failure.to_domain()?),
            },
        })
    }
}

/// What a successful read of a rendition showed, reduced to what the checks need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub target_duration: SignedDuration,
    pub newest_sequence: u64,
    pub segment_count: u32,
    pub newest_segment_duration: SignedDuration,
    #[serde(default)]
    pub newest_segment_start: Option<Timestamp>,
    pub mean_segment_duration: SignedDuration,
    #[serde(default)]
    pub cadence_spread: Option<SignedDuration>,
    pub ended: bool,
    #[serde(default)]
    pub gaps: Option<Gaps>,
    /// Where the playlist says its timeline breaks (HLS `EXT-X-DISCONTINUITY`), oldest first.
    /// Absent or empty when it signals none.
    #[serde(default)]
    pub timeline_breaks: Vec<TimelineBreak>,
    /// The oldest segment from which `timeline_breaks` is complete: the read cannot tell
    /// whether the timeline breaks before an older one. Required, because no default is safe:
    /// too low hides a clock step the read could not see, too high restarts the live edge's
    /// measurement on every read.
    pub timeline_breaks_known_from: u64,
    #[serde(default)]
    pub spec_warnings: Vec<SpecWarning>,
    /// The longest `EXTINF` the read lists. Absent from older agents: the checks that need it
    /// read unknown.
    #[serde(default)]
    pub longest_segment_duration: Option<SignedDuration>,
    /// Segments a delta update left out before the first one it lists (`EXT-X-SKIP`), 0 for
    /// a whole playlist. Absent from older agents: the playlist's window is then unknown.
    #[serde(default)]
    pub skipped_segments: Option<u64>,
}

/// The segments a playlist declares as having no media (HLS `EXT-X-GAP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gaps {
    pub newest_sequence: u64,
    pub count: u32,
}

/// A point where the playlist says its timeline breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineBreak {
    /// Sequence number of the first segment after the break.
    pub sequence: u64,
    /// The start of the first segment after the break minus the end of the one before it, by
    /// their `EXT-X-PROGRAM-DATE-TIME`; absent when the playlist does not timestamp both sides.
    #[serde(default)]
    pub timestamp_jump: Option<SignedDuration>,
}

impl From<&domain::TimelineBreak> for TimelineBreak {
    fn from(signalled: &domain::TimelineBreak) -> Self {
        Self {
            sequence: signalled.sequence,
            timestamp_jump: signalled.timestamp_jump,
        }
    }
}

impl TimelineBreak {
    fn to_domain(self) -> domain::TimelineBreak {
        domain::TimelineBreak {
            sequence: self.sequence,
            timestamp_jump: self.timestamp_jump,
        }
    }
}

impl From<&domain::RenditionSnapshot> for Snapshot {
    fn from(snapshot: &domain::RenditionSnapshot) -> Self {
        Self {
            target_duration: snapshot.target_duration,
            newest_sequence: snapshot.newest_sequence,
            segment_count: snapshot.segment_count,
            newest_segment_duration: snapshot.newest_segment_duration,
            newest_segment_start: snapshot.newest_segment_start,
            mean_segment_duration: snapshot.mean_segment_duration,
            cadence_spread: snapshot.cadence_spread,
            ended: snapshot.ended,
            gaps: snapshot.gaps.map(|gaps| Gaps {
                newest_sequence: gaps.newest_sequence,
                count: gaps.count,
            }),
            timeline_breaks: snapshot
                .timeline_breaks
                .iter()
                .map(TimelineBreak::from)
                .collect(),
            timeline_breaks_known_from: snapshot.timeline_breaks_known_from,
            spec_warnings: snapshot
                .spec_warnings
                .iter()
                .map(SpecWarning::from)
                .collect(),
            longest_segment_duration: snapshot.longest_segment_duration,
            skipped_segments: snapshot.skipped_segments,
        }
    }
}

impl Snapshot {
    /// The snapshot's durations within their bounds. Timeline jumps are not bounded: two
    /// program date-times can be any distance apart, and the checks compare their magnitude
    /// only.
    fn check(&self) -> Result<(), Unplaced> {
        bounded("target_duration", self.target_duration)?;
        bounded("newest_segment_duration", self.newest_segment_duration)?;
        bounded("mean_segment_duration", self.mean_segment_duration)?;
        if let Some(spread) = self.cadence_spread {
            bounded("cadence_spread", spread)?;
        }
        if let Some(longest) = self.longest_segment_duration {
            bounded("longest_segment_duration", longest)?;
        }
        Ok(())
    }

    pub fn to_domain(&self) -> domain::RenditionSnapshot {
        domain::RenditionSnapshot {
            target_duration: self.target_duration,
            newest_sequence: self.newest_sequence,
            segment_count: self.segment_count,
            newest_segment_duration: self.newest_segment_duration,
            newest_segment_start: self.newest_segment_start,
            mean_segment_duration: self.mean_segment_duration,
            cadence_spread: self.cadence_spread,
            ended: self.ended,
            gaps: self.gaps.map(|gaps| domain::SegmentGaps {
                newest_sequence: gaps.newest_sequence,
                count: gaps.count,
            }),
            timeline_breaks: self
                .timeline_breaks
                .iter()
                .copied()
                .map(TimelineBreak::to_domain)
                .collect(),
            timeline_breaks_known_from: self.timeline_breaks_known_from,
            spec_warnings: self
                .spec_warnings
                .iter()
                .map(SpecWarning::to_domain)
                .collect(),
            longest_segment_duration: self.longest_segment_duration,
            skipped_segments: self.skipped_segments,
        }
    }
}

/// A specification breach in a playlist that still parsed, with its line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecWarning {
    #[serde(default)]
    pub line: Option<u32>,
    pub message: String,
    /// What kind of breach: the parser's code, or the agent's `ladder_truncated`. It decides
    /// which check judges the warning. Absent from older agents: a rendition's warning without
    /// one is judged by `spec_breach` (an advisory), a ladder's by `manifest_invalid`
    /// (degraded), because an older agent sends its truncation warning that way. An agent that
    /// leaves the code off a ladder breach players tolerate keeps the stream degraded.
    #[serde(default)]
    pub code: Option<String>,
}

impl From<&domain::SpecWarning> for SpecWarning {
    fn from(warning: &domain::SpecWarning) -> Self {
        Self {
            line: warning.line,
            message: warning.message.clone(),
            code: warning.code.clone(),
        }
    }
}

impl SpecWarning {
    fn to_domain(&self) -> domain::SpecWarning {
        domain::SpecWarning {
            line: self.line,
            message: self.message.clone(),
            code: self.code.as_deref().and_then(plain_code),
        }
    }
}

/// The longest warning code kept.
const MAX_CODE_LENGTH: usize = 64;

/// A warning's code as the server keeps it: a plain lowercase name (`[a-z][a-z0-9_]*`, at most
/// [`MAX_CODE_LENGTH`] characters), or none. The code decides which check judges the warning
/// and is stored with it, so anything else an agent puts there (a typo, a token from a broken
/// agent) is dropped, and the warning is judged as one without a code: by `spec_breach` on a
/// rendition, by `manifest_invalid` (degraded) on the ladder.
fn plain_code(code: &str) -> Option<String> {
    let mut chars = code.chars();
    let plain = code.len() <= MAX_CODE_LENGTH
        && chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    plain.then(|| code.to_owned())
}

/// One timed download of a segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub rendition: String,
    pub sequence: u64,
    pub started_at: Timestamp,
    /// The segment's duration as its playlist declares it.
    pub segment_duration: SignedDuration,
    pub outcome: SampleOutcome,
    #[serde(default)]
    pub request: Option<RequestRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleOutcome {
    Downloaded {
        time_to_first_byte: SignedDuration,
        total: SignedDuration,
        bytes: u64,
    },
    Failed(Failure),
}

impl Sample {
    pub fn from_domain(sample: &domain::SegmentSample, request: Option<RequestRecord>) -> Self {
        Self {
            rendition: sample.rendition.as_str().to_owned(),
            sequence: sample.sequence,
            started_at: sample.started_at,
            segment_duration: sample.segment_duration,
            outcome: match &sample.outcome {
                domain::SampleOutcome::Downloaded {
                    time_to_first_byte,
                    total,
                    bytes,
                } => SampleOutcome::Downloaded {
                    time_to_first_byte: *time_to_first_byte,
                    total: *total,
                    bytes: *bytes,
                },
                domain::SampleOutcome::Failed(failure) => {
                    SampleOutcome::Failed(Failure::from(failure))
                }
            },
            request,
        }
    }

    fn to_domain(&self) -> Result<domain::SegmentSample, Unplaced> {
        bounded("segment_duration", self.segment_duration)?;
        if let SampleOutcome::Downloaded {
            time_to_first_byte,
            total,
            bytes,
        } = &self.outcome
        {
            bounded("time_to_first_byte", *time_to_first_byte)?;
            bounded("total", *total)?;
            bounded_bytes("bytes", *bytes)?;
        }
        check_request(self.request.as_ref())?;
        Ok(domain::SegmentSample {
            rendition: domain::RenditionKey::reported(&self.rendition)?,
            sequence: self.sequence,
            started_at: self.started_at,
            segment_duration: self.segment_duration,
            outcome: match &self.outcome {
                SampleOutcome::Downloaded {
                    time_to_first_byte,
                    total,
                    bytes,
                } => domain::SampleOutcome::Downloaded {
                    time_to_first_byte: *time_to_first_byte,
                    total: *total,
                    bytes: *bytes,
                },
                SampleOutcome::Failed(failure) => {
                    domain::SampleOutcome::Failed(failure.to_domain()?)
                }
            },
        })
    }
}

/// Why a request produced no usable response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailureKind,
    /// The HTTP status, for `http_status` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Operator-facing detail, already free of secrets.
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    HttpStatus,
    Timeout,
    Network,
    Blocked,
    TooLarge,
    Invalid,
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HttpStatus => "http_status",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Blocked => "blocked",
            Self::TooLarge => "too_large",
            Self::Invalid => "invalid",
        })
    }
}

impl From<&domain::FetchFailure> for Failure {
    fn from(failure: &domain::FetchFailure) -> Self {
        let (kind, status) = match failure.kind {
            domain::FailureKind::HttpStatus(status) => (FailureKind::HttpStatus, Some(status)),
            domain::FailureKind::Timeout => (FailureKind::Timeout, None),
            domain::FailureKind::Network => (FailureKind::Network, None),
            domain::FailureKind::Blocked => (FailureKind::Blocked, None),
            domain::FailureKind::TooLarge => (FailureKind::TooLarge, None),
            domain::FailureKind::Invalid => (FailureKind::Invalid, None),
        };
        Self {
            kind,
            status,
            detail: failure.detail.clone(),
        }
    }
}

impl Failure {
    fn to_domain(&self) -> Result<domain::FetchFailure, Unplaced> {
        let kind = match (self.kind, self.status) {
            (FailureKind::HttpStatus, Some(status)) => domain::FailureKind::HttpStatus(status),
            (FailureKind::HttpStatus, None) => {
                return Err(Unplaced(
                    "an http_status failure needs its status".to_owned(),
                ));
            }
            (FailureKind::Timeout, _) => domain::FailureKind::Timeout,
            (FailureKind::Network, _) => domain::FailureKind::Network,
            (FailureKind::Blocked, _) => domain::FailureKind::Blocked,
            (FailureKind::TooLarge, _) => domain::FailureKind::TooLarge,
            (FailureKind::Invalid, _) => domain::FailureKind::Invalid,
        };
        Ok(domain::FetchFailure::new(kind, self.detail.clone()))
    }
}

/// The request behind an observation, for the request log: what was asked, where it was
/// answered from, how fast, and the allowlisted response headers. Redacted by the agent's
/// fetcher before it leaves the agent; header values the agent sent are never recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRecord {
    /// The URL asked for, with secret query values replaced by `REDACTED`.
    pub url: String,
    /// The final status, when a response arrived.
    #[serde(default)]
    pub status: Option<u16>,
    /// The address that answered: which edge served it.
    #[serde(default)]
    pub server_ip: Option<IpAddr>,
    #[serde(default)]
    pub time_to_first_byte: Option<SignedDuration>,
    pub elapsed: SignedDuration,
    /// Body bytes read, after decompression.
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub headers: Vec<Header>,
    #[serde(default)]
    pub redirects: Vec<Redirect>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redirect {
    pub status: u16,
    /// Redacted like the request's URL.
    pub to: String,
}

/// The answer to a batch every report of which was taken (200).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReceipt {
    /// Endpoints whose reports were stored and judged.
    #[serde(default)]
    pub stored: Vec<Uuid>,
    /// Endpoints whose report this batch id had already delivered: nothing stored again.
    #[serde(default)]
    pub duplicates: Vec<Uuid>,
    /// Observations dropped for being more than five minutes old on the server's clock (their
    /// time corrected by the report's `clock_offset`).
    #[serde(default)]
    pub refused_too_old: u32,
    /// Observations dropped for being more than 30 seconds in the future on the server's
    /// clock (a rendition read by when it completes, since it is judged then): the agent's
    /// clock is wrong and its offset does not say so, or a read's elapsed time is.
    #[serde(default)]
    pub refused_too_new: u32,
}

/// An endpoint whose report was refused because its session no longer holds the assignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FencedEndpoint {
    pub endpoint_id: Uuid,
    /// The generation now current, `None` when the endpoint is assigned to nobody (deleted,
    /// disabled, or between owners).
    #[serde(default)]
    pub current_generation: Option<i64>,
}

/// The 409 answer when at least one report came from a session that no longer holds its
/// assignment: a problem document (`code` `stale_generation`) that also lists the fenced
/// endpoints and the receipt for the rest of the batch, which was stored. The agent stops the
/// fenced sessions, drops their observations, and treats everything else as delivered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleGeneration {
    #[serde(flatten)]
    pub problem: Problem,
    pub fenced: Vec<FencedEndpoint>,
    pub receipt: BatchReceipt,
}

impl StaleGeneration {
    pub fn new(fenced: Vec<FencedEndpoint>, receipt: BatchReceipt) -> Self {
        Self {
            problem: Problem::new(
                409,
                "stale_generation",
                "these endpoints are no longer assigned to this session; stop their sessions. \
                 The rest of the batch was stored.",
            ),
            fenced,
            receipt,
        }
    }
}

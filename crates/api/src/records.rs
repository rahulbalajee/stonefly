//! The agents' records as the public API shows them: the request behind each read, reads of a
//! ladder and of a rendition, a failure, and a probe test's result. Stored as the agent sent
//! them (the agent protocol's types, as JSON) and scrubbed of the endpoint's secret values by
//! the application; decoded here into schemas of their own so the console gets typed fields.
//! Durations are milliseconds, as everywhere else in this API.
//!
//! A record this build cannot decode, which only a newer agent protocol could have written, is
//! left out with a warning rather than failing the whole read.

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use stonefly_protocol as protocol;
use utoipa::ToSchema;

/// A duration in milliseconds, with the fraction.
fn ms(duration: SignedDuration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// `value` as the protocol type it was stored as; `None`, logged, when it is not one.
pub(crate) fn decode<T: DeserializeOwned>(what: &'static str, value: Value) -> Option<T> {
    match serde_json::from_value(value) {
        Ok(decoded) => Some(decoded),
        Err(err) => {
            tracing::warn!(record = what, error = %err, "a stored agent record does not decode; left out");
            None
        }
    }
}

/// How a request or a read failed.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = FetchFailureKind)]
pub(crate) enum FailureKindDto {
    /// The server answered with an error status (`status`).
    HttpStatus,
    Timeout,
    /// DNS, connection or TLS.
    Network,
    /// The fetch policy refused the address or the redirect.
    Blocked,
    /// The body was larger than allowed.
    TooLarge,
    /// The body could not be read as what it should be.
    Invalid,
}

impl From<protocol::FailureKind> for FailureKindDto {
    fn from(kind: protocol::FailureKind) -> Self {
        match kind {
            protocol::FailureKind::HttpStatus => Self::HttpStatus,
            protocol::FailureKind::Timeout => Self::Timeout,
            protocol::FailureKind::Network => Self::Network,
            protocol::FailureKind::Blocked => Self::Blocked,
            protocol::FailureKind::TooLarge => Self::TooLarge,
            protocol::FailureKind::Invalid => Self::Invalid,
        }
    }
}

/// Why a request produced no usable response.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = FetchFailure)]
pub(crate) struct FailureDto {
    kind: FailureKindDto,
    /// The HTTP status, for `http_status` only.
    status: Option<u16>,
    /// What went wrong, in words.
    detail: String,
}

impl From<protocol::Failure> for FailureDto {
    fn from(failure: protocol::Failure) -> Self {
        Self {
            kind: failure.kind.into(),
            status: failure.status,
            detail: failure.detail,
        }
    }
}

/// A response header kept for the request log (cache status, age, the serving edge).
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ResponseHeader)]
pub(crate) struct HeaderDto {
    name: String,
    value: String,
}

/// A redirect the request followed.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Redirect)]
pub(crate) struct RedirectDto {
    status: u16,
    /// Where it pointed, redacted like the request's URL.
    to: String,
}

/// The request behind a read or a download: what was asked, which edge answered, how fast, and
/// the response headers kept. Secret values are replaced by `REDACTED`; the request headers
/// sent are never recorded.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = RequestRecord)]
pub(crate) struct RequestRecordDto {
    url: String,
    /// The final status, when a response arrived.
    status: Option<u16>,
    /// The address that answered: which edge served it.
    server_ip: Option<String>,
    time_to_first_byte_ms: Option<f64>,
    elapsed_ms: f64,
    /// Body bytes read, after decompression.
    bytes: u64,
    headers: Vec<HeaderDto>,
    redirects: Vec<RedirectDto>,
}

impl From<protocol::RequestRecord> for RequestRecordDto {
    fn from(record: protocol::RequestRecord) -> Self {
        Self {
            url: record.url,
            status: record.status,
            server_ip: record.server_ip.map(|ip| ip.to_string()),
            time_to_first_byte_ms: record.time_to_first_byte.map(ms),
            elapsed_ms: ms(record.elapsed),
            bytes: record.bytes,
            headers: record
                .headers
                .into_iter()
                .map(|header| HeaderDto {
                    name: header.name,
                    value: header.value,
                })
                .collect(),
            redirects: record
                .redirects
                .into_iter()
                .map(|redirect| RedirectDto {
                    status: redirect.status,
                    to: redirect.to,
                })
                .collect(),
        }
    }
}

/// A breach of the playlist specification that players tolerate, with its line.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = SpecWarning)]
pub(crate) struct SpecWarningDto {
    line: Option<u32>,
    message: String,
}

impl From<protocol::SpecWarning> for SpecWarningDto {
    fn from(warning: protocol::SpecWarning) -> Self {
        Self {
            line: warning.line,
            message: warning.message,
        }
    }
}

fn warnings(list: Vec<protocol::SpecWarning>) -> Vec<SpecWarningDto> {
    list.into_iter().map(SpecWarningDto::from).collect()
}

/// A read of the ladder (the multivariant playlist).
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = LadderRead)]
pub(crate) struct LadderReadDto {
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    started_at: Timestamp,
    /// The rendition keys it lists; empty when it failed.
    renditions: Vec<String>,
    spec_warnings: Vec<SpecWarningDto>,
    /// Why it failed; null when it was read.
    failure: Option<FailureDto>,
    request: Option<RequestRecordDto>,
}

impl From<protocol::LadderRead> for LadderReadDto {
    fn from(read: protocol::LadderRead) -> Self {
        let (renditions, spec_warnings, failure) = match read.outcome {
            protocol::LadderOutcome::Ok {
                renditions,
                spec_warnings,
            } => (renditions, warnings(spec_warnings), None),
            protocol::LadderOutcome::Failed(failure) => {
                (Vec::new(), Vec::new(), Some(failure.into()))
            }
        };
        Self {
            started_at: read.started_at,
            renditions,
            spec_warnings,
            failure,
            request: read.request.map(RequestRecordDto::from),
        }
    }
}

/// Segments a playlist declares as having no media (HLS `EXT-X-GAP`).
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = SegmentGaps)]
pub(crate) struct GapsDto {
    newest_sequence: u64,
    count: u32,
}

/// Where a playlist says its timeline breaks (HLS `EXT-X-DISCONTINUITY`).
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = TimelineBreak)]
pub(crate) struct TimelineBreakDto {
    /// The first segment after the break.
    sequence: u64,
    /// The start of that segment minus the end of the one before it; null when the playlist
    /// does not timestamp both.
    timestamp_jump_ms: Option<f64>,
}

/// What a successful read of a rendition's playlist showed.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = PlaylistSnapshot)]
pub(crate) struct SnapshotDto {
    target_duration_ms: f64,
    newest_sequence: u64,
    segment_count: u32,
    newest_segment_duration_ms: f64,
    /// RFC 3339, UTC, from the playlist's program date-time; null without one.
    #[schema(value_type = Option<String>, format = DateTime)]
    newest_segment_start: Option<Timestamp>,
    mean_segment_duration_ms: f64,
    /// The longest minus the shortest segment duration listed, leaving out segments next to a
    /// discontinuity; null with fewer than two.
    cadence_spread_ms: Option<f64>,
    /// The playlist is closed (`EXT-X-ENDLIST`).
    ended: bool,
    gaps: Option<GapsDto>,
    timeline_breaks: Vec<TimelineBreakDto>,
    /// The oldest segment from which `timeline_breaks` is complete.
    timeline_breaks_known_from: u64,
    spec_warnings: Vec<SpecWarningDto>,
}

impl From<protocol::Snapshot> for SnapshotDto {
    fn from(snapshot: protocol::Snapshot) -> Self {
        Self {
            target_duration_ms: ms(snapshot.target_duration),
            newest_sequence: snapshot.newest_sequence,
            segment_count: snapshot.segment_count,
            newest_segment_duration_ms: ms(snapshot.newest_segment_duration),
            newest_segment_start: snapshot.newest_segment_start,
            mean_segment_duration_ms: ms(snapshot.mean_segment_duration),
            cadence_spread_ms: snapshot.cadence_spread.map(ms),
            ended: snapshot.ended,
            gaps: snapshot.gaps.map(|gaps| GapsDto {
                newest_sequence: gaps.newest_sequence,
                count: gaps.count,
            }),
            timeline_breaks: snapshot
                .timeline_breaks
                .into_iter()
                .map(|signalled| TimelineBreakDto {
                    sequence: signalled.sequence,
                    timestamp_jump_ms: signalled.timestamp_jump.map(ms),
                })
                .collect(),
            timeline_breaks_known_from: snapshot.timeline_breaks_known_from,
            spec_warnings: warnings(snapshot.spec_warnings),
        }
    }
}

/// One reload of one rendition's playlist.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = RenditionRead)]
pub(crate) struct RenditionReadDto {
    /// The rendition's key: the last two segments of its URI's path, any that may carry a credential shown as REDACTED.
    rendition: String,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    started_at: Timestamp,
    elapsed_ms: f64,
    /// What the playlist showed; null when the read failed.
    playlist: Option<SnapshotDto>,
    /// Why it failed; null when it was read.
    failure: Option<FailureDto>,
    request: Option<RequestRecordDto>,
}

impl From<protocol::RenditionRead> for RenditionReadDto {
    fn from(read: protocol::RenditionRead) -> Self {
        let (playlist, failure) = match read.outcome {
            protocol::ReadOutcome::Ok(snapshot) => (Some(snapshot.into()), None),
            protocol::ReadOutcome::Failed(failure) => (None, Some(failure.into())),
        };
        Self {
            rendition: read.rendition,
            started_at: read.started_at,
            elapsed_ms: ms(read.elapsed),
            playlist,
            failure,
            request: read.request.map(RequestRecordDto::from),
        }
    }
}

/// A rendition a probe test found in the ladder.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = RenditionSummary)]
pub(crate) struct RenditionSummaryDto {
    key: String,
    /// Bits per second, as the ladder declares it.
    bandwidth: Option<u64>,
    /// `1280x720`.
    resolution: Option<String>,
    codecs: Option<String>,
}

/// What a tested URL turned out to be.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ProbeTestFindings)]
pub(crate) struct FindingsDto {
    /// `ladder` (a multivariant playlist) or `rendition` (a media playlist).
    manifest: String,
    renditions: Vec<RenditionSummaryDto>,
    target_duration_ms: Option<f64>,
    /// No end-of-stream marker: a live stream.
    live: Option<bool>,
    /// Whether segments carry wall-clock timestamps, which the live-edge check needs.
    program_date_time: Option<bool>,
    /// `none`, or the encryption method the playlist declares.
    encryption: Option<String>,
    /// Breaches of the specification that players tolerate.
    diagnostics: Vec<SpecWarningDto>,
    /// Advice in words, such as a server-side ad insertion URL that would open an ad session
    /// on every reload.
    notes: Vec<String>,
}

/// What the agent found when it ran a probe test.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ProbeTestResult)]
pub(crate) struct ProbeTestResultDto {
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    started_at: Timestamp,
    /// Every request the test made, in order.
    requests: Vec<RequestRecordDto>,
    /// What the URL is; null when the test failed.
    findings: Option<FindingsDto>,
    /// Why the test failed; null when it succeeded.
    failure: Option<FailureDto>,
}

impl From<protocol::ProbeTestResult> for ProbeTestResultDto {
    fn from(result: protocol::ProbeTestResult) -> Self {
        let (findings, failure) = match result.outcome {
            protocol::ProbeTestOutcome::Ok(found) => (
                Some(FindingsDto {
                    manifest: found.manifest,
                    renditions: found
                        .renditions
                        .into_iter()
                        .map(|summary| RenditionSummaryDto {
                            key: summary.key,
                            bandwidth: summary.bandwidth,
                            resolution: summary.resolution,
                            codecs: summary.codecs,
                        })
                        .collect(),
                    target_duration_ms: found.target_duration.map(ms),
                    live: found.live,
                    program_date_time: found.program_date_time,
                    encryption: found.encryption,
                    diagnostics: warnings(found.diagnostics),
                    notes: found.notes,
                }),
                None,
            ),
            protocol::ProbeTestOutcome::Failed(failure) => (None, Some(failure.into())),
        };
        Self {
            started_at: result.started_at,
            requests: result
                .requests
                .into_iter()
                .map(RequestRecordDto::from)
                .collect(),
            findings,
            failure,
        }
    }
}

pub(crate) fn ladder(value: Value) -> Option<LadderReadDto> {
    decode::<protocol::LadderRead>("ladder read", value).map(LadderReadDto::from)
}

pub(crate) fn rendition(value: Value) -> Option<RenditionReadDto> {
    decode::<protocol::RenditionRead>("rendition read", value).map(RenditionReadDto::from)
}

pub(crate) fn request(value: Value) -> Option<RequestRecordDto> {
    decode::<protocol::RequestRecord>("request", value).map(RequestRecordDto::from)
}

pub(crate) fn failure(value: Value) -> Option<FailureDto> {
    decode::<protocol::Failure>("failure", value).map(FailureDto::from)
}

pub(crate) fn probe_test_result(value: Value) -> Option<ProbeTestResultDto> {
    decode::<protocol::ProbeTestResult>("probe test result", value).map(ProbeTestResultDto::from)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use serde_json::json;

    use super::*;

    #[test]
    fn a_record_this_build_cannot_read_is_left_out() {
        assert!(ladder(json!({ "url": "https://cdn.example.com/a.m3u8" })).is_none());
        assert!(failure(json!({ "kind": "eaten_by_a_grue", "detail": "" })).is_none());
        let read = failure(json!({ "kind": "http_status", "status": 403, "detail": "forbidden" }))
            .unwrap();
        assert_eq!(read.status, Some(403));
    }
}

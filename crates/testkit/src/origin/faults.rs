//! The faults the control API injects.
//!
//! [`Fault`] is a closed set. What a fault does is decided in exhaustive matches here
//! (`Fault::contribute`, `Fault::freezes`, `Fault::slot`, `Fault::validate`, `Fault::kind`)
//! and clippy denies wildcard arms, so a new fault is a new variant and the compiler lists
//! every place that must decide what it does.

use std::fmt;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::config::{Name, StreamConfig};

const MAX_DELAY: SignedDuration = SignedDuration::from_secs(60);
const MAX_SKEW: SignedDuration = SignedDuration::from_hours(24);
const MAX_JUMP: i64 = 1_000_000_000;
const MAX_TOKEN_LENGTH: usize = 128;

/// One injected fault, as the control API takes it: a JSON object whose `kind` names the
/// variant, for example `{"kind": "http_status", "target": "segment", "status": 503}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fault {
    /// Media playlists stop advancing, as when the encoder stops feeding the packager.
    /// Cleared, the playlists return to the wall-clock window at once. The media is
    /// continuous across it (segment `n` is file `n mod L` of the loop, which follows file
    /// `n - 1`), so there is no `EXT-X-DISCONTINUITY`: nothing the fault leaves behind may
    /// change the playlists, because a restarted origin would not know of it. The segments of
    /// the frozen playlist stay available for their duration plus the playlist's (RFC 8216
    /// section 6.2.2).
    ///
    /// Written `Stall {}` rather than `Stall` because serde checks unknown fields only on
    /// struct variants: `{"kind": "stall", "for": "10s"}` must be refused, not taken as a
    /// stall that never ends.
    Stall {},

    /// Requests for `target` answer `status` (400 to 599). `rendition` narrows a media or
    /// segment target to one rendition, the case of one failing rendition in a ladder.
    HttpStatus {
        target: Target,
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Segment responses wait `delay` (more than zero, at most 60 s) before answering, so
    /// time to first byte and download time grow. `rendition` narrows it to one rendition.
    SlowSegments {
        delay: SignedDuration,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// The multivariant playlist leaves `rendition` out. Its media playlist still answers, as
    /// when a packager drops a rendition from the ladder.
    DropRendition { rendition: Name },

    /// Media playlists end with `EXT-X-ENDLIST` and stop advancing, as when an event is over.
    /// Cleared, the stream resumes as after a stall.
    EndList {},

    /// Media sequence numbers shift by `by`, forwards or backwards, as when a packager fails
    /// over to one with another counter. Program date times do not move. Cleared, the
    /// numbers shift back.
    SequenceJump { by: i64 },

    /// `EXT-X-PROGRAM-DATE-TIME` runs `by` ahead of the timeline (behind when negative): a
    /// step of the encoder's clock, as when it is set by hand or resynchronised. Every listed
    /// segment moves at once, and the offset then stays constant. At most 24 h either way.
    PdtSkew { by: SignedDuration },

    /// Every request needs `Authorization: Bearer <token>` or the query parameter
    /// `token=<token>`, and answers 403 without. A playlist fetched with the query parameter
    /// carries it on its URIs, as CDN token propagation does, so players can follow it.
    RequireToken { token: Token },

    /// Media playlists come from a cache in front of the origin that refills every `ttl`, as
    /// a CDN edge does: each one is the playlist as it stood at the latest fill, with an `Age`
    /// header. Fills fall at the stream's epoch plus whole multiples of `ttl`, and the cache
    /// starts with a fill when the fault is applied, so what a playlist shows is a function of
    /// the clock alone: the same on every replica, however many clients poll, and never going
    /// back. `ttl` is at most the playlist's duration (`window` segments), so every segment a
    /// cached copy lists can still be fetched. A `ttl` up to about two target durations is the
    /// apparent stall the probe's 2.5 target duration tolerance exists for.
    StaleCache { ttl: SignedDuration },
}

impl Fault {
    /// Every `kind` the control API knows, in declaration order.
    pub const KINDS: [&'static str; 9] = [
        "stall",
        "http_status",
        "slow_segments",
        "drop_rendition",
        "end_list",
        "sequence_jump",
        "pdt_skew",
        "require_token",
        "stale_cache",
    ];
}

/// Which requests an [`Fault::HttpStatus`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// The multivariant playlist; `master` is accepted too, the name most people use.
    #[serde(alias = "master")]
    Multivariant,
    Media,
    Segment,
}

/// The token a [`Fault::RequireToken`] demands. Limited to the characters a URL query can
/// carry unescaped, so the token propagated onto playlist URIs needs no encoding. It is
/// written as `REDACTED` wherever it is shown, in the control API's answers and in logs.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Token(String);

impl Token {
    pub fn new(raw: &str) -> Result<Self, String> {
        let unreserved = raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'));
        if raw.is_empty() || raw.len() > MAX_TOKEN_LENGTH || !unreserved {
            return Err(format!(
                "a token is 1 to {MAX_TOKEN_LENGTH} characters of A-Z, a-z, 0-9, '-', '.', '_' \
                 or '~'"
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    pub(crate) fn matches(&self, presented: &str) -> bool {
        self.0 == presented
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Token {
    type Error = String;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(&raw)
    }
}

impl Serialize for Token {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("REDACTED")
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(REDACTED)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FaultError {
    #[error("no stream named {0:?}")]
    UnknownStream(String),

    #[error("no fault kind named {0:?}")]
    UnknownKind(String),

    #[error("invalid fault: {0}")]
    Invalid(String),
}

/// A fault in force, with when it was applied.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActiveFault {
    #[serde(flatten)]
    pub fault: Fault,
    pub applied_at: Timestamp,
}

/// What a request asks for, as far as faults care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request<'r> {
    Multivariant,
    Media(&'r str),
    Segment(&'r str),
}

impl<'r> Request<'r> {
    fn target(self) -> Target {
        match self {
            Self::Multivariant => Target::Multivariant,
            Self::Media(_) => Target::Media,
            Self::Segment(_) => Target::Segment,
        }
    }

    fn rendition(self) -> Option<&'r str> {
        match self {
            Self::Multivariant => None,
            Self::Media(rendition) | Self::Segment(rendition) => Some(rendition),
        }
    }
}

/// A [`Fault::StaleCache`] in force: its refill period and when it was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stale {
    pub(crate) ttl: SignedDuration,
    pub(crate) since: Timestamp,
}

/// What the faults in force do to one request.
#[derive(Debug, Default)]
pub(crate) struct Effects<'f> {
    pub(crate) token: Option<&'f Token>,
    pub(crate) status: Option<u16>,
    pub(crate) delay: Option<SignedDuration>,
    pub(crate) dropped: Vec<&'f Name>,
    pub(crate) end_list: bool,
    pub(crate) sequence_offset: i64,
    pub(crate) pdt_skew: SignedDuration,
    pub(crate) stale: Option<Stale>,
}

impl<'f> Effects<'f> {
    /// Folds the faults in the order they were applied, so a later one wins where two
    /// overlap (a status for every rendition, then one for a single rendition).
    pub(crate) fn of(faults: &'f [ActiveFault], request: Request<'_>) -> Self {
        let mut effects = Self::default();
        for active in faults {
            active
                .fault
                .contribute(request, active.applied_at, &mut effects);
        }
        effects
    }
}

/// Faults with the same slot replace each other: a second stall is still one stall, and a
/// second status on segments of `720p` replaces the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot<'f> {
    kind: &'static str,
    target: Option<Target>,
    rendition: Option<&'f Name>,
}

impl Fault {
    /// The `kind` the control API names it by.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Stall {} => "stall",
            Self::HttpStatus { .. } => "http_status",
            Self::SlowSegments { .. } => "slow_segments",
            Self::DropRendition { .. } => "drop_rendition",
            Self::EndList {} => "end_list",
            Self::SequenceJump { .. } => "sequence_jump",
            Self::PdtSkew { .. } => "pdt_skew",
            Self::RequireToken { .. } => "require_token",
            Self::StaleCache { .. } => "stale_cache",
        }
    }

    /// Whether the fault holds the playlists still while it is in force.
    pub(crate) fn freezes(&self) -> bool {
        match self {
            Self::Stall {} | Self::EndList {} => true,
            Self::HttpStatus { .. }
            | Self::SlowSegments { .. }
            | Self::DropRendition { .. }
            | Self::SequenceJump { .. }
            | Self::PdtSkew { .. }
            | Self::RequireToken { .. }
            | Self::StaleCache { .. } => false,
        }
    }

    pub(crate) fn slot(&self) -> Slot<'_> {
        let (target, rendition) = match self {
            Self::HttpStatus {
                target, rendition, ..
            } => (Some(*target), rendition.as_ref()),
            Self::SlowSegments { rendition, .. } => (None, rendition.as_ref()),
            Self::DropRendition { rendition } => (None, Some(rendition)),
            Self::Stall {}
            | Self::EndList {}
            | Self::SequenceJump { .. }
            | Self::PdtSkew { .. }
            | Self::RequireToken { .. }
            | Self::StaleCache { .. } => (None, None),
        };
        Slot {
            kind: self.kind(),
            target,
            rendition,
        }
    }

    /// The rules that need only the stream's configuration. Rules that depend on the faults
    /// already in force or on the clock are checked where that state lives.
    pub(crate) fn validate(&self, stream: &StreamConfig) -> Result<(), FaultError> {
        let invalid = |reason: String| Err(FaultError::Invalid(reason));
        let known = |rendition: Option<&Name>| match rendition {
            Some(name) if stream.rendition(name.as_str()).is_none() => {
                Err(FaultError::Invalid(format!(
                    "stream {} has no rendition {:?}",
                    stream.name,
                    name.as_str()
                )))
            }
            Some(_) | None => Ok(()),
        };
        match self {
            Self::Stall {} | Self::EndList {} | Self::RequireToken { .. } => Ok(()),
            Self::HttpStatus {
                target,
                status,
                rendition,
            } => {
                if !(400..=599).contains(status) {
                    return invalid(format!("status {status} must be an error, 400 to 599"));
                }
                if *target == Target::Multivariant && rendition.is_some() {
                    return invalid(
                        "a rendition narrows media and segment targets only".to_owned(),
                    );
                }
                known(rendition.as_ref())
            }
            Self::SlowSegments { delay, rendition } => {
                if !delay.is_positive() || *delay > MAX_DELAY {
                    return invalid(format!(
                        "delay {delay} must be more than zero and at most {MAX_DELAY}"
                    ));
                }
                known(rendition.as_ref())
            }
            Self::DropRendition { rendition } => known(Some(rendition)),
            Self::SequenceJump { by } => {
                if *by == 0 || by.unsigned_abs() > MAX_JUMP.unsigned_abs() {
                    return invalid(format!(
                        "a sequence jump of {by} must be non-zero and at most {MAX_JUMP} either way"
                    ));
                }
                Ok(())
            }
            Self::PdtSkew { by } => {
                if by.is_zero() || by.abs() > MAX_SKEW {
                    return invalid(format!(
                        "a PDT skew of {by} must be non-zero and at most {MAX_SKEW} either way"
                    ));
                }
                Ok(())
            }
            Self::StaleCache { ttl } => {
                let playlist = i32::try_from(stream.window)
                    .ok()
                    .and_then(|window| stream.segment_duration.checked_mul(window))
                    .unwrap_or(SignedDuration::MAX);
                if !ttl.is_positive() || *ttl > playlist {
                    return invalid(format!(
                        "ttl {ttl} must be more than zero and at most the playlist's duration, \
                         {playlist} ({} segments of {}), so every segment a cached copy lists \
                         can still be fetched",
                        stream.window, stream.segment_duration
                    ));
                }
                Ok(())
            }
        }
    }

    fn contribute<'f>(
        &'f self,
        request: Request<'_>,
        applied_at: Timestamp,
        effects: &mut Effects<'f>,
    ) {
        let narrows = |rendition: Option<&Name>| {
            rendition.is_none_or(|name| request.rendition() == Some(name.as_str()))
        };
        match self {
            // Freezing is state, not a per-request effect: see `StreamRuntime`.
            Self::Stall {} => {}
            Self::EndList {} => effects.end_list = true,
            Self::HttpStatus {
                target,
                status,
                rendition,
            } => {
                if *target == request.target() && narrows(rendition.as_ref()) {
                    effects.status = Some(*status);
                }
            }
            Self::SlowSegments { delay, rendition } => {
                if request.target() == Target::Segment && narrows(rendition.as_ref()) {
                    effects.delay = Some(*delay);
                }
            }
            Self::DropRendition { rendition } => effects.dropped.push(rendition),
            Self::SequenceJump { by } => effects.sequence_offset = *by,
            Self::PdtSkew { by } => effects.pdt_skew = *by,
            Self::RequireToken { token } => effects.token = Some(token),
            Self::StaleCache { ttl } => {
                effects.stale = Some(Stale {
                    ttl: *ttl,
                    since: applied_at,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::origin::config::OriginConfig;

    fn fault(json: &str) -> Result<Fault, String> {
        serde_json::from_str(json).map_err(|err| err.to_string())
    }

    fn stream() -> StreamConfig {
        OriginConfig::builtin().unwrap().streams.remove(0)
    }

    fn name(raw: &str) -> Name {
        Name::parse(raw).unwrap()
    }

    #[test]
    fn every_fault_reads_from_its_documented_json() {
        let cases = [
            (r#"{"kind": "stall"}"#, Fault::Stall {}),
            (
                r#"{"kind": "http_status", "target": "master", "status": 503}"#,
                Fault::HttpStatus {
                    target: Target::Multivariant,
                    status: 503,
                    rendition: None,
                },
            ),
            (
                r#"{"kind": "http_status", "target": "segment", "status": 404, "rendition": "720p"}"#,
                Fault::HttpStatus {
                    target: Target::Segment,
                    status: 404,
                    rendition: Some(name("720p")),
                },
            ),
            (
                r#"{"kind": "slow_segments", "delay": "3s"}"#,
                Fault::SlowSegments {
                    delay: SignedDuration::from_secs(3),
                    rendition: None,
                },
            ),
            (
                r#"{"kind": "drop_rendition", "rendition": "360p"}"#,
                Fault::DropRendition {
                    rendition: name("360p"),
                },
            ),
            (r#"{"kind": "end_list"}"#, Fault::EndList {}),
            (
                r#"{"kind": "sequence_jump", "by": -50}"#,
                Fault::SequenceJump { by: -50 },
            ),
            (
                r#"{"kind": "pdt_skew", "by": "-30s"}"#,
                Fault::PdtSkew {
                    by: SignedDuration::from_secs(-30),
                },
            ),
            (
                r#"{"kind": "require_token", "token": "abc-123"}"#,
                Fault::RequireToken {
                    token: Token::new("abc-123").unwrap(),
                },
            ),
            (
                r#"{"kind": "stale_cache", "ttl": "8s"}"#,
                Fault::StaleCache {
                    ttl: SignedDuration::from_secs(8),
                },
            ),
        ];
        let mut kinds: Vec<&str> = Vec::new();
        for (json, expected) in cases {
            assert_eq!(fault(json), Ok(expected.clone()), "{json}");
            if !kinds.contains(&expected.kind()) {
                kinds.push(expected.kind());
            }
        }
        // Every variant has an example above, and KINDS lists each one once.
        assert_eq!(kinds, Fault::KINDS);
    }

    #[test]
    fn malformed_faults_are_refused_by_the_schema() {
        for json in [
            r#"{"kind": "earthquake"}"#,
            r#"{"kind": "stall", "for": "10s"}"#,
            r#"{"kind": "http_status", "target": "playlist", "status": 503}"#,
            r#"{"kind": "http_status", "target": "media"}"#,
            r#"{"kind": "drop_rendition", "rendition": "720P"}"#,
            r#"{"kind": "require_token", "token": "has space"}"#,
            r#"{"kind": "require_token", "token": ""}"#,
            r#"{"kind": "pdt_skew", "by": "soon"}"#,
            r#"{"target": "media", "status": 503}"#,
            r#"{"kind": "stale_cache"}"#,
            r#"{"kind": "stale_cache", "every": 2, "behind": 1}"#,
            r#"{"kind": "stale_cache", "ttl": "soon"}"#,
        ] {
            assert!(fault(json).is_err(), "{json} was accepted");
        }
    }

    #[test]
    fn faults_out_of_range_for_the_stream_are_refused() {
        let stream = stream();
        let cases = [
            (
                r#"{"kind": "http_status", "target": "media", "status": 200}"#,
                "400 to 599",
            ),
            (
                r#"{"kind": "http_status", "target": "segment", "status": 600}"#,
                "400 to 599",
            ),
            (
                r#"{"kind": "http_status", "target": "multivariant", "status": 503, "rendition": "720p"}"#,
                "media and segment",
            ),
            (
                r#"{"kind": "http_status", "target": "media", "status": 503, "rendition": "4k"}"#,
                "no rendition \"4k\"",
            ),
            (r#"{"kind": "slow_segments", "delay": "0s"}"#, "delay"),
            (r#"{"kind": "slow_segments", "delay": "-1s"}"#, "delay"),
            (r#"{"kind": "slow_segments", "delay": "61s"}"#, "delay"),
            (
                r#"{"kind": "slow_segments", "delay": "1s", "rendition": "4k"}"#,
                "no rendition",
            ),
            (
                r#"{"kind": "drop_rendition", "rendition": "4k"}"#,
                "no rendition",
            ),
            (r#"{"kind": "sequence_jump", "by": 0}"#, "jump"),
            (r#"{"kind": "sequence_jump", "by": 2000000000}"#, "jump"),
            (r#"{"kind": "pdt_skew", "by": "0s"}"#, "skew"),
            (r#"{"kind": "pdt_skew", "by": "25h"}"#, "skew"),
            (r#"{"kind": "stale_cache", "ttl": "0s"}"#, "ttl"),
            (r#"{"kind": "stale_cache", "ttl": "-1s"}"#, "ttl"),
            (
                r#"{"kind": "stale_cache", "ttl": "24001ms"}"#,
                "at most the playlist",
            ),
        ];
        for (json, expected) in cases {
            let parsed = fault(json).unwrap();
            let err = parsed.validate(&stream).unwrap_err();
            assert!(err.to_string().contains(expected), "{json} => {err}");
        }
        for json in [
            r#"{"kind": "stall"}"#,
            r#"{"kind": "http_status", "target": "segment", "status": 503, "rendition": "720p"}"#,
            r#"{"kind": "slow_segments", "delay": "60s"}"#,
            r#"{"kind": "sequence_jump", "by": -5}"#,
            r#"{"kind": "pdt_skew", "by": "-24h"}"#,
            r#"{"kind": "stale_cache", "ttl": "24s"}"#,
            r#"{"kind": "stale_cache", "ttl": "1ms"}"#,
        ] {
            assert!(fault(json).unwrap().validate(&stream).is_ok(), "{json}");
        }
    }

    #[test]
    fn a_token_is_never_shown() {
        let fault = fault(r#"{"kind": "require_token", "token": "s3cret"}"#).unwrap();
        let shown = serde_json::to_string(&ActiveFault {
            fault: fault.clone(),
            applied_at: Timestamp::UNIX_EPOCH,
        })
        .unwrap();
        assert_eq!(
            shown,
            r#"{"kind":"require_token","token":"REDACTED","applied_at":"1970-01-01T00:00:00Z"}"#
        );
        assert!(!format!("{fault:?}").contains("s3cret"));
    }

    #[test]
    fn effects_apply_to_the_targets_and_renditions_they_name() {
        let at = Timestamp::UNIX_EPOCH;
        let active = |json: &str| ActiveFault {
            fault: fault(json).unwrap(),
            applied_at: at,
        };
        let faults = [
            active(r#"{"kind": "http_status", "target": "media", "status": 503}"#),
            active(
                r#"{"kind": "http_status", "target": "media", "status": 404, "rendition": "720p"}"#,
            ),
            active(r#"{"kind": "slow_segments", "delay": "2s", "rendition": "360p"}"#),
            active(r#"{"kind": "drop_rendition", "rendition": "540p"}"#),
            active(r#"{"kind": "sequence_jump", "by": 7}"#),
            active(r#"{"kind": "pdt_skew", "by": "5s"}"#),
            active(r#"{"kind": "end_list"}"#),
            active(r#"{"kind": "stale_cache", "ttl": "8s"}"#),
        ];
        let master = Effects::of(&faults, Request::Multivariant);
        assert_eq!(master.status, None);
        assert_eq!(master.dropped, [&name("540p")]);

        assert_eq!(
            Effects::of(&faults, Request::Media("720p")).status,
            Some(404)
        );
        let low = Effects::of(&faults, Request::Media("360p"));
        assert_eq!(low.status, Some(503));
        assert_eq!(low.delay, None);
        assert!(low.end_list);
        assert_eq!(low.sequence_offset, 7);
        assert_eq!(low.pdt_skew, SignedDuration::from_secs(5));
        assert_eq!(
            low.stale,
            Some(Stale {
                ttl: SignedDuration::from_secs(8),
                since: at
            })
        );

        assert_eq!(
            Effects::of(&faults, Request::Segment("360p")).delay,
            Some(SignedDuration::from_secs(2))
        );
        assert_eq!(Effects::of(&faults, Request::Segment("720p")).delay, None);
        assert_eq!(Effects::of(&faults, Request::Segment("720p")).status, None);
    }

    #[test]
    fn only_stall_and_end_list_freeze_the_playlists() {
        let freezing: Vec<&str> = [
            r#"{"kind": "stall"}"#,
            r#"{"kind": "end_list"}"#,
            r#"{"kind": "sequence_jump", "by": 1}"#,
            r#"{"kind": "stale_cache", "ttl": "4s"}"#,
        ]
        .iter()
        .map(|json| fault(json).unwrap())
        .filter(Fault::freezes)
        .map(|fault| fault.kind())
        .collect();
        assert_eq!(freezing, ["stall", "end_list"]);
    }

    #[test]
    fn faults_on_the_same_target_share_a_slot() {
        let slot = |json: &str| fault(json).unwrap();
        let a = slot(r#"{"kind": "http_status", "target": "media", "status": 503}"#);
        let b = slot(r#"{"kind": "http_status", "target": "media", "status": 404}"#);
        let c = slot(
            r#"{"kind": "http_status", "target": "media", "status": 404, "rendition": "720p"}"#,
        );
        let d = slot(r#"{"kind": "http_status", "target": "segment", "status": 404}"#);
        assert_eq!(a.slot(), b.slot());
        assert_ne!(a.slot(), c.slot());
        assert_ne!(a.slot(), d.slot());
        assert_eq!(
            slot(r#"{"kind": "pdt_skew", "by": "1s"}"#).slot(),
            slot(r#"{"kind": "pdt_skew", "by": "9s"}"#).slot()
        );
    }
}

//! The faults the control API injects.
//!
//! [`Fault`] is a closed set. What a fault does is decided in exhaustive matches here
//! (`Fault::contribute`, `Fault::freezes`, `Fault::signalled_clock`, `Fault::slot`,
//! `Fault::validate`, `Fault::kind`) and clippy denies wildcard arms, so a new fault is a new
//! variant and the compiler lists every place that must decide what it does.

use std::fmt;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::config::{MAX_SEGMENT_DURATION, Name, StreamConfig};
use super::media_clock::Moment;

const MAX_DELAY: SignedDuration = SignedDuration::from_secs(60);
const MAX_SKEW: SignedDuration = SignedDuration::from_hours(24);
const MAX_JUMP: i64 = 1_000_000_000;
const MAX_TOKEN_LENGTH: usize = 128;
/// The longest target duration an `inflated_target` declares: the longest segment duration a
/// stream may have.
const MAX_TARGET_DURATION: u64 = MAX_SEGMENT_DURATION.as_secs().unsigned_abs();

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
    /// `rendition` narrows it to one rendition, whose playlist stops while the others go on,
    /// as when one encoder output of a ladder fails.
    ///
    /// A struct variant, so `{"kind": "stall", "for": "10s"}` is refused (serde checks
    /// unknown fields only on struct variants) rather than taken as a stall that never ends.
    Stall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Requests for `target` answer `status` (400 to 599). `rendition` narrows a media or
    /// segment target to one rendition, the case of one failing rendition in a ladder.
    HttpStatus {
        target: Target,
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Requests for `target` break at the connection: `reset` closes it before any byte of a
    /// response, `hang` answers nothing until the client gives up, `close_mid_body` sends the
    /// headers and half the body, then closes. `rendition` narrows a media or segment target
    /// to one rendition.
    Connection {
        target: Target,
        mode: ConnectionMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Segment responses take `delay` (more than zero, at most 60 s). With `mode`
    /// `first_byte` (the default) the response waits `delay` before it starts, so time to
    /// first byte grows; with `throttle` the headers and first bytes leave at once and the
    /// rest of the body trickles out over `delay`, as on a congested link, so the download is
    /// slow while the first byte is not. `rendition` narrows it to one rendition.
    SlowSegments {
        delay: SignedDuration,
        #[serde(default)]
        mode: SlowMode,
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
    /// numbers shift back. The shift relabels every playlist served at once, frozen and cached
    /// ones too, and moves none of them on the timeline: one numbering is in force at a time,
    /// so a segment's number names one segment.
    SequenceJump { by: i64 },

    /// `EXT-X-PROGRAM-DATE-TIME` runs `by` ahead of the timeline (behind when negative): a
    /// step of the encoder's clock, as when it is set by hand or resynchronised. At most 24 h
    /// either way.
    ///
    /// Unsignalled (the default), every listed segment moves at once, in frozen and cached
    /// playlists too, and the offset then stays constant: nothing in the playlist says the
    /// clock stepped. Cleared, the timestamps move back at once.
    ///
    /// With `discontinuity`, the encoder signals the step as encoders do: the first segment it
    /// completes after the fault is applied (on the stream's media clock, like a gap) carries
    /// `EXT-X-DISCONTINUITY` and the new timestamps, while the segments before it keep theirs,
    /// so no playlist already served changes. Cleared, or replaced by another `pdt_skew`, it
    /// steps back the same way at the segment then being produced. Those steps are the
    /// stream's history and stay in it: `EXT-X-DISCONTINUITY-SEQUENCE` counts each once its
    /// segment leaves the playlist (RFC 8216 section 6.2.2), so unlike every other fault this
    /// one leaves something behind when cleared, and a restarted origin, which knows nothing of
    /// it, numbers its discontinuities lower.
    PdtSkew {
        by: SignedDuration,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        discontinuity: bool,
    },

    /// The stream's timeline runs at `rate` (between 0 and 1, exclusive) of the wall clock
    /// from now on, while `EXTINF` and the program date times still say real time: an
    /// encoder starved of input, or a packager falling behind. New segments come slower
    /// (production rate below real time once `rate` is under 0.4) and the live edge drifts
    /// behind the clock a little more with every segment. Cleared, the timeline catches up
    /// with the clock at once: a burst of segments, which the production rate reports when
    /// the drift lasted longer than its two-minute window. A second drift continues from where
    /// the first left the stream. Replacing or clearing a drift changes the timeline from that
    /// moment on only: a playlist frozen or cached before it still shows the stream as it
    /// stood then.
    Drift { rate: f64 },

    /// Every request needs `Authorization: Bearer <token>` or the query parameter
    /// `token=<token>`, and answers 403 without. A playlist fetched with the query parameter
    /// carries it on its URIs, as CDN token propagation does, so players can follow it.
    RequireToken { token: Token },

    /// Media playlists come from a cache in front of the origin that refills every `ttl`, as
    /// a CDN edge does: each one lists the segments the playlist listed at the latest fill,
    /// with an `Age` header (faults that label or break playlists, a sequence jump for one,
    /// act on the copy at once). Fills fall at the stream's epoch plus whole multiples of
    /// `ttl`, and the cache starts with a fill when the fault is applied, so what a playlist
    /// shows is a function of the clock alone: the same on every replica, however many
    /// clients poll, and never going back. `ttl` is at most the playlist's duration (`window`
    /// segments), so every segment a cached copy lists can still be fetched. A `ttl` up to
    /// about two target durations is the apparent stall the probe's 2.5 target duration
    /// tolerance exists for.
    StaleCache { ttl: SignedDuration },

    /// Media playlists mark every segment produced from now on with `EXT-X-GAP`, as a
    /// packager does when its input has no media for a while, and those segments answer 404.
    /// Players skip them. `rendition` narrows it to one rendition.
    Gap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Segments produced from now on declare uneven durations, `spread` apart: in each run of
    /// three, one is two thirds of `spread` shorter than the segment duration and two are a
    /// third longer, so they still add up to the stream's cadence. Only the declared `EXTINF`
    /// varies; each segment's bytes, program date time and publication time keep the cadence.
    /// The longest must still round to at most the target duration, so the fault breaches
    /// nothing else. `rendition` narrows it to one rendition.
    IrregularCadence {
        spread: SignedDuration,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Media playlists are broken in the way `defect` names: `missing_target_duration` and
    /// `truncated` make them unusable (players refuse them), `extinf_over_target` is a breach
    /// players tolerate. `rendition` narrows it to one rendition.
    MalformedPlaylist {
        defect: Defect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendition: Option<Name>,
    },

    /// Media playlists declare `target_duration` (whole seconds) in `EXT-X-TARGETDURATION`
    /// instead of the stream's own (its segment duration rounded up), as a packager does
    /// whose target is set by hand: the segments, their timing and the window stay as they
    /// are. Legal, since every `EXTINF` still rounds to at most the target, but players pace
    /// their reloads by it, and a window of `window` segments may then last less than three
    /// target durations. Like a sequence jump's labels, it applies to every playlist served at
    /// once, frozen and cached ones too. An `extinf_over_target` defect, which declares a
    /// target below the segments, wins while both are in force. Above the stream's own target
    /// duration and at most 60 s.
    InflatedTarget { target_duration: u64 },
}

impl Fault {
    /// Every `kind` the control API knows, in declaration order.
    pub const KINDS: [&'static str; 15] = [
        "stall",
        "http_status",
        "connection",
        "slow_segments",
        "drop_rendition",
        "end_list",
        "sequence_jump",
        "pdt_skew",
        "drift",
        "require_token",
        "stale_cache",
        "gap",
        "irregular_cadence",
        "malformed_playlist",
        "inflated_target",
    ];
}

/// Which requests a [`Fault::HttpStatus`] or a [`Fault::Connection`] breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// The multivariant playlist; `master` is accepted too, the name most people use.
    #[serde(alias = "master")]
    Multivariant,
    Media,
    Segment,
}

/// How a [`Fault::Connection`] breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    /// The connection closes before any byte of a response. The HTTP stack cannot send a TCP
    /// RST, and clients treat both alike: a network error with nothing received.
    Reset,
    /// No response until the client gives up (5 minutes at most, then the connection closes).
    Hang,
    /// Headers and half the body, then the connection closes: the declared
    /// `Content-Length` is never reached.
    CloseMidBody,
}

/// How a [`Fault::SlowSegments`] slows a segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlowMode {
    /// The response starts after the delay.
    #[default]
    FirstByte,
    /// The response starts at once and its body takes the delay to arrive.
    Throttle,
}

/// What a [`Fault::MalformedPlaylist`] breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Defect {
    /// No `EXT-X-TARGETDURATION`: unusable, a player cannot pace its reloads.
    MissingTargetDuration,
    /// The body stops after the header tags, before the first segment, as when a packager
    /// rewrites playlists in place and a read catches one half written: unusable.
    Truncated,
    /// `EXT-X-TARGETDURATION` one second below the rounded segment duration, so every
    /// `EXTINF` exceeds it (a packager truncating instead of rounding up): a breach of RFC
    /// 8216 section 4.3.3.1 that players tolerate. Refused for segments that round to 1 s,
    /// which leave no lower target duration.
    ExtinfOverTarget,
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
    /// Where the stream stood when the fault was applied, for faults that shape only what is
    /// produced from then on.
    #[serde(skip)]
    pub(crate) anchor: Anchor,
}

/// Where a stream stood when a fault was applied. A drift's starting point is not here: the
/// media clock keeps it, with every earlier rate (see `MediaClock`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Anchor {
    /// The first segment not yet complete on the live media clock, whatever freeze holds the
    /// playlists: the first one a gap or an irregular cadence shapes.
    pub(crate) segment: u64,
    /// The moment of the change that applied it, which orders it among changes made at the
    /// same instant.
    pub(crate) moment: Moment,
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

/// A [`Fault::StaleCache`] in force: its refill period and the moment it was applied, which
/// is its first fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stale {
    pub(crate) ttl: SignedDuration,
    pub(crate) since: Moment,
}

/// A [`Fault::IrregularCadence`] in force: the spread, and the first segment it shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cadence {
    pub(crate) spread: SignedDuration,
    pub(crate) from: u64,
}

impl Cadence {
    /// The declared duration of segment `index` in a stream of `segment` long segments.
    pub(crate) fn duration(self, segment: SignedDuration, index: u64) -> SignedDuration {
        if index < self.from {
            return segment;
        }
        let third = self.spread / 3;
        if index.is_multiple_of(3) {
            segment - third * 2
        } else {
            segment + third
        }
    }
}

/// What replaces the answer to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Status(u16),
    Connection(ConnectionMode),
}

/// A [`Fault::SlowSegments`] in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slow {
    pub(crate) delay: SignedDuration,
    pub(crate) mode: SlowMode,
}

/// Which renditions a freezing fault holds still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Freeze<'f> {
    No,
    All,
    Rendition(&'f Name),
}

/// What the faults in force do to one request.
#[derive(Debug, Default)]
pub(crate) struct Effects<'f> {
    pub(crate) token: Option<&'f Token>,
    pub(crate) failure: Option<Failure>,
    pub(crate) slow: Option<Slow>,
    pub(crate) dropped: Vec<&'f Name>,
    pub(crate) end_list: bool,
    pub(crate) sequence_offset: i64,
    pub(crate) pdt_skew: SignedDuration,
    pub(crate) stale: Option<Stale>,
    /// Segments from this one on are declared gaps.
    pub(crate) gaps_from: Option<u64>,
    pub(crate) cadence: Option<Cadence>,
    pub(crate) defect: Option<Defect>,
    /// Declared instead of the stream's own target duration.
    pub(crate) target_duration: Option<u64>,
}

impl<'f> Effects<'f> {
    /// Folds the faults in the order they were applied, so a later one wins where two
    /// overlap (a status for every rendition, then one for a single rendition).
    pub(crate) fn of(faults: &'f [ActiveFault], request: Request<'_>) -> Self {
        let mut effects = Self::default();
        for active in faults {
            active.fault.contribute(request, active, &mut effects);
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
            Self::Stall { .. } => "stall",
            Self::HttpStatus { .. } => "http_status",
            Self::Connection { .. } => "connection",
            Self::SlowSegments { .. } => "slow_segments",
            Self::DropRendition { .. } => "drop_rendition",
            Self::EndList {} => "end_list",
            Self::SequenceJump { .. } => "sequence_jump",
            Self::PdtSkew { .. } => "pdt_skew",
            Self::Drift { .. } => "drift",
            Self::RequireToken { .. } => "require_token",
            Self::StaleCache { .. } => "stale_cache",
            Self::Gap { .. } => "gap",
            Self::IrregularCadence { .. } => "irregular_cadence",
            Self::MalformedPlaylist { .. } => "malformed_playlist",
            Self::InflatedTarget { .. } => "inflated_target",
        }
    }

    /// How far a fault puts the encoder's clock off the timeline by signalled steps, for the
    /// segments produced while it is in force. `None` for faults that step no clock that way;
    /// with none of those in force the encoder's clock is back on the timeline, so an
    /// unsignalled skew that replaces a signalled one ends it with a signalled step back
    /// before it relabels the playlists.
    pub(crate) fn signalled_clock(&self) -> Option<SignedDuration> {
        match self {
            Self::PdtSkew {
                by,
                discontinuity: true,
            } => Some(*by),
            Self::PdtSkew {
                discontinuity: false,
                ..
            }
            | Self::Stall { .. }
            | Self::HttpStatus { .. }
            | Self::Connection { .. }
            | Self::SlowSegments { .. }
            | Self::DropRendition { .. }
            | Self::EndList {}
            | Self::SequenceJump { .. }
            | Self::Drift { .. }
            | Self::RequireToken { .. }
            | Self::StaleCache { .. }
            | Self::Gap { .. }
            | Self::IrregularCadence { .. }
            | Self::MalformedPlaylist { .. }
            | Self::InflatedTarget { .. } => None,
        }
    }

    /// Which playlists the fault holds still while it is in force.
    pub(crate) fn freezes(&self) -> Freeze<'_> {
        match self {
            Self::Stall { rendition: None } | Self::EndList {} => Freeze::All,
            Self::Stall {
                rendition: Some(rendition),
            } => Freeze::Rendition(rendition),
            Self::HttpStatus { .. }
            | Self::Connection { .. }
            | Self::SlowSegments { .. }
            | Self::DropRendition { .. }
            | Self::SequenceJump { .. }
            | Self::PdtSkew { .. }
            | Self::Drift { .. }
            | Self::RequireToken { .. }
            | Self::StaleCache { .. }
            | Self::Gap { .. }
            | Self::IrregularCadence { .. }
            | Self::MalformedPlaylist { .. }
            | Self::InflatedTarget { .. } => Freeze::No,
        }
    }

    pub(crate) fn slot(&self) -> Slot<'_> {
        let (target, rendition) = match self {
            Self::HttpStatus {
                target, rendition, ..
            }
            | Self::Connection {
                target, rendition, ..
            } => (Some(*target), rendition.as_ref()),
            Self::Stall { rendition }
            | Self::SlowSegments { rendition, .. }
            | Self::Gap { rendition }
            | Self::IrregularCadence { rendition, .. }
            | Self::MalformedPlaylist { rendition, .. } => (None, rendition.as_ref()),
            Self::DropRendition { rendition } => (None, Some(rendition)),
            Self::EndList {}
            | Self::SequenceJump { .. }
            | Self::PdtSkew { .. }
            | Self::Drift { .. }
            | Self::RequireToken { .. }
            | Self::StaleCache { .. }
            | Self::InflatedTarget { .. } => (None, None),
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
        let narrowed = |target: Target, rendition: Option<&Name>| {
            if target == Target::Multivariant && rendition.is_some() {
                return invalid("a rendition narrows media and segment targets only".to_owned());
            }
            known(rendition)
        };
        let segment = stream.segment_duration;
        let target_duration = stream
            .timeline()
            .map_or(1, |timeline| timeline.target_duration());
        match self {
            Self::EndList {} | Self::RequireToken { .. } => Ok(()),
            Self::Stall { rendition } | Self::Gap { rendition } => known(rendition.as_ref()),
            Self::HttpStatus {
                target,
                status,
                rendition,
            } => {
                if !(400..=599).contains(status) {
                    return invalid(format!("status {status} must be an error, 400 to 599"));
                }
                narrowed(*target, rendition.as_ref())
            }
            Self::Connection {
                target, rendition, ..
            } => narrowed(*target, rendition.as_ref()),
            Self::SlowSegments {
                delay, rendition, ..
            } => {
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
            Self::PdtSkew { by, .. } => {
                if by.is_zero() || by.abs() > MAX_SKEW {
                    return invalid(format!(
                        "a PDT skew of {by} must be non-zero and at most {MAX_SKEW} either way"
                    ));
                }
                Ok(())
            }
            Self::Drift { rate } => {
                if !(rate.is_finite() && *rate > 0.0 && *rate < 1.0) {
                    return invalid(format!(
                        "rate {rate} must be between 0 and 1, exclusive: the share of real time \
                         the timeline keeps (0.5 is half speed)"
                    ));
                }
                Ok(())
            }
            Self::StaleCache { ttl } => {
                let playlist = playlist_duration(stream);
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
            Self::IrregularCadence { spread, rendition } => {
                let third = *spread / 3;
                let longest = segment + third;
                let shortest = segment - third * 2;
                // Rounded as RFC 8216 section 4.3.3.1 rounds EXTINF against the target.
                let rounds_to = longest.as_secs_f64().round();
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "target durations are a few seconds, far below 2^52"
                )]
                let target = target_duration as f64;
                if !spread.is_positive() || !shortest.is_positive() || rounds_to > target {
                    return invalid(format!(
                        "spread {spread} must be more than zero, leave the shortest segment \
                         ({shortest}) above zero, and keep the longest ({longest}) within the \
                         target duration of {target_duration} s"
                    ));
                }
                // RFC 8216 section 6.2.2: a playlist lasts at least three target durations.
                // The shortest window holds one short segment more than its share.
                let shortest_window = playlist_duration(stream) - third * 2;
                if shortest_window.as_secs_f64() < 3.0 * target {
                    return invalid(format!(
                        "spread {spread} would make a window of {} segments last \
                         {shortest_window}, under three target durations",
                        stream.window
                    ));
                }
                known(rendition.as_ref())
            }
            Self::MalformedPlaylist { defect, rendition } => {
                let declarable = match defect {
                    Defect::MissingTargetDuration | Defect::Truncated => true,
                    Defect::ExtinfOverTarget => segment.as_secs_f64().round() >= 2.0,
                };
                if !declarable {
                    return invalid(format!(
                        "extinf_over_target needs segments that round to 2 s or more, to declare a \
                         target duration of at least 1 s below them; these are {segment}"
                    ));
                }
                known(rendition.as_ref())
            }
            Self::InflatedTarget {
                target_duration: declared,
            } => {
                if *declared <= target_duration || *declared > MAX_TARGET_DURATION {
                    return invalid(format!(
                        "target_duration {declared} must be above the stream's own target \
                         duration of {target_duration} s and at most {MAX_TARGET_DURATION} s"
                    ));
                }
                Ok(())
            }
        }
    }

    fn contribute<'f>(
        &'f self,
        request: Request<'_>,
        active: &ActiveFault,
        effects: &mut Effects<'f>,
    ) {
        let narrows = |rendition: Option<&Name>| {
            rendition.is_none_or(|name| request.rendition() == Some(name.as_str()))
        };
        // Faults that shape playlists and segments apply to the rendition named, and to the
        // multivariant request only through what it reports for the stream as a whole.
        let rendition_level = |rendition: Option<&Name>| {
            request.target() != Target::Multivariant && narrows(rendition)
        };
        match self {
            // Freezing is state, not a per-request effect: see `StreamRuntime`.
            Self::Stall { .. } => {}
            Self::EndList {} => effects.end_list = true,
            Self::HttpStatus {
                target,
                status,
                rendition,
            } => {
                if *target == request.target() && narrows(rendition.as_ref()) {
                    effects.failure = Some(Failure::Status(*status));
                }
            }
            Self::Connection {
                target,
                mode,
                rendition,
            } => {
                if *target == request.target() && narrows(rendition.as_ref()) {
                    effects.failure = Some(Failure::Connection(*mode));
                }
            }
            Self::SlowSegments {
                delay,
                mode,
                rendition,
            } => {
                if request.target() == Target::Segment && narrows(rendition.as_ref()) {
                    effects.slow = Some(Slow {
                        delay: *delay,
                        mode: *mode,
                    });
                }
            }
            Self::DropRendition { rendition } => effects.dropped.push(rendition),
            Self::SequenceJump { by } => effects.sequence_offset = *by,
            Self::PdtSkew {
                by,
                discontinuity: false,
            } => effects.pdt_skew = *by,
            // A signalled step is history, not a per-request effect: the segments produced
            // before it keep their timestamps. See `ClockSteps` and `StreamRuntime`.
            Self::PdtSkew {
                discontinuity: true,
                ..
            } => {}
            // The media clock is state with a history, not a per-request effect: a view from
            // before a drift was replaced or cleared needs the rate in force then. See
            // `MediaClock` and `StreamRuntime`.
            Self::Drift { .. } => {}
            Self::RequireToken { token } => effects.token = Some(token),
            Self::StaleCache { ttl } => {
                effects.stale = Some(Stale {
                    ttl: *ttl,
                    since: active.anchor.moment,
                });
            }
            Self::Gap { rendition } => {
                if rendition_level(rendition.as_ref()) {
                    effects.gaps_from = Some(active.anchor.segment);
                }
            }
            Self::IrregularCadence { spread, rendition } => {
                if rendition_level(rendition.as_ref()) {
                    effects.cadence = Some(Cadence {
                        spread: *spread,
                        from: active.anchor.segment,
                    });
                }
            }
            Self::MalformedPlaylist { defect, rendition } => {
                if request.target() == Target::Media && narrows(rendition.as_ref()) {
                    effects.defect = Some(*defect);
                }
            }
            Self::InflatedTarget { target_duration } => {
                if request.target() == Target::Media {
                    effects.target_duration = Some(*target_duration);
                }
            }
        }
    }
}

/// How long a playlist of the stream lasts: `window` segments.
fn playlist_duration(stream: &StreamConfig) -> SignedDuration {
    i32::try_from(stream.window)
        .ok()
        .and_then(|window| stream.segment_duration.checked_mul(window))
        .unwrap_or(SignedDuration::MAX)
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

    /// One stream of `segment_duration` segments, for the rules that depend on it.
    fn stream_of(segment_duration: &str, window: u32) -> StreamConfig {
        OriginConfig::from_json(&format!(
            r#"{{"streams": [{{"name": "demo", "segment_duration": "{segment_duration}",
                "window": {window}, "renditions": [
                {{"name": "720p", "bandwidth": 1000, "codecs": "avc1.64001f"}}]}}]}}"#
        ))
        .unwrap()
        .streams
        .remove(0)
    }

    fn name(raw: &str) -> Name {
        Name::parse(raw).unwrap()
    }

    fn active(json: &str) -> ActiveFault {
        ActiveFault {
            fault: fault(json).unwrap(),
            applied_at: Timestamp::UNIX_EPOCH,
            anchor: Anchor {
                segment: 100,
                moment: Moment::live(Timestamp::UNIX_EPOCH),
            },
        }
    }

    #[test]
    fn every_fault_reads_from_its_documented_json() {
        let cases = [
            (r#"{"kind": "stall"}"#, Fault::Stall { rendition: None }),
            (
                r#"{"kind": "stall", "rendition": "540p"}"#,
                Fault::Stall {
                    rendition: Some(name("540p")),
                },
            ),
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
                r#"{"kind": "connection", "target": "media", "mode": "close_mid_body"}"#,
                Fault::Connection {
                    target: Target::Media,
                    mode: ConnectionMode::CloseMidBody,
                    rendition: None,
                },
            ),
            (
                r#"{"kind": "slow_segments", "delay": "3s"}"#,
                Fault::SlowSegments {
                    delay: SignedDuration::from_secs(3),
                    mode: SlowMode::FirstByte,
                    rendition: None,
                },
            ),
            (
                r#"{"kind": "slow_segments", "delay": "3s", "mode": "throttle", "rendition": "360p"}"#,
                Fault::SlowSegments {
                    delay: SignedDuration::from_secs(3),
                    mode: SlowMode::Throttle,
                    rendition: Some(name("360p")),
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
                    discontinuity: false,
                },
            ),
            (
                r#"{"kind": "pdt_skew", "by": "-30s", "discontinuity": true}"#,
                Fault::PdtSkew {
                    by: SignedDuration::from_secs(-30),
                    discontinuity: true,
                },
            ),
            (
                r#"{"kind": "drift", "rate": 0.5}"#,
                Fault::Drift { rate: 0.5 },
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
            (r#"{"kind": "gap"}"#, Fault::Gap { rendition: None }),
            (
                r#"{"kind": "irregular_cadence", "spread": "1.2s"}"#,
                Fault::IrregularCadence {
                    spread: SignedDuration::from_millis(1_200),
                    rendition: None,
                },
            ),
            (
                r#"{"kind": "malformed_playlist", "defect": "truncated", "rendition": "720p"}"#,
                Fault::MalformedPlaylist {
                    defect: Defect::Truncated,
                    rendition: Some(name("720p")),
                },
            ),
            (
                r#"{"kind": "inflated_target", "target_duration": 12}"#,
                Fault::InflatedTarget {
                    target_duration: 12,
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
            r#"{"kind": "pdt_skew", "by": "1s", "discontinuity": "yes"}"#,
            r#"{"target": "media", "status": 503}"#,
            r#"{"kind": "stale_cache"}"#,
            r#"{"kind": "stale_cache", "every": 2, "behind": 1}"#,
            r#"{"kind": "stale_cache", "ttl": "soon"}"#,
            r#"{"kind": "connection", "target": "media"}"#,
            r#"{"kind": "connection", "target": "media", "mode": "explode"}"#,
            r#"{"kind": "slow_segments", "delay": "1s", "mode": "sideways"}"#,
            r#"{"kind": "drift"}"#,
            r#"{"kind": "drift", "rate": "half"}"#,
            r#"{"kind": "gap", "count": 3}"#,
            r#"{"kind": "irregular_cadence"}"#,
            r#"{"kind": "malformed_playlist", "defect": "on_fire"}"#,
            r#"{"kind": "inflated_target"}"#,
            r#"{"kind": "inflated_target", "target_duration": "12s"}"#,
            r#"{"kind": "inflated_target", "target_duration": -1}"#,
            r#"{"kind": "inflated_target", "target_duration": 7.5}"#,
            r#"{"kind": "inflated_target", "target_duration": 12, "rendition": "720p"}"#,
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
            (
                r#"{"kind": "connection", "target": "master", "mode": "reset", "rendition": "720p"}"#,
                "media and segment",
            ),
            (
                r#"{"kind": "connection", "target": "segment", "mode": "hang", "rendition": "4k"}"#,
                "no rendition",
            ),
            (r#"{"kind": "stall", "rendition": "4k"}"#, "no rendition"),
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
            (
                r#"{"kind": "pdt_skew", "by": "0s", "discontinuity": true}"#,
                "skew",
            ),
            (r#"{"kind": "drift", "rate": 0}"#, "between 0 and 1"),
            (r#"{"kind": "drift", "rate": 1}"#, "between 0 and 1"),
            (r#"{"kind": "drift", "rate": -0.5}"#, "between 0 and 1"),
            (r#"{"kind": "drift", "rate": 2.5}"#, "between 0 and 1"),
            (r#"{"kind": "stale_cache", "ttl": "0s"}"#, "ttl"),
            (r#"{"kind": "stale_cache", "ttl": "-1s"}"#, "ttl"),
            (
                r#"{"kind": "stale_cache", "ttl": "24001ms"}"#,
                "at most the playlist",
            ),
            (r#"{"kind": "gap", "rendition": "4k"}"#, "no rendition"),
            (r#"{"kind": "irregular_cadence", "spread": "0s"}"#, "spread"),
            // 4 s + 0.5 s rounds to 5, above the target duration of 4.
            (
                r#"{"kind": "irregular_cadence", "spread": "1.5s"}"#,
                "within the target duration",
            ),
            (
                r#"{"kind": "irregular_cadence", "spread": "1s", "rendition": "4k"}"#,
                "no rendition",
            ),
            (
                r#"{"kind": "malformed_playlist", "defect": "truncated", "rendition": "4k"}"#,
                "no rendition",
            ),
            // The built-in stream's own target duration is 4 s.
            (
                r#"{"kind": "inflated_target", "target_duration": 4}"#,
                "above the stream's own target duration of 4 s",
            ),
            (
                r#"{"kind": "inflated_target", "target_duration": 0}"#,
                "above the stream's own",
            ),
            (
                r#"{"kind": "inflated_target", "target_duration": 61}"#,
                "at most 60 s",
            ),
        ];
        for (json, expected) in cases {
            let parsed = fault(json).unwrap();
            let err = parsed.validate(&stream).unwrap_err();
            assert!(err.to_string().contains(expected), "{json} => {err}");
        }
        for json in [
            r#"{"kind": "stall"}"#,
            r#"{"kind": "stall", "rendition": "360p"}"#,
            r#"{"kind": "http_status", "target": "segment", "status": 503, "rendition": "720p"}"#,
            r#"{"kind": "connection", "target": "master", "mode": "hang"}"#,
            r#"{"kind": "slow_segments", "delay": "60s", "mode": "throttle"}"#,
            r#"{"kind": "sequence_jump", "by": -5}"#,
            r#"{"kind": "pdt_skew", "by": "-24h"}"#,
            r#"{"kind": "pdt_skew", "by": "24h", "discontinuity": true}"#,
            r#"{"kind": "drift", "rate": 0.01}"#,
            r#"{"kind": "drift", "rate": 0.99}"#,
            r#"{"kind": "stale_cache", "ttl": "24s"}"#,
            r#"{"kind": "stale_cache", "ttl": "1ms"}"#,
            r#"{"kind": "gap", "rendition": "540p"}"#,
            r#"{"kind": "irregular_cadence", "spread": "1.47s"}"#,
            r#"{"kind": "malformed_playlist", "defect": "extinf_over_target"}"#,
            r#"{"kind": "malformed_playlist", "defect": "missing_target_duration"}"#,
            r#"{"kind": "inflated_target", "target_duration": 5}"#,
            r#"{"kind": "inflated_target", "target_duration": 60}"#,
        ] {
            assert!(fault(json).unwrap().validate(&stream).is_ok(), "{json}");
        }
    }

    #[test]
    fn rules_that_depend_on_the_segment_duration_follow_it() {
        let extinf =
            fault(r#"{"kind": "malformed_playlist", "defect": "extinf_over_target"}"#).unwrap();
        // 1.4 s rounds to 1: no target duration below it is left.
        let err = extinf.validate(&stream_of("1.4s", 10)).unwrap_err();
        assert!(err.to_string().contains("2 s or more"), "{err}");
        assert!(extinf.validate(&stream_of("1.5s", 10)).is_ok());

        // A 3-segment window of 4 s segments lasts 12 s, exactly three target durations, so
        // any shorter segment would make it too short.
        let cadence = fault(r#"{"kind": "irregular_cadence", "spread": "0.3s"}"#).unwrap();
        let err = cadence.validate(&stream_of("4s", 3)).unwrap_err();
        assert!(err.to_string().contains("three target durations"), "{err}");
        assert!(cadence.validate(&stream_of("4s", 4)).is_ok());
        // The shortest segment must stay above zero.
        let wide = fault(r#"{"kind": "irregular_cadence", "spread": "0.9s"}"#).unwrap();
        let err = wide.validate(&stream_of("600ms", 20)).unwrap_err();
        assert!(err.to_string().contains("above zero"), "{err}");
    }

    #[test]
    fn a_token_is_never_shown() {
        let fault = fault(r#"{"kind": "require_token", "token": "s3cret"}"#).unwrap();
        let shown = serde_json::to_string(&ActiveFault {
            fault: fault.clone(),
            applied_at: Timestamp::UNIX_EPOCH,
            anchor: Anchor::default(),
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
            active(r#"{"kind": "gap", "rendition": "540p"}"#),
            active(r#"{"kind": "irregular_cadence", "spread": "1.2s"}"#),
            active(r#"{"kind": "malformed_playlist", "defect": "truncated", "rendition": "360p"}"#),
            active(
                r#"{"kind": "connection", "target": "segment", "mode": "reset", "rendition": "540p"}"#,
            ),
            active(r#"{"kind": "drift", "rate": 0.5}"#),
            active(r#"{"kind": "inflated_target", "target_duration": 12}"#),
        ];
        let master = Effects::of(&faults, Request::Multivariant);
        assert_eq!(master.failure, None);
        assert_eq!(master.target_duration, None);
        assert_eq!(master.dropped, [&name("540p")]);
        assert_eq!(master.gaps_from, None);
        assert_eq!(master.cadence, None);
        assert_eq!(master.defect, None);

        assert_eq!(
            Effects::of(&faults, Request::Media("720p")).failure,
            Some(Failure::Status(404))
        );
        let low = Effects::of(&faults, Request::Media("360p"));
        assert_eq!(low.failure, Some(Failure::Status(503)));
        assert_eq!(low.slow, None);
        assert!(low.end_list);
        assert_eq!(low.sequence_offset, 7);
        assert_eq!(low.pdt_skew, SignedDuration::from_secs(5));
        assert_eq!(
            low.stale,
            Some(Stale {
                ttl: SignedDuration::from_secs(8),
                since: Moment::live(Timestamp::UNIX_EPOCH)
            })
        );
        assert_eq!(low.defect, Some(Defect::Truncated));
        assert_eq!(low.target_duration, Some(12));
        assert_eq!(low.gaps_from, None);
        assert_eq!(
            low.cadence,
            Some(Cadence {
                spread: SignedDuration::from_millis(1_200),
                from: 100
            })
        );
        assert_eq!(
            Effects::of(&faults, Request::Media("540p")).gaps_from,
            Some(100)
        );

        assert_eq!(
            Effects::of(&faults, Request::Segment("360p")).slow,
            Some(Slow {
                delay: SignedDuration::from_secs(2),
                mode: SlowMode::FirstByte
            })
        );
        assert_eq!(Effects::of(&faults, Request::Segment("720p")).slow, None);
        assert_eq!(
            Effects::of(&faults, Request::Segment("720p")).target_duration,
            None,
            "a target duration is declared by media playlists only"
        );
        assert_eq!(Effects::of(&faults, Request::Segment("720p")).failure, None);
        assert_eq!(
            Effects::of(&faults, Request::Segment("540p")).failure,
            Some(Failure::Connection(ConnectionMode::Reset))
        );
        assert_eq!(
            Effects::of(&faults, Request::Media("540p")).defect,
            None,
            "a defect applies to media playlists of the rendition it names"
        );
    }

    #[test]
    fn only_a_signalled_skew_steps_the_clock_by_signalled_steps() {
        let signalled = active(r#"{"kind": "pdt_skew", "by": "-60s", "discontinuity": true}"#);
        assert_eq!(
            signalled.fault.signalled_clock(),
            Some(SignedDuration::from_secs(-60))
        );
        // It relabels nothing per request: what it does is the stream's history.
        let faults = [signalled];
        assert_eq!(
            Effects::of(&faults, Request::Media("720p")).pdt_skew,
            SignedDuration::ZERO
        );
        for json in [
            r#"{"kind": "pdt_skew", "by": "-60s"}"#,
            r#"{"kind": "sequence_jump", "by": 5}"#,
            r#"{"kind": "stall"}"#,
            r#"{"kind": "drift", "rate": 0.5}"#,
        ] {
            assert_eq!(fault(json).unwrap().signalled_clock(), None, "{json}");
        }
        // Shown as applied, and an unsignalled skew as before the option existed.
        let shown = |json: &str| serde_json::to_value(fault(json).unwrap()).unwrap();
        assert_eq!(
            shown(r#"{"kind": "pdt_skew", "by": "-60s", "discontinuity": true}"#)["discontinuity"],
            serde_json::Value::Bool(true)
        );
        assert_eq!(
            shown(r#"{"kind": "pdt_skew", "by": "-60s"}"#).get("discontinuity"),
            None
        );
    }

    #[test]
    fn stalls_and_end_list_freeze_what_they_name() {
        let freezes = |json: &str| fault(json).unwrap().freezes() != Freeze::No;
        assert!(freezes(r#"{"kind": "stall"}"#));
        assert!(freezes(r#"{"kind": "end_list"}"#));
        assert_eq!(
            fault(r#"{"kind": "stall", "rendition": "540p"}"#)
                .unwrap()
                .freezes(),
            Freeze::Rendition(&name("540p"))
        );
        for json in [
            r#"{"kind": "sequence_jump", "by": 1}"#,
            r#"{"kind": "stale_cache", "ttl": "4s"}"#,
            r#"{"kind": "drift", "rate": 0.5}"#,
            r#"{"kind": "gap"}"#,
        ] {
            assert!(!freezes(json), "{json}");
        }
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
        // A signalled skew replaces an unsignalled one, and the other way round: one clock.
        assert_eq!(
            slot(r#"{"kind": "pdt_skew", "by": "1s"}"#).slot(),
            slot(r#"{"kind": "pdt_skew", "by": "9s", "discontinuity": true}"#).slot()
        );
        assert_ne!(
            slot(r#"{"kind": "stall"}"#).slot(),
            slot(r#"{"kind": "stall", "rendition": "720p"}"#).slot()
        );
        assert_eq!(
            slot(r#"{"kind": "connection", "target": "media", "mode": "reset"}"#).slot(),
            slot(r#"{"kind": "connection", "target": "media", "mode": "hang"}"#).slot()
        );
    }

    #[test]
    fn an_irregular_cadence_keeps_the_stream_on_time() {
        let segment = SignedDuration::from_secs(4);
        let cadence = Cadence {
            spread: SignedDuration::from_millis(1_200),
            from: 10,
        };
        let declared: Vec<i128> = (8..16)
            .map(|index| cadence.duration(segment, index).as_millis())
            .collect();
        assert_eq!(
            declared,
            [4_000, 4_000, 4_400, 4_400, 3_200, 4_400, 4_400, 3_200]
        );
        // Every run of three adds up to three segments.
        let run: i128 = (12..15)
            .map(|index| cadence.duration(segment, index).as_millis())
            .sum();
        assert_eq!(run, 12_000);
    }
}

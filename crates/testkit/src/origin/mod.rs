//! A synthetic live HLS origin with fault injection: the fake origin of the integration tests,
//! the kind end-to-end checks, demos and the soak test. `stonefly-testorigin` serves it as a
//! process; tests run it in process with [`RunningOrigin`] or call its routers directly.
//!
//! **Timeline.** Each stream's segments come from the clock: segment `n` covers
//! `[epoch + n * d, epoch + (n + 1) * d)` and is listed once complete, with
//! `EXT-X-PROGRAM-DATE-TIME` on every segment. With no fault in force, a restarted origin
//! serves the same playlist at the same moment, and so does one with faults once they are
//! cleared: a cleared fault leaves nothing behind in the playlists. The one exception is a
//! `pdt_skew` with `discontinuity`, whose signalled clock steps stay in the stream's history
//! (`EXT-X-DISCONTINUITY-SEQUENCE` counts them), as a real encoder's do.
//!
//! **Faults live in process memory.** Applying one changes only the process that took the
//! request, so the origin runs as one replica and its deployment pins `replicas: 1`. Two
//! replicas behind one Service would answer the same request differently.
//!
//! **Faults and the probe rules they drive** (each to every level it has; the
//! `origin_rules` test proves it through the real parser and state machine):
//!
//! | rule | faults |
//! |---|---|
//! | `manifest_unreachable` | `http_status` or `connection` on the multivariant or every media playlist, `require_token` |
//! | `manifest_invalid` | `malformed_playlist`: `missing_target_duration`, `truncated` (fail) |
//! | `segment_exceeds_target` | `malformed_playlist`: `extinf_over_target` (an advisory) |
//! | `stream_ended` | `end_list` |
//! | `playlist_stalled` | `stall` (all or one rendition), `stale_cache` with a `ttl` over 2.5 target durations (warn) |
//! | `production_rate` | `drift` below 0.4, a `sequence_jump` either way, clearing a long `drift` |
//! | `live_edge` | `drift` (growing lag), `stall`, `pdt_skew` (a step back: falling behind, then a steady lag; with `discontinuity`, measured afresh) |
//! | `segment_missing` | `http_status` or `connection` (`reset`, `close_mid_body`) on segments, `gap` |
//! | `segment_slow` | `slow_segments` (`first_byte` or `throttle`), `connection` `hang` on segments |
//! | `rendition_missing` | `drop_rendition`, `http_status` or `connection` on one rendition |
//! | `cadence_irregular` | `irregular_cadence` |
//! | `timestamps_ahead` | `pdt_skew` ahead |
//! | `latency_high` | `pdt_skew` back, once the lag holds steady above six segments |
//! | `target_duration_inflated` | `inflated_target` at 1.5 times the segment duration and 2 s more (an advisory) |
//! | `window_short` | `inflated_target` above a third of the window's duration (an advisory) |
//!
//! `spec_breach` has no fault: every playlist the origin serves is clean but for the defects
//! above, so `crates/infra-media/tests/rules.rs` drives it through the parser instead.
//!
//! **Media routes**, on one listener:
//!
//! - `GET /live/{stream}/master.m3u8`: the multivariant playlist.
//! - `GET /live/{stream}/{rendition}/index.m3u8`: a media playlist, the newest `window`
//!   segments.
//! - `GET /live/{stream}/{rendition}/{sequence}.ts`: a segment by media sequence number; 404
//!   before it is published and once it has been out of the playlist longer than RFC 8216
//!   section 6.2.2 asks a server to keep it.
//! - `GET /healthz`.
//!
//! **Control API**, on another listener, so nothing a probe or player reaches can change the
//! stream:
//!
//! - `GET /control/streams`, `GET /control/streams/{name}/faults`: state.
//! - `POST /control/streams/{name}/faults` with a [`Fault`] as JSON: apply it.
//! - `DELETE /control/streams/{name}/faults`: clear every fault.
//! - `DELETE /control/streams/{name}/faults/{kind}`: clear the faults of one kind.
//!
//! **Segments** come from a [`SegmentSource`]: synthetic null packets of the right size in
//! tests, real looping media in the container image.

mod config;
mod control;
mod faults;
mod media_clock;
mod playlists;
mod segments;
mod server;
mod stream;
mod timeline;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use axum::Router;
use jiff::Timestamp;
use stonefly_application::ports::Clock;

pub use config::{ConfigError, Name, OriginConfig, RenditionConfig, Resolution, StreamConfig};
pub use faults::{ActiveFault, ConnectionMode, Defect, Fault, FaultError, SlowMode, Target, Token};
pub use segments::{
    MEDIA_MANIFEST, MediaDirectory, SegmentError, SegmentRequest, SegmentSource, SyntheticSegments,
};
pub use server::{RunningOrigin, serve};
pub use stream::StreamStatus;
pub use timeline::Timeline;

use stream::StreamRuntime;

#[derive(Debug, thiserror::Error)]
pub enum OriginError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error("the segment source cannot serve this configuration")]
    Segments(#[from] SegmentError),
}

/// The origin: its streams, its clock and where its segment bytes come from. Cheap to clone;
/// clones share the faults in force.
#[derive(Clone)]
pub struct Origin {
    inner: Arc<Inner>,
}

struct Inner {
    streams: BTreeMap<String, StreamRuntime>,
    clock: Arc<dyn Clock>,
    segments: Arc<dyn SegmentSource>,
}

impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Origin")
            .field("streams", &self.inner.streams.keys().collect::<Vec<_>>())
            .field("segments", &self.inner.segments)
            .finish_non_exhaustive()
    }
}

impl Origin {
    /// Validates the configuration against itself and against the segment source, so a
    /// mismatch fails at start rather than on the first request.
    pub fn new(
        config: OriginConfig,
        clock: Arc<dyn Clock>,
        segments: Arc<dyn SegmentSource>,
    ) -> Result<Self, OriginError> {
        config.validate()?;
        segments.check(&config)?;
        let loop_length = segments.loop_length();
        let mut streams = BTreeMap::new();
        for stream in config.streams {
            let name = stream.name.to_string();
            let runtime = StreamRuntime::new(stream, loop_length).ok_or_else(|| {
                ConfigError::Invalid(format!("stream {name}: segment_duration must be positive"))
            })?;
            streams.insert(name, runtime);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                streams,
                clock,
                segments,
            }),
        })
    }

    /// The media routes and `/healthz`.
    pub fn router(&self) -> Router {
        server::media_router(self.clone())
    }

    /// The control API. Serve it on its own listener, never where a probe or player connects.
    pub fn control_router(&self) -> Router {
        control::control_router(self.clone())
    }

    pub fn apply_fault(&self, stream: &str, fault: Fault) -> Result<StreamStatus, FaultError> {
        self.runtime(stream)?.apply(fault, self.now())
    }

    pub fn clear_faults(&self, stream: &str) -> Result<StreamStatus, FaultError> {
        Ok(self.runtime(stream)?.remove(None, self.now()))
    }

    /// Clears the faults of one kind (`stall`, `http_status`, ...), leaving the others in
    /// force. Clearing a kind that is not in force changes nothing.
    pub fn clear_fault_kind(&self, stream: &str, kind: &str) -> Result<StreamStatus, FaultError> {
        let runtime = self.runtime(stream)?;
        let kind = Fault::KINDS
            .into_iter()
            .find(|known| *known == kind)
            .ok_or_else(|| FaultError::UnknownKind(kind.to_owned()))?;
        Ok(runtime.remove(Some(kind), self.now()))
    }

    pub fn status(&self, stream: &str) -> Result<StreamStatus, FaultError> {
        Ok(self.runtime(stream)?.status(self.now()))
    }

    pub fn statuses(&self) -> Vec<StreamStatus> {
        let now = self.now();
        self.inner
            .streams
            .values()
            .map(|runtime| runtime.status(now))
            .collect()
    }

    pub fn stream_names(&self) -> Vec<&str> {
        self.inner.streams.keys().map(String::as_str).collect()
    }

    /// The segment source's kind, for logs.
    pub fn segment_source(&self) -> &'static str {
        self.inner.segments.kind()
    }

    fn runtime(&self, stream: &str) -> Result<&StreamRuntime, FaultError> {
        self.stream(stream)
            .ok_or_else(|| FaultError::UnknownStream(stream.to_owned()))
    }

    pub(crate) fn stream(&self, name: &str) -> Option<&StreamRuntime> {
        self.inner.streams.get(name)
    }

    pub(crate) fn now(&self) -> Timestamp {
        self.inner.clock.now()
    }

    pub(crate) fn segments(&self) -> &dyn SegmentSource {
        self.inner.segments.as_ref()
    }
}

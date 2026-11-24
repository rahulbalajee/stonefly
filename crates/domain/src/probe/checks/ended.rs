use super::per_rendition;
use crate::probe::{Check, CheckKind, EndpointHistory, Thresholds, Verdict};

/// The server marked the stream finished (HLS `EXT-X-ENDLIST`).
///
/// Fails today. With schedules (Phase 2) an end after the scheduled end is expected and quiet.
#[derive(Debug, Clone, Copy, Default)]
pub struct StreamEnded;

impl Check for StreamEnded {
    fn kind(&self) -> CheckKind {
        CheckKind::StreamEnded
    }

    fn evaluate(&self, history: &EndpointHistory, _thresholds: &Thresholds) -> Verdict {
        per_rendition(history, "no successful read yet", |rendition| {
            let snapshot = rendition.latest()?;
            Some(if snapshot.ended {
                Verdict::fail("stream ended: the playlist carries EXT-X-ENDLIST")
            } else {
                Verdict::ok("live")
            })
        })
    }
}

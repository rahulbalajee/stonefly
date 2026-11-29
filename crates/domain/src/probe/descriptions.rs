//! What each check kind looks for, in plain words: the registry the console builds a probe
//! profile's severity form from (`GET /api/v1/check-kinds`). Kept apart from [`CheckKind`]'s
//! definition so a description can change without touching the kinds; the match is exhaustive,
//! so a new kind cannot be listed without one.

use super::CheckKind;

impl CheckKind {
    /// One or two sentences for an operator choosing the kind's severity: what it finds, and
    /// for an advisory, why it is harmless to playback by default.
    pub fn description(self) -> &'static str {
        match self {
            Self::ManifestUnreachable => {
                "The playlists cannot be fetched: the multivariant playlist, or every \
                 rendition, fails to load."
            }
            Self::ManifestInvalid => {
                "The playlists arrive but cannot be used: they do not parse, or renditions \
                 over the agent's limit were left unread."
            }
            Self::StreamEnded => "The server marked the stream as finished (EXT-X-ENDLIST).",
            Self::PlaylistStalled => {
                "The newest segment has not changed for too long: nothing new reaches viewers."
            }
            Self::ProductionRate => {
                "New segments do not appear at the rate real time demands: far fewer (the \
                 origin falls behind) or far more (a backlog flushing), or the sequence went \
                 backwards."
            }
            Self::LiveEdge => {
                "The live edge is falling behind the wall clock: the lag is high and still \
                 growing, so the origin receives segments slower than real time."
            }
            Self::SegmentMissing => {
                "Segments are missing: a sampled segment could not be downloaded, or the \
                 playlist declares a gap (EXT-X-GAP) near the live edge."
            }
            Self::SegmentSlow => {
                "Segments download slower than they play: a player on that rendition would \
                 rebuffer."
            }
            Self::RenditionMissing => {
                "Renditions the stream had are gone: missing from the ladder, or failing while \
                 others work."
            }
            Self::CadenceIrregular => {
                "Segment durations vary more than a steady encoder's do. Harmless by default: \
                 ad cue splits do this on healthy streams."
            }
            Self::TimestampsAhead => {
                "The playlist's timestamps (EXT-X-PROGRAM-DATE-TIME) run ahead of the clock. \
                 Playback is unaffected; anything timed by the wall clock (DVR positions, \
                 clips, ad timing) is shifted."
            }
            Self::LatencyHigh => {
                "The live edge is held steadily far behind real time: every viewer watches the \
                 same long delay, unusual latency on the contribution path rather than a fault."
            }
            Self::WindowShort => {
                "A live playlist lists fewer than three target durations of segments, leaving \
                 players no room before the live edge (RFC 8216 requires three)."
            }
            Self::TargetDurationInflated => {
                "The declared target duration is far above the longest segment: stalls are \
                 noticed later and players sit further behind the live edge."
            }
            Self::SegmentExceedsTarget => {
                "A segment's duration, rounded, exceeds the target duration (RFC 8216 4.3.3.1). \
                 Players tolerate it."
            }
            Self::SpecBreach => "Any other breach of the HLS specification that players tolerate.",
        }
    }
}

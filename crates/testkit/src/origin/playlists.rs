//! Playlists built on the model of `stonefly-infra-media`, so the origin writes exactly what
//! the probe's parser reads, and a test can hold every playlist to zero diagnostics.

use jiff::{SignedDuration, Timestamp};
use stonefly_infra_media::hls::{
    MediaPlaylist, MediaSegment, MultivariantPlaylist, Resolution as HlsResolution, VariantStream,
};

use super::config::{Name, StreamConfig};
use super::faults::{Cadence, Defect};
use super::timeline::{ClockSteps, Discontinuities, Timeline};

/// EXTINF with a fractional part needs protocol version 3 (RFC 8216 section 7).
const VERSION: u64 = 3;

/// The timeline indices a media playlist lists at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) first: u64,
    pub(crate) newest: u64,
}

impl Window {
    /// The newest `length` complete segments at `at`, less any that a negative sequence jump
    /// would number below zero. `None` until the first segment completes.
    pub(crate) fn at(
        timeline: &Timeline,
        length: u32,
        at: Timestamp,
        sequence_offset: i64,
    ) -> Option<Self> {
        let newest = timeline.newest(at)?;
        let mut first = newest.saturating_sub(u64::from(length.saturating_sub(1)));
        if sequence_offset < 0 {
            first = first.max(sequence_offset.unsigned_abs());
        }
        (first <= newest).then_some(Self { first, newest })
    }

    /// The oldest segment still served. RFC 8216 section 6.2.2 keeps a segment available
    /// after it leaves the playlist for its own duration plus the playlist's, so a client
    /// holding a playlist one reload old (or a stale cached copy) can still fetch it.
    pub(crate) fn oldest_available(&self, length: u32) -> u64 {
        self.first
            .saturating_sub(u64::from(length).saturating_add(1))
    }
}

/// The media sequence number of timeline index `index` under a sequence jump.
pub(crate) fn published(index: u64, offset: i64) -> Option<u64> {
    u64::try_from(i128::from(index) + i128::from(offset)).ok()
}

/// The timeline index of media sequence number `sequence`, undoing a sequence jump.
pub(crate) fn unpublished(sequence: u64, offset: i64) -> Option<u64> {
    u64::try_from(i128::from(sequence) - i128::from(offset)).ok()
}

/// Everything a media playlist depends on.
#[derive(Debug)]
pub(crate) struct MediaInputs<'a> {
    pub(crate) timeline: &'a Timeline,
    pub(crate) window: Window,
    pub(crate) end_list: bool,
    pub(crate) sequence_offset: i64,
    /// An unsignalled skew: every listed segment's timestamp moves by it.
    pub(crate) pdt_skew: SignedDuration,
    /// The wraps of looping media.
    pub(crate) discontinuities: Discontinuities,
    /// The signalled steps of the encoder's clock.
    pub(crate) steps: &'a ClockSteps,
    /// Appended to every URI: empty, or `?token=...` when the token travels in the query.
    pub(crate) query: &'a str,
    /// Segments from this one on carry `EXT-X-GAP`.
    pub(crate) gaps_from: Option<u64>,
    pub(crate) cadence: Option<Cadence>,
    pub(crate) defect: Option<Defect>,
    /// Declared instead of the stream's own target duration.
    pub(crate) target_duration: Option<u64>,
}

/// The media playlist as served: the model rendered, then broken as a
/// [`Defect`] asks.
pub(crate) fn media_playlist(inputs: &MediaInputs<'_>) -> String {
    let mut playlist = media_model(inputs);
    match inputs.defect {
        None => playlist.render(),
        Some(Defect::Truncated) => {
            // The header tags as written so far, and nothing after them.
            playlist.segments.clear();
            playlist.end_list = false;
            playlist.render()
        }
        // Rendered after the model, so it wins over an inflated target.
        Some(Defect::ExtinfOverTarget) => {
            playlist.target_duration = rounded_seconds(inputs.timeline.segment_duration())
                .saturating_sub(1)
                .max(1);
            playlist.render()
        }
        Some(Defect::MissingTargetDuration) => playlist
            .render()
            .lines()
            .filter(|line| !line.starts_with("#EXT-X-TARGETDURATION:"))
            .flat_map(|line| [line, "\n"])
            .collect(),
    }
}

/// A duration rounded to whole seconds, halves up, as RFC 8216 rounds `EXTINF`.
fn rounded_seconds(duration: SignedDuration) -> u64 {
    u64::try_from((duration.as_millis() + 500) / 1_000).unwrap_or(0)
}

fn media_model(inputs: &MediaInputs<'_>) -> MediaPlaylist {
    let segment = inputs.timeline.segment_duration();
    let segments = (inputs.window.first..=inputs.window.newest)
        .map(|index| {
            // `Window::at` keeps every listed index at or above any negative offset.
            let sequence = published(index, inputs.sequence_offset).unwrap_or(index);
            let program_date_time = inputs
                .timeline
                .start_of(index)
                .and_then(|start| start.checked_add(inputs.steps.offset(index)).ok())
                .and_then(|start| start.checked_add(inputs.pdt_skew).ok());
            let duration = inputs
                .cadence
                .map_or(segment, |cadence| cadence.duration(segment, index));
            MediaSegment {
                uri: format!("{sequence}.ts{}", inputs.query),
                duration: duration.as_secs_f64(),
                title: None,
                discontinuity: inputs.steps.tagged(inputs.discontinuities, index),
                program_date_time,
                key: None,
                map: None,
                byte_range: None,
                gap: inputs.gaps_from.is_some_and(|from| index >= from),
            }
        })
        .collect();
    MediaPlaylist {
        version: Some(VERSION),
        target_duration: inputs
            .target_duration
            .unwrap_or_else(|| inputs.timeline.target_duration()),
        media_sequence: published(inputs.window.first, inputs.sequence_offset).unwrap_or(0),
        discontinuity_sequence: inputs
            .steps
            .sequence(inputs.discontinuities, inputs.window.first),
        skipped_segments: 0,
        playlist_type: None,
        end_list: inputs.end_list,
        i_frames_only: false,
        // Every segment starts with a keyframe: the rendered media is encoded that way, and
        // synthetic segments carry no pictures at all.
        independent_segments: true,
        low_latency: false,
        segments,
    }
}

pub(crate) fn multivariant_playlist(
    stream: &StreamConfig,
    dropped: &[&Name],
    query: &str,
) -> MultivariantPlaylist {
    let variants = stream
        .renditions
        .iter()
        .filter(|rendition| !dropped.contains(&&rendition.name))
        .map(|rendition| VariantStream {
            uri: format!("{}/index.m3u8{query}", rendition.name),
            bandwidth: Some(rendition.bandwidth),
            average_bandwidth: None,
            codecs: Some(rendition.codecs.clone()),
            resolution: rendition.resolution.map(|size| HlsResolution {
                width: size.width,
                height: size.height,
            }),
            frame_rate: None,
            audio: None,
            video: None,
            subtitles: None,
            closed_captions: None,
        })
        .collect();
    MultivariantPlaylist {
        version: Some(VERSION),
        independent_segments: true,
        variants,
        i_frame_streams: Vec::new(),
        renditions: Vec::new(),
        session_keys: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timeline() -> Timeline {
        Timeline::new(Timestamp::UNIX_EPOCH, SignedDuration::from_secs(4)).unwrap()
    }

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(SignedDuration::from_secs(seconds))
            .unwrap()
    }

    #[test]
    fn the_window_lists_the_newest_complete_segments() {
        let window = Window::at(&timeline(), 6, at(4_001), 0).unwrap();
        assert_eq!(
            window,
            Window {
                first: 994,
                newest: 999
            }
        );
        assert_eq!(window.oldest_available(6), 987);
        // Early in a stream the window is short.
        assert_eq!(
            Window::at(&timeline(), 6, at(8), 0),
            Some(Window {
                first: 0,
                newest: 1
            })
        );
        assert_eq!(Window::at(&timeline(), 6, at(3), 0), None);
    }

    #[test]
    fn a_negative_jump_never_lists_a_number_below_zero() {
        let window = Window::at(&timeline(), 6, at(4_001), -996).unwrap();
        assert_eq!(
            window,
            Window {
                first: 996,
                newest: 999
            }
        );
        assert_eq!(published(996, -996), Some(0));
        assert_eq!(Window::at(&timeline(), 6, at(4_001), -1_000), None);
    }

    #[test]
    fn publishing_and_unpublishing_are_inverse() {
        for offset in [-5, 0, 7] {
            for index in [5, 10, 1_000] {
                let sequence = published(index, offset).unwrap();
                assert_eq!(unpublished(sequence, offset), Some(index));
            }
        }
        assert_eq!(published(3, -4), None);
        assert_eq!(unpublished(3, 4), None);
        assert_eq!(unpublished(u64::MAX, -1), None);
    }
}

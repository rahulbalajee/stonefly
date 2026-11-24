//! From a parsed playlist to what the probe checks judge.

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    RenditionKey, RenditionSnapshot, SegmentGaps, SpecWarning, TimelineBreak,
};

use super::diagnostics::{Diagnostic, Severity};
use super::model::{MediaPlaylist, MultivariantPlaylist};

/// Reduces a media playlist to the format-neutral snapshot the checks read. `diagnostics` are
/// the parse's warnings; they become the snapshot's specification breaches.
pub fn rendition_snapshot(
    playlist: &MediaPlaylist,
    diagnostics: &[Diagnostic],
) -> RenditionSnapshot {
    let segments = &playlist.segments;
    let durations: Vec<f64> = segments.iter().map(|segment| segment.duration).collect();
    let newest = durations.last().copied().unwrap_or_default();
    #[allow(
        clippy::cast_precision_loss,
        reason = "a playlist lists at most a few thousand segments"
    )]
    let mean = durations.iter().sum::<f64>() / durations.len().max(1) as f64;

    // Segments next to a discontinuity, and gaps, are left out of the cadence: ad breaks and
    // restarts legitimately shorten them.
    let steady: Vec<f64> = segments
        .iter()
        .enumerate()
        .filter(|(index, segment)| {
            !segment.discontinuity
                && !segment.gap
                && !segments
                    .get(index + 1)
                    .is_some_and(|next| next.discontinuity)
        })
        .map(|(_, segment)| segment.duration)
        .collect();
    let cadence_spread = (steady.len() >= 2).then(|| {
        let longest = steady.iter().copied().fold(f64::MIN, f64::max);
        let shortest = steady.iter().copied().fold(f64::MAX, f64::min);
        seconds(longest - shortest)
    });

    RenditionSnapshot {
        target_duration: SignedDuration::from_secs(
            i64::try_from(playlist.target_duration).unwrap_or(i64::MAX),
        ),
        newest_sequence: playlist
            .newest_sequence()
            .unwrap_or(playlist.media_sequence),
        segment_count: u32::try_from(segments.len()).unwrap_or(u32::MAX),
        newest_segment_duration: seconds(newest),
        newest_segment_start: newest_segment_start(playlist),
        mean_segment_duration: seconds(mean),
        cadence_spread,
        ended: playlist.end_list,
        gaps: declared_gaps(playlist),
        timeline_breaks: timeline_breaks(playlist),
        timeline_breaks_known_from: timeline_breaks_known_from(playlist),
        spec_warnings: spec_warnings(diagnostics),
    }
}

/// The warnings among `diagnostics`, as the domain's specification breaches.
pub(crate) fn spec_warnings(diagnostics: &[Diagnostic]) -> Vec<SpecWarning> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Warning)
        .map(|diagnostic| SpecWarning {
            line: diagnostic.line,
            message: diagnostic.message.clone(),
        })
        .collect()
}

/// The segments the playlist declares as having no media (`EXT-X-GAP`).
fn declared_gaps(playlist: &MediaPlaylist) -> Option<SegmentGaps> {
    let (index, _) = playlist
        .segments
        .iter()
        .enumerate()
        .rev()
        .find(|(_, segment)| segment.gap)?;
    let count = playlist
        .segments
        .iter()
        .filter(|segment| segment.gap)
        .count();
    Some(SegmentGaps {
        newest_sequence: playlist.sequence_of(index),
        count: u32::try_from(count).unwrap_or(u32::MAX),
    })
}

/// The wall-clock start of the newest segment: the last `EXT-X-PROGRAM-DATE-TIME` plus the
/// durations of the segments after it. A discontinuity after that timestamp breaks the chain
/// (RFC 8216 4.3.2.6), so the start is then unknown.
fn newest_segment_start(playlist: &MediaPlaylist) -> Option<Timestamp> {
    let segments = &playlist.segments;
    let (index, stamped) = segments
        .iter()
        .enumerate()
        .rev()
        .find(|(_, segment)| segment.program_date_time.is_some())?;
    let later = segments.get(index + 1..).unwrap_or_default();
    if later.iter().any(|segment| segment.discontinuity) {
        return None;
    }
    let before_newest: f64 = segments
        .get(index..segments.len().saturating_sub(1))
        .unwrap_or_default()
        .iter()
        .map(|segment| segment.duration)
        .sum();
    stamped
        .program_date_time?
        .checked_add(seconds(before_newest))
        .ok()
}

/// Every `EXT-X-DISCONTINUITY` as a break in the timeline, with how far the program date times
/// jump across it. The segment after a discontinuity is placed only by its own
/// `EXT-X-PROGRAM-DATE-TIME` (RFC 8216 4.3.2.6: the chain of durations does not cross one);
/// the segment before it by its own, or by the latest one before it plus the durations in
/// between, as long as no discontinuity intervenes. The media sequence of the segment after
/// the break names it, so the discontinuity sequence adds nothing here.
fn timeline_breaks(playlist: &MediaPlaylist) -> Vec<TimelineBreak> {
    let mut breaks = Vec::new();
    // Where the previous segment ended on the wall clock, while the chain says.
    let mut previous_end: Option<Timestamp> = None;
    for (index, segment) in playlist.segments.iter().enumerate() {
        let start = if segment.discontinuity {
            let start = segment.program_date_time;
            breaks.push(TimelineBreak {
                sequence: playlist.sequence_of(index),
                timestamp_jump: start
                    .zip(previous_end)
                    .map(|(start, end)| start.duration_since(end)),
            });
            start
        } else {
            segment.program_date_time.or(previous_end)
        };
        previous_end = start.and_then(|start| start.checked_add(seconds(segment.duration)).ok());
    }
    breaks
}

/// The oldest segment for which [`timeline_breaks`] holds everything there is to know: the
/// oldest one the playlist lists, which follows the skipped range in a delta update (RFC
/// 8216bis 4.4.5.2: `EXT-X-SKIP` replaces the skipped segments together with their tags,
/// `EXT-X-DISCONTINUITY` included), or the one after it when a discontinuity precedes it,
/// since the jump into it starts in a segment the playlist does not list.
fn timeline_breaks_known_from(playlist: &MediaPlaylist) -> u64 {
    let oldest = playlist.sequence_of(0);
    let jump_unseen = playlist
        .segments
        .first()
        .is_some_and(|segment| segment.discontinuity);
    if jump_unseen {
        oldest.saturating_add(1)
    } else {
        oldest
    }
}

/// The renditions a ladder lists, as keys: each variant's URI, then each alternative
/// rendition's, without query string or fragment, first occurrence kept. An agent reading
/// every rendition reads exactly these, keyed the same way: `ManifestUnreachable` counts a
/// listed key without reads as unprobed.
pub fn ladder_keys(playlist: &MultivariantPlaylist) -> Vec<RenditionKey> {
    let variants = playlist.variants.iter().map(|variant| variant.uri.as_str());
    let alternatives = playlist
        .renditions
        .iter()
        .filter_map(|rendition| rendition.uri.as_deref());
    let mut keys: Vec<RenditionKey> = Vec::new();
    for uri in variants.chain(alternatives) {
        let bare = uri.split(['?', '#']).next().unwrap_or(uri);
        if let Ok(key) = RenditionKey::parse(bare)
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
    keys
}

fn seconds(value: f64) -> SignedDuration {
    SignedDuration::try_from_secs_f64(value).unwrap_or(SignedDuration::ZERO)
}

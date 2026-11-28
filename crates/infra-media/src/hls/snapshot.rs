//! From a parsed playlist to what the probe checks judge.

use std::collections::{HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    RenditionKey, RenditionSnapshot, SegmentGaps, SpecWarning, TimelineBreak,
};

use super::diagnostics::{Diagnostic, Severity};
use super::model::{MediaPlaylist, MultivariantPlaylist};
use crate::reader::{LadderEntry, SegmentLink};

/// Reduces a media playlist to the format-neutral snapshot the checks read. `diagnostics` are
/// the parse's warnings; they become the snapshot's specification breaches.
pub fn rendition_snapshot(
    playlist: &MediaPlaylist,
    diagnostics: &[Diagnostic],
) -> RenditionSnapshot {
    let segments = &playlist.segments;
    let durations: Vec<f64> = segments.iter().map(|segment| segment.duration).collect();
    let newest = durations.last().copied().unwrap_or_default();
    let longest = durations.iter().copied().reduce(f64::max);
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
        longest_segment_duration: longest.map(seconds),
        skipped_segments: Some(playlist.skipped_segments),
    }
}

/// The warnings among `diagnostics`, as the domain's specification breaches, each with the
/// parser's code: the server judges each code with exactly one check.
pub(crate) fn spec_warnings(diagnostics: &[Diagnostic]) -> Vec<SpecWarning> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Warning)
        .map(|diagnostic| SpecWarning {
            line: diagnostic.line,
            message: diagnostic.message.clone(),
            code: Some(diagnostic.code.as_str().to_owned()),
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

/// The renditions a ladder lists, as keys: each variant's, then each alternative rendition's,
/// as [`RenditionKey::from_uri`] makes them from its URI, one per URI (without query string or
/// fragment), first occurrence kept. Two URIs whose keys would be equal (they differ only in a
/// token, or in a segment before the last two) are told apart by a number in ladder order. An
/// agent reading every rendition reads exactly these, keyed the same way: `ManifestUnreachable`
/// counts a listed key without reads as unprobed. [`ladder_entries`] gives the same keys with
/// the URIs to read them at.
pub fn ladder_keys(playlist: &MultivariantPlaylist) -> Vec<RenditionKey> {
    ladder_entries(playlist)
        .into_iter()
        .map(|entry| entry.key)
        .collect()
}

/// The renditions a ladder lists, one per key of [`ladder_keys`] and in its order: the one
/// place both are derived, so they cannot drift. Each keeps the URI and attributes of the first
/// occurrence of its URI.
pub fn ladder_entries(playlist: &MultivariantPlaylist) -> Vec<LadderEntry> {
    // (uri, variant, bandwidth, resolution, codecs), variants first.
    let variants = playlist.variants.iter().map(|variant| {
        (
            variant.uri.as_str(),
            true,
            variant.bandwidth,
            variant
                .resolution
                .map(|resolution| format!("{}x{}", resolution.width, resolution.height)),
            variant.codecs.clone(),
        )
    });
    let alternatives = playlist
        .renditions
        .iter()
        .filter_map(|rendition| Some((rendition.uri.as_deref()?, false, None, None, None)));
    let mut entries: Vec<LadderEntry> = Vec::new();
    // Sets and counters, not searches of `entries`: a 5 MiB ladder lists about 100,000
    // entries, and comparing each with every earlier one held a worker thread for minutes.
    let mut listed: HashSet<&str> = HashSet::new();
    let mut taken: HashSet<RenditionKey> = HashSet::new();
    // For each key given to more than one URI, the number its next one tries first.
    let mut next_number: HashMap<RenditionKey, u32> = HashMap::new();
    for (uri, variant, bandwidth, resolution, codecs) in variants.chain(alternatives) {
        let bare = uri.split(['?', '#']).next().unwrap_or(uri);
        if !listed.insert(bare) {
            continue;
        }
        let Some(base) = RenditionKey::from_uri(bare, RenditionKey::LISTED_SEGMENTS) else {
            continue;
        };
        let key = if taken.contains(&base) {
            let next = next_number.entry(base.clone()).or_insert(2);
            loop {
                let candidate = base.numbered(*next);
                *next = next.saturating_add(1);
                if !taken.contains(&candidate) {
                    break candidate;
                }
            }
        } else {
            base
        };
        taken.insert(key.clone());
        entries.push(LadderEntry {
            key,
            uri: uri.to_owned(),
            variant,
            bandwidth,
            resolution,
            codecs,
        });
    }
    entries
}

/// Every segment a media playlist lists, oldest first, numbered as the snapshot numbers them.
pub fn segment_links(playlist: &MediaPlaylist) -> Vec<SegmentLink> {
    playlist
        .segments
        .iter()
        .enumerate()
        .map(|(index, segment)| SegmentLink {
            sequence: playlist.sequence_of(index),
            uri: segment.uri.clone(),
            duration: seconds(segment.duration),
            gap: segment.gap,
            byte_range: segment.byte_range.is_some(),
        })
        .collect()
}

fn seconds(value: f64) -> SignedDuration {
    SignedDuration::try_from_secs_f64(value).unwrap_or(SignedDuration::ZERO)
}

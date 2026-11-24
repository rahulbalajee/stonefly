//! The parser never panics, and reads back exactly what the renderer writes.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use stonefly_infra_media::hls::{
    ByteRange, IFrameStream, Key, KeyMethod, MediaPlaylist, MediaSegment, MediaType,
    MultivariantPlaylist, Playlist, PlaylistType, Rendition, Resolution, VariantStream,
    ladder_keys, parse, rendition_snapshot,
};
use stonefly_infra_media::{HlsReader, ManifestReader, ManifestView};

const VOCABULARY: [&str; 24] = [
    "#EXTM3U",
    "#EXTINF:6.0,",
    "#EXTINF:",
    "#EXTINF:1e400,",
    "#EXT-X-TARGETDURATION:6",
    "#EXT-X-TARGETDURATION:",
    "#EXT-X-MEDIA-SEQUENCE:18446744073709551615",
    "#EXT-X-SKIP:SKIPPED-SEGMENTS=18446744073709551615",
    "#EXT-X-DISCONTINUITY",
    "#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z",
    "#EXT-X-KEY:METHOD=AES-128,URI=\"k\"",
    "#EXT-X-KEY:METHOD=",
    "#EXT-X-MAP:URI=\"",
    "#EXT-X-BYTERANGE:1@",
    "#EXT-X-ENDLIST",
    "#EXT-X-STREAM-INF:BANDWIDTH=1",
    "#EXT-X-STREAM-INF:BANDWIDTH=\"",
    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"b\"",
    "#EXT-X-I-FRAME-STREAM-INF:URI=\"i\"",
    "#EXT-X-PART-INF:PART-TARGET=1",
    "seg.ts",
    "",
    "# comment",
    "\u{feff}",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..2048)) {
        let _ = parse(&bytes);
    }

    #[test]
    fn arbitrary_tag_soup_never_panics_and_snapshots_stay_coherent(
        picks in prop::collection::vec(prop::sample::select(VOCABULARY.to_vec()), 0..60),
        crlf in any::<bool>(),
    ) {
        let text = picks.join(if crlf { "\r\n" } else { "\n" });
        if let Ok(parsed) = parse(text.as_bytes())
            && let Playlist::Media(playlist) = &parsed.playlist
        {
            prop_assert!(!playlist.segments.is_empty());
            let snapshot = rendition_snapshot(playlist, &parsed.diagnostics);
            prop_assert_eq!(Some(snapshot.newest_sequence), playlist.newest_sequence());
            prop_assert!(snapshot.mean_segment_duration >= SignedDuration::ZERO);
        }
    }

    #[test]
    fn media_playlists_round_trip(playlist in media_playlist()) {
        let rendered = playlist.render();
        let parsed = parse(rendered.as_bytes()).map_err(|invalid| TestCaseError::fail(format!("{invalid}\n{rendered}")))?;
        prop_assert_eq!(parsed.playlist, Playlist::Media(playlist), "{}", rendered);
    }

    /// Every discontinuity is a timeline break named by the sequence number of its segment.
    /// A jump is known only when the segment after the break carries its own timestamp and
    /// the one before it is placed; when both carry their own, it is the difference.
    #[test]
    fn every_discontinuity_is_a_timeline_break(playlist in media_playlist()) {
        let snapshot = rendition_snapshot(&playlist, &[]);
        let expected: Vec<u64> = playlist
            .segments
            .iter()
            .enumerate()
            .filter(|(_, segment)| segment.discontinuity)
            .map(|(index, _)| playlist.sequence_of(index))
            .collect();
        let named: Vec<u64> = snapshot.timeline_breaks.iter().map(|at| at.sequence).collect();
        prop_assert_eq!(named, expected);
        let positions = playlist
            .segments
            .iter()
            .enumerate()
            .filter(|(_, segment)| segment.discontinuity)
            .map(|(index, _)| index);
        for (index, found) in positions.zip(&snapshot.timeline_breaks) {
            let after = playlist.segments[index].program_date_time;
            let before = index.checked_sub(1).map(|previous| &playlist.segments[previous]);
            if after.is_none() || before.is_none() {
                prop_assert_eq!(found.timestamp_jump, None);
            }
            if let (Some(after), Some(before)) = (after, before)
                && let Some(stamped) = before.program_date_time
            {
                let end = stamped
                    .checked_add(SignedDuration::try_from_secs_f64(before.duration).unwrap())
                    .unwrap();
                prop_assert_eq!(found.timestamp_jump, Some(after.duration_since(end)));
            }
        }
    }

    #[test]
    fn multivariant_playlists_round_trip(playlist in multivariant_playlist()) {
        let rendered = playlist.render();
        let parsed = parse(rendered.as_bytes()).map_err(|invalid| TestCaseError::fail(format!("{invalid}\n{rendered}")))?;
        prop_assert_eq!(parsed.playlist, Playlist::Multivariant(playlist), "{}", rendered);
    }

    /// A session reads every rendition the checks expect, keyed the same way: the ladder view
    /// lists exactly the ladder's keys, in order, each with a URI that names it.
    #[test]
    fn ladder_views_list_exactly_the_ladder_keys(playlist in multivariant_playlist()) {
        let rendered = playlist.render();
        let ManifestView::Ladder(view) = HlsReader.view(rendered.as_bytes())
            .map_err(|unreadable| TestCaseError::fail(format!("{unreadable}\n{rendered}")))?
        else {
            return Err(TestCaseError::fail("a multivariant playlist read as a rendition"));
        };
        let keys: Vec<_> = view.renditions.iter().map(|entry| entry.key.clone()).collect();
        prop_assert_eq!(&keys, &ladder_keys(&playlist));
        prop_assert_eq!(&keys, &view.snapshot.renditions);
        for entry in &view.renditions {
            prop_assert!(entry.uri.starts_with(entry.key.as_str()), "{:?}", entry);
        }
    }

    /// Every listed segment is a link, numbered as the snapshot numbers the newest one.
    #[test]
    fn rendition_views_link_every_segment(playlist in media_playlist()) {
        let rendered = playlist.render();
        let ManifestView::Rendition(view) = HlsReader.view(rendered.as_bytes())
            .map_err(|unreadable| TestCaseError::fail(format!("{unreadable}\n{rendered}")))?
        else {
            return Err(TestCaseError::fail("a media playlist read as a ladder"));
        };
        prop_assert_eq!(view.segments.len(), playlist.segments.len());
        for (index, (link, segment)) in view.segments.iter().zip(&playlist.segments).enumerate() {
            prop_assert_eq!(link.sequence, playlist.sequence_of(index));
            prop_assert_eq!(&link.uri, &segment.uri);
            prop_assert_eq!(link.gap, segment.gap);
            prop_assert_eq!(link.byte_range, segment.byte_range.is_some());
        }
        prop_assert_eq!(view.segments.last().map(|link| link.sequence), Some(view.snapshot.newest_sequence));
    }
}

fn word() -> impl Strategy<Value = String> {
    "[a-z0-9][a-z0-9._-]{0,11}"
}

fn decimal(max_millis: u32) -> impl Strategy<Value = f64> {
    (0..=max_millis).prop_map(|millis| f64::from(millis) / 1000.0)
}

fn key() -> impl Strategy<Value = Key> {
    (
        prop::sample::select(vec![
            KeyMethod::Aes128,
            KeyMethod::SampleAes,
            KeyMethod::SampleAesCtr,
            KeyMethod::Other("X-CUSTOM".to_owned()),
        ]),
        prop::option::of(word()),
        prop::option::of(word()),
    )
        .prop_map(|(method, uri, key_format)| Key {
            method,
            uri,
            key_format,
        })
}

fn media_playlist() -> impl Strategy<Value = MediaPlaylist> {
    let header = (
        prop::option::of(1_u64..12),
        1_u64..30,
        0_u64..1_000_000_000,
        0_u64..1000,
        0_u64..10,
        prop::option::of(prop::sample::select(vec![
            PlaylistType::Event,
            PlaylistType::Vod,
        ])),
        any::<[bool; 4]>(),
        prop::option::of(word()),
    );
    let segment = (
        word(),
        decimal(30_000),
        prop::option::of("[A-Za-z0-9]{1,10}"),
        any::<[bool; 2]>(),
        prop::option::of((1_700_000_000_i64..1_900_000_000, 0_i32..1000)),
        prop::option::of(key()),
        prop::option::of((1_u64..1_000_000, prop::option::of(0_u64..1_000_000))),
    );
    (header, prop::collection::vec(segment, 1..20)).prop_map(|(header, segments)| {
        let (
            version,
            target_duration,
            media_sequence,
            discontinuity_sequence,
            skipped_segments,
            playlist_type,
            flags,
            map,
        ) = header;
        let [end_list, i_frames_only, independent_segments, low_latency] = flags;
        MediaPlaylist {
            version,
            target_duration,
            media_sequence,
            discontinuity_sequence,
            skipped_segments,
            playlist_type,
            end_list,
            i_frames_only,
            independent_segments,
            low_latency,
            segments: segments
                .into_iter()
                .map(
                    |(uri, duration, title, [discontinuity, gap], stamp, key, range)| {
                        MediaSegment {
                            uri: format!("{uri}.ts"),
                            duration,
                            title,
                            discontinuity,
                            program_date_time: stamp.map(|(seconds, millis)| {
                                Timestamp::new(seconds, millis * 1_000_000).unwrap()
                            }),
                            key,
                            map: map.clone(),
                            byte_range: range.map(|(length, offset)| ByteRange { length, offset }),
                            gap,
                        }
                    },
                )
                .collect(),
        }
    })
}

fn multivariant_playlist() -> impl Strategy<Value = MultivariantPlaylist> {
    let variant = (
        word(),
        prop::option::of(1_u64..100_000_000),
        prop::option::of(1_u64..100_000_000),
        prop::option::of("[a-z0-9.]{1,8}(,[a-z0-9.]{1,8})?"),
        prop::option::of((1_u64..8000, 1_u64..8000)),
        prop::option::of(decimal(120_000)),
        prop::option::of(word()),
        prop::option::of(word()),
        prop::option::of(word()),
        prop::option::of(prop_oneof![Just("NONE".to_owned()), word()]),
    )
        .prop_map(
            |(
                uri,
                bandwidth,
                average_bandwidth,
                codecs,
                resolution,
                frame_rate,
                audio,
                video,
                subtitles,
                closed_captions,
            )| {
                VariantStream {
                    uri: format!("{uri}.m3u8"),
                    bandwidth,
                    average_bandwidth,
                    codecs,
                    resolution: resolution.map(|(width, height)| Resolution { width, height }),
                    frame_rate,
                    audio,
                    video,
                    subtitles,
                    closed_captions,
                }
            },
        );
    let rendition = (
        prop::sample::select(vec![
            MediaType::Audio,
            MediaType::Video,
            MediaType::Subtitles,
            MediaType::ClosedCaptions,
        ]),
        word(),
        word(),
        prop::option::of(word()),
        prop::option::of(word()),
        any::<[bool; 2]>(),
    )
        .prop_map(
            |(media_type, group_id, name, language, uri, [default, autoselect])| Rendition {
                media_type,
                group_id,
                name,
                language,
                uri,
                default,
                autoselect,
            },
        );
    let i_frames =
        (word(), prop::option::of(1_u64..10_000_000)).prop_map(|(uri, bandwidth)| IFrameStream {
            uri: format!("{uri}.m3u8"),
            bandwidth,
        });
    (
        prop::option::of(1_u64..12),
        any::<bool>(),
        prop::collection::vec(variant, 1..6),
        prop::collection::vec(i_frames, 0..3),
        prop::collection::vec(rendition, 0..4),
        prop::collection::vec(key(), 0..3),
    )
        .prop_map(
            |(
                version,
                independent_segments,
                variants,
                i_frame_streams,
                renditions,
                session_keys,
            )| {
                MultivariantPlaylist {
                    version,
                    independent_segments,
                    variants,
                    i_frame_streams,
                    renditions,
                    session_keys,
                }
            },
        )
}

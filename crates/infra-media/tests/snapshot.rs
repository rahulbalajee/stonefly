//! From parsed playlists to the domain's snapshot and ladder keys.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{SegmentGaps, TimelineBreak};
use stonefly_infra_media::hls::{Playlist, Severity, ladder_keys, parse, rendition_snapshot};

fn snapshot(text: &str) -> stonefly_domain::probe::RenditionSnapshot {
    let parsed = parse(text.as_bytes()).unwrap();
    match &parsed.playlist {
        Playlist::Media(playlist) => rendition_snapshot(playlist, &parsed.diagnostics),
        Playlist::Multivariant(_) => panic!("not a media playlist"),
    }
}

fn at(raw: &str) -> Timestamp {
    raw.parse().unwrap()
}

#[test]
fn a_live_playlist_gives_its_newest_segment_and_live_edge() {
    let snap = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6.0,\na.ts\n#EXTINF:6.006,\nb.ts\n#EXTINF:5.994,\nc.ts\n",
    );
    assert_eq!(snap.target_duration, SignedDuration::from_secs(6));
    assert_eq!(snap.newest_sequence, 102);
    assert_eq!(snap.segment_count, 3);
    assert_eq!(
        snap.newest_segment_duration,
        SignedDuration::from_millis(5994)
    );
    // The timestamp is on the first segment; the newest starts 12.006 s later.
    assert_eq!(
        snap.newest_segment_start,
        Some(at("2026-11-23T10:00:12.006Z"))
    );
    assert_eq!(snap.live_edge(), Some(at("2026-11-23T10:00:18Z")));
    assert_eq!(snap.mean_segment_duration, SignedDuration::from_secs(6));
    assert_eq!(snap.cadence_spread, Some(SignedDuration::from_millis(12)));
    assert!(!snap.ended);
    assert!(snap.spec_warnings.is_empty());
    // The longest segment listed, and no delta update.
    assert_eq!(
        snap.longest_segment_duration,
        Some(SignedDuration::from_millis(6006))
    );
    assert_eq!(snap.skipped_segments, Some(0));
}

#[test]
fn a_discontinuity_after_the_last_timestamp_hides_the_live_edge() {
    let snap = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n\
         #EXTINF:6,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(snap.newest_segment_start, None);
    let stamped_again = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n\
         #EXTINF:6,\na.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:05:00Z\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(
        stamped_again.newest_segment_start,
        Some(at("2026-11-23T10:05:00Z"))
    );
    let none = snapshot("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n");
    assert_eq!(none.newest_segment_start, None);
    assert_eq!(none.cadence_spread, None);
}

#[test]
fn cadence_leaves_out_segments_next_to_a_discontinuity_and_gaps() {
    let snap = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n#EXTINF:2.5,\nb.ts\n\
         #EXT-X-DISCONTINUITY\n#EXTINF:3.1,\nc.ts\n#EXTINF:6,\nd.ts\n#EXT-X-GAP\n#EXTINF:1,\ne.ts\n#EXTINF:6,\nf.ts\n",
    );
    assert_eq!(snap.cadence_spread, Some(SignedDuration::ZERO));
}

#[test]
fn signalled_breaks_reach_the_snapshot_with_how_far_the_timestamps_jump() {
    // 101 follows a clock step back of 60 s, 103 a loop of the same media whose timestamps run
    // on, and 104 a step ahead of 30 s. 102 carries no timestamp of its own: it continues
    // 101's. The discontinuity sequence counts breaks that already left the playlist and
    // changes nothing here.
    let snap = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n\
         #EXT-X-DISCONTINUITY-SEQUENCE:3\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6,\na.ts\n\
         #EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T09:59:06Z\n#EXTINF:6,\nb.ts\n\
         #EXTINF:6,\nc.ts\n\
         #EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T09:59:18Z\n#EXTINF:6,\nd.ts\n\
         #EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T09:59:54Z\n#EXTINF:6,\ne.ts\n",
    );
    assert_eq!(
        snap.timeline_breaks,
        [
            TimelineBreak {
                sequence: 101,
                timestamp_jump: Some(SignedDuration::from_secs(-60)),
            },
            TimelineBreak {
                sequence: 103,
                timestamp_jump: Some(SignedDuration::ZERO),
            },
            TimelineBreak {
                sequence: 104,
                timestamp_jump: Some(SignedDuration::from_secs(30)),
            },
        ]
    );
    // The live edge is on the newest timeline, as before.
    assert_eq!(snap.newest_segment_start, Some(at("2026-11-23T09:59:54Z")));

    let continuous = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n\
         #EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n",
    );
    assert!(continuous.timeline_breaks.is_empty());
}

#[test]
fn a_break_without_timestamps_on_both_sides_has_no_jump() {
    let unknown = |sequence| TimelineBreak {
        sequence,
        timestamp_jump: None,
    };
    // The segment before the break has left the playlist.
    let first = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-DISCONTINUITY\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(first.timeline_breaks, [unknown(7)]);
    // Nothing timestamps the segment after the break, so the chain ends there; nor the one
    // after the next break, whose predecessor is then unplaced too.
    let unstamped = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n\
         #EXTINF:6,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:6,\nb.ts\n#EXT-X-DISCONTINUITY\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:01:00Z\n#EXTINF:6,\nc.ts\n",
    );
    assert_eq!(unstamped.timeline_breaks, [unknown(1), unknown(2)]);
    // Nothing timestamps the segment before it.
    let before = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n#EXT-X-DISCONTINUITY\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(before.timeline_breaks, [unknown(1)]);
}

#[test]
fn a_delta_update_knows_its_timeline_breaks_from_the_first_segment_it_lists() {
    // Ten segments skipped from 100: the listing starts at 110. The break before 112 is
    // listed with its jump; any break before 110 went with the skipped tags (RFC 8216bis
    // 4.4.5.2), so the breaks are known from 110 only. Numbering counts the skipped segments.
    let head = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:6\n\
                #EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=36\n#EXT-X-MEDIA-SEQUENCE:100\n\
                #EXT-X-SKIP:SKIPPED-SEGMENTS=10\n";
    let delta = snapshot(&format!(
        "{head}#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:01:00Z\n#EXTINF:6,\nk.ts\n#EXTINF:6,\nl.ts\n\
         #EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:12Z\n#EXTINF:6,\nm.ts\n\
         #EXT-X-GAP\n#EXTINF:6,\nn.ts\n"
    ));
    assert!(delta.spec_warnings.is_empty(), "{:?}", delta.spec_warnings);
    assert_eq!(delta.newest_sequence, 113);
    assert_eq!(delta.segment_count, 4);
    assert_eq!(delta.skipped_segments, Some(10));
    assert_eq!(
        delta.longest_segment_duration,
        Some(SignedDuration::from_secs(6))
    );
    assert_eq!(delta.timeline_breaks_known_from, 110);
    assert_eq!(
        delta.timeline_breaks,
        [TimelineBreak {
            sequence: 112,
            timestamp_jump: Some(SignedDuration::from_secs(-60)),
        }]
    );
    assert_eq!(
        delta.gaps,
        Some(SegmentGaps {
            newest_sequence: 113,
            count: 1,
        })
    );

    // The first segment listed follows a break: whether one precedes it is listed, but the
    // jump into it starts in a skipped segment, so the breaks are fully known from 111.
    let broken_first = snapshot(&format!(
        "{head}#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n\
         #EXTINF:6,\nk.ts\n#EXTINF:6,\nl.ts\n"
    ));
    assert_eq!(
        broken_first.timeline_breaks,
        [TimelineBreak {
            sequence: 110,
            timestamp_jump: None,
        }]
    );
    assert_eq!(broken_first.timeline_breaks_known_from, 111);
}

#[test]
fn a_whole_playlist_knows_its_timeline_breaks_from_the_oldest_segment_it_lists() {
    // Segments before 100 have left the window, so a break among them is not listed.
    let whole = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(whole.timeline_breaks_known_from, 100);
    // The oldest segment listed follows a break whose jump starts in a segment that left.
    let broken_oldest = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-DISCONTINUITY\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n",
    );
    assert_eq!(broken_oldest.timeline_breaks_known_from, 101);
}

#[test]
fn declared_gaps_reach_the_snapshot() {
    let holed = snapshot(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-GAP\n#EXTINF:6,\na.ts\n\
         #EXT-X-GAP\n#EXTINF:6,\nb.ts\n#EXTINF:6,\nc.ts\n",
    );
    assert_eq!(
        holed.gaps,
        Some(SegmentGaps {
            newest_sequence: 101,
            count: 2,
        })
    );
    let whole = snapshot("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n");
    assert_eq!(whole.gaps, None);
}

#[test]
fn warnings_become_specification_breaches_and_endlist_ends() {
    let snap = snapshot("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.6,\na.ts\n#EXT-X-ENDLIST\n");
    assert!(snap.ended);
    assert_eq!(snap.spec_warnings.len(), 1);
    assert_eq!(
        snap.spec_warnings[0].to_string(),
        "line 3: EXTINF 6.6 rounds to 7, above the target duration 6"
    );
    assert_eq!(
        snap.spec_warnings[0].code.as_deref(),
        Some("segment_exceeds_target")
    );
}

/// Every warning carries the parser's own code to the server, which judges each code with
/// exactly one check; fatal findings never become warnings.
#[test]
fn each_warning_keeps_the_parsers_code() {
    let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:6\n\
                #EXTINF:6.6,\na.ts\nloose.ts\n#EXTINF:6,\nb.ts\n#EXT-X-MEDIA-SEQUENCE:9\n\
                #EXT-X-DISCONTINUITY-SEQUENCE:x\n";
    let parsed = parse(text.as_bytes()).unwrap();
    let Playlist::Media(playlist) = &parsed.playlist else {
        panic!("not a media playlist")
    };
    let expected: Vec<&str> = parsed
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Warning)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect();
    assert!(expected.len() >= 4, "{expected:?}");
    for code in [
        "duplicate_tag",
        "segment_exceeds_target",
        "uri_without_tag",
        "misplaced_tag",
    ] {
        assert!(expected.contains(&code), "{code} missing from {expected:?}");
    }
    let snap = rendition_snapshot(playlist, &parsed.diagnostics);
    let codes: Vec<&str> = snap
        .spec_warnings
        .iter()
        .map(|warning| warning.code.as_deref().unwrap())
        .collect();
    assert_eq!(codes, expected);
}

#[test]
fn a_playlist_without_segments_has_no_longest_segment() {
    // Read as a live playlist that has not listed a segment yet, where the parser allows it.
    let parsed = parse(b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n").unwrap();
    let Playlist::Media(mut playlist) = parsed.playlist else {
        panic!("not a media playlist")
    };
    playlist.segments.clear();
    let snap = rendition_snapshot(&playlist, &[]);
    assert_eq!(snap.longest_segment_duration, None);
}

#[test]
fn ladder_keys_drop_queries_and_repeats() {
    let parsed = parse(
        b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio.m3u8?token=1\"\n\
          #EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"cc\",INSTREAM-ID=\"CC1\"\n\
          #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nhi.m3u8?token=abc\n\
          #EXT-X-STREAM-INF:BANDWIDTH=2,AUDIO=\"a\"\nhi.m3u8?token=def#frag\n\
          #EXT-X-STREAM-INF:BANDWIDTH=3\n?only-a-query\n",
    )
    .unwrap();
    let Playlist::Multivariant(playlist) = parsed.playlist else {
        panic!("not a multivariant playlist")
    };
    let keys: Vec<_> = ladder_keys(&playlist)
        .iter()
        .map(|key| key.as_str().to_owned())
        .collect();
    assert_eq!(keys, ["hi.m3u8", "audio.m3u8"]);
}

fn keys_of(ladder: &str) -> Vec<String> {
    let Playlist::Multivariant(playlist) = parse(ladder.as_bytes()).unwrap().playlist else {
        panic!("not a multivariant playlist")
    };
    ladder_keys(&playlist)
        .iter()
        .map(|key| key.as_str().to_owned())
        .collect()
}

/// A ladder whose variants sit under per-rendition path tokens, `token` making each one: two
/// renditions differ only in their token, and a third is listed absolute.
fn tokened_ladder(token: impl Fn(u32) -> String) -> String {
    format!(
        "#EXTM3U\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1\n{a}/low.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=2\n{b}/low.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=3\nhttps://cdn.example.com/live/{c}/720p/index.m3u8\n",
        a = token(1),
        b = token(2),
        c = token(3),
    )
}

#[test]
fn renditions_that_differ_only_in_a_path_token_keep_apart_and_the_same_at_every_reload() {
    // Made up and split, so no secret scanner matches a literal; the payload changes at every
    // reload, as a token minted per request would.
    let jwt = |reload: u32, rendition: u32| {
        format!(
            "{}.{}{reload}{rendition}.c2lnbmF0dXJl",
            concat!("eyJ", "hbGciOiJIUzI1NiJ9"),
            concat!("eyJ", "zdWIiOiJ0ZXN0In0"),
        )
    };
    let first = keys_of(&tokened_ladder(|n| jwt(1, n)));
    assert_eq!(
        first,
        [
            "REDACTED/low.m3u8",
            "REDACTED/low.m3u8 (2)",
            "720p/index.m3u8"
        ]
    );
    assert_eq!(keys_of(&tokened_ladder(|n| jwt(2, n))), first);
    // A token of no particular shape, longer than any name, is left out too.
    let opaque = |n: u32| format!("{n}{}", "a1b2c3d4".repeat(9));
    assert_eq!(keys_of(&tokened_ladder(opaque)), first);
}

#[test]
fn numbered_keys_never_take_a_key_another_rendition_has() {
    // The third URI's own key is what the second's would be numbered; the second takes the
    // next number instead, and the same URI listed again is still one rendition.
    let keys = keys_of(
        "#EXTM3U\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1\na/x/v.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=2\nx/v.m3u8 (2)\n\
         #EXT-X-STREAM-INF:BANDWIDTH=3\nb/x/v.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=4\nc/x/v.m3u8?t=1\n\
         #EXT-X-STREAM-INF:BANDWIDTH=5\nc/x/v.m3u8?t=2\n",
    );
    assert_eq!(
        keys,
        ["x/v.m3u8", "x/v.m3u8 (2)", "x/v.m3u8 (3)", "x/v.m3u8 (4)"]
    );
}

//! What a probe session follows from a manifest: the renditions of a ladder and the segments
//! of a rendition, keyed exactly as the checks key them.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::SignedDuration;
use stonefly_infra_media::hls::{Playlist, ladder_keys, parse};
use stonefly_infra_media::{
    HlsReader, LadderEntry, Manifest, ManifestFormat, ManifestReader, ManifestView, SegmentLink,
    reader_for,
};

const LADDER: &str = "#EXTM3U\n\
    #EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio/en.m3u8?t=1\"\n\
    #EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"cc\",INSTREAM-ID=\"CC1\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\",AUDIO=\"a\"\n\
    720p/index.m3u8?token=abc\n\
    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"a\"\n\
    360p/index.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=900000,AUDIO=\"a\"\n\
    720p/index.m3u8?token=def\n";

#[test]
fn a_ladder_lists_each_rendition_once_with_its_uri_and_attributes() {
    let ManifestView::Ladder(view) = HlsReader.view(LADDER.as_bytes()).unwrap() else {
        panic!("not a ladder")
    };
    let entries: Vec<(&str, &str, bool, Option<u64>)> = view
        .renditions
        .iter()
        .map(|entry| {
            (
                entry.key.as_str(),
                entry.uri.as_str(),
                entry.variant,
                entry.bandwidth,
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            (
                "720p/index.m3u8",
                "720p/index.m3u8?token=abc",
                true,
                Some(2_800_000)
            ),
            ("360p/index.m3u8", "360p/index.m3u8", true, Some(800_000)),
            ("audio/en.m3u8", "audio/en.m3u8?t=1", false, None),
        ]
    );
    let top = &view.renditions[0];
    assert_eq!(top.resolution.as_deref(), Some("1280x720"));
    assert_eq!(top.codecs.as_deref(), Some("avc1.64001f,mp4a.40.2"));
    assert_eq!(view.encryption.as_deref(), Some("SAMPLE-AES"));
}

#[test]
fn ladder_entries_are_keyed_exactly_as_the_checks_key_the_ladder() {
    let ManifestView::Ladder(view) = HlsReader.view(LADDER.as_bytes()).unwrap() else {
        panic!("not a ladder")
    };
    let keys: Vec<_> = view
        .renditions
        .iter()
        .map(|entry| entry.key.clone())
        .collect();
    assert_eq!(keys, view.snapshot.renditions);
    let Playlist::Multivariant(playlist) = parse(LADDER.as_bytes()).unwrap().playlist else {
        panic!("not a ladder")
    };
    assert_eq!(keys, ladder_keys(&playlist));
}

#[test]
fn a_rendition_lists_its_segments_with_sequence_numbers_and_durations() {
    let body = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:41\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z\n#EXTINF:4.0,\n41.ts\n\
        #EXT-X-GAP\n#EXTINF:4.0,\n42.ts\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:3.84,\nall.ts?x=1\n";
    let ManifestView::Rendition(view) = reader_for(ManifestFormat::Hls)
        .view(body.as_bytes())
        .unwrap()
    else {
        panic!("not a rendition")
    };
    assert_eq!(
        view.segments,
        [
            SegmentLink {
                sequence: 41,
                uri: "41.ts".to_owned(),
                duration: SignedDuration::from_secs(4),
                gap: false,
                byte_range: false,
            },
            SegmentLink {
                sequence: 42,
                uri: "42.ts".to_owned(),
                duration: SignedDuration::from_secs(4),
                gap: true,
                byte_range: false,
            },
            SegmentLink {
                sequence: 43,
                uri: "all.ts?x=1".to_owned(),
                duration: SignedDuration::from_millis(3840),
                gap: false,
                byte_range: true,
            },
        ]
    );
    assert_eq!(view.snapshot.newest_sequence, 43);
    assert_eq!(view.encryption.as_deref(), Some("AES-128"));
    assert!(view.program_date_time);
}

#[test]
fn a_clear_rendition_without_timestamps_says_so() {
    let ManifestView::Rendition(view) = HlsReader
        .view(b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n")
        .unwrap()
    else {
        panic!("not a rendition")
    };
    assert_eq!(view.encryption, None);
    assert!(!view.program_date_time);
    let ManifestView::Ladder(ladder) = HlsReader
        .view(b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n")
        .unwrap()
    else {
        panic!("not a ladder")
    };
    assert_eq!(ladder.encryption, None);
    assert_eq!(
        ladder.renditions,
        [LadderEntry {
            key: ladder.snapshot.renditions[0].clone(),
            uri: "low.m3u8".to_owned(),
            variant: true,
            bandwidth: Some(1),
            resolution: None,
            codecs: None,
        }]
    );
}

#[test]
fn read_is_the_view_without_the_links() {
    for body in [
        LADDER.as_bytes(),
        b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n".as_slice(),
    ] {
        let read = HlsReader.read(body).unwrap();
        let viewed = HlsReader.view(body).unwrap().into_manifest();
        assert_eq!(read, viewed);
        assert!(matches!(read, Manifest::Ladder(_) | Manifest::Rendition(_)));
    }
    let unreadable = HlsReader.view(b"<html>").unwrap_err();
    assert!(unreadable.detail.contains("line 1"), "{unreadable}");
}

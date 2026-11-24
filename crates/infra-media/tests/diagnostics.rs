//! Every finding the parser makes, with the line it points at, and the tolerances it keeps.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use stonefly_infra_media::hls::{
    Diagnostic, DiagnosticCode, KeyMethod, MediaPlaylist, MultivariantPlaylist, Parsed, Playlist,
    Severity, parse,
};

fn ok(text: &str) -> Parsed {
    parse(text.as_bytes()).unwrap_or_else(|invalid| panic!("{invalid}: {text}"))
}

fn media(text: &str) -> (MediaPlaylist, Vec<Diagnostic>) {
    let parsed = ok(text);
    match parsed.playlist {
        Playlist::Media(playlist) => (playlist, parsed.diagnostics),
        Playlist::Multivariant(_) => panic!("not a media playlist"),
    }
}

fn multivariant(text: &str) -> (MultivariantPlaylist, Vec<Diagnostic>) {
    let parsed = ok(text);
    match parsed.playlist {
        Playlist::Multivariant(playlist) => (playlist, parsed.diagnostics),
        Playlist::Media(_) => panic!("not a multivariant playlist"),
    }
}

/// Asserts that `diagnostics` hold exactly one finding with `code`, on `line`.
#[track_caller]
fn has(diagnostics: &[Diagnostic], code: DiagnosticCode, line: Option<u32>) {
    let found: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == code)
        .collect();
    assert_eq!(found.len(), 1, "{code}: {diagnostics:?}");
    assert_eq!(found[0].line, line, "{code}: {diagnostics:?}");
}

#[track_caller]
fn refused(text: &[u8], code: DiagnosticCode, line: Option<u32>) {
    let invalid = parse(text).unwrap_err();
    let reason = invalid.reason().unwrap();
    assert_eq!(reason.code, code, "{invalid}");
    assert_eq!(reason.line, line, "{invalid}");
    assert_eq!(reason.severity, Severity::Fatal);
    assert!(
        invalid.to_string().starts_with("invalid playlist: "),
        "{invalid}"
    );
}

#[test]
fn unusable_bodies_are_refused_with_their_reason() {
    refused(&[0xff, 0xfe, 0x00], DiagnosticCode::NotUtf8, None);
    refused(
        b"<html><body>404</body></html>",
        DiagnosticCode::MissingHeader,
        Some(1),
    );
    refused(b"", DiagnosticCode::MissingHeader, None);
    refused(
        b"\n\n#EXTINF:6,\na.ts",
        DiagnosticCode::MissingHeader,
        Some(3),
    );
    refused(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n",
        DiagnosticCode::MixedPlaylistTypes,
        Some(3),
    );
    refused(
        b"#EXTM3U\n#EXT-X-VERSION:3\n",
        DiagnosticCode::NotAPlaylist,
        None,
    );
    refused(
        b"#EXTM3U\n#EXTINF:6,\na.ts\n",
        DiagnosticCode::MissingTargetDuration,
        None,
    );
    refused(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-ENDLIST\n",
        DiagnosticCode::NoSegments,
        None,
    );
    refused(
        b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\"\n",
        DiagnosticCode::NoVariantStreams,
        None,
    );
    for bad in ["abc", "-1", "NaN", "inf", "100000"] {
        let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:{bad},\na.ts\n");
        refused(text.as_bytes(), DiagnosticCode::InvalidTagValue, Some(3));
    }
    refused(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:six\n#EXTINF:6,\na.ts\n",
        DiagnosticCode::InvalidTagValue,
        Some(2),
    );
    refused(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:0\n#EXTINF:0.2,\na.ts\n",
        DiagnosticCode::InvalidTagValue,
        Some(2),
    );
    refused(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:x\n#EXTINF:6,\na.ts\n",
        DiagnosticCode::InvalidTagValue,
        Some(3),
    );
}

#[test]
fn a_refusal_keeps_the_warnings_found_before_it() {
    let invalid = parse(b"\xef\xbb\xbf#EXTM3U\n#EXT-X-VERSION:x\n#EXTINF:6,\na.ts\n").unwrap_err();
    let codes: Vec<_> = invalid
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect();
    assert_eq!(
        codes,
        [
            DiagnosticCode::ByteOrderMark,
            DiagnosticCode::InvalidTagValue,
            DiagnosticCode::MissingTargetDuration,
        ]
    );
}

#[test]
fn tolerated_breaches_are_warnings_on_their_line() {
    let (playlist, diagnostics) = media(
        "\u{feff}#EXTM3U\n#EXT-X-VERSION:three\n#EXT-X-TARGETDURATION:6\n#EXT-X-TARGETDURATION:9\n\
         #EXT-X-DISCONTINUITY-SEQUENCE:x\n#EXT-X-PLAYLIST-TYPE:LIVE\n#EXTINF:6.6,\na.ts\n\
         #EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-PROGRAM-DATE-TIME:yesterday\n#EXT-X-BYTERANGE:x@y\n\
         #EXTINF:6\nb.ts\norphan.ts\n#EXTINF:6,\n#EXTINF:6,\nc.ts\n#EXTINF:6,\n",
    );
    has(&diagnostics, DiagnosticCode::ByteOrderMark, Some(1));
    has(&diagnostics, DiagnosticCode::DuplicateTag, Some(4));
    has(&diagnostics, DiagnosticCode::SegmentExceedsTarget, Some(7));
    has(&diagnostics, DiagnosticCode::MisplacedTag, Some(9));
    has(&diagnostics, DiagnosticCode::UriWithoutTag, Some(14));
    let invalid: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::InvalidTagValue)
        .map(|diagnostic| diagnostic.line.unwrap())
        .collect();
    assert_eq!(invalid, [2, 5, 6, 10, 11, 12]);
    let dangling: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::TagWithoutUri)
        .map(|diagnostic| diagnostic.line.unwrap())
        .collect();
    assert_eq!(dangling, [15, 18]);
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity == Severity::Warning)
    );
    assert_eq!(playlist.target_duration, 6);
    assert_eq!(playlist.media_sequence, 5);
    assert_eq!(playlist.segments.len(), 3);
    let rendered = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::SegmentExceedsTarget)
        .unwrap()
        .to_string();
    assert_eq!(
        rendered,
        "line 7: EXTINF 6.6 rounds to 7, above the target duration 6"
    );
}

#[test]
fn numbers_outside_rfc_notation_are_read_with_a_warning() {
    let (playlist, diagnostics) = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:+6\n#EXT-X-MEDIA-SEQUENCE:+7\n#EXTINF:6e0,\na.ts\n\
         #EXT-X-BYTERANGE:+5@0\n#EXTINF:.5,\nb.ts\n",
    );
    let lines: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.line.unwrap(), diagnostic.code))
        .collect();
    assert_eq!(
        lines,
        [
            (2, DiagnosticCode::InvalidTagValue),
            (3, DiagnosticCode::InvalidTagValue),
            (4, DiagnosticCode::InvalidTagValue),
            (6, DiagnosticCode::InvalidTagValue),
        ]
    );
    assert_eq!(
        diagnostics[2].to_string(),
        "line 4: EXTINF duration \"6e0\" is not in decimal notation; read as 6"
    );
    assert_eq!(
        diagnostics[0].to_string(),
        "line 2: EXT-X-TARGETDURATION value \"+6\" is not a decimal integer; read as 6"
    );
    assert_eq!(playlist.target_duration, 6);
    assert_eq!(playlist.media_sequence, 7);
    let durations: Vec<f64> = playlist
        .segments
        .iter()
        .map(|segment| segment.duration)
        .collect();
    assert_eq!(durations, [6.0, 0.5]);
    assert_eq!(playlist.segments[1].byte_range, None);
}

#[test]
fn segment_tags_apply_to_the_next_segment_and_keys_until_the_next_key() {
    let (playlist, diagnostics) = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-DISCONTINUITY-SEQUENCE:2\n\
         #EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-MAP:URI=\"init.mp4\"\n\
         #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://k1\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n\
         #EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00.000+0000\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:4.0,first\na.m4s\n\
         #EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4.0,\nb.m4s\n\
         #EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:k2\"\n#EXT-X-BYTERANGE:500\n#EXTINF:4,\nc.m4s\n\
         #EXT-X-KEY:METHOD=X-CUSTOM\n# a comment\n#EXT-X-UNKNOWN-TAG:1\n#EXTINF:4,\nd.m4s\n",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(playlist.discontinuity_sequence, 2);
    assert!(playlist.independent_segments);
    let [a, b, c, d] = &playlist.segments[..] else {
        panic!("{:?}", playlist.segments)
    };
    assert_eq!(a.title.as_deref(), Some("first"));
    assert_eq!(a.map.as_deref(), Some("init.mp4"));
    assert_eq!(a.key.as_ref().unwrap().method, KeyMethod::SampleAes);
    assert_eq!(
        a.key.as_ref().unwrap().key_format.as_deref(),
        Some("com.apple.streamingkeydelivery")
    );
    assert_eq!(
        a.program_date_time.unwrap().to_string(),
        "2026-11-23T10:00:00Z"
    );
    assert_eq!(a.byte_range.unwrap().offset, Some(0));
    assert!(!a.discontinuity && !a.gap);
    assert!(b.discontinuity && b.gap && b.key.is_none() && b.program_date_time.is_none());
    assert_eq!(c.key.as_ref().unwrap().method, KeyMethod::SampleAesCtr);
    assert_eq!(c.byte_range.unwrap().offset, None);
    assert_eq!(
        d.key.as_ref().unwrap().method,
        KeyMethod::Other("X-CUSTOM".to_owned())
    );
    assert_eq!(d.key.as_ref().unwrap().method.as_str(), "X-CUSTOM");
    assert_eq!(playlist.newest_sequence(), Some(10));
}

#[test]
fn unusable_keys_and_maps_are_reported_and_ignored() {
    let (playlist, diagnostics) = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-KEY:URI=\"k\"\n#EXT-X-KEY\n#EXT-X-KEY:METHOD=\"open\n\
         #EXT-X-MAP:BYTERANGE=\"1@0\"\n#EXT-X-MAP\n#EXT-X-MAP:URI=\"x\n#EXT-X-SKIP:FOO=1\n#EXTINF:6,\na.ts\n",
    );
    let lines: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.line.unwrap(), diagnostic.code))
        .collect();
    assert_eq!(
        lines,
        [
            (3, DiagnosticCode::MissingAttribute),
            (4, DiagnosticCode::MissingAttribute),
            (5, DiagnosticCode::InvalidTagValue),
            (6, DiagnosticCode::MissingAttribute),
            (7, DiagnosticCode::MissingAttribute),
            (8, DiagnosticCode::InvalidTagValue),
            (9, DiagnosticCode::InvalidTagValue),
        ]
    );
    assert!(playlist.segments[0].key.is_none() && playlist.segments[0].map.is_none());
}

#[test]
fn low_latency_and_delta_playlists_number_their_segments_right() {
    let (playlist, diagnostics) = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=24\n\
         #EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-MEDIA-SEQUENCE:100\n#EXT-X-SKIP:SKIPPED-SEGMENTS=6\n\
         #EXTINF:4,\na.m4s\n#EXT-X-PART:DURATION=1.0,URI=\"p.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"q.m4s\"\n",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(playlist.low_latency);
    assert_eq!(playlist.newest_sequence(), Some(106));
    assert_eq!(playlist.sequence_of(0), 106);
}

#[test]
fn multivariant_breaches_are_warnings_on_their_line() {
    let (playlist, diagnostics) = multivariant(
        "#EXTM3U\n#EXT-X-VERSION:x\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-SESSION-KEY:METHOD=NONE\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.widevine\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\"\n#EXT-X-MEDIA:TYPE=TELEPATHY,GROUP-ID=\"a\",NAME=\"x\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\nstray.m3u8\n\
         #EXT-X-STREAM-INF:RESOLUTION=1280x720,FRAME-RATE=fast,AVERAGE-BANDWIDTH=many\nnobandwidth.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-STREAM-INF:BANDWIDTH=\"open\n\
         #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,FRAME-RATE=29.97,CLOSED-CAPTIONS=NONE\nlow.m3u8\n\
         #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1\n#EXT-X-I-FRAME-STREAM-INF:URI=\"open\n#EXT-X-STREAM-INF:BANDWIDTH=2\n",
    );
    let lines: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.line.unwrap(), diagnostic.code))
        .collect();
    assert_eq!(
        lines,
        [
            (2, DiagnosticCode::InvalidTagValue),
            (5, DiagnosticCode::InvalidTagValue),
            (7, DiagnosticCode::MissingAttribute),
            (8, DiagnosticCode::MissingAttribute),
            (9, DiagnosticCode::InvalidTagValue),
            (10, DiagnosticCode::UriWithoutTag),
            (11, DiagnosticCode::MissingAttribute),
            (11, DiagnosticCode::InvalidTagValue),
            (11, DiagnosticCode::InvalidTagValue),
            (13, DiagnosticCode::TagWithoutUri),
            (14, DiagnosticCode::InvalidTagValue),
            (14, DiagnosticCode::TagWithoutUri),
            (17, DiagnosticCode::MissingAttribute),
            (18, DiagnosticCode::InvalidTagValue),
            (19, DiagnosticCode::TagWithoutUri),
        ]
    );
    assert_eq!(playlist.version, Some(7));
    assert!(playlist.independent_segments);
    assert_eq!(playlist.session_keys.len(), 1);
    assert_eq!(playlist.renditions.len(), 0);
    let uris: Vec<_> = playlist
        .variants
        .iter()
        .map(|variant| variant.uri.as_str())
        .collect();
    assert_eq!(uris, ["nobandwidth.m3u8", "low.m3u8"]);
    let low = &playlist.variants[1];
    assert_eq!(low.frame_rate, Some(29.97));
    assert_eq!(low.closed_captions.as_deref(), Some("NONE"));
    assert_eq!(playlist.variants[0].resolution.unwrap().height, 720);
    assert!(playlist.i_frame_streams.is_empty());
}

#[test]
fn findings_are_capped_with_a_count_of_the_rest() {
    let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:6\n");
    for _ in 0..150 {
        text.push_str("#EXT-X-PROGRAM-DATE-TIME:never\n");
    }
    text.push_str("#EXTINF:6,\na.ts\n");
    let (_, diagnostics) = media(&text);
    assert_eq!(diagnostics.len(), 101);
    let last = diagnostics.last().unwrap();
    assert_eq!(last.code, DiagnosticCode::TooManyFindings);
    assert_eq!(last.to_string(), "50 more findings not listed");
}

#[test]
fn codes_have_stable_names() {
    let names: Vec<_> = [
        DiagnosticCode::NotUtf8,
        DiagnosticCode::ByteOrderMark,
        DiagnosticCode::MissingHeader,
        DiagnosticCode::MixedPlaylistTypes,
        DiagnosticCode::NotAPlaylist,
        DiagnosticCode::MissingTargetDuration,
        DiagnosticCode::NoSegments,
        DiagnosticCode::NoVariantStreams,
        DiagnosticCode::InvalidTagValue,
        DiagnosticCode::DuplicateTag,
        DiagnosticCode::MisplacedTag,
        DiagnosticCode::SegmentExceedsTarget,
        DiagnosticCode::UriWithoutTag,
        DiagnosticCode::TagWithoutUri,
        DiagnosticCode::MissingAttribute,
        DiagnosticCode::TooManyFindings,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        names,
        [
            "not_utf8",
            "byte_order_mark",
            "missing_header",
            "mixed_playlist_types",
            "not_a_playlist",
            "missing_target_duration",
            "no_segments",
            "no_variant_streams",
            "invalid_tag_value",
            "duplicate_tag",
            "misplaced_tag",
            "segment_exceeds_target",
            "uri_without_tag",
            "tag_without_uri",
            "missing_attribute",
            "too_many_findings",
        ]
    );
}

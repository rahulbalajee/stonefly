//! The playlist examples of RFC 8216 section 8, parsed.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use stonefly_infra_media::hls::{
    KeyMethod, MediaPlaylist, MediaType, MultivariantPlaylist, Playlist, Resolution, ladder_keys,
    parse,
};

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/hls/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(path).unwrap()
}

fn media(name: &str) -> MediaPlaylist {
    let parsed = parse(&fixture(name)).unwrap();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    match parsed.playlist {
        Playlist::Media(playlist) => playlist,
        Playlist::Multivariant(_) => panic!("{name} parsed as a multivariant playlist"),
    }
}

fn multivariant(name: &str) -> MultivariantPlaylist {
    let parsed = parse(&fixture(name)).unwrap();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    match parsed.playlist {
        Playlist::Multivariant(playlist) => playlist,
        Playlist::Media(_) => panic!("{name} parsed as a media playlist"),
    }
}

#[test]
fn simple_media_playlist() {
    let playlist = media("rfc8216-8-1-simple-media.m3u8");
    assert_eq!(playlist.target_duration, 10);
    assert_eq!(playlist.version, Some(3));
    assert!(playlist.end_list);
    let durations: Vec<f64> = playlist
        .segments
        .iter()
        .map(|segment| segment.duration)
        .collect();
    assert_eq!(durations, [9.009, 9.009, 3.003]);
    assert_eq!(
        playlist.segments[0].uri,
        "http://media.example.com/first.ts"
    );
    assert_eq!(playlist.newest_sequence(), Some(2));
}

#[test]
fn live_media_playlist() {
    let playlist = media("rfc8216-8-2-live-media.m3u8");
    assert_eq!(playlist.target_duration, 8);
    assert_eq!(playlist.media_sequence, 2680);
    assert_eq!(playlist.newest_sequence(), Some(2682));
    assert!(!playlist.end_list);
    assert_eq!(
        playlist.segments[2].uri,
        "https://priv.example.com/fileSequence2682.ts"
    );
}

#[test]
fn encrypted_media_playlist_keeps_each_key_until_the_next() {
    let playlist = media("rfc8216-8-3-encrypted-media.m3u8");
    assert_eq!(playlist.media_sequence, 7794);
    assert_eq!(playlist.target_duration, 15);
    let keys: Vec<_> = playlist
        .segments
        .iter()
        .map(|segment| segment.key.as_ref().unwrap().uri.clone().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "https://priv.example.com/key.php?r=52",
            "https://priv.example.com/key.php?r=52",
            "https://priv.example.com/key.php?r=52",
            "https://priv.example.com/key.php?r=53",
        ]
    );
    assert_eq!(
        playlist.segments[0].key.as_ref().unwrap().method,
        KeyMethod::Aes128
    );
}

#[test]
fn multivariant_playlist() {
    let playlist = multivariant("rfc8216-8-4-multivariant.m3u8");
    let bandwidths: Vec<_> = playlist
        .variants
        .iter()
        .map(|variant| variant.bandwidth)
        .collect();
    assert_eq!(
        bandwidths,
        [
            Some(1_280_000),
            Some(2_560_000),
            Some(7_680_000),
            Some(65_000)
        ]
    );
    assert_eq!(playlist.variants[0].average_bandwidth, Some(1_000_000));
    assert_eq!(playlist.variants[3].codecs.as_deref(), Some("mp4a.40.5"));
    assert_eq!(
        playlist.variants[3].uri,
        "http://example.com/audio-only.m3u8"
    );
}

#[test]
fn multivariant_playlist_with_i_frames() {
    let playlist = multivariant("rfc8216-8-5-multivariant-iframes.m3u8");
    assert_eq!(playlist.variants.len(), 4);
    let streams: Vec<_> = playlist
        .i_frame_streams
        .iter()
        .map(|stream| (stream.uri.as_str(), stream.bandwidth))
        .collect();
    assert_eq!(
        streams,
        [
            ("low/iframe.m3u8", Some(86_000)),
            ("mid/iframe.m3u8", Some(150_000)),
            ("hi/iframe.m3u8", Some(550_000)),
        ]
    );
}

#[test]
fn multivariant_playlist_with_alternative_audio() {
    let playlist = multivariant("rfc8216-8-6-multivariant-alternative-audio.m3u8");
    assert_eq!(playlist.renditions.len(), 3);
    let english = &playlist.renditions[0];
    assert_eq!(english.media_type, MediaType::Audio);
    assert_eq!(english.group_id, "aac");
    assert_eq!(english.name, "English");
    assert_eq!(english.language.as_deref(), Some("en"));
    assert!(english.default && english.autoselect);
    assert!(!playlist.renditions[2].autoselect);
    assert!(
        playlist
            .variants
            .iter()
            .all(|variant| variant.audio.as_deref() == Some("aac"))
    );
    let keys: Vec<_> = ladder_keys(&playlist)
        .iter()
        .map(|key| key.as_str().to_owned())
        .collect();
    assert_eq!(
        keys,
        [
            "low/video-only.m3u8",
            "mid/video-only.m3u8",
            "hi/video-only.m3u8",
            "main/english-audio.m3u8",
            "main/german-audio.m3u8",
            "commentary/audio-only.m3u8",
        ]
    );
}

#[test]
fn multivariant_playlist_with_alternative_video() {
    let playlist = multivariant("rfc8216-8-7-multivariant-alternative-video.m3u8");
    assert_eq!(playlist.renditions.len(), 9);
    assert!(
        playlist
            .renditions
            .iter()
            .all(|rendition| rendition.media_type == MediaType::Video)
    );
    let groups: Vec<_> = playlist
        .variants
        .iter()
        .map(|variant| variant.video.as_deref().unwrap())
        .collect();
    assert_eq!(groups, ["low", "mid", "hi"]);
    assert_eq!(playlist.variants[0].resolution, None::<Resolution>);
}

//! The `ManifestReader` port and its HLS reader.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_media::{
    HlsReader, Manifest, ManifestFormat, ManifestReader, ManifestView, Unreadable, reader_for,
};

#[test]
fn formats_have_stable_names_and_each_has_a_reader() {
    for format in ManifestFormat::ALL {
        assert_eq!(ManifestFormat::parse(format.as_str()), Some(format));
        assert_eq!(reader_for(format).format(), format);
    }
    assert_eq!(ManifestFormat::Hls.to_string(), "hls");
    assert_eq!(ManifestFormat::parse("HLS"), None);
    assert_eq!(ManifestFormat::parse("dash"), None);
}

#[test]
fn a_multivariant_playlist_reads_as_a_ladder_with_its_breaches() {
    let manifest = HlsReader
        .read(b"#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=640x360\nlow.m3u8?t=1\n#EXT-X-STREAM-INF:BANDWIDTH=2\nhi.m3u8\n")
        .unwrap();
    let Manifest::Ladder(ladder) = manifest else {
        panic!("not a ladder: {manifest:?}")
    };
    let keys: Vec<_> = ladder.renditions.iter().map(|key| key.as_str()).collect();
    assert_eq!(keys, ["low.m3u8", "hi.m3u8"]);
    assert_eq!(ladder.spec_warnings.len(), 1);
    assert_eq!(
        ladder.spec_warnings[0].to_string(),
        "line 2: EXT-X-STREAM-INF has no BANDWIDTH"
    );
}

#[test]
fn a_media_playlist_reads_as_a_rendition() {
    let manifest = reader_for(ManifestFormat::Hls)
        .read(b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:9\n#EXTINF:4,\na.ts\n")
        .unwrap();
    let Manifest::Rendition(snapshot) = manifest else {
        panic!("not a rendition: {manifest:?}")
    };
    assert_eq!(snapshot.newest_sequence, 9);
    assert!(snapshot.spec_warnings.is_empty());
}

#[test]
fn an_unusable_body_becomes_an_invalid_read_with_its_line() {
    let unreadable = HlsReader
        .read(b"<html>Service Unavailable</html>")
        .unwrap_err();
    assert_eq!(
        unreadable,
        Unreadable {
            detail: "invalid playlist: line 1: the first line is not #EXTM3U (an error page served as a playlist?)".to_owned()
        }
    );
    assert_eq!(unreadable.to_string(), unreadable.detail);
    let failure = FetchFailure::from(unreadable);
    assert_eq!(failure.kind, FailureKind::Invalid);
    assert!(failure.detail.contains("line 1"));
}

/// A multivariant playlist listing `entries` variants, then a repeat of the eighth one's URI
/// with a query, which de-duplication must drop.
fn wide_ladder(entries: usize) -> String {
    let mut body = String::from("#EXTM3U\n");
    for index in 0..entries {
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={index}\nv{index}.m3u8\n"
        ));
    }
    body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=1\nv7.m3u8?again=1\n");
    body
}

fn read_time(body: &str) -> std::time::Duration {
    let started = std::time::Instant::now();
    let view = HlsReader.view(body.as_bytes()).unwrap();
    let elapsed = started.elapsed();
    assert!(matches!(view, ManifestView::Ladder(_)), "not a ladder");
    elapsed
}

#[test]
fn a_ladder_reads_in_time_linear_in_its_entries() {
    // A 5 MiB body (the fetcher's playlist cap) holds about 100,000 variants. Keys are
    // de-duplicated as the ladder is read; comparing each with every earlier one took minutes
    // of a worker thread on such a ladder, before any limit of the agent could apply.
    //
    // Measured mainly as how the time grows, not against a tight wall-clock limit, which a
    // machine busy with other builds failed (5.09 s against 5 s for 100,000 entries). Ten
    // times the entries take about ten times as long when the reader is linear and about a
    // hundred times when it compares each entry with every earlier one; 40 sits between with
    // room for either. Each size counts
    // its fastest read, since load only ever slows a read down, and the sizes take turns so a
    // spell of load falls on both. The sizes are large enough that a read lasts tens of
    // milliseconds at least (at 1,000 entries a 4 ms read under load gave a ratio of 41), and a
    // first read of the smaller size fails a quadratic reader in seconds rather than letting
    // the larger one hang the run: 10,000 entries take well under a second when linear and
    // about 20 s when each entry is compared with every earlier one.
    let (small, large) = (wide_ladder(10_000), wide_ladder(100_000));
    let first = read_time(&small);
    assert!(
        first < std::time::Duration::from_secs(5),
        "10,000 entries took {first:?}: is each entry compared with every earlier one?"
    );
    let mut fastest = (first, std::time::Duration::MAX);
    let mut ratio = f64::INFINITY;
    for _ in 0..3 {
        fastest.0 = fastest.0.min(read_time(&small));
        fastest.1 = fastest.1.min(read_time(&large));
        ratio = fastest.1.as_secs_f64() / fastest.0.as_secs_f64();
        if ratio < 40.0 {
            break;
        }
    }
    assert!(
        ratio < 40.0,
        "10 times the entries took {ratio:.0} times as long ({:?} for 10,000, {:?} for 100,000)",
        fastest.0,
        fastest.1
    );

    // And a ladder as wide as the cap allows reads whole, the repeat dropped.
    let ManifestView::Ladder(ladder) = HlsReader.view(wide_ladder(100_000).as_bytes()).unwrap()
    else {
        panic!("not a ladder");
    };
    assert_eq!(
        ladder.renditions.len(),
        100_000,
        "the repeat of v7 is dropped"
    );
    assert_eq!(ladder.snapshot.renditions.len(), 100_000);
    assert_eq!(ladder.renditions[7].uri, "v7.m3u8");
}

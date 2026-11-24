//! Where segment bytes come from: a port with two adapters.
//!
//! [`SyntheticSegments`] serves null MPEG-TS packets of the size the declared bandwidth gives,
//! for Rust tests and for streams of any segment duration: Phase 1 never decodes, so the size
//! is what matters. [`MediaDirectory`] serves real segments rendered by ffmpeg at image build,
//! looping, and only for streams that match how they were rendered. Content faults (black,
//! frozen or silent pictures, Phase 5) arrive as a third source.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use jiff::SignedDuration;
use serde::Deserialize;

use super::config::{Name, OriginConfig, RenditionConfig, Resolution, StreamConfig};

/// The file the render stage writes beside the renditions, saying how they were rendered.
pub const MEDIA_MANIFEST: &str = "manifest.json";

/// MPEG-TS packets are 188 bytes.
const PACKET: usize = 188;

/// A source of segment bytes.
pub trait SegmentSource: Send + Sync + fmt::Debug {
    /// Short name for logs: `synthetic`, `media-directory`.
    fn kind(&self) -> &'static str;

    /// Segments before the content repeats. Media with timestamps restarts them at each
    /// wrap, so playlists mark a discontinuity there. `None` when nothing repeats or the
    /// bytes carry no timestamps.
    fn loop_length(&self) -> Option<u64>;

    /// Refuses, at start, a configuration this source cannot serve.
    fn check(&self, config: &OriginConfig) -> Result<(), SegmentError>;

    /// The bytes of one segment.
    fn segment(&self, request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError>;
}

/// Which segment to serve.
#[derive(Debug, Clone, Copy)]
pub struct SegmentRequest<'a> {
    pub stream: &'a StreamConfig,
    pub rendition: &'a RenditionConfig,
    /// Position on the stream's timeline: the media sequence number before any sequence
    /// jump fault shifts it.
    pub index: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum SegmentError {
    #[error("cannot read the media directory {path}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },

    #[error("media directory {path}: {reason}")]
    Layout { path: String, reason: String },

    #[error("rendition {0} has no media in the media directory")]
    MissingRendition(String),

    #[error("cannot read the media manifest {path}")]
    Manifest {
        path: String,
        #[source]
        source: serde_json::Error,
    },

    /// A stream the rendered media cannot serve truthfully.
    #[error("{0}")]
    Mismatch(String),
}

/// Null packets (PID 0x1FFF), as many as the rendition's bandwidth fills in one segment.
/// Decoders discard them. The first packet's payload names the segment
/// (`stonefly-testorigin demo/720p/42`) so a test can tell which one it fetched.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyntheticSegments;

impl SegmentSource for SyntheticSegments {
    fn kind(&self) -> &'static str {
        "synthetic"
    }

    fn loop_length(&self) -> Option<u64> {
        None
    }

    fn check(&self, _config: &OriginConfig) -> Result<(), SegmentError> {
        // Any rendition has a size, so any configuration can be served.
        Ok(())
    }

    fn segment(&self, request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        let bytes = request
            .rendition
            .segment_bytes(request.stream.segment_duration);
        let packets = usize::try_from(bytes)
            .unwrap_or(usize::MAX)
            .checked_div(PACKET)
            .unwrap_or(0)
            .max(1);
        let mut out = Vec::with_capacity(packets.saturating_mul(PACKET));
        for _ in 0..packets {
            out.extend_from_slice(&NULL_PACKET_HEADER);
            out.resize(out.len() + (PACKET - NULL_PACKET_HEADER.len()), 0xFF);
        }
        let label = format!(
            "stonefly-testorigin {}/{}/{}",
            request.stream.name, request.rendition.name, request.index
        );
        let room = PACKET - NULL_PACKET_HEADER.len();
        let label = label.as_bytes().get(..room).unwrap_or(label.as_bytes());
        if let Some(payload) =
            out.get_mut(NULL_PACKET_HEADER.len()..NULL_PACKET_HEADER.len() + label.len())
        {
            payload.copy_from_slice(label);
        }
        Ok(Bytes::from(out))
    }
}

/// Wraps an I/O error with the path it concerns.
fn read(at: &Path) -> impl FnOnce(io::Error) -> SegmentError + '_ {
    move |source| SegmentError::Read {
        path: at.display().to_string(),
        source,
    }
}

/// Sync byte, PID 0x1FFF (null), payload only, continuity counter 0. Receivers ignore the
/// payload of null packets (ISO/IEC 13818-1 section 2.4.3.3).
const NULL_PACKET_HEADER: [u8; 4] = [0x47, 0x1F, 0xFF, 0x10];

/// How the media was rendered, from [`MEDIA_MANIFEST`]: the render stage writes it, and the
/// origin refuses to serve a stream that does not match it, because a 2 s stream served from
/// 4 s files would tell the probe one cadence in its playlists and play another.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaManifest {
    segment_duration: SignedDuration,
    /// Files per rendition: the loop's length in segments.
    loop_segments: u64,
    renditions: Vec<RenderedRendition>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderedRendition {
    name: Name,
    resolution: Option<Resolution>,
}

/// Rendered segments, one subdirectory per rendition (`720p/000.ts`, `720p/001.ts`, ...),
/// with [`MEDIA_MANIFEST`] beside them, read into memory at start and served in a loop:
/// segment `n` is file `n mod L`. Every rendition holds the same number of files, so the loops
/// stay aligned.
pub struct MediaDirectory {
    path: PathBuf,
    manifest: MediaManifest,
    renditions: BTreeMap<String, Vec<Bytes>>,
    loop_length: u64,
}

impl MediaDirectory {
    /// Reads the manifest and every rendition's segments into memory, refusing a directory
    /// that does not match its manifest. A few tens of megabytes for the image's 64 s loop,
    /// and no file system access once serving starts.
    pub fn load(path: &Path) -> Result<Self, SegmentError> {
        let shown = path.display().to_string();
        let layout = |reason: String| SegmentError::Layout {
            path: shown.clone(),
            reason,
        };
        let manifest_path = path.join(MEDIA_MANIFEST);
        let text = std::fs::read(&manifest_path).map_err(read(&manifest_path))?;
        let manifest: MediaManifest =
            serde_json::from_slice(&text).map_err(|source| SegmentError::Manifest {
                path: manifest_path.display().to_string(),
                source,
            })?;

        let mut renditions = BTreeMap::new();
        for entry in std::fs::read_dir(path).map_err(read(path))? {
            let entry = entry.map_err(read(path))?;
            let directory = entry.path();
            if !entry.file_type().map_err(read(&directory))?.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let mut files: Vec<PathBuf> = std::fs::read_dir(&directory)
                .map_err(read(&directory))?
                .filter_map(Result::ok)
                .map(|file| file.path())
                .filter(|file| file.extension().is_some_and(|extension| extension == "ts"))
                .collect();
            files.sort();
            let mut segments = Vec::with_capacity(files.len());
            for file in &files {
                segments.push(Bytes::from(std::fs::read(file).map_err(read(file))?));
            }
            renditions.insert(name, segments);
        }

        let listed: BTreeSet<&str> = manifest
            .renditions
            .iter()
            .map(|rendition| rendition.name.as_str())
            .collect();
        let found: BTreeSet<&str> = renditions.keys().map(String::as_str).collect();
        if listed != found {
            return Err(layout(format!(
                "{MEDIA_MANIFEST} lists the renditions {} but the directory holds {}",
                join(listed),
                join(found)
            )));
        }
        if manifest.loop_segments == 0 || !manifest.segment_duration.is_positive() {
            return Err(layout(format!(
                "{MEDIA_MANIFEST} needs a positive segment_duration and loop_segments"
            )));
        }
        for (name, segments) in &renditions {
            if u64::try_from(segments.len()).ok() != Some(manifest.loop_segments) {
                return Err(layout(format!(
                    "rendition {name} holds {} .ts segments; {MEDIA_MANIFEST} says {}",
                    segments.len(),
                    manifest.loop_segments
                )));
            }
        }
        Ok(Self {
            path: path.to_owned(),
            loop_length: manifest.loop_segments,
            manifest,
            renditions,
        })
    }
}

fn join<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

impl fmt::Debug for MediaDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaDirectory")
            .field("path", &self.path)
            .field("segment_duration", &self.manifest.segment_duration)
            .field("renditions", &self.renditions.keys().collect::<Vec<_>>())
            .field("loop_length", &self.loop_length)
            .finish()
    }
}

impl SegmentSource for MediaDirectory {
    fn kind(&self) -> &'static str {
        "media-directory"
    }

    fn loop_length(&self) -> Option<u64> {
        Some(self.loop_length)
    }

    /// Refuses a stream whose segment duration differs from the rendered one, or that
    /// names a rendition the media lacks or declares another resolution for it.
    fn check(&self, config: &OriginConfig) -> Result<(), SegmentError> {
        let rendered = &self.manifest;
        let names = join(rendered.renditions.iter().map(|r| r.name.as_str()));
        for stream in &config.streams {
            let mismatch = |reason: String| {
                Err(SegmentError::Mismatch(format!(
                    "stream {}: {reason}. The media in {} was rendered with {:#} segments for \
                     {names}; serve other streams with --segments synthetic",
                    stream.name,
                    self.path.display(),
                    rendered.segment_duration
                )))
            };
            if stream.segment_duration != rendered.segment_duration {
                return mismatch(format!(
                    "segment_duration {:#} differs from the media's, so its playlists would \
                     declare a cadence its segments do not play",
                    stream.segment_duration
                ));
            }
            for rendition in &stream.renditions {
                let Some(media) = rendered
                    .renditions
                    .iter()
                    .find(|media| media.name == rendition.name)
                else {
                    return mismatch(format!("rendition {} was not rendered", rendition.name));
                };
                if let (Some(declared), Some(actual)) = (rendition.resolution, media.resolution)
                    && declared != actual
                {
                    return mismatch(format!(
                        "rendition {} declares {}x{} but was rendered at {}x{}",
                        rendition.name,
                        declared.width,
                        declared.height,
                        actual.width,
                        actual.height
                    ));
                }
            }
        }
        Ok(())
    }

    fn segment(&self, request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        let name = request.rendition.name.as_str();
        let segments = self
            .renditions
            .get(name)
            .ok_or_else(|| SegmentError::MissingRendition(name.to_owned()))?;
        let position = usize::try_from(request.index % self.loop_length).unwrap_or(0);
        segments
            .get(position)
            .cloned()
            .ok_or_else(|| SegmentError::MissingRendition(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn config() -> OriginConfig {
        OriginConfig::from_json(
            r#"{"streams": [{"name": "demo", "segment_duration": "2s", "renditions": [
                {"name": "high", "bandwidth": 1000000, "codecs": "avc1.64001f"},
                {"name": "low", "bandwidth": 200000, "codecs": "avc1.4d401e"}]}]}"#,
        )
        .unwrap()
    }

    fn request(config: &OriginConfig, rendition: usize, index: u64) -> SegmentRequest<'_> {
        let stream = &config.streams[0];
        SegmentRequest {
            stream,
            rendition: &stream.renditions[rendition],
            index,
        }
    }

    /// A fresh directory under the system temp dir, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "stonefly-testkit-media-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self, relative: &str, content: &[u8]) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn synthetic_segments_are_null_packets_of_the_declared_size() {
        let config = config();
        let bytes = SyntheticSegments.segment(&request(&config, 0, 7)).unwrap();
        // 1 Mbit/s for 2 s is 250,000 bytes; whole packets, so 1,329 of them.
        assert_eq!(bytes.len(), 1_329 * PACKET);
        for packet in bytes.chunks(PACKET) {
            assert_eq!(packet.len(), PACKET);
            assert_eq!(packet[0], 0x47, "sync byte");
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            assert_eq!(pid, 0x1FFF, "null packet PID");
        }
    }

    #[test]
    fn synthetic_segments_name_themselves_and_are_deterministic() {
        let config = config();
        let first = SyntheticSegments.segment(&request(&config, 1, 42)).unwrap();
        let again = SyntheticSegments.segment(&request(&config, 1, 42)).unwrap();
        let next = SyntheticSegments.segment(&request(&config, 1, 43)).unwrap();
        assert_eq!(first, again);
        assert_ne!(first, next);
        let label = b"stonefly-testorigin demo/low/42";
        assert_eq!(&first[4..4 + label.len()], label);
        assert_eq!(SyntheticSegments.loop_length(), None);
        assert!(SyntheticSegments.check(&config).is_ok());
    }

    /// A manifest as the image's render stage writes it.
    fn manifest(segment_duration: &str, loop_segments: u64, renditions: &[(&str, &str)]) -> String {
        let renditions: Vec<String> = renditions
            .iter()
            .map(|(name, resolution)| {
                format!(r#"{{"name": "{name}", "resolution": "{resolution}"}}"#)
            })
            .collect();
        format!(
            r#"{{"segment_duration": "{segment_duration}", "loop_segments": {loop_segments},
                "renditions": [{}]}}"#,
            renditions.join(", ")
        )
    }

    /// `high` and `low` at 2 s, `count` files each, with a matching manifest.
    fn rendered(count: u64) -> Scratch {
        let scratch = Scratch::new();
        scratch.file(
            "manifest.json",
            manifest("2s", count, &[("high", "1280x720"), ("low", "640x360")]).as_bytes(),
        );
        for rendition in ["high", "low"] {
            for index in 0..count {
                scratch.file(&format!("{rendition}/{index:03}.ts"), b"x");
            }
        }
        scratch
    }

    #[test]
    fn a_media_directory_loops_its_files_in_name_order() {
        let scratch = Scratch::new();
        scratch.file(
            "manifest.json",
            manifest("2s", 3, &[("high", "1280x720"), ("low", "640x360")]).as_bytes(),
        );
        for rendition in ["high", "low"] {
            for (index, name) in ["002.ts", "000.ts", "001.ts"].iter().enumerate() {
                scratch.file(
                    &format!("{rendition}/{name}"),
                    format!("{rendition}-{name}-{index}").as_bytes(),
                );
            }
            scratch.file(&format!("{rendition}/notes.txt"), b"ignored");
        }
        let media = MediaDirectory::load(&scratch.0).unwrap();
        assert_eq!(media.loop_length(), Some(3));
        let config = config();
        assert!(media.check(&config).is_ok());
        let served: Vec<Bytes> = (0..5)
            .map(|index| media.segment(&request(&config, 1, index)).unwrap())
            .collect();
        assert!(served[0].starts_with(b"low-000.ts"));
        assert!(served[1].starts_with(b"low-001.ts"));
        assert!(served[2].starts_with(b"low-002.ts"));
        assert_eq!(
            served[3], served[0],
            "segment 3 is the loop's first file again"
        );
        assert_eq!(served[4], served[1]);
    }

    #[test]
    fn a_media_directory_serves_a_subset_of_its_renditions() {
        let media = MediaDirectory::load(&rendered(2).0).unwrap();
        let one = OriginConfig::from_json(
            r#"{"streams": [{"name": "demo", "segment_duration": "2s", "renditions": [
                {"name": "low", "bandwidth": 200000, "codecs": "avc1.4d401e"}]}]}"#,
        )
        .unwrap();
        assert!(media.check(&one).is_ok());
    }

    #[test]
    fn a_media_directory_refuses_a_stream_it_was_not_rendered_for() {
        let media = MediaDirectory::load(&rendered(2).0).unwrap();
        let cases = [
            (
                r#"{"streams": [{"name": "fast", "segment_duration": "1s", "renditions": [
                    {"name": "high", "bandwidth": 1000000, "codecs": "avc1.64001f"}]}]}"#,
                &[
                    "stream fast",
                    "1s",
                    "rendered with 2s segments",
                    "--segments synthetic",
                ][..],
            ),
            (
                r#"{"streams": [{"name": "demo", "segment_duration": "2s", "renditions": [
                    {"name": "4k", "bandwidth": 1000000, "codecs": "avc1.64001f"}]}]}"#,
                &["4k", "high, low"][..],
            ),
            (
                r#"{"streams": [{"name": "demo", "segment_duration": "2s", "renditions": [
                    {"name": "high", "bandwidth": 1000000, "codecs": "avc1.64001f",
                     "resolution": "1920x1080"}]}]}"#,
                &["high", "1920x1080", "1280x720"][..],
            ),
        ];
        for (json, expected) in cases {
            let config = OriginConfig::from_json(json).unwrap();
            let err = media.check(&config).unwrap_err().to_string();
            for part in expected {
                assert!(err.contains(part), "{json}\n=> {err}");
            }
        }
    }

    #[test]
    fn a_media_directory_must_match_its_manifest() {
        let missing = Scratch::new();
        missing.file("high/000.ts", b"x");
        let err = MediaDirectory::load(&missing.0).unwrap_err().to_string();
        assert!(err.contains("manifest.json"), "{err}");

        let garbled = rendered(2);
        garbled.file("manifest.json", b"{\"segment_duration\": \"2s\"}");
        let err = MediaDirectory::load(&garbled.0).unwrap_err();
        assert!(err.to_string().contains("manifest.json"), "{err}");

        // The manifest says 3 segments a rendition; the directories hold 2.
        let short = rendered(2);
        short.file(
            "manifest.json",
            manifest("2s", 3, &[("high", "1280x720"), ("low", "640x360")]).as_bytes(),
        );
        let err = MediaDirectory::load(&short.0).unwrap_err().to_string();
        assert!(err.contains("3"), "{err}");

        // A rendition the manifest names has no directory, or one it does not name has one.
        let absent = rendered(2);
        absent.file(
            "manifest.json",
            manifest(
                "2s",
                2,
                &[("high", "1280x720"), ("low", "640x360"), ("mid", "960x540")],
            )
            .as_bytes(),
        );
        let err = MediaDirectory::load(&absent.0).unwrap_err().to_string();
        assert!(err.contains("mid"), "{err}");
        let extra = rendered(2);
        extra.file("other/000.ts", b"x");
        extra.file("other/001.ts", b"x");
        let err = MediaDirectory::load(&extra.0).unwrap_err().to_string();
        assert!(err.contains("other"), "{err}");

        let missing = Path::new("/nonexistent/stonefly-media");
        let err = MediaDirectory::load(missing).unwrap_err();
        assert!(
            err.to_string().contains("/nonexistent/stonefly-media"),
            "{err}"
        );
    }
}

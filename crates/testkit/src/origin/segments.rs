//! Where segment bytes come from: a port with two adapters.
//!
//! [`SyntheticSegments`] serves null MPEG-TS packets of the size the declared bandwidth gives,
//! for Rust tests: Phase 1 never decodes, so the size is what matters. [`MediaDirectory`]
//! serves real segments rendered by ffmpeg at image build, looping. Content faults (black,
//! frozen or silent pictures, Phase 5) arrive as a third source.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use axum::body::Bytes;

use super::config::{OriginConfig, RenditionConfig, StreamConfig};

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

/// Rendered segments, one subdirectory per rendition (`720p/000.ts`, `720p/001.ts`, ...),
/// read into memory at start and served in a loop: segment `n` is file `n mod L`. Every
/// rendition must hold the same number of files, so the loops stay aligned.
pub struct MediaDirectory {
    path: PathBuf,
    renditions: BTreeMap<String, Vec<Bytes>>,
    loop_length: u64,
}

impl MediaDirectory {
    /// Reads every rendition's segments into memory. A few tens of megabytes for the image's
    /// 60 s loop, and no file system access once serving starts.
    pub fn load(path: &Path) -> Result<Self, SegmentError> {
        let shown = path.display().to_string();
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
        let mut counts = renditions.values().map(Vec::len);
        let Some(count) = counts.next() else {
            return Err(SegmentError::Layout {
                path: shown,
                reason: "no rendition subdirectories".to_owned(),
            });
        };
        if count == 0 || counts.any(|other| other != count) {
            let found: Vec<String> = renditions
                .iter()
                .map(|(name, segments)| format!("{name}: {}", segments.len()))
                .collect();
            return Err(SegmentError::Layout {
                path: shown,
                reason: format!(
                    "every rendition needs the same number of .ts segments, at least one \
                     (found {})",
                    found.join(", ")
                ),
            });
        }
        Ok(Self {
            path: path.to_owned(),
            renditions,
            loop_length: u64::try_from(count).unwrap_or(u64::MAX),
        })
    }
}

impl fmt::Debug for MediaDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaDirectory")
            .field("path", &self.path)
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

    fn check(&self, config: &OriginConfig) -> Result<(), SegmentError> {
        for stream in &config.streams {
            for rendition in &stream.renditions {
                if !self.renditions.contains_key(rendition.name.as_str()) {
                    return Err(SegmentError::MissingRendition(rendition.name.to_string()));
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

    #[test]
    fn a_media_directory_loops_its_files_in_name_order() {
        let scratch = Scratch::new();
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
    fn a_media_directory_must_cover_every_configured_rendition() {
        let scratch = Scratch::new();
        scratch.file("high/000.ts", b"x");
        let media = MediaDirectory::load(&scratch.0).unwrap();
        let err = media.check(&config()).unwrap_err();
        assert!(err.to_string().contains("low"), "{err}");
    }

    #[test]
    fn a_media_directory_with_uneven_or_no_segments_is_refused() {
        let uneven = Scratch::new();
        uneven.file("high/000.ts", b"x");
        uneven.file("high/001.ts", b"x");
        uneven.file("low/000.ts", b"x");
        let err = MediaDirectory::load(&uneven.0).unwrap_err();
        assert!(err.to_string().contains("same number"), "{err}");

        let empty = Scratch::new();
        let err = MediaDirectory::load(&empty.0).unwrap_err();
        assert!(err.to_string().contains("no rendition"), "{err}");

        let missing = Path::new("/nonexistent/stonefly-media");
        let err = MediaDirectory::load(missing).unwrap_err();
        assert!(
            err.to_string().contains("/nonexistent/stonefly-media"),
            "{err}"
        );
    }
}

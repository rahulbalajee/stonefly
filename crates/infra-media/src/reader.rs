//! The `ManifestReader` port: the bytes of a manifest in, the domain's format-neutral
//! observations out. The agent picks a reader by the endpoint's [`ManifestFormat`] and never
//! looks inside a manifest itself, so a new format is a new reader and a new variant here,
//! with the checks and the state machine unchanged.

use std::fmt;

use jiff::SignedDuration;
use stonefly_domain::probe::{
    FailureKind, FetchFailure, LadderSnapshot, RenditionKey, RenditionSnapshot,
};

use crate::hls;

/// The manifest formats Stonefly reads. The names are stable: endpoints store them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestFormat {
    /// HTTP Live Streaming (RFC 8216).
    Hls,
}

impl ManifestFormat {
    pub const ALL: [Self; 1] = [Self::Hls];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.as_str() == raw)
    }
}

impl fmt::Display for ManifestFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a manifest turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Manifest {
    /// A ladder: the renditions to follow (an HLS multivariant playlist).
    Ladder(LadderSnapshot),
    /// One rendition's segment list (an HLS media playlist).
    Rendition(RenditionSnapshot),
}

/// A manifest as a probe session follows it: what the checks judge, and where the session goes
/// next (the renditions of a ladder, the segments of a rendition), in format-neutral terms. The
/// session never looks inside a manifest itself, so it reads DASH the day a DASH reader exists.
#[derive(Debug, Clone, PartialEq)]
pub enum ManifestView {
    Ladder(LadderView),
    Rendition(RenditionView),
}

impl ManifestView {
    /// What the checks judge, without the links.
    pub fn into_manifest(self) -> Manifest {
        match self {
            Self::Ladder(view) => Manifest::Ladder(view.snapshot),
            Self::Rendition(view) => Manifest::Rendition(view.snapshot),
        }
    }
}

/// A ladder with its renditions.
#[derive(Debug, Clone, PartialEq)]
pub struct LadderView {
    pub snapshot: LadderSnapshot,
    /// One entry per key of `snapshot.renditions`, in the same order. A session that reads
    /// every rendition reads exactly these: the checks count a listed key without reads as
    /// unprobed (ADR 0012), so the two lists must never differ.
    pub renditions: Vec<LadderEntry>,
    /// The encryption method the ladder announces for its renditions (HLS
    /// `EXT-X-SESSION-KEY`), `None` when it announces none.
    pub encryption: Option<String>,
}

/// One rendition a ladder lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LadderEntry {
    pub key: RenditionKey,
    /// The URI as the ladder writes it, query included: resolve it against the ladder's URL.
    /// It may carry a token, so it is for requests only, never for a record or a log.
    pub uri: String,
    /// A variant of the ladder (HLS `EXT-X-STREAM-INF`) rather than an alternative rendition
    /// of one of its groups (HLS `EXT-X-MEDIA`, such as an audio language).
    pub variant: bool,
    /// Peak bits per second, for variants that declare it.
    pub bandwidth: Option<u64>,
    /// `WIDTHxHEIGHT`, for variants that declare it.
    pub resolution: Option<String>,
    pub codecs: Option<String>,
}

/// A rendition's segment list with its segments.
#[derive(Debug, Clone, PartialEq)]
pub struct RenditionView {
    pub snapshot: RenditionSnapshot,
    /// Every segment the read lists, oldest first.
    pub segments: Vec<SegmentLink>,
    /// The encryption method in force for the newest segment, `None` when it is clear.
    pub encryption: Option<String>,
    /// Whether any segment carries a wall-clock timestamp, which the live-edge check needs.
    pub program_date_time: bool,
}

/// One segment a rendition lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentLink {
    pub sequence: u64,
    /// As the playlist writes it; like [`LadderEntry::uri`], for requests only.
    pub uri: String,
    /// As the playlist declares it.
    pub duration: SignedDuration,
    /// The playlist declares that the segment has no media (HLS `EXT-X-GAP`).
    pub gap: bool,
    /// The segment is a byte range of the resource `uri` names (HLS `EXT-X-BYTERANGE`), not
    /// the whole of it.
    pub byte_range: bool,
}

/// A manifest that arrived but cannot be used. Becomes a [`FailureKind::Invalid`] read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    /// Operator-facing reason, with the line when there is one. Holds no secrets: it quotes
    /// at most a tag's value, never a URL.
    pub detail: String,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Unreadable {}

impl From<Unreadable> for FetchFailure {
    fn from(unreadable: Unreadable) -> Self {
        Self::new(FailureKind::Invalid, unreadable.detail)
    }
}

/// Reads one manifest format. Implementations are pure: no I/O, no clock, no state, so one
/// instance serves every endpoint of its format.
pub trait ManifestReader: fmt::Debug + Send + Sync {
    fn format(&self) -> ManifestFormat;

    /// Reads a manifest body with the links a probe session follows. Never panics, whatever
    /// the bytes.
    fn view(&self, body: &[u8]) -> Result<ManifestView, Unreadable>;

    /// Reads a manifest body for what the checks judge. Never panics, whatever the bytes.
    fn read(&self, body: &[u8]) -> Result<Manifest, Unreadable> {
        self.view(body).map(ManifestView::into_manifest)
    }
}

/// The HLS reader, backed by [`hls::parse`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HlsReader;

impl ManifestReader for HlsReader {
    fn format(&self) -> ManifestFormat {
        ManifestFormat::Hls
    }

    fn view(&self, body: &[u8]) -> Result<ManifestView, Unreadable> {
        let parsed = hls::parse(body).map_err(|invalid| Unreadable {
            detail: invalid.to_string(),
        })?;
        Ok(match &parsed.playlist {
            hls::Playlist::Multivariant(playlist) => {
                let renditions = hls::ladder_entries(playlist);
                ManifestView::Ladder(LadderView {
                    snapshot: LadderSnapshot {
                        renditions: renditions.iter().map(|entry| entry.key.clone()).collect(),
                        spec_warnings: hls::spec_warnings(&parsed.diagnostics),
                    },
                    renditions,
                    encryption: playlist
                        .session_keys
                        .first()
                        .map(|key| key.method.as_str().to_owned()),
                })
            }
            hls::Playlist::Media(playlist) => ManifestView::Rendition(RenditionView {
                snapshot: hls::rendition_snapshot(playlist, &parsed.diagnostics),
                segments: hls::segment_links(playlist),
                encryption: playlist
                    .segments
                    .last()
                    .and_then(|segment| segment.key.as_ref())
                    .map(|key| key.method.as_str().to_owned()),
                program_date_time: playlist
                    .segments
                    .iter()
                    .any(|segment| segment.program_date_time.is_some()),
            }),
        })
    }
}

/// The reader for a format. The single place a new format is registered.
pub fn reader_for(format: ManifestFormat) -> &'static dyn ManifestReader {
    match format {
        ManifestFormat::Hls => &HlsReader,
    }
}

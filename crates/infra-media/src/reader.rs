//! The `ManifestReader` port: the bytes of a manifest in, the domain's format-neutral
//! observations out. The agent picks a reader by the endpoint's [`ManifestFormat`] and never
//! looks inside a manifest itself, so a new format is a new reader and a new variant here,
//! with the checks and the state machine unchanged.

use std::fmt;

use stonefly_domain::probe::{FailureKind, FetchFailure, LadderSnapshot, RenditionSnapshot};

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

    /// Reads a manifest body. Never panics, whatever the bytes.
    fn read(&self, body: &[u8]) -> Result<Manifest, Unreadable>;
}

/// The HLS reader, backed by [`hls::parse`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HlsReader;

impl ManifestReader for HlsReader {
    fn format(&self) -> ManifestFormat {
        ManifestFormat::Hls
    }

    fn read(&self, body: &[u8]) -> Result<Manifest, Unreadable> {
        let parsed = hls::parse(body).map_err(|invalid| Unreadable {
            detail: invalid.to_string(),
        })?;
        Ok(match &parsed.playlist {
            hls::Playlist::Multivariant(playlist) => Manifest::Ladder(LadderSnapshot {
                renditions: hls::ladder_keys(playlist),
                spec_warnings: hls::spec_warnings(&parsed.diagnostics),
            }),
            hls::Playlist::Media(playlist) => {
                Manifest::Rendition(hls::rendition_snapshot(playlist, &parsed.diagnostics))
            }
        })
    }
}

/// The reader for a format. The single place a new format is registered.
pub fn reader_for(format: ManifestFormat) -> &'static dyn ManifestReader {
    match format {
        ManifestFormat::Hls => &HlsReader,
    }
}

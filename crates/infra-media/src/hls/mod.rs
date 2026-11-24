//! HLS playlists (RFC 8216).
//!
//! [`parse`] reads the bytes of a playlist into a [`Playlist`]. It does not stop at the first
//! problem: it reports every finding with its line, refuses the playlist only when a player
//! could not use it either ([`Severity::Fatal`]), and keeps the rest as warnings. "Line 14:
//! EXTINF 6.6 rounds to 7, above the target duration 6" is the finding a NOC can act on, where
//! a bare parse error is not.
//!
//! [`rendition_snapshot`] and [`ladder_keys`] turn a parsed playlist into the domain's
//! format-neutral observations.

mod attributes;
mod diagnostics;
mod lines;
mod model;
mod numbers;
mod parser;
mod render;
mod snapshot;

use std::fmt;

pub use diagnostics::{Diagnostic, DiagnosticCode, Severity};
pub use model::{
    ByteRange, IFrameStream, Key, KeyMethod, MediaPlaylist, MediaSegment, MediaType,
    MultivariantPlaylist, Playlist, PlaylistType, Rendition, Resolution, VariantStream,
};
pub(crate) use snapshot::spec_warnings;
pub use snapshot::{ladder_entries, ladder_keys, rendition_snapshot, segment_links};

/// A playlist that parsed, with the warnings found on the way.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub playlist: Playlist,
    /// Warnings only; anything fatal makes the parse fail.
    pub diagnostics: Vec<Diagnostic>,
}

/// A playlist no player could use. `diagnostics` holds at least one fatal finding, and every
/// warning found before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub diagnostics: Vec<Diagnostic>,
}

impl Invalid {
    fn new(findings: diagnostics::Findings) -> Self {
        Self {
            diagnostics: findings.into_vec(),
        }
    }

    /// The first fatal finding: the reason the playlist was refused.
    pub fn reason(&self) -> Option<&Diagnostic> {
        self.diagnostics
            .iter()
            .find(|diagnostic| diagnostic.severity == Severity::Fatal)
    }
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason() {
            Some(reason) => write!(f, "invalid playlist: {reason}"),
            None => f.write_str("invalid playlist"),
        }
    }
}

impl std::error::Error for Invalid {}

/// Parses an HLS playlist. Never panics, whatever the bytes.
pub fn parse(input: &[u8]) -> Result<Parsed, Invalid> {
    parser::parse(input)
}

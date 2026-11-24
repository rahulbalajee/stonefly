//! Where an endpoint's playback URL comes from, and what format it serves.

use std::fmt;

use super::PlaybackUrl;
use crate::ValidationError;

/// The registry of source kinds. Each kind is a way to obtain the URL to probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceKind {
    /// The stored URL, used as is. Covers every standard Brightcove live URL: their pathmap
    /// tokens carry no expiry, so a stored URL keeps working.
    Static,
}

impl SourceKind {
    pub const ALL: [Self; 1] = [Self::Static];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw.trim())
            .ok_or_else(|| ValidationError::new("source.kind", "must be one of: static"))
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An endpoint's source with its kind's configuration.
///
/// A resolver kind (fresh URLs from the playback API before a forensic watermark token
/// expires) will be a new variant carrying its job reference instead of a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSource {
    Static { url: PlaybackUrl },
}

impl EndpointSource {
    pub fn kind(&self) -> SourceKind {
        match self {
            Self::Static { .. } => SourceKind::Static,
        }
    }

    /// The host requests go to, and so the host an auth profile's credential would be sent to.
    /// A resolver kind whose host is only known when it resolves will say so here; the agent
    /// checks the resolved host against the profile again before sending (PR 1.5).
    pub fn host(&self) -> &str {
        match self {
            Self::Static { url } => url.host(),
        }
    }
}

/// The streaming format an endpoint serves, which picks the agent's manifest reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamFormat {
    /// HTTP Live Streaming (RFC 8216).
    Hls,
}

impl StreamFormat {
    pub const ALL: [Self; 1] = [Self::Hls];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|format| format.as_str() == raw.trim())
            .ok_or_else(|| ValidationError::new("format", "must be one of: hls"))
    }
}

impl fmt::Display for StreamFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

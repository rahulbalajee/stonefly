//! What an HLS playlist says, as far as a monitor reads it.

use jiff::Timestamp;

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Multivariant(MultivariantPlaylist),
    Media(MediaPlaylist),
}

/// A media playlist (RFC 8216 section 4.3.3): one rendition's segments.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    pub version: Option<u64>,
    /// `EXT-X-TARGETDURATION`, in whole seconds.
    pub target_duration: u64,
    /// `EXT-X-MEDIA-SEQUENCE`: the sequence number of the first segment (0 when absent).
    pub media_sequence: u64,
    pub discontinuity_sequence: u64,
    /// `EXT-X-SKIP` `SKIPPED-SEGMENTS`: segments a delta update left out before the first one.
    pub skipped_segments: u64,
    pub playlist_type: Option<PlaylistType>,
    pub end_list: bool,
    pub i_frames_only: bool,
    pub independent_segments: bool,
    /// Low-latency HLS tags are present (`EXT-X-PART-INF`). Parts are not read.
    pub low_latency: bool,
    pub segments: Vec<MediaSegment>,
}

impl MediaPlaylist {
    /// Sequence number of the segment at `index`.
    pub fn sequence_of(&self, index: usize) -> u64 {
        let offset = u64::try_from(index).unwrap_or(u64::MAX);
        self.media_sequence
            .saturating_add(self.skipped_segments)
            .saturating_add(offset)
    }

    /// Sequence number of the newest segment; `None` without segments.
    pub fn newest_sequence(&self) -> Option<u64> {
        self.segments
            .len()
            .checked_sub(1)
            .map(|index| self.sequence_of(index))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistType {
    Event,
    Vod,
}

impl PlaylistType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Event => "EVENT",
            Self::Vod => "VOD",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaSegment {
    pub uri: String,
    /// `EXTINF` duration in seconds.
    pub duration: f64,
    pub title: Option<String>,
    /// `EXT-X-DISCONTINUITY` precedes this segment.
    pub discontinuity: bool,
    pub program_date_time: Option<Timestamp>,
    /// The key in effect for this segment (`EXT-X-KEY` applies until the next one).
    pub key: Option<Key>,
    /// The `EXT-X-MAP` URI in effect for this segment.
    pub map: Option<String>,
    pub byte_range: Option<ByteRange>,
    pub gap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub length: u64,
    pub offset: Option<u64>,
}

/// An `EXT-X-KEY` or `EXT-X-SESSION-KEY`. `METHOD=NONE` is the absence of a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub method: KeyMethod,
    pub uri: Option<String>,
    /// `KEYFORMAT`, which names the DRM system for sample encryption (Widevine, PlayReady,
    /// FairPlay); absent means `identity`, a plain AES-128 key.
    pub key_format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyMethod {
    Aes128,
    SampleAes,
    SampleAesCtr,
    /// A method RFC 8216 does not define, kept as written.
    Other(String),
}

impl KeyMethod {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "AES-128" => Self::Aes128,
            "SAMPLE-AES" => Self::SampleAes,
            "SAMPLE-AES-CTR" => Self::SampleAesCtr,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Aes128 => "AES-128",
            Self::SampleAes => "SAMPLE-AES",
            Self::SampleAesCtr => "SAMPLE-AES-CTR",
            Self::Other(raw) => raw,
        }
    }
}

/// A multivariant playlist (RFC 8216 section 4.3.4): the ladder of a stream.
#[derive(Debug, Clone, PartialEq)]
pub struct MultivariantPlaylist {
    pub version: Option<u64>,
    pub independent_segments: bool,
    pub variants: Vec<VariantStream>,
    pub i_frame_streams: Vec<IFrameStream>,
    pub renditions: Vec<Rendition>,
    pub session_keys: Vec<Key>,
}

/// An `EXT-X-STREAM-INF` and its URI.
#[derive(Debug, Clone, PartialEq)]
pub struct VariantStream {
    pub uri: String,
    pub bandwidth: Option<u64>,
    pub average_bandwidth: Option<u64>,
    pub codecs: Option<String>,
    pub resolution: Option<Resolution>,
    pub frame_rate: Option<f64>,
    pub audio: Option<String>,
    pub video: Option<String>,
    pub subtitles: Option<String>,
    pub closed_captions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IFrameStream {
    pub uri: String,
    pub bandwidth: Option<u64>,
}

/// An `EXT-X-MEDIA`: an alternative rendition (audio, video, subtitles, captions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendition {
    pub media_type: MediaType,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub uri: Option<String>,
    pub default: bool,
    pub autoselect: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

impl MediaType {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "AUDIO" => Some(Self::Audio),
            "VIDEO" => Some(Self::Video),
            "SUBTITLES" => Some(Self::Subtitles),
            "CLOSED-CAPTIONS" => Some(Self::ClosedCaptions),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "AUDIO",
            Self::Video => "VIDEO",
            Self::Subtitles => "SUBTITLES",
            Self::ClosedCaptions => "CLOSED-CAPTIONS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u64,
    pub height: u64,
}

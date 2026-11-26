//! Findings about a playlist's text, each tied to the line it came from.

use std::fmt;

/// How much a finding matters to a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// The playlist cannot be used. Players would refuse it, and so does the probe.
    Fatal,
    /// The playlist breaks RFC 8216 in a way players tolerate. Reported, not failed.
    Warning,
}

/// What a finding is about. The names are stable: they reach the API and the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosticCode {
    /// The body is not UTF-8.
    NotUtf8,
    /// The body starts with a byte order mark, which RFC 8216 forbids.
    ByteOrderMark,
    /// The first line is not `#EXTM3U`: usually an error page served with status 200.
    MissingHeader,
    /// Tags of a media playlist and of a multivariant playlist in one file.
    MixedPlaylistTypes,
    /// Neither segments nor variant streams.
    NotAPlaylist,
    MissingTargetDuration,
    NoSegments,
    NoVariantStreams,
    /// A known tag whose value cannot be read.
    InvalidTagValue,
    /// A tag that may appear once appears again; the first one counts.
    DuplicateTag,
    /// A tag in a place RFC 8216 does not allow, such as `EXT-X-MEDIA-SEQUENCE` after a segment.
    MisplacedTag,
    /// A segment whose `EXTINF`, rounded to the nearest integer, exceeds the target duration.
    SegmentExceedsTarget,
    /// A URI line with no `EXTINF` or `EXT-X-STREAM-INF` before it.
    UriWithoutTag,
    /// An `EXTINF` or `EXT-X-STREAM-INF` with no URI line after it.
    TagWithoutUri,
    /// A required attribute is missing from an attribute list.
    MissingAttribute,
    /// More findings than are kept; the count is in the message.
    TooManyFindings,
}

impl DiagnosticCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotUtf8 => "not_utf8",
            Self::ByteOrderMark => "byte_order_mark",
            Self::MissingHeader => "missing_header",
            Self::MixedPlaylistTypes => "mixed_playlist_types",
            Self::NotAPlaylist => "not_a_playlist",
            Self::MissingTargetDuration => "missing_target_duration",
            Self::NoSegments => "no_segments",
            Self::NoVariantStreams => "no_variant_streams",
            Self::InvalidTagValue => "invalid_tag_value",
            Self::DuplicateTag => "duplicate_tag",
            Self::MisplacedTag => "misplaced_tag",
            Self::SegmentExceedsTarget => "segment_exceeds_target",
            Self::UriWithoutTag => "uri_without_tag",
            Self::TagWithoutUri => "tag_without_uri",
            Self::MissingAttribute => "missing_attribute",
            Self::TooManyFindings => "too_many_findings",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// 1-based line number; `None` for findings about the whole body.
    pub line: Option<u32>,
    pub severity: Severity,
    pub code: DiagnosticCode,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Collects findings, keeping at most [`Findings::LIMIT`] so a hostile or broken playlist
/// cannot make a report unbounded.
#[derive(Debug, Default)]
pub(crate) struct Findings {
    kept: Vec<Diagnostic>,
    dropped: usize,
    fatal: bool,
}

impl Findings {
    pub(crate) const LIMIT: usize = 100;

    pub(crate) fn warn(&mut self, line: u32, code: DiagnosticCode, message: impl Into<String>) {
        self.push(Some(line), Severity::Warning, code, message.into());
    }

    pub(crate) fn fatal(
        &mut self,
        line: Option<u32>,
        code: DiagnosticCode,
        message: impl Into<String>,
    ) {
        self.push(line, Severity::Fatal, code, message.into());
    }

    pub(crate) fn has_fatal(&self) -> bool {
        self.fatal
    }

    fn push(
        &mut self,
        line: Option<u32>,
        severity: Severity,
        code: DiagnosticCode,
        message: String,
    ) {
        self.fatal |= severity == Severity::Fatal;
        // A fatal finding is always kept: it is why the playlist is refused.
        if self.kept.len() < Self::LIMIT || severity == Severity::Fatal {
            self.kept.push(Diagnostic {
                line,
                severity,
                code,
                message,
            });
        } else {
            self.dropped += 1;
        }
    }

    pub(crate) fn into_vec(mut self) -> Vec<Diagnostic> {
        if self.dropped > 0 {
            let dropped = self.dropped;
            self.kept.push(Diagnostic {
                line: None,
                severity: Severity::Warning,
                code: DiagnosticCode::TooManyFindings,
                message: format!("{dropped} more findings not listed"),
            });
        }
        self.kept
    }
}

/// The longest text from a playlist a finding quotes.
const MAX_QUOTED: usize = 16;

/// Text from a playlist as a finding shows it. Findings reach records and the console, and a
/// broken line may hold a URI whose path carries a token (a pathmap JWT has no expiry), so only
/// text too short to be one is quoted: at most 16 characters, without the `eyJ` every JWT
/// starts with. Longer text is named by its length; the line number says where to look.
pub(crate) fn quoted(text: &str) -> String {
    let length = text.chars().count();
    if length <= MAX_QUOTED && !text.contains("eyJ") {
        format!("{text:?}")
    } else {
        format!("({length} characters, not shown)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_text_too_short_to_be_a_token_is_quoted() {
        assert_eq!(quoted("BAD NAME"), "\"BAD NAME\"");
        assert_eq!(quoted(&"a".repeat(16)), format!("\"{}\"", "a".repeat(16)));
        assert_eq!(quoted(&"a".repeat(17)), "(17 characters, not shown)");
        assert_eq!(quoted("x.eyJy.z"), "(8 characters, not shown)");
    }
}

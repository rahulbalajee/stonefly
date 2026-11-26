//! The parser: one pass over the lines, collecting findings instead of stopping at the first.

use jiff::Timestamp;

use super::attributes::Attributes;
use super::diagnostics::{DiagnosticCode as Code, Findings, quoted};
use super::lines::{Line, LineKind, lines};
use super::model::{
    ByteRange, IFrameStream, Key, KeyMethod, MediaPlaylist, MediaSegment, MediaType,
    MultivariantPlaylist, Playlist, PlaylistType, Rendition, VariantStream,
};
use super::numbers::{decimal_float, decimal_integer};
use super::{Invalid, Parsed};

/// The longest segment taken seriously: a day. Anything longer is a broken `EXTINF`.
const MAX_SEGMENT_SECONDS: f64 = 86_400.0;

/// Tags that only a media playlist has, and only a multivariant playlist has. Either set
/// decides the type; both together make the playlist unusable.
const MEDIA_TAGS: [&str; 7] = [
    "EXTINF",
    "EXT-X-TARGETDURATION",
    "EXT-X-MEDIA-SEQUENCE",
    "EXT-X-ENDLIST",
    "EXT-X-PLAYLIST-TYPE",
    "EXT-X-I-FRAMES-ONLY",
    "EXT-X-PART-INF",
];
const MULTIVARIANT_TAGS: [&str; 4] = [
    "EXT-X-STREAM-INF",
    "EXT-X-I-FRAME-STREAM-INF",
    "EXT-X-MEDIA",
    "EXT-X-SESSION-KEY",
];

pub(crate) fn parse(input: &[u8]) -> Result<Parsed, Invalid> {
    let mut findings = Findings::default();
    let Ok(mut text) = std::str::from_utf8(input) else {
        findings.fatal(None, Code::NotUtf8, "the body is not UTF-8 text");
        return Err(Invalid::new(findings));
    };
    if let Some(rest) = text.strip_prefix('\u{feff}') {
        findings.warn(
            1,
            Code::ByteOrderMark,
            "the body starts with a byte order mark",
        );
        text = rest;
    }
    let all: Vec<Line<'_>> = lines(text).collect();
    let first = all.iter().find(|line| line.kind != LineKind::Blank);
    let header = matches!(
        first.map(|line| line.kind),
        Some(LineKind::Tag {
            name: "EXTM3U",
            value: None
        })
    );
    if !header {
        findings.fatal(
            first.map(|line| line.number),
            Code::MissingHeader,
            "the first line is not #EXTM3U (an error page served as a playlist?)",
        );
        return Err(Invalid::new(findings));
    }

    let media = first_tag(&all, &MEDIA_TAGS);
    let multivariant = first_tag(&all, &MULTIVARIANT_TAGS);
    let playlist = match (media, multivariant) {
        (Some(media), Some(multivariant)) => {
            findings.fatal(
                Some(media.max(multivariant)),
                Code::MixedPlaylistTypes,
                "media playlist tags and multivariant playlist tags in one playlist",
            );
            None
        }
        (Some(_), None) => parse_media(&all, &mut findings).map(Playlist::Media),
        (None, Some(_)) => parse_multivariant(&all, &mut findings).map(Playlist::Multivariant),
        (None, None) => {
            findings.fatal(
                None,
                Code::NotAPlaylist,
                "the playlist lists neither segments nor variant streams",
            );
            None
        }
    };
    match playlist {
        Some(playlist) if !findings.has_fatal() => Ok(Parsed {
            playlist,
            diagnostics: findings.into_vec(),
        }),
        Some(_) | None => Err(Invalid::new(findings)),
    }
}

fn first_tag(all: &[Line<'_>], names: &[&str]) -> Option<u32> {
    all.iter().find_map(|line| match line.kind {
        LineKind::Tag { name, .. } if names.contains(&name) => Some(line.number),
        LineKind::Tag { .. } | LineKind::Uri(_) | LineKind::Comment | LineKind::Blank => None,
    })
}

/// Keeps the first value of a tag that may appear once, and reports the others.
fn set_once<T>(slot: &mut Option<T>, value: T, line: u32, tag: &str, findings: &mut Findings) {
    if slot.is_some() {
        findings.warn(
            line,
            Code::DuplicateTag,
            format!("{tag} appears again; the first one counts"),
        );
    } else {
        *slot = Some(value);
    }
}

/// Reads a tag's `decimal-integer` value. One Rust can read but RFC 8216 does not allow
/// (`+6`) is used, with a warning, as players use it; `None` when it cannot be read at all.
fn whole_number(value: Option<&str>, line: u32, tag: &str, findings: &mut Findings) -> Option<u64> {
    let raw = value?.trim();
    if let Some(number) = decimal_integer(raw) {
        return Some(number);
    }
    let number = raw.parse::<u64>().ok()?;
    findings.warn(
        line,
        Code::InvalidTagValue,
        format!("{tag} value {raw:?} is not a decimal integer; read as {number}"),
    );
    Some(number)
}

#[derive(Debug)]
struct PendingSegment {
    duration: f64,
    title: Option<String>,
    line: u32,
}

#[derive(Debug, Default)]
struct MediaBuilder {
    version: Option<u64>,
    target_duration: Option<u64>,
    media_sequence: Option<u64>,
    discontinuity_sequence: Option<u64>,
    skipped_segments: u64,
    playlist_type: Option<PlaylistType>,
    end_list: bool,
    i_frames_only: bool,
    independent_segments: bool,
    low_latency: bool,
    segments: Vec<MediaSegment>,
    extinf_lines: Vec<u32>,
    pending: Option<PendingSegment>,
    discontinuity: bool,
    program_date_time: Option<Timestamp>,
    byte_range: Option<ByteRange>,
    gap: bool,
    key: Option<Key>,
    map: Option<String>,
}

fn parse_media(all: &[Line<'_>], findings: &mut Findings) -> Option<MediaPlaylist> {
    let mut builder = MediaBuilder::default();
    for line in all {
        match line.kind {
            LineKind::Tag { name, value } => builder.tag(name, value, line.number, findings),
            LineKind::Uri(uri) => builder.uri(uri, line.number, findings),
            LineKind::Comment | LineKind::Blank => {}
        }
    }
    builder.finish(findings)
}

impl MediaBuilder {
    fn tag(&mut self, name: &str, value: Option<&str>, line: u32, findings: &mut Findings) {
        let started = !self.segments.is_empty() || self.pending.is_some();
        match name {
            "EXT-X-VERSION" => match whole_number(value, line, name, findings) {
                Some(version) => set_once(&mut self.version, version, line, name, findings),
                None => findings.warn(
                    line,
                    Code::InvalidTagValue,
                    "EXT-X-VERSION is not a whole number",
                ),
            },
            "EXT-X-TARGETDURATION" => match whole_number(value, line, name, findings) {
                // Reloads are paced by the target duration (RFC 8216 6.3.4); zero cannot pace
                // them. Only the first one counts, so only the first is refused.
                Some(0) if self.target_duration.is_none() => findings.fatal(
                    Some(line),
                    Code::InvalidTagValue,
                    "EXT-X-TARGETDURATION is 0, so no player can pace its reloads",
                ),
                Some(target) => set_once(&mut self.target_duration, target, line, name, findings),
                None => findings.fatal(
                    Some(line),
                    Code::InvalidTagValue,
                    "EXT-X-TARGETDURATION is not a whole number of seconds",
                ),
            },
            "EXT-X-MEDIA-SEQUENCE" => {
                if started {
                    findings.warn(
                        line,
                        Code::MisplacedTag,
                        "EXT-X-MEDIA-SEQUENCE after the first segment",
                    );
                }
                match whole_number(value, line, name, findings) {
                    Some(sequence) => set_once(&mut self.media_sequence, sequence, line, name, findings),
                    None => findings.fatal(
                        Some(line),
                        Code::InvalidTagValue,
                        "EXT-X-MEDIA-SEQUENCE is not a whole number, so segments cannot be numbered",
                    ),
                }
            }
            "EXT-X-DISCONTINUITY-SEQUENCE" => {
                if started {
                    findings.warn(
                        line,
                        Code::MisplacedTag,
                        "EXT-X-DISCONTINUITY-SEQUENCE after the first segment",
                    );
                }
                match whole_number(value, line, name, findings) {
                    Some(sequence) => set_once(
                        &mut self.discontinuity_sequence,
                        sequence,
                        line,
                        name,
                        findings,
                    ),
                    None => findings.warn(
                        line,
                        Code::InvalidTagValue,
                        "EXT-X-DISCONTINUITY-SEQUENCE is not a whole number",
                    ),
                }
            }
            "EXT-X-PLAYLIST-TYPE" => match value.map(str::trim) {
                Some("EVENT") => set_once(
                    &mut self.playlist_type,
                    PlaylistType::Event,
                    line,
                    name,
                    findings,
                ),
                Some("VOD") => set_once(
                    &mut self.playlist_type,
                    PlaylistType::Vod,
                    line,
                    name,
                    findings,
                ),
                Some(_) | None => findings.warn(
                    line,
                    Code::InvalidTagValue,
                    "EXT-X-PLAYLIST-TYPE is neither EVENT nor VOD",
                ),
            },
            "EXT-X-ENDLIST" => self.end_list = true,
            "EXT-X-I-FRAMES-ONLY" => self.i_frames_only = true,
            "EXT-X-INDEPENDENT-SEGMENTS" => self.independent_segments = true,
            "EXT-X-PART-INF" | "EXT-X-PART" => self.low_latency = true,
            "EXT-X-SKIP" => self.skip(value, line, findings),
            "EXTINF" => self.extinf(value, line, findings),
            "EXT-X-DISCONTINUITY" => self.discontinuity = true,
            "EXT-X-GAP" => self.gap = true,
            "EXT-X-PROGRAM-DATE-TIME" => {
                match value.and_then(|raw| raw.trim().parse::<Timestamp>().ok()) {
                    Some(at) => self.program_date_time = Some(at),
                    None => findings.warn(
                        line,
                        Code::InvalidTagValue,
                        "EXT-X-PROGRAM-DATE-TIME is not a date and time with an offset",
                    ),
                }
            }
            "EXT-X-BYTERANGE" => match value.and_then(byte_range) {
                Some(range) => self.byte_range = Some(range),
                None => findings.warn(
                    line,
                    Code::InvalidTagValue,
                    "EXT-X-BYTERANGE is not LENGTH[@OFFSET]",
                ),
            },
            "EXT-X-KEY" => {
                if let Some(key) = key(value, line, "EXT-X-KEY", findings) {
                    self.key = key;
                }
            }
            "EXT-X-MAP" => match value.map(Attributes::parse) {
                Some(Ok(attributes)) => match attributes.string("URI") {
                    Some(uri) => self.map = Some(uri),
                    None => findings.warn(line, Code::MissingAttribute, "EXT-X-MAP has no URI"),
                },
                Some(Err(reason)) => {
                    findings.warn(line, Code::InvalidTagValue, format!("EXT-X-MAP: {reason}"));
                }
                None => findings.warn(line, Code::MissingAttribute, "EXT-X-MAP has no URI"),
            },
            // Clients ignore tags they do not know (RFC 8216 section 6.3.1), and so do we.
            _ => {}
        }
    }

    fn skip(&mut self, value: Option<&str>, line: u32, findings: &mut Findings) {
        let skipped = value
            .map(Attributes::parse)
            .and_then(Result::ok)
            .and_then(|attributes| attributes.decimal("SKIPPED-SEGMENTS").ok().flatten());
        match skipped {
            Some(count) => self.skipped_segments = count,
            None => findings.warn(
                line,
                Code::InvalidTagValue,
                "EXT-X-SKIP has no whole SKIPPED-SEGMENTS",
            ),
        }
    }

    fn extinf(&mut self, value: Option<&str>, line: u32, findings: &mut Findings) {
        if let Some(previous) = self.pending.take() {
            findings.warn(
                previous.line,
                Code::TagWithoutUri,
                "EXTINF with no segment URI after it",
            );
        }
        let raw = value.unwrap_or_default();
        let (duration, title) = match raw.split_once(',') {
            Some((duration, title)) => (duration, title.trim()),
            None => {
                findings.warn(
                    line,
                    Code::InvalidTagValue,
                    "EXTINF has no comma after the duration",
                );
                (raw, "")
            }
        };
        let text = duration.trim();
        let strict = decimal_float(text);
        match strict.or_else(|| text.parse::<f64>().ok()) {
            Some(seconds)
                if seconds.is_finite() && (0.0..=MAX_SEGMENT_SECONDS).contains(&seconds) =>
            {
                if strict.is_none() {
                    findings.warn(
                        line,
                        Code::InvalidTagValue,
                        format!(
                            "EXTINF duration {text:?} is not in decimal notation; read as {seconds}"
                        ),
                    );
                }
                self.pending = Some(PendingSegment {
                    duration: seconds,
                    title: (!title.is_empty()).then(|| title.to_owned()),
                    line,
                });
            }
            Some(_) | None => findings.fatal(
                Some(line),
                Code::InvalidTagValue,
                format!(
                    "EXTINF duration {} is not a number of seconds",
                    quoted(text)
                ),
            ),
        }
    }

    fn uri(&mut self, uri: &str, line: u32, findings: &mut Findings) {
        let Some(pending) = self.pending.take() else {
            findings.warn(
                line,
                Code::UriWithoutTag,
                "segment URI with no EXTINF before it",
            );
            return;
        };
        self.segments.push(MediaSegment {
            uri: uri.to_owned(),
            duration: pending.duration,
            title: pending.title,
            discontinuity: std::mem::take(&mut self.discontinuity),
            program_date_time: self.program_date_time.take(),
            key: self.key.clone(),
            map: self.map.clone(),
            byte_range: self.byte_range.take(),
            gap: std::mem::take(&mut self.gap),
        });
        self.extinf_lines.push(pending.line);
    }

    fn finish(mut self, findings: &mut Findings) -> Option<MediaPlaylist> {
        if let Some(pending) = self.pending.take() {
            findings.warn(
                pending.line,
                Code::TagWithoutUri,
                "EXTINF with no segment URI after it",
            );
        }
        let Some(target_duration) = self.target_duration else {
            findings.fatal(None, Code::MissingTargetDuration, "no EXT-X-TARGETDURATION");
            return None;
        };
        if self.segments.is_empty() {
            findings.fatal(
                None,
                Code::NoSegments,
                "the media playlist lists no segments",
            );
            return None;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "target durations are a few seconds, far below 2^52"
        )]
        let target = target_duration as f64;
        for (segment, line) in self.segments.iter().zip(&self.extinf_lines) {
            let rounded = segment.duration.round();
            if rounded > target {
                findings.warn(
                    *line,
                    Code::SegmentExceedsTarget,
                    format!(
                        "EXTINF {} rounds to {rounded}, above the target duration {target_duration}",
                        segment.duration
                    ),
                );
            }
        }
        Some(MediaPlaylist {
            version: self.version,
            target_duration,
            media_sequence: self.media_sequence.unwrap_or(0),
            discontinuity_sequence: self.discontinuity_sequence.unwrap_or(0),
            skipped_segments: self.skipped_segments,
            playlist_type: self.playlist_type,
            end_list: self.end_list,
            i_frames_only: self.i_frames_only,
            independent_segments: self.independent_segments,
            low_latency: self.low_latency,
            segments: self.segments,
        })
    }
}

fn byte_range(raw: &str) -> Option<ByteRange> {
    let (length, offset) = match raw.trim().split_once('@') {
        Some((length, offset)) => (length, Some(decimal_integer(offset)?)),
        None => (raw.trim(), None),
    };
    Some(ByteRange {
        length: decimal_integer(length)?,
        offset,
    })
}

/// Reads an `EXT-X-KEY` or `EXT-X-SESSION-KEY`. `Some(None)` is `METHOD=NONE`; `None` means
/// the tag was unusable and reported.
fn key(value: Option<&str>, line: u32, tag: &str, findings: &mut Findings) -> Option<Option<Key>> {
    let attributes = match value.map(Attributes::parse) {
        Some(Ok(attributes)) => attributes,
        Some(Err(reason)) => {
            findings.warn(line, Code::InvalidTagValue, format!("{tag}: {reason}"));
            return None;
        }
        None => {
            findings.warn(line, Code::MissingAttribute, format!("{tag} has no METHOD"));
            return None;
        }
    };
    let Some(method) = attributes.get("METHOD") else {
        findings.warn(line, Code::MissingAttribute, format!("{tag} has no METHOD"));
        return None;
    };
    if method == "NONE" {
        return Some(None);
    }
    Some(Some(Key {
        method: KeyMethod::parse(method),
        uri: attributes.string("URI"),
        key_format: attributes.string("KEYFORMAT"),
    }))
}

#[derive(Debug)]
struct PendingVariant {
    variant: VariantStream,
    line: u32,
}

fn parse_multivariant(all: &[Line<'_>], findings: &mut Findings) -> Option<MultivariantPlaylist> {
    let mut playlist = MultivariantPlaylist {
        version: None,
        independent_segments: false,
        variants: Vec::new(),
        i_frame_streams: Vec::new(),
        renditions: Vec::new(),
        session_keys: Vec::new(),
    };
    let mut pending: Option<PendingVariant> = None;
    for line in all {
        let number = line.number;
        match line.kind {
            LineKind::Tag { name, value } => match name {
                "EXT-X-VERSION" => match whole_number(value, number, name, findings) {
                    Some(version) => {
                        set_once(&mut playlist.version, version, number, name, findings);
                    }
                    None => findings.warn(
                        number,
                        Code::InvalidTagValue,
                        "EXT-X-VERSION is not a whole number",
                    ),
                },
                "EXT-X-INDEPENDENT-SEGMENTS" => playlist.independent_segments = true,
                "EXT-X-STREAM-INF" => {
                    if let Some(previous) = pending.take() {
                        findings.warn(
                            previous.line,
                            Code::TagWithoutUri,
                            "EXT-X-STREAM-INF with no URI after it",
                        );
                    }
                    pending = Some(PendingVariant {
                        variant: variant(value, number, findings),
                        line: number,
                    });
                }
                "EXT-X-I-FRAME-STREAM-INF" => {
                    if let Some(stream) = i_frame_stream(value, number, findings) {
                        playlist.i_frame_streams.push(stream);
                    }
                }
                "EXT-X-MEDIA" => {
                    if let Some(rendition) = rendition(value, number, findings) {
                        playlist.renditions.push(rendition);
                    }
                }
                "EXT-X-SESSION-KEY" => match key(value, number, name, findings) {
                    Some(Some(key)) => playlist.session_keys.push(key),
                    Some(None) => findings.warn(
                        number,
                        Code::InvalidTagValue,
                        "EXT-X-SESSION-KEY with METHOD=NONE",
                    ),
                    None => {}
                },
                _ => {}
            },
            LineKind::Uri(uri) => match pending.take() {
                Some(PendingVariant { mut variant, .. }) => {
                    variant.uri = uri.to_owned();
                    playlist.variants.push(variant);
                }
                None => findings.warn(
                    number,
                    Code::UriWithoutTag,
                    "URI with no EXT-X-STREAM-INF before it",
                ),
            },
            LineKind::Comment | LineKind::Blank => {}
        }
    }
    if let Some(previous) = pending {
        findings.warn(
            previous.line,
            Code::TagWithoutUri,
            "EXT-X-STREAM-INF with no URI after it",
        );
    }
    if playlist.variants.is_empty() {
        findings.fatal(
            None,
            Code::NoVariantStreams,
            "the multivariant playlist lists no variant streams",
        );
        return None;
    }
    Some(playlist)
}

/// Reads one typed attribute; a bad value is reported and read as absent.
fn typed<T>(
    read: Result<Option<T>, String>,
    tag: &str,
    line: u32,
    findings: &mut Findings,
) -> Option<T> {
    read.unwrap_or_else(|reason| {
        findings.warn(line, Code::InvalidTagValue, format!("{tag}: {reason}"));
        None
    })
}

fn variant(value: Option<&str>, line: u32, findings: &mut Findings) -> VariantStream {
    let tag = "EXT-X-STREAM-INF";
    let mut variant = VariantStream {
        uri: String::new(),
        bandwidth: None,
        average_bandwidth: None,
        codecs: None,
        resolution: None,
        frame_rate: None,
        audio: None,
        video: None,
        subtitles: None,
        closed_captions: None,
    };
    let attributes = match Attributes::parse(value.unwrap_or_default()) {
        Ok(attributes) => attributes,
        Err(reason) => {
            findings.warn(line, Code::InvalidTagValue, format!("{tag}: {reason}"));
            return variant;
        }
    };
    variant.bandwidth = typed(attributes.decimal("BANDWIDTH"), tag, line, findings);
    if attributes.get("BANDWIDTH").is_none() {
        findings.warn(
            line,
            Code::MissingAttribute,
            "EXT-X-STREAM-INF has no BANDWIDTH",
        );
    }
    variant.average_bandwidth = typed(attributes.decimal("AVERAGE-BANDWIDTH"), tag, line, findings);
    variant.resolution = typed(attributes.resolution("RESOLUTION"), tag, line, findings);
    variant.frame_rate = typed(attributes.float("FRAME-RATE"), tag, line, findings);
    variant.codecs = attributes.string("CODECS");
    variant.audio = attributes.string("AUDIO");
    variant.video = attributes.string("VIDEO");
    variant.subtitles = attributes.string("SUBTITLES");
    variant.closed_captions = attributes.string("CLOSED-CAPTIONS");
    variant
}

fn i_frame_stream(value: Option<&str>, line: u32, findings: &mut Findings) -> Option<IFrameStream> {
    let tag = "EXT-X-I-FRAME-STREAM-INF";
    let attributes = match Attributes::parse(value.unwrap_or_default()) {
        Ok(attributes) => attributes,
        Err(reason) => {
            findings.warn(line, Code::InvalidTagValue, format!("{tag}: {reason}"));
            return None;
        }
    };
    let Some(uri) = attributes.string("URI") else {
        findings.warn(line, Code::MissingAttribute, format!("{tag} has no URI"));
        return None;
    };
    Some(IFrameStream {
        uri,
        bandwidth: typed(attributes.decimal("BANDWIDTH"), tag, line, findings),
    })
}

fn rendition(value: Option<&str>, line: u32, findings: &mut Findings) -> Option<Rendition> {
    let tag = "EXT-X-MEDIA";
    let attributes = match Attributes::parse(value.unwrap_or_default()) {
        Ok(attributes) => attributes,
        Err(reason) => {
            findings.warn(line, Code::InvalidTagValue, format!("{tag}: {reason}"));
            return None;
        }
    };
    let media_type = attributes.get("TYPE").and_then(MediaType::parse);
    let (Some(media_type), Some(group_id), Some(name)) = (
        media_type,
        attributes.string("GROUP-ID"),
        attributes.string("NAME"),
    ) else {
        findings.warn(
            line,
            Code::MissingAttribute,
            "EXT-X-MEDIA needs a known TYPE, a GROUP-ID and a NAME",
        );
        return None;
    };
    Some(Rendition {
        media_type,
        group_id,
        name,
        language: attributes.string("LANGUAGE"),
        uri: attributes.string("URI"),
        default: attributes.yes("DEFAULT"),
        autoselect: attributes.yes("AUTOSELECT"),
    })
}

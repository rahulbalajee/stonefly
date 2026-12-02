//! What the origin serves, read from JSON: streams, their renditions and their timelines.
//!
//! ```json
//! {
//!   "streams": [{
//!     "name": "demo",
//!     "segment_duration": "4s",
//!     "window": 6,
//!     "epoch": "2026-01-01T00:00:00Z",
//!     "renditions": [
//!       { "name": "720p", "bandwidth": 2800000, "resolution": "1280x720",
//!         "codecs": "avc1.64001f,mp4a.40.2" }
//!     ]
//!   }]
//! }
//! ```
//!
//! `segment_duration`, `window` and `epoch` may be left out; the defaults are those above.
//! Unknown fields are refused, so a misspelt setting fails at start instead of being ignored.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::timeline::Timeline;

/// The configuration `stonefly-testorigin` serves without `--config`: one stream, `demo`, with
/// three renditions and 4 s segments, matching the media the container image renders.
const BUILTIN: &str = include_str!("builtin.json");

/// The probe's fetcher refuses segments above 50 MiB, so a larger one tests nothing.
const MAX_SEGMENT_BYTES: u64 = 50 * 1024 * 1024;
const MIN_SEGMENT_DURATION: SignedDuration = SignedDuration::from_millis(500);
pub(crate) const MAX_SEGMENT_DURATION: SignedDuration = SignedDuration::from_secs(60);
const MAX_WINDOW: u32 = 1_000;
const MAX_NAME_LENGTH: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read the origin configuration {path}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("the origin configuration is not valid JSON for this schema")]
    Json(#[from] serde_json::Error),

    #[error("invalid origin configuration: {0}")]
    Invalid(String),
}

/// Every stream the origin serves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginConfig {
    pub streams: Vec<StreamConfig>,
}

/// One live stream: a ladder of renditions on one segment clock.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamConfig {
    pub name: Name,
    pub renditions: Vec<RenditionConfig>,
    /// Every segment lasts exactly this long, in whole milliseconds.
    #[serde(default = "default_segment_duration")]
    pub segment_duration: SignedDuration,
    /// How many segments each media playlist lists.
    #[serde(default = "default_window")]
    pub window: u32,
    /// Where sequence number 0 starts. Every replica with the same epoch serves the same
    /// sequence numbers at the same moment.
    #[serde(default = "default_epoch")]
    pub epoch: Timestamp,
}

/// One rendition of a stream, as the multivariant playlist describes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenditionConfig {
    pub name: Name,
    /// `BANDWIDTH`, in bits per second. Synthetic segments are sized from it.
    pub bandwidth: u64,
    #[serde(default)]
    pub resolution: Option<Resolution>,
    /// `CODECS`, for example `avc1.64001f,mp4a.40.2`.
    pub codecs: String,
}

fn default_segment_duration() -> SignedDuration {
    SignedDuration::from_secs(4)
}

fn default_window() -> u32 {
    6
}

fn default_epoch() -> Timestamp {
    // 2026-01-01T00:00:00Z: a fixed epoch, so restarts and replicas agree by default.
    Timestamp::constant(1_767_225_600, 0)
}

impl OriginConfig {
    /// The built-in configuration: one stream, `demo`, with renditions `720p`, `540p` and
    /// `360p` and 4 s segments, matching the media the container image renders.
    pub fn builtin() -> Result<Self, ConfigError> {
        Self::from_json(BUILTIN)
    }

    /// Parses and validates a configuration.
    pub fn from_json(text: &str) -> Result<Self, ConfigError> {
        let config: Self = serde_json::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_json(&text)
    }

    /// Rules serde cannot express. The origin refuses to start on a configuration that fails
    /// them, rather than serving playlists a player would reject.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.streams.is_empty() {
            return Err(ConfigError::Invalid(
                "the origin needs at least one stream".to_owned(),
            ));
        }
        let mut names = HashSet::new();
        for stream in &self.streams {
            if !names.insert(stream.name.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "stream {:?} appears twice",
                    stream.name.as_str()
                )));
            }
            stream.validate().map_err(|reason| {
                ConfigError::Invalid(format!("stream {}: {reason}", stream.name))
            })?;
        }
        Ok(())
    }

    pub fn stream(&self, name: &str) -> Option<&StreamConfig> {
        self.streams
            .iter()
            .find(|stream| stream.name.as_str() == name)
    }
}

impl StreamConfig {
    /// `None` only for a configuration that failed [`OriginConfig::validate`].
    pub fn timeline(&self) -> Option<Timeline> {
        Timeline::new(self.epoch, self.segment_duration)
    }

    pub fn rendition(&self, name: &str) -> Option<&RenditionConfig> {
        self.renditions
            .iter()
            .find(|rendition| rendition.name.as_str() == name)
    }

    fn validate(&self) -> Result<(), String> {
        let duration = self.segment_duration;
        if duration < MIN_SEGMENT_DURATION || duration > MAX_SEGMENT_DURATION {
            return Err(format!(
                "segment_duration {duration} is outside {MIN_SEGMENT_DURATION} to {MAX_SEGMENT_DURATION}"
            ));
        }
        if duration.subsec_nanos() % 1_000_000 != 0 {
            return Err(format!(
                "segment_duration {duration} must be whole milliseconds"
            ));
        }
        if !(3..=MAX_WINDOW).contains(&self.window) {
            return Err(format!(
                "window {} must list 3 to {MAX_WINDOW} segments",
                self.window
            ));
        }
        let timeline = self
            .timeline()
            .ok_or_else(|| format!("segment_duration {duration} must be positive"))?;
        // RFC 8216 section 6.2.2: a live playlist lasts at least three target durations, or
        // players may stall at its end.
        let listed = duration.as_millis() * i128::from(self.window);
        let required = i128::from(timeline.target_duration()) * 3_000;
        if listed < required {
            return Err(format!(
                "a window of {} segments of {duration} is shorter than three target durations \
                 ({} s each)",
                self.window,
                timeline.target_duration()
            ));
        }
        if self.renditions.is_empty() {
            return Err("a stream needs at least one rendition".to_owned());
        }
        let mut names = HashSet::new();
        for rendition in &self.renditions {
            if !names.insert(rendition.name.as_str()) {
                return Err(format!(
                    "rendition {:?} appears twice",
                    rendition.name.as_str()
                ));
            }
            rendition
                .validate(duration)
                .map_err(|reason| format!("rendition {}: {reason}", rendition.name))?;
        }
        Ok(())
    }
}

impl RenditionConfig {
    /// Bytes in one segment at the declared bandwidth: bandwidth x duration / 8.
    pub fn segment_bytes(&self, duration: SignedDuration) -> u64 {
        let millis = u128::try_from(duration.as_millis()).unwrap_or(0);
        let bytes = u128::from(self.bandwidth) * millis / 8_000;
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }

    fn validate(&self, segment_duration: SignedDuration) -> Result<(), String> {
        if self.bandwidth == 0 {
            return Err("bandwidth must be above zero bits per second".to_owned());
        }
        let bytes = self.segment_bytes(segment_duration);
        if bytes > MAX_SEGMENT_BYTES {
            return Err(format!(
                "bandwidth {} makes {bytes}-byte segments, above the fetcher's 50 MiB cap",
                self.bandwidth
            ));
        }
        // The value is written inside a quoted attribute, so it cannot hold a quote, and a
        // line break would end the tag.
        let printable = self
            .codecs
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '"');
        if self.codecs.is_empty() || !printable {
            return Err(format!(
                "codecs {:?} must be a non-empty list such as avc1.64001f,mp4a.40.2",
                self.codecs
            ));
        }
        Ok(())
    }
}

/// A stream or rendition name. Names appear in URL paths, so they hold lowercase ASCII
/// letters, digits, `-` and `_`, start with a letter or digit, and are at most 64 long.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let starts_well = raw
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit());
        let allowed = raw
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if starts_well && allowed && raw.len() <= MAX_NAME_LENGTH {
            Ok(Self(raw.to_owned()))
        } else {
            Err(format!(
                "{raw:?} is not a valid name: use 1 to {MAX_NAME_LENGTH} lowercase letters, \
                 digits, '-' or '_', starting with a letter or digit"
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Name {
    type Error = String;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<Name> for String {
    fn from(name: Name) -> Self {
        name.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A frame size, written `1280x720` as in the `RESOLUTION` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Resolution {
    pub width: u64,
    pub height: u64,
}

impl TryFrom<String> for Resolution {
    type Error = String;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        // RFC 8216 section 4.2: decimal-resolution is two decimal-integers, digits only. Rust's
        // integer parser also takes a leading '+', so check the grammar first.
        let dimension = |digits: &str| {
            let all_digits = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
            all_digits
                .then(|| digits.parse::<u64>().ok())
                .flatten()
                .filter(|value| *value > 0)
        };
        let parsed = raw.split_once('x').and_then(|(width, height)| {
            Some(Self {
                width: dimension(width)?,
                height: dimension(height)?,
            })
        });
        parsed.ok_or_else(|| format!("{raw:?} is not a resolution such as 1280x720"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_json(overrides: &str) -> String {
        format!(
            r#"{{"streams": [{{
                "name": "demo",
                "renditions": [
                    {{"name": "720p", "bandwidth": 2800000, "resolution": "1280x720",
                      "codecs": "avc1.64001f,mp4a.40.2"}}
                ]{overrides}
            }}]}}"#
        )
    }

    fn rejection(json: &str) -> String {
        match OriginConfig::from_json(json) {
            Ok(config) => panic!("accepted {config:?}"),
            Err(err) => format!("{err}: {:?}", std::error::Error::source(&err)),
        }
    }

    #[test]
    fn the_builtin_configuration_is_one_stream_with_three_renditions_and_4s_segments() {
        let config = OriginConfig::builtin().unwrap();
        assert_eq!(config.streams.len(), 1);
        let stream = &config.streams[0];
        assert_eq!(stream.name.as_str(), "demo");
        assert_eq!(stream.segment_duration, SignedDuration::from_secs(4));
        let names: Vec<&str> = stream.renditions.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["720p", "540p", "360p"]);
    }

    #[test]
    fn left_out_settings_take_their_defaults() {
        let config = OriginConfig::from_json(&stream_json("")).unwrap();
        let stream = &config.streams[0];
        assert_eq!(stream.segment_duration, SignedDuration::from_secs(4));
        assert_eq!(stream.window, 6);
        assert_eq!(
            stream.epoch,
            "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            stream.renditions[0].resolution,
            Some(Resolution {
                width: 1280,
                height: 720
            })
        );
    }

    #[test]
    fn durations_read_in_the_friendly_and_the_iso_format() {
        for (raw, millis) in [
            ("\"1.5s\"", 1_500),
            ("\"PT2S\"", 2_000),
            ("\"1500ms\"", 1_500),
        ] {
            let config = OriginConfig::from_json(&stream_json(&format!(
                r#", "segment_duration": {raw}, "window": 10"#
            )))
            .unwrap();
            assert_eq!(
                config.streams[0].segment_duration.as_millis(),
                millis,
                "{raw}"
            );
        }
    }

    #[test]
    fn segment_bytes_follow_the_bandwidth() {
        let config = OriginConfig::from_json(&stream_json("")).unwrap();
        let rendition = &config.streams[0].renditions[0];
        // 2.8 Mbit/s for 4 s is 1.4 MB.
        assert_eq!(
            rendition.segment_bytes(SignedDuration::from_secs(4)),
            1_400_000
        );
    }

    #[test]
    fn invalid_configurations_are_refused_with_the_reason() {
        let cases = [
            (r#"{"streams": []}"#.to_owned(), "at least one stream"),
            (stream_json(r#", "segment_duration": "0s""#), "segment_duration"),
            (stream_json(r#", "segment_duration": "-4s""#), "segment_duration"),
            (stream_json(r#", "segment_duration": "2m""#), "segment_duration"),
            (stream_json(r#", "segment_duration": "4000500us""#), "whole milliseconds"),
            (stream_json(r#", "window": 2"#), "window"),
            (stream_json(r#", "window": 1001"#), "window"),
            (stream_json(r#", "segment_duration": "1.5s", "window": 3"#), "three target durations"),
            (stream_json(r#", "colour": "blue""#), "unknown field"),
            (
                r#"{"streams": [{"name": "Demo", "renditions": []}]}"#.to_owned(),
                "not a valid name",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": []}]}"#.to_owned(),
                "at least one rendition",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 1000, "codecs": "avc1.64001f"},
                    {"name": "a", "bandwidth": 2000, "codecs": "avc1.64001f"}]}]}"#
                    .to_owned(),
                "rendition \"a\" appears twice",
            ),
            (
                r#"{"streams": [
                    {"name": "demo", "renditions": [{"name": "a", "bandwidth": 1000, "codecs": "x"}]},
                    {"name": "demo", "renditions": [{"name": "a", "bandwidth": 1000, "codecs": "x"}]}]}"#
                    .to_owned(),
                "stream \"demo\" appears twice",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 0, "codecs": "avc1.64001f"}]}]}"#
                    .to_owned(),
                "bandwidth",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 900000000, "codecs": "avc1.64001f"}]}]}"#
                    .to_owned(),
                "50 MiB",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 1000, "codecs": ""}]}]}"#
                    .to_owned(),
                "codecs",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 1000, "codecs": "avc1\"x"}]}]}"#
                    .to_owned(),
                "codecs",
            ),
            (
                r#"{"streams": [{"name": "demo", "renditions": [
                    {"name": "a", "bandwidth": 1000, "codecs": "x", "resolution": "720p"}]}]}"#
                    .to_owned(),
                "not a resolution",
            ),
        ];
        for (json, expected) in cases {
            let message = rejection(&json);
            assert!(message.contains(expected), "{json}\n=> {message}");
        }
    }

    #[test]
    fn a_resolution_is_two_runs_of_digits() {
        let parse = |raw: &str| Resolution::try_from(raw.to_owned());
        assert_eq!(
            parse("1280x720"),
            Ok(Resolution {
                width: 1280,
                height: 720
            })
        );
        for bad in [
            "+1280x720",
            "1280x+720",
            "1280x720 ",
            " 1280x720",
            "1280X720",
            "0x720",
            "1280x0",
            "x720",
            "1280x",
            "1_280x720",
            "1280x720x1",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_are_url_safe() {
        for good in ["demo", "720p", "a", "channel-1", "low_latency"] {
            assert!(Name::parse(good).is_ok(), "{good}");
        }
        let too_long = "a".repeat(65);
        for bad in [
            "",
            "-demo",
            "Demo",
            "a/b",
            "a.b",
            "index.m3u8",
            "a b",
            too_long.as_str(),
        ] {
            assert!(Name::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_configuration_file_that_cannot_be_read_names_its_path() {
        let err =
            OriginConfig::from_file(Path::new("/nonexistent/stonefly-origin.json")).unwrap_err();
        assert!(
            err.to_string()
                .contains("/nonexistent/stonefly-origin.json"),
            "{err}"
        );
    }
}

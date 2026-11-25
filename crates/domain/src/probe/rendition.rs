use serde::{Deserialize, Serialize};
use std::fmt;

use crate::ValidationError;

/// Identifies one rendition of an endpoint across reloads.
///
/// It is the rendition's URI as the ladder lists it, without its query string: stable from one
/// reload to the next even when a CDN token in the query changes. For HLS that is the media
/// playlist URI of an `EXT-X-STREAM-INF` or `EXT-X-MEDIA` entry; for DASH it will be the
/// representation id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RenditionKey(String);

impl RenditionKey {
    pub const MAX_LEN: usize = 512;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let key = raw.trim();
        if key.is_empty() || key.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "rendition",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        if key.chars().any(char::is_control) {
            return Err(ValidationError::new(
                "rendition",
                "must not contain control characters",
            ));
        }
        Ok(Self(key.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RenditionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_trimmed_and_bounded() {
        assert_eq!(
            RenditionKey::parse(" 720p/index.m3u8 ").unwrap().as_str(),
            "720p/index.m3u8"
        );
        assert_eq!(RenditionKey::parse("a").unwrap().to_string(), "a");
        for bad in ["", "   ", "bad\nkey", &"k".repeat(513)] {
            assert!(RenditionKey::parse(bad).is_err(), "accepted {bad:?}");
        }
    }
}

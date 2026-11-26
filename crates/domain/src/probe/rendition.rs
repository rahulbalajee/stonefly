use serde::{Deserialize, Serialize};
use std::fmt;

use crate::ValidationError;

/// Identifies one rendition of an endpoint across reloads.
///
/// For HLS it is made from the rendition's URI as the ladder lists it ([`Self::from_uri`]):
/// its last two path segments, without the scheme, host, query or fragment, and with every
/// segment that may carry a credential replaced. A ladder may list its renditions under a path
/// token (BLIVE's pathmap JWT has no expiry and grants playback), and a key is stored, judged
/// and shown everywhere a rendition is named, so it never holds one; it stays the same from one
/// reload to the next when a token in the path or the query changes. Two renditions of one
/// ladder whose keys would be equal are told apart by a number in ladder order
/// ([`Self::numbered`]). For DASH it will be the representation id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RenditionKey(String);

/// What stands in for a path segment that may carry a credential.
const REDACTED: &str = "REDACTED";

/// The key of a URI whose path names nothing (`https://cdn.example.com/`).
const UNNAMED: &str = "playlist";

/// The longest path segment a key shows as written. Rendition names are short (`720p`,
/// `index_3.m3u8`, a 36-character id); a longer segment is shown as `REDACTED`, because the
/// tokens no rule recognises by their shape (ADR 0016) are long opaque strings, and a key loses
/// nothing by hiding them. It also bounds a key well within [`RenditionKey::MAX_LEN`].
const MAX_SEGMENT: usize = 64;

/// The longest file extension kept after `REDACTED` (`m3u8`, `ts`, `mp4`, `vtt`, `m4s`), as
/// redaction keeps it after a JWT (ADR 0016).
const MAX_EXTENSION: usize = 5;

impl RenditionKey {
    pub const MAX_LEN: usize = 512;

    /// How many path segments of a listed rendition's URI its key keeps: the rendition's own
    /// name and the directory it sits in (`720p/index.m3u8`), which tells the renditions of a
    /// ladder apart in the layouts packagers use, while a token, which sits earlier in the path,
    /// is left out.
    pub const LISTED_SEGMENTS: usize = 2;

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

    /// The key of the rendition at `uri`, as a playlist writes it (absolute or relative): the
    /// last `segments` named segments of its path, without the scheme, host, query or fragment
    /// (`.` and `..` name nothing). A segment that may carry a credential is replaced, keeping a
    /// short file extension:
    ///
    /// - one holding `eyJ`, the start of every JWT, once percent-decoded (`<jwt>.m3u8` shows as
    ///   `REDACTED.m3u8`);
    /// - one longer than 64 characters, or holding a control character, whole;
    /// - one holding `=`, a path parameter, from the `=` on (`key=<t>.m3u8` shows as
    ///   `key=REDACTED.m3u8`), its name kept when it is plain letters, digits, `-`, `_` and `.`.
    ///
    /// A path that names nothing gives `playlist`; `None` when the URI is empty before its query
    /// or fragment (`?only-a-query`), which names no rendition of its own. A key made here is
    /// made the same again from itself, so [`Self::reported`] keeps it as it is.
    pub fn from_uri(uri: &str, segments: usize) -> Option<Self> {
        let bare = uri.split(['?', '#']).next().unwrap_or_default();
        if bare.trim().is_empty() {
            return None;
        }
        let named: Vec<&str> = without_authority(bare)
            .split('/')
            .map(str::trim)
            .filter(|segment| !matches!(*segment, "" | "." | ".."))
            .collect();
        let tail = named
            .get(named.len().saturating_sub(segments)..)
            .unwrap_or_default();
        let shown: Vec<String> = tail.iter().map(|segment| shown_segment(segment)).collect();
        Some(Self::parse(&shown.join("/")).unwrap_or_else(|_| Self(UNNAMED.to_owned())))
    }

    /// This key as the `n`th rendition of a ladder with it (`720p/index.m3u8 (2)`), for keys
    /// [`Self::from_uri`] made the same for different URIs: two renditions whose URIs differ
    /// only in a token. Numbered in ladder order, so the same ladder numbers them the same at
    /// every reload, whatever its tokens.
    #[must_use]
    pub fn numbered(&self, n: u32) -> Self {
        let suffix = format!(" ({n})");
        let room = Self::MAX_LEN.saturating_sub(suffix.len());
        let base: String = self.0.chars().take(room).collect();
        Self(format!("{}{suffix}", base.trim_end()))
    }

    /// A key an agent reported, in the form [`Self::from_uri`] gives a listed rendition, with
    /// its number kept: the agent's own keys come back unchanged, and a key that holds a URL or
    /// a token (an agent built before keys left them out, or one with a bug) is stored without
    /// it. A second guard at ingestion, behind the agent's own.
    pub fn reported(raw: &str) -> Result<Self, ValidationError> {
        let key = Self::parse(raw)?;
        let (base, number) = split_number(key.as_str());
        // Nothing before a query or a fragment: no rendition's name, and the rest may be a
        // token.
        let base = Self::from_uri(base, Self::LISTED_SEGMENTS)
            .unwrap_or_else(|| Self(REDACTED.to_owned()));
        Ok(match number {
            Some(n) => base.numbered(n),
            None => base,
        })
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

/// The path of a URI: what follows `scheme://host[:port]` or `//host`, or the URI itself when
/// it is relative.
fn without_authority(uri: &str) -> &str {
    let after_scheme = match uri.split_once("://") {
        Some((scheme, rest)) if is_scheme(scheme) => rest,
        Some(_) | None => match uri.strip_prefix("//") {
            Some(rest) => rest,
            None => return uri,
        },
    };
    after_scheme
        .find('/')
        .and_then(|at| after_scheme.get(at..))
        .unwrap_or_default()
}

/// RFC 3986: a letter, then letters, digits, `+`, `-` and `.`.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// A path segment as a key shows it: as written, or with what may carry a credential replaced.
fn shown_segment(raw: &str) -> String {
    if raw.chars().count() > MAX_SEGMENT {
        return format!("{REDACTED}{}", extension(raw));
    }
    let decoded = percent_decoded(raw);
    if decoded.contains("eyJ") || decoded.chars().any(char::is_control) {
        return format!("{REDACTED}{}", extension(&decoded));
    }
    if let Some((name, _)) = decoded.split_once('=') {
        let plain = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        let name = if plain { name } else { REDACTED };
        return format!("{name}={REDACTED}{}", extension(&decoded));
    }
    raw.to_owned()
}

/// `.ext` when the text ends in a short extension of lower-case letters and digits, else
/// nothing. Lower case only, so it can never hold `eyJ` and a key made from a key is the same.
fn extension(text: &str) -> String {
    match text.rsplit_once('.') {
        Some((_, ext))
            if (1..=MAX_EXTENSION).contains(&ext.len())
                && ext
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()) =>
        {
            format!(".{ext}")
        }
        Some(_) | None => String::new(),
    }
}

/// The text percent-decoded until no escape is left (`%2565` reads as `e`), as a server that
/// decodes more than once would read it; bytes that are not UTF-8 are replaced. Called on
/// segments of at most [`MAX_SEGMENT`] characters, so the rounds cost nothing.
fn percent_decoded(raw: &str) -> String {
    let mut text = raw.to_owned();
    loop {
        let bytes = text.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while let Some(&byte) = bytes.get(at) {
            let escape = if byte == b'%' {
                bytes
                    .get(at + 1)
                    .zip(bytes.get(at + 2))
                    .and_then(|(high, low)| Some((hex(*high)? << 4) | hex(*low)?))
            } else {
                None
            };
            match escape {
                Some(value) => {
                    decoded.push(value);
                    at += 3;
                }
                None => {
                    decoded.push(byte);
                    at += 1;
                }
            }
        }
        let next = String::from_utf8_lossy(&decoded).into_owned();
        if next == text {
            return text;
        }
        text = next;
    }
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

/// The key without a ` (n)` ending [`RenditionKey::numbered`] wrote, and the number.
fn split_number(key: &str) -> (&str, Option<u32>) {
    let numbered = key.strip_suffix(')').and_then(|rest| {
        let (base, digits) = rest.rsplit_once(" (")?;
        let n: u32 = digits.parse().ok()?;
        (n.to_string() == digits).then_some((base, n))
    });
    match numbered {
        Some((base, n)) => (base, Some(n)),
        None => (key, None),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use proptest::prelude::*;

    use super::*;

    // Made up and split, so no secret scanner matches a literal.
    const JWT: &str = concat!(
        "eyJ",
        "hbGciOiJIUzI1NiJ9",
        ".",
        "eyJ",
        "zdWIiOiJ0ZXN0In0",
        ".",
        "c2lnbmF0dXJlLW5vdC1yZWFs"
    );

    fn key(uri: &str) -> String {
        RenditionKey::from_uri(uri, RenditionKey::LISTED_SEGMENTS)
            .unwrap()
            .to_string()
    }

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

    #[test]
    fn a_key_is_the_last_two_segments_of_the_path() {
        assert_eq!(key("720p/index.m3u8?token=abc#t=1"), "720p/index.m3u8");
        assert_eq!(key("index_3.m3u8"), "index_3.m3u8");
        assert_eq!(key("../a/./b/720p/index.m3u8"), "720p/index.m3u8");
        assert_eq!(
            key("https://cdn.example.com:8443/job/eu/acct/720p/index.m3u8"),
            "720p/index.m3u8"
        );
        assert_eq!(key("//cdn.example.com/live/720p.m3u8"), "live/720p.m3u8");
        assert_eq!(key("http://[::1/r2/index.m3u8"), "r2/index.m3u8");
        assert_eq!(key("https://cdn.example.com/"), "playlist");
        assert_eq!(key("https://cdn.example.com"), "playlist");
        assert_eq!(key("/"), "playlist");
        assert_eq!(RenditionKey::from_uri("?only-a-query", 2), None);
        assert_eq!(RenditionKey::from_uri(" #frag", 2), None);
        let url = "https://cdn.example.com/job/720p/index.m3u8";
        assert_eq!(
            RenditionKey::from_uri(url, 1).unwrap().as_str(),
            "index.m3u8"
        );
    }

    #[test]
    fn a_segment_that_may_carry_a_credential_is_replaced() {
        // A pathmap JWT, absolute or relative, and the same rotated: one key.
        let blive = format!("https://cdn.example.com/job/eu/acct/{JWT}/720p/index.m3u8");
        assert_eq!(key(&blive), "720p/index.m3u8");
        assert_eq!(key(&format!("{JWT}/low.m3u8")), "REDACTED/low.m3u8");
        assert_eq!(key(&format!("audio/{JWT}.m3u8")), "audio/REDACTED.m3u8");
        assert_eq!(key(&format!("wmt:{JWT}/index.m3u8")), "REDACTED/index.m3u8");
        assert_eq!(key(&format!("live/_{JWT}")), "live/REDACTED");
        // Percent-encoded, once or twice.
        assert_eq!(key("a/%65yJhbGci.x.y.ts"), "a/REDACTED.ts");
        assert_eq!(key("a/%2565yJhbGci.x.y.ts"), "a/REDACTED.ts");
        // Path parameters: the name stays when it is plain.
        assert_eq!(key("hi/key=s3cr3t.m3u8"), "hi/key=REDACTED.m3u8");
        assert_eq!(
            key("hdntl=exp=1~hmac=ab/index.m3u8"),
            "hdntl=REDACTED/index.m3u8"
        );
        assert_eq!(key("x/a%3Fb=s3cr3t"), "x/REDACTED=REDACTED");
        assert_eq!(key("x/token%3Ds3cr3t.ts"), "x/token=REDACTED.ts");
        // A long opaque segment, and control characters.
        let long = format!("{}.m3u8", "a1b2".repeat(20));
        assert_eq!(key(&format!("v/{long}")), "v/REDACTED.m3u8");
        assert_eq!(key("v/a%01b"), "v/REDACTED");
        // An extension is short and lower case, so it holds no token.
        assert_eq!(key(&format!("v/{JWT}.eyJab")), "v/REDACTED");
        assert_eq!(key("v/x=1.M3U8"), "v/x=REDACTED");
        // What holds nothing of that keeps its spelling. The price of looking for `eyJ` alone,
        // not a whole JWT: a name with it inside reads `REDACTED` too.
        assert_eq!(key("v/my%20stream.m3u8"), "v/my%20stream.m3u8");
        assert_eq!(key("keyJar/index.m3u8"), "REDACTED/index.m3u8");
    }

    #[test]
    fn numbered_keys_tell_equal_keys_apart_and_fit() {
        let base = RenditionKey::parse("REDACTED/low.m3u8").unwrap();
        assert_eq!(base.numbered(2).as_str(), "REDACTED/low.m3u8 (2)");
        let long = RenditionKey::parse(&"k".repeat(512)).unwrap();
        let numbered = long.numbered(7);
        assert_eq!(numbered.as_str().len(), 512);
        assert!(numbered.as_str().ends_with("k (7)"));
    }

    #[test]
    fn a_reported_key_holding_a_url_or_a_token_is_stored_without_it() {
        let reported = |raw: &str| RenditionKey::reported(raw).unwrap().to_string();
        for own in [
            "720p/index.m3u8",
            "REDACTED/low.m3u8 (2)",
            "fallback/key=REDACTED.m3u8",
            "playlist",
            "v.m3u8",
            "index.m3u8 (12)",
        ] {
            assert_eq!(reported(own), own);
        }
        let leaked = format!("https://cdn.example.com/live/{JWT}/720p/index.m3u8");
        assert_eq!(reported(&leaked), "720p/index.m3u8");
        assert_eq!(
            reported(&format!("{JWT}/low.m3u8 (2)")),
            "REDACTED/low.m3u8 (2)"
        );
        assert_eq!(reported("a (02)"), "a (02)");
        assert_eq!(reported(&format!("?{JWT}")), "REDACTED");
        assert!(RenditionKey::reported("bad\nkey").is_err());
        assert!(RenditionKey::reported(" ").is_err());
    }

    proptest! {
        /// Whatever a ladder lists, its key holds no JWT start, no URL, no unplain value and no
        /// overlong segment, and comes back unchanged when an agent reports it, numbered or not.
        #[test]
        fn keys_hold_no_token_and_are_their_own_key(
            uri in r#"(https?://[a-z.]{1,12}(:[0-9]{1,4})?)?(/?([a-zA-Z0-9%=:;~,._ -]|eyJ|%2[05]|%3[dD]|%65){0,24}){0,5}([?#].{0,8})?"#,
            n in 2_u32..100_000,
        ) {
            if let Some(key) = RenditionKey::from_uri(&uri, RenditionKey::LISTED_SEGMENTS) {
                let shown = key.as_str();
                prop_assert!(!percent_decoded(shown).contains("eyJ"), "{shown}");
                prop_assert!(!shown.contains("://"), "{shown}");
                prop_assert!(shown.split('/').count() <= RenditionKey::LISTED_SEGMENTS, "{shown}");
                for segment in shown.split('/') {
                    prop_assert!(segment.chars().count() <= MAX_SEGMENT, "{shown}");
                    if let Some((_, value)) = segment.split_once('=') {
                        prop_assert!(value.starts_with(REDACTED), "{shown}");
                    }
                }
                prop_assert_eq!(RenditionKey::reported(shown).unwrap(), key.clone());
                let numbered = key.numbered(n);
                prop_assert_eq!(RenditionKey::reported(numbered.as_str()).unwrap(), numbered);
            }
        }
    }
}

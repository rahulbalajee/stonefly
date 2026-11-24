//! The secret values one fetch sent, and their removal from everything it records.
//!
//! Servers echo what they receive: a CDN that reflects a request header in `x-cache`, an
//! origin that carries a token on in a redirect's Location, an error that quotes a host the
//! server chose. Redaction recognises secrets by their shape and place in a URL; an echo can
//! put one anywhere. So the fetcher keeps every value it sent that is secret, those a
//! credential scheme set (header, cookie, query and bearer values) and those redaction hid in
//! a URL it requested, and replaces each occurrence with `REDACTED` in the record and the
//! failure before they leave the fetch.
//!
//! An occurrence is found as written or under any percent-encoding: the text is decoded to a
//! fixed point first, as redaction decodes, and a space may be written `+` as forms write
//! it. Other transformations a server could apply (base64, hex, JSON escapes, hashing, case
//! changes) are not looked for: ADR 0016 says why.

use std::fmt;

use secrecy::{ExposeSecret, SecretString};

use crate::redact::{REDACTED, percent_decode};

/// Values shorter than this are not scrubbed. Such values are flags, regions and renditions
/// (`eu`, `720p`, `true`), common inside ordinary header values and URLs, so replacing them
/// would garble the cache headers the record exists for; and a credential that short is a
/// guess away whatever a record shows. At the length of `REDACTED` it also guarantees a
/// scrubbed text is never longer than the original, so the header cut still holds.
pub(crate) const MIN_SCRUBBED: usize = 8;

const _: () = assert!(MIN_SCRUBBED >= REDACTED.len());

/// The secret values a fetch sent, each in the forms an echo is matched in. Held as
/// [`SecretString`], so they are wiped when the fetch ends; plain copies exist only inside
/// [`Secrets::add`] and [`Secrets::scrub`].
#[derive(Default)]
pub(crate) struct Secrets(Vec<SecretString>);

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({} forms)", self.0.len())
    }
}

impl Secrets {
    /// Keeps one value the fetch sent. It is matched after percent-decoding, as the text it
    /// is looked for in is, and with spaces and `+` swapped, as form encoding writes them.
    pub(crate) fn add(&mut self, value: &SecretString) {
        let decoded = decode(value.expose_secret());
        let forms = [
            decoded.expose_secret().replace(' ', "+"),
            decoded.expose_secret().replace('+', " "),
        ];
        for form in [decoded].into_iter().chain(forms.map(SecretString::from)) {
            let new = !self
                .0
                .iter()
                .any(|kept| kept.expose_secret() == form.expose_secret());
            if form.expose_secret().len() >= MIN_SCRUBBED && new {
                self.0.push(form);
            }
        }
    }

    pub(crate) fn extend(&mut self, values: impl IntoIterator<Item = SecretString>) {
        for value in values {
            self.add(&value);
        }
    }

    /// `text` with every occurrence of a kept value replaced by `REDACTED`. Occurrences that
    /// overlap or touch become one. The rest keeps its exact spelling.
    pub(crate) fn scrub(&self, text: &str) -> String {
        if self.0.is_empty() {
            return text.to_owned();
        }
        let decoded = percent_decode(text);
        let bytes: Vec<u8> = decoded.iter().map(|(byte, _)| *byte).collect();
        let mut hidden = vec![false; bytes.len()];
        for form in &self.0 {
            let needle = form.expose_secret().as_bytes();
            for (at, window) in bytes.windows(needle.len()).enumerate() {
                if window == needle
                    && let Some(span) = hidden.get_mut(at..at + needle.len())
                {
                    span.fill(true);
                }
            }
        }
        if !hidden.contains(&true) {
            return text.to_owned();
        }
        let mut shown = Vec::with_capacity(text.len());
        let mut in_secret = false;
        for ((_, span), &hide) in decoded.iter().zip(&hidden) {
            if !hide {
                shown.extend_from_slice(text.as_bytes().get(span.clone()).unwrap_or_default());
            } else if !in_secret {
                shown.extend_from_slice(REDACTED.as_bytes());
            }
            in_secret = hide;
        }
        // A cut inside a character can only come from an escape that decoded to part of
        // one; the text stays readable either way.
        String::from_utf8_lossy(&shown).into_owned()
    }
}

/// The value percent-decoded to a fixed point, as [`Secrets::scrub`] decodes the text.
fn decode(value: &str) -> SecretString {
    let bytes: Vec<u8> = percent_decode(value)
        .into_iter()
        .map(|(byte, _)| byte)
        .collect();
    SecretString::from(
        String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets(values: &[&str]) -> Secrets {
        let mut secrets = Secrets::default();
        secrets.extend(values.iter().map(|value| SecretString::from(*value)));
        secrets
    }

    #[test]
    fn a_secret_is_found_as_written_and_under_any_percent_encoding() {
        let secrets = secrets(&["tok s3cret/value+1"]);
        for (text, shown) in [
            ("tok s3cret/value+1", "REDACTED"),
            ("edge tok s3cret/value+1 hit", "edge REDACTED hit"),
            // Every byte encoded, some only, mixed-case hex, twice.
            ("tok%20s3cret%2Fvalue%2B1", "REDACTED"),
            ("tok%20s3cret/value%2b1", "REDACTED"),
            ("%74ok%2520s3cret%252Fvalue%252B1", "REDACTED"),
            // Form encoding writes the space as `+`.
            ("?a=1&t=tok+s3cret%2Fvalue%2B1&b=2", "?a=1&t=REDACTED&b=2"),
        ] {
            assert_eq!(secrets.scrub(text), shown, "{text}");
        }
    }

    #[test]
    fn a_secret_with_a_plus_is_found_where_a_decoder_made_it_a_space() {
        let secrets = secrets(&["brr.s3cret+value"]);
        assert_eq!(secrets.scrub("x brr.s3cret value"), "x REDACTED");
    }

    #[test]
    fn overlapping_and_adjacent_occurrences_become_one() {
        let secrets = secrets(&["abcdefgh", "efghijkl"]);
        assert_eq!(secrets.scrub("1abcdefghijkl2"), "1REDACTED2");
        assert_eq!(secrets.scrub("abcdefghabcdefgh"), "REDACTED");
        assert_eq!(secrets.scrub("abcdefgh-abcdefgh"), "REDACTED-REDACTED");
    }

    #[test]
    fn short_values_are_not_scrubbed() {
        let secrets = secrets(&["eu", "1234567", "%41%41%41%41"]);
        for text in ["region-eu-west", "x1234567x", "AAAA", "%41%41%41%41"] {
            assert_eq!(secrets.scrub(text), text);
        }
        assert_eq!(format!("{secrets:?}"), "Secrets(0 forms)");
    }

    #[test]
    fn text_without_a_secret_keeps_its_spelling_and_scrubbing_never_lengthens() {
        let secrets = secrets(&["s3cret-value", "an%2Fescaped%2Fone"]);
        for text in ["", "a%2fb%zz%", "Hit from cloudfront", "\u{fffd}é€"] {
            assert_eq!(secrets.scrub(text), text);
        }
        for text in [
            "s3cret-value",
            "an/escaped/one",
            "an%252Fescaped%252Fone!",
            "s3cret-values3cret-value",
        ] {
            assert!(secrets.scrub(text).len() <= text.len(), "{text}");
            assert!(secrets.scrub(text).contains(REDACTED), "{text}");
        }
        assert_eq!(Secrets::default().scrub("s3cret-value"), "s3cret-value");
    }

    #[test]
    fn debug_shows_how_many_forms_and_no_value() {
        let secrets = secrets(&["tok s3cret+1"]);
        let shown = format!("{secrets:?}");
        assert_eq!(shown, "Secrets(3 forms)");
    }
}

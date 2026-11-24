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
//! A value a scheme set is kept whatever its length: the scheme declared it a credential, and
//! a short token is still one. A value redaction hid is kept from [`MIN_SCRUBBED`] bytes:
//! redaction hides every query value, most of them ordinary text.
//!
//! An occurrence is found as written or under any percent-encoding: the text is decoded to a
//! fixed point first, as redaction decodes, and a space may be written `+` as forms write
//! it. Letters are compared without regard to ASCII case, because the URL parser lowercases
//! the host names a server puts in a redirect, and a server may change a value's case anywhere
//! else. Other transformations a server could apply (base64, hex, JSON escapes, hashing) are
//! not looked for: ADR 0016 says why.

use std::fmt;

use secrecy::{ExposeSecret, SecretString};

use crate::redact::{REDACTED, percent_decode};

/// Values redaction hid that are shorter than this are not scrubbed. Redaction hides every
/// query value of an endpoint that keeps none, and most are flags, regions and renditions
/// (`eu`, `720p`, `true`), common inside ordinary header values and URLs, so replacing them
/// would garble the cache headers the record exists for. Values a credential scheme set have
/// no minimum: see [`Secrets::add`].
pub(crate) const MIN_SCRUBBED: usize = 8;

/// The secret values a fetch sent, each in the forms an echo is matched in. Held as
/// [`SecretString`], so they are wiped when the fetch ends; plain copies exist only inside
/// [`Secrets::keep`] and [`Secrets::scrub`].
#[derive(Default)]
pub(crate) struct Secrets(Vec<SecretString>);

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({} forms)", self.0.len())
    }
}

impl Secrets {
    /// Keeps a value a credential scheme set, however short: the scheme declared it a
    /// credential, and a six-character token is no guess away. Only an empty value, which
    /// would match everywhere and hides nothing, is skipped.
    pub(crate) fn add(&mut self, value: &SecretString) {
        self.keep(value, 1);
    }

    /// Keeps a value redaction hid in a URL the fetch requested, when it is at least
    /// [`MIN_SCRUBBED`] bytes long: redaction hides ordinary query values too.
    pub(crate) fn add_hidden(&mut self, value: &SecretString) {
        self.keep(value, MIN_SCRUBBED);
    }

    pub(crate) fn extend(&mut self, values: impl IntoIterator<Item = SecretString>) {
        for value in values {
            self.add(&value);
        }
    }

    pub(crate) fn extend_hidden(&mut self, values: impl IntoIterator<Item = SecretString>) {
        for value in values {
            self.add_hidden(&value);
        }
    }

    /// Keeps the forms of one value at least `min` bytes long. It is matched after
    /// percent-decoding, as the text it is looked for in is, and with spaces and `+` swapped,
    /// as form encoding writes them; each form is kept in ASCII lower case, as the text is
    /// compared.
    fn keep(&mut self, value: &SecretString, min: usize) {
        let decoded = SecretString::from(
            decode(value.expose_secret())
                .expose_secret()
                .to_ascii_lowercase(),
        );
        let forms = [
            decoded.expose_secret().replace(' ', "+"),
            decoded.expose_secret().replace('+', " "),
        ];
        for form in [decoded].into_iter().chain(forms.map(SecretString::from)) {
            let new = !self
                .0
                .iter()
                .any(|kept| kept.expose_secret() == form.expose_secret());
            if form.expose_secret().len() >= min && new {
                self.0.push(form);
            }
        }
    }

    /// `text` with every occurrence of a kept value replaced by `REDACTED`, whatever the case
    /// of its letters. Occurrences that overlap or touch become one. The rest keeps its exact
    /// spelling.
    ///
    /// A value shorter than `REDACTED` makes the text longer, so callers that bound a length
    /// cut after scrubbing. Such a value can also occur inside a `REDACTED` that redaction or
    /// an earlier scrub wrote, so once anything is found, every `REDACTED` in the text, in any
    /// case, is hidden with it: a match inside or across one leaves a single `REDACTED`, never
    /// pieces.
    ///
    /// Each value is searched for in one pass over the text, so the time is linear in the text
    /// times the number of forms kept, plus their lengths.
    pub(crate) fn scrub(&self, text: &str) -> String {
        if self.0.is_empty() {
            return text.to_owned();
        }
        let decoded = percent_decode(text);
        let folded: Vec<u8> = decoded
            .iter()
            .map(|(byte, _)| byte.to_ascii_lowercase())
            .collect();
        // For each decoded byte, the end of the longest occurrence that starts there.
        let mut reach = vec![0; folded.len()];
        let mut found = false;
        for form in &self.0 {
            found |= mark(&mut reach, &folded, form.expose_secret().as_bytes());
        }
        if !found {
            return text.to_owned();
        }
        mark(
            &mut reach,
            &folded,
            REDACTED.to_ascii_lowercase().as_bytes(),
        );
        let mut shown = Vec::with_capacity(text.len());
        let mut hidden_to = 0;
        let mut in_secret = false;
        for (at, ((_, span), end)) in decoded.iter().zip(reach).enumerate() {
            hidden_to = hidden_to.max(end);
            let hide = at < hidden_to;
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

/// Notes each occurrence of `needle` in `haystack` in `reach`, at its start, as its end. True
/// when there is one.
fn mark(reach: &mut [usize], haystack: &[u8], needle: &[u8]) -> bool {
    let mut found = false;
    for start in occurrences(haystack, needle) {
        if let Some(end) = reach.get_mut(start) {
            *end = (*end).max(start + needle.len());
            found = true;
        }
    }
    found
}

/// Where `needle` starts in `haystack`, overlapping occurrences included; none for an empty
/// needle. This is Knuth, Morris and Pratt's search: after a mismatch it goes on from the
/// longest start of the needle that still matches, instead of comparing the whole needle again
/// one byte further on, so the time is linear in both lengths where comparing at every
/// position takes their product. A server chooses the text, and a credential may be kilobytes.
fn occurrences(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    // For each length of a matched start of the needle, the length of the longest shorter
    // start of the needle that also ends it: where a mismatch goes on from.
    let mut fallback = vec![0; needle.len() + 1];
    let mut matched = 0;
    for (at, byte) in needle.iter().enumerate().skip(1) {
        matched = advance(needle, &fallback, matched, *byte);
        if let Some(slot) = fallback.get_mut(at + 1) {
            *slot = matched;
        }
    }
    let mut starts = Vec::new();
    matched = 0;
    for (at, byte) in haystack.iter().enumerate() {
        matched = advance(needle, &fallback, matched, *byte);
        if matched == needle.len() {
            starts.push(at + 1 - matched);
        }
    }
    starts
}

/// How much of the needle is matched after `byte`, when `matched` bytes of it were before.
fn advance(needle: &[u8], fallback: &[usize], mut matched: usize, byte: u8) -> usize {
    // A full match has no next byte to compare, so it falls back like a mismatch.
    while matched > 0 && needle.get(matched) != Some(&byte) {
        matched = fallback.get(matched).copied().unwrap_or_default();
    }
    if needle.get(matched) == Some(&byte) {
        matched += 1;
    }
    matched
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
    fn a_secret_is_found_whatever_the_case_of_its_letters() {
        // The URL parser lowercases a host name, so a value a server echoed into a redirect's
        // host is recorded lowercased; a server may change a value's case anywhere else too.
        let secrets = secrets(&["Cke-S3CRET-Value6", "Hdr S3cret/Value+7"]);
        for (text, shown) in [
            ("http://cke-s3cret-value6.test/", "http://REDACTED.test/"),
            ("Hit HDR S3CRET/VALUE+7 from Edge", "Hit REDACTED from Edge"),
            ("cKE-s3cret-VALUE6", "REDACTED"),
            // Lower-case hex, of the value as sent and of the value lowercased, once and twice.
            ("%43%6b%65%2dS3CRET%2dValue6", "REDACTED"),
            ("hdr+s3cret%2fvalue%2b7", "REDACTED"),
            ("x=hdr%2520s3cret%252fvalue%252b7;", "x=REDACTED;"),
        ] {
            assert_eq!(secrets.scrub(text), shown, "{text}");
        }
    }

    #[test]
    fn a_short_secret_in_another_case_inside_an_earlier_redaction_leaves_one_redacted() {
        // Case is ignored for `REDACTED` too, so a match inside one in any case joins it.
        let secrets = secrets(&["act", "AB"]);
        assert_eq!(secrets.scrub("token=REDACTED"), "token=REDACTED");
        assert_eq!(secrets.scrub("REDACTEDab redacted"), "REDACTED REDACTED");
        let once = secrets.scrub("xACTx ab");
        assert_eq!(once, "xREDACTEDx REDACTED");
        assert_eq!(secrets.scrub(&once), once);
    }

    #[test]
    fn scrubbing_stays_linear_in_the_text_and_each_value() {
        // Over a long run of one letter, a value of that letter matches at every position and
        // a value ending in another letter fails only at its last byte. Comparing each value
        // at every position would take the product of the lengths; each byte is read once.
        let text = "a".repeat(1 << 20);
        let secrets = secrets(&[&"A".repeat(100_000), &format!("{}b", "a".repeat(100_000))]);
        let shown = secrets.scrub(&text);
        assert!(shown == REDACTED, "{} bytes shown", shown.len());
    }

    #[test]
    fn the_search_finds_every_occurrence_a_comparison_at_each_position_finds() {
        // Every text of up to six bytes over a small alphabet against every value of up to
        // three, overlapping and repeated occurrences included.
        fn words(alphabet: &[u8], max: usize) -> Vec<Vec<u8>> {
            let mut words = vec![Vec::new()];
            let mut last = vec![Vec::new()];
            for _ in 0..max {
                last = last
                    .iter()
                    .flat_map(|word: &Vec<u8>| {
                        alphabet
                            .iter()
                            .map(move |byte| [word.as_slice(), &[*byte]].concat())
                    })
                    .collect();
                words.extend(last.iter().cloned());
            }
            words
        }
        for needle in words(b"ab", 3).iter().filter(|needle| !needle.is_empty()) {
            for haystack in words(b"abc", 6) {
                let expected: Vec<usize> = haystack
                    .windows(needle.len())
                    .enumerate()
                    .filter(|(_, window)| window == needle)
                    .map(|(at, _)| at)
                    .collect();
                assert_eq!(
                    occurrences(&haystack, needle),
                    expected,
                    "{haystack:?} {needle:?}"
                );
            }
        }
        assert_eq!(occurrences(b"abc", b""), Vec::<usize>::new());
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
    fn a_value_a_scheme_set_is_scrubbed_however_short() {
        // A six-character token is no guess away, and the scheme declared every value it set
        // a credential, so none has a minimum length.
        let secrets = secrets(&["q7xk2p", "eu", "%41%41", ""]);
        for (text, shown) in [
            ("Hit q7xk2p", "Hit REDACTED"),
            ("region-eu-west", "region-REDACTED-west"),
            ("x%2541%41y", "xREDACTEDy"),
        ] {
            assert_eq!(secrets.scrub(text), shown, "{text}");
        }
        // An empty value matches nothing, rather than everywhere.
        assert_eq!(format!("{secrets:?}"), "Secrets(3 forms)");
    }

    #[test]
    fn a_short_secret_inside_an_earlier_redaction_leaves_one_redacted() {
        // A short value can occur inside `REDACTED` itself, which redaction or an earlier
        // scrub already wrote: the two become one, so no piece of `REDACTED` is left over and
        // scrubbing the result again changes nothing.
        let secrets = secrets(&["ACT", "ab"]);
        assert_eq!(secrets.scrub("token=REDACTED"), "token=REDACTED");
        assert_eq!(secrets.scrub("REDACTEDab REDACTED"), "REDACTED REDACTED");
        let once = secrets.scrub("xACTx ab");
        assert_eq!(once, "xREDACTEDx REDACTED");
        assert_eq!(secrets.scrub(&once), once);
    }

    #[test]
    fn short_values_redaction_hid_are_not_scrubbed() {
        let mut secrets = Secrets::default();
        for value in ["eu", "1234567", "%41%41%41%41"] {
            secrets.add_hidden(&SecretString::from(value));
        }
        for text in ["region-eu-west", "x1234567x", "AAAA", "%41%41%41%41"] {
            assert_eq!(secrets.scrub(text), text);
        }
        assert_eq!(format!("{secrets:?}"), "Secrets(0 forms)");
        secrets.add_hidden(&SecretString::from("12345678"));
        assert_eq!(secrets.scrub("x12345678x"), "xREDACTEDx");
    }

    #[test]
    fn text_without_a_secret_keeps_its_spelling_and_a_long_secret_never_lengthens_it() {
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

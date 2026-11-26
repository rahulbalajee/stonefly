//! Attribute lists (RFC 8216 section 4.2): `NAME=value,NAME="quoted, with commas",...`.

use super::diagnostics::quoted;
use super::model::Resolution;
use super::numbers::{decimal_float, decimal_integer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attributes<'a> {
    pairs: Vec<(&'a str, &'a str)>,
}

impl<'a> Attributes<'a> {
    /// Parses an attribute list. Quoted values lose their quotes; a repeated name keeps its
    /// first value. Spaces around commas are tolerated, as players tolerate them.
    pub(crate) fn parse(input: &'a str) -> Result<Self, String> {
        let mut pairs: Vec<(&'a str, &'a str)> = Vec::new();
        let mut rest = input.trim_start();
        while !rest.is_empty() {
            let (name, after) = rest
                .split_once('=')
                .ok_or_else(|| format!("attribute {} has no '='", quoted(rest.trim())))?;
            let name = name.trim();
            let valid_name = !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
            if !valid_name {
                return Err(format!("attribute name {} is not valid", quoted(name)));
            }
            let value;
            if let Some(quoted) = after.strip_prefix('"') {
                let end = quoted
                    .find('"')
                    .ok_or_else(|| format!("the quoted value of {name} is not closed"))?;
                value = quoted.get(..end).unwrap_or_default();
                rest = quoted.get(end + 1..).unwrap_or_default();
            } else {
                let end = after.find(',').unwrap_or(after.len());
                value = after.get(..end).unwrap_or_default().trim();
                rest = after.get(end..).unwrap_or_default();
            }
            if !pairs.iter().any(|(existing, _)| *existing == name) {
                pairs.push((name, value));
            }
            rest = rest.trim_start();
            if let Some(next) = rest.strip_prefix(',') {
                rest = next.trim_start();
            } else if !rest.is_empty() {
                return Err(format!("expected ',' after the value of {name}"));
            }
        }
        Ok(Self { pairs })
    }

    pub(crate) fn get(&self, name: &str) -> Option<&'a str> {
        self.pairs
            .iter()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| *value)
    }

    pub(crate) fn string(&self, name: &str) -> Option<String> {
        self.get(name).map(str::to_owned)
    }

    pub(crate) fn decimal(&self, name: &str) -> Result<Option<u64>, String> {
        self.get(name)
            .map(|raw| {
                decimal_integer(raw)
                    .ok_or_else(|| format!("{name}={} is not a whole number", quoted(raw)))
            })
            .transpose()
    }

    pub(crate) fn float(&self, name: &str) -> Result<Option<f64>, String> {
        self.get(name)
            .map(|raw| match decimal_float(raw) {
                Some(value) if value.is_finite() => Ok(value),
                Some(_) | None => Err(format!("{name}={} is not a number", quoted(raw))),
            })
            .transpose()
    }

    pub(crate) fn resolution(&self, name: &str) -> Result<Option<Resolution>, String> {
        self.get(name)
            .map(|raw| {
                let parsed = raw.split_once(['x', 'X']).and_then(|(width, height)| {
                    Some(Resolution {
                        width: decimal_integer(width)?,
                        height: decimal_integer(height)?,
                    })
                });
                parsed.ok_or_else(|| format!("{name}={} is not WIDTHxHEIGHT", quoted(raw)))
            })
            .transpose()
    }

    /// An enumerated `YES`; anything else, or absence, is no.
    pub(crate) fn yes(&self, name: &str) -> bool {
        self.get(name) == Some("YES")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_values_keep_commas_and_lose_quotes() {
        let attributes =
            Attributes::parse(r#"BANDWIDTH=1280000,CODECS="avc1.4d401f, mp4a.40.2", AUDIO="aac""#)
                .unwrap();
        assert_eq!(attributes.get("CODECS"), Some("avc1.4d401f, mp4a.40.2"));
        assert_eq!(attributes.get("AUDIO"), Some("aac"));
        assert_eq!(attributes.decimal("BANDWIDTH").unwrap(), Some(1_280_000));
        assert_eq!(attributes.get("MISSING"), None);
    }

    #[test]
    fn the_first_of_a_repeated_name_wins() {
        let attributes = Attributes::parse("A=1,A=2").unwrap();
        assert_eq!(attributes.get("A"), Some("1"));
    }

    #[test]
    fn typed_readers_reject_bad_values() {
        let attributes = Attributes::parse(
            "BANDWIDTH=fast,FRAME-RATE=-1,RESOLUTION=1920by1080,GOOD=1920x1080,DEFAULT=YES",
        )
        .unwrap();
        assert!(attributes.decimal("BANDWIDTH").is_err());
        assert!(attributes.float("FRAME-RATE").is_err());
        assert!(attributes.resolution("RESOLUTION").is_err());
        assert_eq!(
            attributes.resolution("GOOD").unwrap(),
            Some(Resolution {
                width: 1920,
                height: 1080
            })
        );
        assert!(attributes.yes("DEFAULT"));
        assert!(!attributes.yes("AUTOSELECT"));
        assert_eq!(attributes.float("NONE").unwrap(), None);
    }

    #[test]
    fn values_outside_rfc_notation_are_rejected() {
        let attributes =
            Attributes::parse("BANDWIDTH=+1,FRAME-RATE=3e1,RATE=inf,RESOLUTION=+1x2,SIZE=1x+2")
                .unwrap();
        assert!(attributes.decimal("BANDWIDTH").is_err());
        assert!(attributes.float("FRAME-RATE").is_err());
        assert!(attributes.float("RATE").is_err());
        assert!(attributes.resolution("RESOLUTION").is_err());
        assert!(attributes.resolution("SIZE").is_err());
    }

    #[test]
    fn malformed_lists_say_what_is_wrong() {
        for (input, words) in [
            ("BANDWIDTH", "has no '='"),
            ("=1", "not valid"),
            ("BAD NAME=1", "not valid"),
            ("URI=\"open", "not closed"),
            ("URI=\"a\"x", "expected ','"),
        ] {
            let err = Attributes::parse(input).unwrap_err();
            assert!(err.contains(words), "{input:?}: {err}");
        }
        assert!(Attributes::parse("").unwrap().get("A").is_none());
    }

    #[test]
    fn a_broken_list_never_quotes_a_uri_it_holds() {
        // A URI written without its `URI=`, then one whose query holds an `=`.
        for input in [
            "TYPE=AUDIO,GROUP-ID=\"a\",https://cdn.example.com/live/tok3n-in-the-path/a.m3u8",
            "TYPE=AUDIO,\"https://cdn.example.com/tok3n-in-the-path/a.m3u8?x=1\"",
            "BANDWIDTH=https://cdn.example.com/tok3n-in-the-path/a.m3u8",
        ] {
            let attributes = Attributes::parse(input);
            let err = match attributes {
                Ok(attributes) => attributes.decimal("BANDWIDTH").unwrap_err(),
                Err(err) => err,
            };
            assert!(!err.contains("tok3n"), "{err}");
            assert!(err.contains("characters, not shown"), "{err}");
        }
    }
}

//! Splits a playlist into classified lines. RFC 8216 section 4.1: lines end with LF or CR LF;
//! a line is a tag (`#EXT`), a comment (any other `#`), a URI, or blank. Surrounding
//! whitespace is tolerated, as players tolerate it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineKind<'a> {
    /// `name` excludes the leading `#`; `value` is everything after the first `:`.
    Tag {
        name: &'a str,
        value: Option<&'a str>,
    },
    Uri(&'a str),
    Comment,
    Blank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Line<'a> {
    pub(crate) number: u32,
    pub(crate) kind: LineKind<'a>,
}

pub(crate) fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    text.split('\n').enumerate().map(|(index, raw)| {
        let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        let kind = if line.is_empty() {
            LineKind::Blank
        } else if let Some(tag) = line.strip_prefix('#') {
            if tag.starts_with("EXT") {
                match tag.split_once(':') {
                    Some((name, value)) => LineKind::Tag {
                        name,
                        value: Some(value),
                    },
                    None => LineKind::Tag {
                        name: tag,
                        value: None,
                    },
                }
            } else {
                LineKind::Comment
            }
        } else {
            LineKind::Uri(line)
        };
        Line { number, kind }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_every_kind_of_line_with_crlf_and_padding() {
        let text = "#EXTM3U\r\n#EXTINF:6.0,title\n  seg.ts  \n# a comment\n\n#EXT-X-ENDLIST";
        let kinds: Vec<_> = lines(text).map(|line| (line.number, line.kind)).collect();
        assert_eq!(
            kinds,
            vec![
                (
                    1,
                    LineKind::Tag {
                        name: "EXTM3U",
                        value: None
                    }
                ),
                (
                    2,
                    LineKind::Tag {
                        name: "EXTINF",
                        value: Some("6.0,title")
                    }
                ),
                (3, LineKind::Uri("seg.ts")),
                (4, LineKind::Comment),
                (5, LineKind::Blank),
                (
                    6,
                    LineKind::Tag {
                        name: "EXT-X-ENDLIST",
                        value: None
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_value_keeps_its_own_colons() {
        let line = lines("#EXT-X-PROGRAM-DATE-TIME:2026-11-23T10:00:00Z")
            .next()
            .unwrap();
        assert_eq!(
            line.kind,
            LineKind::Tag {
                name: "EXT-X-PROGRAM-DATE-TIME",
                value: Some("2026-11-23T10:00:00Z"),
            }
        );
    }
}

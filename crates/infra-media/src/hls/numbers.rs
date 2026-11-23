//! Number syntax of RFC 8216 section 4.2. Rust's parsers accept more than the grammar does
//! (`+6`, `6e0`, `inf`), so a value is checked against the grammar before it is converted.

/// A `decimal-integer`: 1 to 20 digits. `None` for anything else, or a value above `u64`.
pub(crate) fn decimal_integer(raw: &str) -> Option<u64> {
    let valid = (1..=20).contains(&raw.len()) && raw.bytes().all(|byte| byte.is_ascii_digit());
    if valid { raw.parse().ok() } else { None }
}

/// A `decimal-floating-point`: digits and at most one period, in positional notation. The
/// result may be infinite for absurdly long input; callers bound it.
pub(crate) fn decimal_float(raw: &str) -> Option<f64> {
    let digits = raw.bytes().filter(u8::is_ascii_digit).count();
    let periods = raw.bytes().filter(|byte| *byte == b'.').count();
    let valid = digits > 0 && periods <= 1 && digits + periods == raw.len();
    if valid { raw.parse().ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_follow_the_grammar() {
        assert_eq!(decimal_integer("0"), Some(0));
        assert_eq!(decimal_integer("18446744073709551615"), Some(u64::MAX));
        for bad in [
            "",
            "+6",
            "-6",
            " 6",
            "6.0",
            "0x6",
            "18446744073709551616",
            "123456789012345678901",
        ] {
            assert_eq!(decimal_integer(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn floats_follow_the_grammar() {
        assert_eq!(decimal_float("6"), Some(6.0));
        assert_eq!(decimal_float("6.006"), Some(6.006));
        assert_eq!(decimal_float(".5"), Some(0.5));
        assert_eq!(decimal_float("5."), Some(5.0));
        for bad in ["", ".", "6e0", "+6", "-1", "inf", "NaN", "1.2.3", "6,0"] {
            assert_eq!(decimal_float(bad), None, "{bad:?}");
        }
    }
}

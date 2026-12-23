//! Low-level byte scanning helpers for the query parser.

/// Converts one ASCII hex digit to its numeric value.
#[must_use]
pub(crate) fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parses the two hex digits at `bytes[pos..pos + 2]`.
#[must_use]
pub(crate) fn hex_pair(bytes: &[u8], pos: usize) -> Option<u8> {
    let hi = *bytes.get(pos)?;
    let lo = *bytes.get(pos + 1)?;
    Some(hex_value(hi)? << 4 | hex_value(lo)?)
}

/// Returns whether `ch` terminates an unquoted non-regex term.
#[must_use]
pub(crate) fn is_term_delimiter_char(ch: char) -> bool {
    ch.is_whitespace() || ch == '(' || ch == ')'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_pairs() {
        assert_eq!(hex_value(b'0'), Some(0));
        assert_eq!(hex_value(b'9'), Some(9));
        assert_eq!(hex_value(b'a'), Some(10));
        assert_eq!(hex_value(b'F'), Some(15));
        assert_eq!(hex_value(b'g'), None);
        assert_eq!(hex_pair(b"ff", 0), Some(0xff));
        assert_eq!(hex_pair(b"A0", 0), Some(0xa0));
        assert_eq!(hex_pair(b"f", 0), None);
        assert_eq!(hex_pair(b"zz", 0), None);
    }

    #[test]
    fn delimiters() {
        assert!(is_term_delimiter_char(' '));
        assert!(is_term_delimiter_char('\t'));
        assert!(is_term_delimiter_char(')'));
        assert!(is_term_delimiter_char('('));
        assert!(!is_term_delimiter_char('-'));
        assert!(is_term_delimiter_char('\u{00a0}'));
    }
}

//! Escaping filenames and paths for display and logs.
//!
//! Linux filenames are arbitrary byte sequences. Display must never lose
//! information: invalid UTF-8 and control bytes are escaped, valid Unicode is
//! preserved.

use std::fmt::Write as _;

/// Renders `bytes` for display, escaping invalid UTF-8 and control bytes.
///
/// Valid UTF-8 is preserved except for control characters and a literal
/// backslash, which are escaped so the output is unambiguous.
#[must_use]
pub fn escape_display(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                push_escaped_str(&mut out, valid);
                break;
            }
            Err(err) => {
                let (valid, after) = rest.split_at(err.valid_up_to());
                if let Ok(s) = std::str::from_utf8(valid) {
                    push_escaped_str(&mut out, s);
                }
                let bad_len = err.error_len().unwrap_or(after.len());
                for byte in &after[..bad_len] {
                    let _ = write!(out, "\\x{byte:02x}");
                }
                rest = &after[bad_len..];
            }
        }
    }
    out
}

fn push_escaped_str(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ascii_is_unchanged() {
        assert_eq!(escape_display(b"report.pdf"), "report.pdf");
    }

    #[test]
    fn valid_unicode_is_preserved() {
        assert_eq!(escape_display("résumé-日本".as_bytes()), "résumé-日本");
    }

    #[test]
    fn invalid_bytes_are_hex_escaped() {
        assert_eq!(escape_display(b"f\xffo"), "f\\xffo");
        assert_eq!(escape_display(b"\xff\xfe"), "\\xff\\xfe");
    }

    #[test]
    fn control_and_backslash_are_escaped() {
        assert_eq!(escape_display(b"a\\b\n\t\x01"), "a\\\\b\\n\\t\\u{1}");
    }

    #[test]
    fn mixed_valid_and_invalid_roundtrips_visually() {
        let name = b"caf\xc3\xa9-\xff.txt";
        assert_eq!(escape_display(name), "café-\\xff.txt");
    }
}

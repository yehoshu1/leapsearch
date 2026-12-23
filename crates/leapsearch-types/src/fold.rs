//! Versioned Unicode folding for caseless name and path matching.
//!
//! Valid UTF-8 input is folded with a canonical caseless matching pipeline:
//! NFD decomposition, per-scalar full case folding, then NFC composition.
//! Invalid UTF-8 input never enters the Unicode path and is folded with an
//! ASCII-only `A-Z -> a-z` transformation over the raw bytes. Case-sensitive
//! folding returns the exact raw bytes.

use unicode_normalization::UnicodeNormalization;

/// Version of the folding policy recorded in snapshots and derived indexes.
pub const FOLD_VERSION: u32 = 1;

/// Returns whether `bytes` is valid UTF-8.
#[must_use]
pub fn is_valid_utf8(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok()
}

/// Folds raw name or path bytes according to the case policy.
///
/// * `case_sensitive == true`: returns the exact input bytes.
/// * Valid UTF-8: NFD -> full case fold -> NFC.
/// * Invalid UTF-8: ASCII-only `A-Z` lowercase on the raw bytes.
#[must_use]
pub fn fold_bytes(bytes: &[u8], case_sensitive: bool) -> Vec<u8> {
    if case_sensitive {
        return bytes.to_vec();
    }
    // ASCII is identical under Unicode canonical caseless matching and the
    // ASCII-only invalid-byte path; skip normalization/case-folding work.
    if bytes.is_ascii() {
        return ascii_fold_bytes(bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => fold_str(text).into_bytes(),
        Err(_) => ascii_fold_bytes(bytes),
    }
}

/// Folds a valid UTF-8 string using canonical caseless matching.
#[must_use]
pub fn fold_str(text: &str) -> String {
    let decomposed: String = text.nfd().collect();
    let mut folded = String::with_capacity(decomposed.len());
    for ch in decomposed.chars() {
        match ch {
            // Full case folding expansions that `char::to_lowercase` does not
            // perform because they are not simple lowercase mappings.
            '\u{00DF}' | '\u{1E9E}' => folded.push_str("ss"), // ß / ẞ
            '\u{017F}' => folded.push('s'),                   // long s ſ
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
            '\u{0149}' => folded.push_str("\u{02BC}n"),
            // Greek final sigma and combining ypogegrammeni.
            '\u{03C2}' => folded.push('\u{03C3}'),
            '\u{0345}' => folded.push('\u{03B9}'),
            // Micro sign folds to Greek mu.
            '\u{00B5}' => folded.push('\u{03BC}'),
            // Turkish İ decomposes (NFD) to I + U+0307 above, and I lowers to
            // i while the combining dot stays; thus İ folds to "i\u{307}" and
            // is distinct from plain "i" (locale-independent default fold).
            other => {
                for lower in other.to_lowercase() {
                    folded.push(lower);
                }
            }
        }
    }
    folded.nfc().collect()
}

/// Folds a valid UTF-8 string using canonical caseless matching with
/// diacritic/combining marks removed (Everything's default matching mode).
#[must_use]
pub fn fold_str_diacritic_insensitive(text: &str) -> String {
    let decomposed: String = text.nfd().collect();
    let mut folded = String::with_capacity(decomposed.len());
    for ch in decomposed.chars() {
        if unicode_normalization::char::is_combining_mark(ch) {
            continue;
        }
        match ch {
            '\u{00DF}' | '\u{1E9E}' => folded.push_str("ss"),
            '\u{017F}' => folded.push('s'),
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
            '\u{0149}' => folded.push_str("\u{02BC}n"),
            '\u{03C2}' => folded.push('\u{03C3}'),
            '\u{00B5}' => folded.push('\u{03BC}'),
            other => {
                for lower in other.to_lowercase() {
                    folded.push(lower);
                }
            }
        }
    }
    folded.nfc().collect()
}

/// Folds raw bytes according to case and diacritic policy.
///
/// `match_diacritics == true` keeps combining marks (canonical caseless
/// matching, composed/decomposed equivalent). `false` strips them so `cafe`
/// matches `café`.
#[must_use]
pub fn fold_bytes_policy(bytes: &[u8], case_sensitive: bool, match_diacritics: bool) -> Vec<u8> {
    if case_sensitive || match_diacritics {
        return fold_bytes(bytes, case_sensitive);
    }
    if bytes.is_ascii() {
        return ascii_fold_bytes(bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => fold_str_diacritic_insensitive(text).into_bytes(),
        Err(_) => ascii_fold_bytes(bytes),
    }
}

/// ASCII-only fold used for invalid UTF-8 bytes.
#[must_use]
pub fn ascii_fold_bytes(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_uppercase() {
                b + (b'a' - b'A')
            } else {
                b
            }
        })
        .collect()
}

/// Folded filename helper (same policy as [`fold_bytes`]).
#[must_use]
pub fn fold_name(name: &[u8], case_sensitive: bool) -> Vec<u8> {
    fold_bytes(name, case_sensitive)
}

/// Folded path helper (same policy as [`fold_bytes`]).
#[must_use]
pub fn fold_path(path: &[u8], case_sensitive: bool) -> Vec<u8> {
    fold_bytes(path, case_sensitive)
}

/// Returns whether already-folded `haystack` contains already-folded `needle`.
#[must_use]
pub fn contains_folded(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Returns whether already-folded `haystack` starts with already-folded `prefix`.
#[must_use]
pub fn starts_with_folded(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.starts_with(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_sensitive_is_exact_raw_bytes() {
        assert_eq!(fold_bytes(b"MiXeD", true), b"MiXeD");
        assert_eq!(fold_bytes(b"caf\xc3\xa9", true), "café".as_bytes());
        assert_eq!(fold_bytes(b"bad\xff", true), b"bad\xff");
    }

    #[test]
    fn composed_and_decomposed_accents_match() {
        let composed = "café".as_bytes();
        let decomposed = "cafe\u{301}".as_bytes();
        assert_eq!(fold_bytes(composed, false), fold_bytes(decomposed, false));
        assert_eq!(
            fold_bytes(b"CAF\xc3\x89", false),
            fold_bytes(composed, false)
        );
        assert_eq!(
            fold_bytes(b"Cafe\xcc\x81", false),
            fold_bytes(decomposed, false)
        );
    }

    #[test]
    fn sharp_s_and_capital_sharp_s_fold_to_ss() {
        assert_eq!(fold_bytes("Straße".as_bytes(), false), b"strasse");
        assert_eq!(fold_bytes("STRASSE".as_bytes(), false), b"strasse");
        assert_eq!(fold_bytes("STRAẞE".as_bytes(), false), b"strasse");
        assert_eq!(fold_name("ß".as_bytes(), false), b"ss");
    }

    #[test]
    fn turkish_dotted_i_is_not_plain_i() {
        let dotted = fold_bytes("İ".as_bytes(), false);
        assert_eq!(dotted, "i\u{307}".as_bytes());
        assert_ne!(dotted, b"i");
        assert_ne!(fold_bytes("İ".as_bytes(), false), fold_bytes(b"I", false));
        assert_eq!(fold_bytes("I".as_bytes(), false), b"i");
        assert_eq!(fold_bytes("ı".as_bytes(), false), "ı".as_bytes());
    }

    #[test]
    fn greek_final_sigma_matches_medial_sigma() {
        assert_eq!(
            fold_bytes("ΟΣ".as_bytes(), false),
            fold_bytes("ος".as_bytes(), false)
        );
        assert_eq!(fold_bytes("ΟΣ".as_bytes(), false), "οσ".as_bytes());
        assert_eq!(
            fold_bytes("ς".as_bytes(), false),
            fold_bytes("σ".as_bytes(), false)
        );
    }

    #[test]
    fn long_s_and_ligatures_fold() {
        assert_eq!(fold_bytes("ſ".as_bytes(), false), b"s");
        assert_eq!(fold_bytes("ﬀ".as_bytes(), false), b"ff");
    }

    #[test]
    fn non_bmp_scalars_fold() {
        // Deseret capital long I (U+10400) -> small long I (U+10428).
        let upper = "\u{10400}".as_bytes();
        let lower = "\u{10428}".as_bytes();
        assert_eq!(fold_bytes(upper, false), lower);
        assert_eq!(fold_bytes("😀ABC".as_bytes(), false), "😀abc".as_bytes());
    }

    #[test]
    fn invalid_utf8_uses_ascii_only_fold() {
        let raw = b"Bad\xffNAME";
        assert_eq!(fold_bytes(raw, false), b"bad\xffname");
        // Non-ASCII bytes are left untouched, even if they resemble part of a
        // valid sequence.
        assert_eq!(fold_bytes(b"Caf\xc3\xa9\xff", false), b"caf\xc3\xa9\xff");
        assert!(!is_valid_utf8(raw));
        assert!(is_valid_utf8("café".as_bytes()));
    }

    #[test]
    fn fold_can_change_byte_length() {
        assert_eq!(fold_bytes("ß".as_bytes(), false).len(), 2);
        assert_eq!(fold_bytes("ẞ".as_bytes(), false).len(), 2);
        assert_eq!(fold_bytes("İ".as_bytes(), false).len(), 3);
        assert_ne!(fold_bytes("ſ".as_bytes(), false).len(), "ſ".len());
        assert_ne!(fold_bytes("ﬀ".as_bytes(), false).len(), "ﬀ".len());
    }

    #[test]
    fn contains_and_prefix_helpers() {
        let hay = fold_bytes("My Report.PDF".as_bytes(), false);
        let needle = fold_bytes(b"report", false);
        assert!(contains_folded(&hay, &needle));
        assert!(starts_with_folded(&hay, &fold_bytes(b"my ", false)));
        assert!(!contains_folded(&hay, b"zip"));
        assert_eq!(FOLD_VERSION, 1);
    }
}

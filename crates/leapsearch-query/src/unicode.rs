//! Query-side Unicode folding helpers.
//!
//! The folding policy lives in `leapsearch_types::fold` so index builders and
//! query evaluation always agree on the same versioned transformation.

pub use leapsearch_types::fold::{
    FOLD_VERSION, ascii_fold_bytes, contains_folded, fold_bytes, fold_name, fold_path, fold_str,
    is_valid_utf8, starts_with_folded,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_fold_wrappers_share_policy() {
        assert_eq!(fold_bytes("CAFÉ".as_bytes(), false), "café".as_bytes());
        assert_eq!(fold_bytes("Straße".as_bytes(), false), b"strasse");
        assert_eq!(fold_bytes(b"RAW\xff", false), b"raw\xff");
        assert_eq!(fold_bytes(b"RAW\xff", true), b"RAW\xff");
        assert!(contains_folded(&fold_name(b"Report.PDF", false), b"report"));
        assert!(starts_with_folded(&fold_path(b"/Home/Me", false), b"/home"));
    }
}

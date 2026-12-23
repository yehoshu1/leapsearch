//! Re-export of the versioned Unicode folding policy from `leapsearch-types`.

pub use leapsearch_types::fold::{
    FOLD_VERSION, ascii_fold_bytes, contains_folded, fold_bytes, fold_name, fold_path, fold_str,
    is_valid_utf8, starts_with_folded,
};

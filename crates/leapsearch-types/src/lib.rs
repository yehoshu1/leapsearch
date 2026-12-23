//! Core value types shared by every leapsearch crate.
//!
//! This crate deliberately has no dependencies on other leapsearch crates, the
//! filesystem, or the UI, so it can be used by the index, monitor, persistence
//! and query layers alike.

pub mod cancel;
pub mod fold;
pub mod ids;
pub mod meta;
pub mod path;
pub mod roots;
pub mod scan;
pub mod status;

pub use cancel::CancelToken;
pub use fold::{
    FOLD_VERSION, ascii_fold_bytes, contains_folded, fold_bytes, fold_bytes_policy, fold_name,
    fold_path, fold_str, fold_str_diacritic_insensitive, is_valid_utf8, starts_with_folded,
};
pub use ids::{ObjectId, PathId, RootId, SnapshotVersion};
pub use meta::{FileKind, ObjectMeta, Timestamp, ValidField};
pub use path::{NameRef, PathEntry, PathFlags};
pub use roots::{FilesystemIdentity, RootRecord, dev_from_major_minor, dev_major_minor};
pub use scan::{ScanStats, ScannedEntry, ScannedRoot};
pub use status::CoverageState;

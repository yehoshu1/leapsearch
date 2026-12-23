//! Plain scan-result records shared between the filesystem scanner and the
//! index builder.
//!
//! The scanner produces a flat pre-order list: every entry carries the index
//! of its parent within the same list (`None` for the root directory's
//! entries). The index builder turns that into `AddPath`/`PutObject`
//! mutations without the index crate depending on `leapsearch-fs`.

use crate::meta::ObjectMeta;

/// Statistics collected during one traversal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Directories whose entries were read (including partially read ones).
    pub dirs_visited: u64,
    /// Directory entries observed on disk, including skipped ones.
    pub entries_seen: u64,
    /// I/O and permission errors handled without aborting the scan.
    pub errors: u64,
    /// Directories not descended into because they are on another mount.
    pub skipped_mounts: u64,
    /// Entries skipped because an exclusion pattern matched.
    pub skipped_excluded: u64,
    /// Entries skipped because of the hidden-file policy.
    pub hidden_skipped: u64,
    /// Symlinks indexed as entries (never followed).
    pub symlinks: u64,
}

/// One scanned directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedEntry {
    /// Raw entry name bytes (never `.` or `..`).
    pub name: Vec<u8>,
    /// Index of the parent entry in the same `ScannedRoot::entries` list.
    pub parent: Option<usize>,
    /// Collected metadata (type in `meta.kind`).
    pub meta: ObjectMeta,
    /// True when metadata or coverage for this entry is incomplete
    /// (permission denied, stat failure after enumeration, mount skip...).
    pub incomplete: bool,
}

/// Result of scanning one configured root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScannedRoot {
    /// Absolute root path bytes.
    pub path: Vec<u8>,
    /// Metadata of the root directory itself.
    pub root_meta: ObjectMeta,
    /// Pre-order flat entries. The root directory itself is not an entry.
    pub entries: Vec<ScannedEntry>,
    /// Traversal statistics.
    pub stats: ScanStats,
    /// True if cancellation stopped the traversal before completion.
    pub cancelled: bool,
}

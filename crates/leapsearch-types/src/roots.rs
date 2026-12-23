//! Root records and filesystem identity descriptors.
//!
//! A [`RootRecord`] is the snapshot-side description of one configured root.
//! It lives in the types crate so the filesystem scanner, index writer,
//! persistence format and application config all agree on the same shape.

use crate::ids::{PathId, RootId};

/// Combined Linux device number from major/minor parts.
///
/// This is the encoding stored in [`crate::ObjectMeta::dev`]: the major number
/// in the high 32 bits and the minor number in the low 32 bits. It differs
/// from the libc `dev_t` encoding and must be converted with
/// [`dev_major_minor`] rather than compared against `st_dev` directly.
#[must_use]
pub const fn dev_from_major_minor(major: u32, minor: u32) -> u64 {
    ((major as u64) << 32) | minor as u64
}

/// Splits a combined device number into `(major, minor)`.
#[must_use]
pub const fn dev_major_minor(dev: u64) -> (u32, u32) {
    ((dev >> 32) as u32, dev as u32)
}

/// Descriptor for one filesystem identity referenced by `ObjectMeta::fs_id`.
///
/// Object identity is `(filesystem identity, inode)`. The filesystem identity
/// is the device major/minor plus optional type metadata from mountinfo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesystemIdentity {
    /// Device major number.
    pub dev_major: u32,
    /// Device minor number.
    pub dev_minor: u32,
    /// Filesystem type name from mountinfo, when known (ASCII bytes).
    pub fs_type: Vec<u8>,
}

impl FilesystemIdentity {
    /// Combined device number for this filesystem.
    #[must_use]
    pub const fn dev(&self) -> u64 {
        dev_from_major_minor(self.dev_major, self.dev_minor)
    }
}

/// Snapshot-side record describing one configured index root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRecord {
    /// Root identifier, unique within an index epoch.
    pub root_id: RootId,
    /// Absolute root path as raw bytes.
    pub path: Vec<u8>,
    /// Path table record that represents this root.
    pub root_path_id: PathId,
    /// Whether the scan descends into other mounts below this root.
    pub cross_mounts: bool,
    /// Reserved policy flag; v1.0 never follows symlinked directories.
    pub follow_symlinks: bool,
    /// Whether dot-prefixed entries are indexed.
    pub include_hidden: bool,
    /// Configured exclusion patterns (raw bytes, with `~` expanded).
    pub exclusions: Vec<Vec<u8>>,
}

impl RootRecord {
    /// Creates a root record with [`PathId::NONE`] as the not-yet-assigned
    /// root path id and default policy flags (`$HOME` first-run defaults).
    #[must_use]
    pub fn new(root_id: RootId, path: Vec<u8>) -> Self {
        Self {
            root_id,
            path,
            root_path_id: PathId::NONE,
            cross_mounts: false,
            follow_symlinks: false,
            include_hidden: true,
            exclusions: Vec::new(),
        }
    }
}

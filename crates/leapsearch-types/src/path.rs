//! Path table records and name-arena references.
//!
//! A path record is one directory entry. Full paths are reconstructed by
//! walking `parent_id`, never duplicated per entry.

use crate::ids::{ObjectId, PathId};

/// Reference to a byte range in the name arena.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct NameRef {
    /// Byte offset into the name arena.
    pub offset: u32,
    /// Byte length (1..=255 for Linux filenames).
    pub len: u16,
}

/// Flag bits stored in [`PathEntry::flags`].
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PathFlags(u16);

impl PathFlags {
    /// Record is present in the current index.
    pub const LIVE: Self = Self(1 << 0);
    /// Entry is a regular file.
    pub const KIND_FILE: Self = Self(1 << 1);
    /// Entry is a directory.
    pub const KIND_DIR: Self = Self(1 << 2);
    /// Entry is a symlink.
    pub const KIND_SYMLINK: Self = Self(1 << 3);
    /// Entry is another special file type.
    pub const KIND_OTHER: Self = Self(1 << 4);
    /// Metadata could not be collected completely.
    pub const META_INCOMPLETE: Self = Self(1 << 5);
    /// Name bytes are not valid UTF-8.
    pub const NAME_INVALID_UTF8: Self = Self(1 << 6);
    /// Entry is the root record for its configured root.
    pub const ROOT_RECORD: Self = Self(1 << 7);

    /// No flags set.
    pub const EMPTY: Self = Self(0);

    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[must_use]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for PathFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// One directory entry in one indexed root.
///
/// The layout is 16 bytes on 32/64-bit targets: three `u32`s, one `u16` and
/// one `u16`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathEntry {
    /// Containing directory's path record (`PathId::NONE` for a root record).
    pub parent_id: PathId,
    /// Shared object metadata record.
    pub object_id: ObjectId,
    /// Byte offset of the name in the name arena.
    pub name_offset: u32,
    /// Byte length of the name.
    pub name_len: u16,
    /// [`PathFlags`] bits.
    pub flags: PathFlags,
}

impl PathEntry {
    /// Creates a live entry.
    #[must_use]
    pub const fn new(
        parent_id: PathId,
        object_id: ObjectId,
        name_offset: u32,
        name_len: u16,
        flags: PathFlags,
    ) -> Self {
        Self {
            parent_id,
            object_id,
            name_offset,
            name_len,
            flags,
        }
    }

    /// Name range as a [`NameRef`].
    #[must_use]
    pub const fn name_ref(&self) -> NameRef {
        NameRef {
            offset: self.name_offset,
            len: self.name_len,
        }
    }
}

const _: () = assert!(std::mem::size_of::<PathEntry>() == 16);
const _: () = assert!(std::mem::size_of::<PathFlags>() == 2);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_compose() {
        let f = PathFlags::LIVE | PathFlags::KIND_FILE;
        assert!(f.contains(PathFlags::LIVE));
        assert!(f.contains(PathFlags::KIND_FILE));
        assert!(!f.contains(PathFlags::KIND_DIR));
    }

    #[test]
    fn entry_name_ref_matches_fields() {
        let e = PathEntry::new(PathId(1), ObjectId(2), 10, 4, PathFlags::LIVE);
        assert_eq!(e.name_ref(), NameRef { offset: 10, len: 4 });
    }
}

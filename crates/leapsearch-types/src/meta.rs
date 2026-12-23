//! Filesystem object metadata, stored separately from path entries so hard
//! links can share one record.

/// Timestamp with nanosecond precision (`mtime`, `ctime`, `btime`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timestamp {
    /// Seconds since the Unix epoch (may be negative).
    pub sec: i64,
    /// Nanoseconds within the second, `0..1_000_000_000`.
    pub nsec: u32,
}

/// Kind of filesystem object.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// Regular file.
    #[default]
    File = 0,
    /// Directory.
    Dir = 1,
    /// Symbolic link (indexed, never followed recursively).
    Symlink = 2,
    /// Socket, FIFO, device node or other special entry.
    Other = 3,
}

/// Bitmask naming which [`ObjectMeta`] fields the filesystem actually supplied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ValidField(u32);

impl ValidField {
    pub const SIZE: Self = Self(1 << 0);
    pub const MTIME: Self = Self(1 << 1);
    pub const CTIME: Self = Self(1 << 2);
    pub const BTIME: Self = Self(1 << 3);
    pub const UID: Self = Self(1 << 4);
    pub const GID: Self = Self(1 << 5);
    pub const NLINK: Self = Self(1 << 6);
    pub const MOUNT_ID: Self = Self(1 << 7);
    pub const FS_ID: Self = Self(1 << 8);
    pub const KIND: Self = Self(1 << 9);
    pub const MODE: Self = Self(1 << 10);
    /// Access time (`atime`) supplied by statx/stat.
    pub const ATIME: Self = Self(1 << 11);

    /// The empty mask: no optional field is known to be valid.
    pub const EMPTY: Self = Self(0);

    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for ValidField {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Metadata for one filesystem object.
///
/// The layout is fixed-width for compact column storage; `validity` records
/// which fields were supplied so missing data is never fabricated.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObjectMeta {
    /// Device identity (`st_dev`, or statx major/minor combined).
    pub dev: u64,
    /// Inode number within `dev`.
    pub ino: u64,
    /// Raw mode bits.
    pub mode: u32,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
    /// Hard-link count.
    pub nlink: u32,
    /// Object kind.
    pub kind: FileKind,
    /// Reserved padding; always zero.
    pub _pad: [u8; 3],
    /// Size in bytes.
    pub size: u64,
    /// Modification time.
    pub mtime: Timestamp,
    /// Status-change time.
    pub ctime: Timestamp,
    /// Creation/birth time, when the filesystem reports it.
    pub btime: Timestamp,
    /// Last access time, when the filesystem reports it.
    pub atime: Timestamp,
    /// Mount ID from statx, when available.
    pub mount_id: u64,
    /// Which optional fields are valid.
    pub validity: ValidField,
    /// Index into the filesystem identity table.
    pub fs_id: u32,
}

impl ObjectMeta {
    /// Returns whether `field` was supplied by the filesystem.
    #[must_use]
    pub const fn has(&self, field: ValidField) -> bool {
        self.validity.contains(field)
    }
}

const _: () = assert!(std::mem::size_of::<ObjectMeta>() == 128);
const _: () = assert!(std::mem::size_of::<Timestamp>() == 16);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validity_mask_checks_each_field() {
        let v = ValidField::SIZE | ValidField::MTIME;
        assert!(v.contains(ValidField::SIZE));
        assert!(v.contains(ValidField::MTIME));
        assert!(!v.contains(ValidField::CTIME));
        assert!(ValidField::ATIME.bits() == (1 << 11));
        assert!(v.contains(ValidField::EMPTY));
    }

    #[test]
    fn default_meta_reports_no_valid_fields() {
        let meta = ObjectMeta::default();
        assert!(!meta.has(ValidField::SIZE));
        assert_eq!(meta.kind, FileKind::File);
    }
}

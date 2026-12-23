//! Stable integer identifiers for roots, paths, objects and snapshots.
//!
//! IDs are only meaningful within one index epoch. They are never reused
//! within an epoch; exhausting the 32-bit space triggers a rebuild instead.

use std::fmt;

/// Identifier of a configured index root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RootId(pub u32);

/// Identifier of one directory entry in the path table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathId(pub u32);

/// Identifier of one filesystem object (shared by hard links).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub u32);

/// Monotonically increasing version of an immutable index snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SnapshotVersion(pub u64);

impl RootId {
    /// Sentinel used when no root applies.
    pub const NONE: Self = Self(u32::MAX);
}

impl PathId {
    /// Sentinel for "no parent" (a root record) and missing entries.
    pub const NONE: Self = Self(u32::MAX);
}

impl ObjectId {
    /// Sentinel used when no object metadata is available.
    pub const NONE: Self = Self(u32::MAX);
}

macro_rules! impl_display {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl fmt::Display for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, concat!(stringify!($ty), "({})"), self.0)
                }
            }
        )+
    };
}

impl_display!(RootId, PathId, ObjectId, SnapshotVersion);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinels_do_not_collide_with_small_ids() {
        assert_ne!(PathId::NONE, PathId(0));
        assert_ne!(PathId::NONE, PathId(1));
        assert_ne!(RootId::NONE, RootId(0));
        assert_ne!(ObjectId::NONE, ObjectId(0));
    }
}

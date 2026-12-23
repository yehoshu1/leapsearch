//! Writer-only lookup maps over the path and object tables.
//!
//! These maps are never part of a published snapshot: they exist in the
//! single-writer coordinator to resolve `(parent, name)` to a path, enumerate a
//! directory's indexed children, and deduplicate objects by filesystem
//! identity and inode. A rebuilt writer reconstructs them from snapshot tables.

use std::collections::HashMap;

use leapsearch_types::{ObjectId, PathId};

use crate::arena::NameArena;
use crate::tables::{ObjectTable, PathTable};

/// Lookup indexes maintained by [`crate::mutation::IndexWriter`].
#[derive(Debug, Clone, Default)]
pub struct LookupMaps {
    /// `(parent directory, raw name bytes) -> child path`.
    pub(crate) path_by_key: HashMap<(PathId, Vec<u8>), PathId>,
    /// Directory `path_id -> direct child path IDs`.
    pub(crate) children: HashMap<PathId, Vec<PathId>>,
    /// `(filesystem identity, inode) -> object`.
    pub(crate) object_by_inode: HashMap<(u32, u64), ObjectId>,
}

impl LookupMaps {
    /// Creates an empty set of maps.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds all maps from the snapshot tables.
    #[must_use]
    pub fn rebuild(paths: &PathTable, objects: &ObjectTable, names: &NameArena) -> Self {
        let mut maps = Self::new();
        for (id, entry) in paths.iter_live() {
            let is_root = entry
                .flags
                .contains(leapsearch_types::PathFlags::ROOT_RECORD);
            if is_root || entry.parent_id == PathId::NONE {
                continue;
            }
            let Some(name) = names.get(entry.name_ref()) else {
                continue;
            };
            maps.path_by_key
                .insert((entry.parent_id, name.to_vec()), id);
            maps.children.entry(entry.parent_id).or_default().push(id);
        }
        for (id, meta) in objects.iter() {
            if meta.validity.contains(leapsearch_types::ValidField::FS_ID) {
                maps.object_by_inode
                    .entry((meta.fs_id, meta.ino))
                    .or_insert(id);
            }
        }
        maps
    }

    /// Resolves a child entry by parent and raw name bytes.
    #[must_use]
    pub fn child(&self, parent: PathId, name: &[u8]) -> Option<PathId> {
        self.path_by_key.get(&(parent, name.to_vec())).copied()
    }

    /// Returns direct indexed children of a directory (may include removed
    /// slots until the caller filters or removal cleaned them).
    #[must_use]
    pub fn children_of(&self, parent: PathId) -> &[PathId] {
        self.children.get(&parent).map_or(&[], Vec::as_slice)
    }

    /// Number of tracked directory child lists.
    #[must_use]
    pub fn directory_count(&self) -> usize {
        self.children.len()
    }

    /// Resolves an object by `(fs_id, inode)`.
    #[must_use]
    pub fn object_by_inode(&self, fs_id: u32, ino: u64) -> Option<ObjectId> {
        self.object_by_inode.get(&(fs_id, ino)).copied()
    }

    /// Number of objects addressable by filesystem identity and inode.
    #[must_use]
    pub fn object_inode_count(&self) -> usize {
        self.object_by_inode.len()
    }

    /// Resolves an existing writer object for a device number and inode.
    #[must_use]
    pub fn object_for_dev_ino(
        &self,
        fs_identities: &[leapsearch_types::FilesystemIdentity],
        dev: u64,
        ino: u64,
    ) -> Option<ObjectId> {
        let fs_id = fs_identities.iter().position(|fs| fs.dev() == dev)? as u32;
        self.object_by_inode(fs_id, ino)
    }
}

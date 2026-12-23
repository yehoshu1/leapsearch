//! Immutable query snapshot.
//!
//! The snapshot holds chunked tables and arenas shared with the writer
//! through `Arc` chunks. Publishing is a cheap clone of the chunk pointers;
//! later writer mutations copy only the chunks they touch.

use std::sync::Arc;

use leapsearch_types::{
    FilesystemIdentity, ObjectId, ObjectMeta, PathEntry, PathId, RootId, RootRecord,
    SnapshotVersion,
};

use crate::arena::NameArena;
use crate::tables::{ObjectTable, PathTable};

/// Parts used to construct an [`IndexSnapshot`] (also used by persistence).
#[derive(Debug, Clone)]
pub struct SnapshotParts {
    pub version: SnapshotVersion,
    pub frame_seq: u64,
    pub index_epoch: u64,
    pub fold_version: u32,
    pub paths: PathTable,
    pub objects: ObjectTable,
    pub names: NameArena,
    pub roots: Vec<RootRecord>,
    pub fs_identities: Vec<FilesystemIdentity>,
    pub next_path_id: u32,
    pub next_object_id: u32,
}

/// A read-only view of the index at one version.
#[derive(Debug, Clone)]
pub struct IndexSnapshot {
    version: SnapshotVersion,
    frame_seq: u64,
    index_epoch: u64,
    fold_version: u32,
    paths: PathTable,
    objects: ObjectTable,
    names: NameArena,
    roots: Vec<RootRecord>,
    fs_identities: Vec<FilesystemIdentity>,
    next_path_id: u32,
    next_object_id: u32,
}

impl IndexSnapshot {
    /// Creates a snapshot from core tables with default metadata.
    ///
    /// Kept for benchmarks and simple fixtures; production snapshots come
    /// from [`IndexSnapshot::from_parts`] or [`crate::mutation::IndexWriter`].
    #[must_use]
    pub fn new(
        version: SnapshotVersion,
        paths: PathTable,
        objects: ObjectTable,
        names: NameArena,
    ) -> Self {
        let next_path_id = u32::try_from(paths.len()).unwrap_or(PathId::NONE.0 - 1);
        let next_object_id = u32::try_from(objects.len()).unwrap_or(ObjectId::NONE.0 - 1);
        Self {
            version,
            frame_seq: 0,
            index_epoch: 0,
            fold_version: 0,
            paths,
            objects,
            names,
            roots: Vec::new(),
            fs_identities: Vec::new(),
            next_path_id,
            next_object_id,
        }
    }

    /// Creates a snapshot from explicit parts.
    #[must_use]
    pub fn from_parts(parts: SnapshotParts) -> Self {
        Self {
            version: parts.version,
            frame_seq: parts.frame_seq,
            index_epoch: parts.index_epoch,
            fold_version: parts.fold_version,
            paths: parts.paths,
            objects: parts.objects,
            names: parts.names,
            roots: parts.roots,
            fs_identities: parts.fs_identities,
            next_path_id: parts.next_path_id,
            next_object_id: parts.next_object_id,
        }
    }

    /// Publishes the snapshot for sharing with query workers.
    #[must_use]
    pub fn publish(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// Snapshot version assigned by the writer.
    #[must_use]
    pub const fn version(&self) -> SnapshotVersion {
        self.version
    }

    /// Last journal frame sequence included in this snapshot.
    #[must_use]
    pub const fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// Index epoch identifier.
    #[must_use]
    pub const fn index_epoch(&self) -> u64 {
        self.index_epoch
    }

    /// Unicode folding policy version recorded by the writer.
    #[must_use]
    pub const fn fold_version(&self) -> u32 {
        self.fold_version
    }

    /// Next path ID the writer will allocate.
    #[must_use]
    pub const fn next_path_id(&self) -> u32 {
        self.next_path_id
    }

    /// Next object ID the writer will allocate.
    #[must_use]
    pub const fn next_object_id(&self) -> u32 {
        self.next_object_id
    }

    #[must_use]
    pub fn entry(&self, id: PathId) -> Option<&PathEntry> {
        self.paths.get(id)
    }

    /// Returns the live entry for `id`, or `None` when absent or removed.
    #[must_use]
    pub fn live_entry(&self, id: PathId) -> Option<&PathEntry> {
        self.entry(id)
            .filter(|e| e.flags.contains(leapsearch_types::PathFlags::LIVE))
    }

    #[must_use]
    pub fn object(&self, id: ObjectId) -> Option<&ObjectMeta> {
        self.objects.get(id)
    }

    #[must_use]
    pub fn name_bytes(&self, entry: &PathEntry) -> Option<&[u8]> {
        self.names.get(entry.name_ref())
    }

    #[must_use]
    pub fn paths(&self) -> &PathTable {
        &self.paths
    }

    #[must_use]
    pub fn objects(&self) -> &ObjectTable {
        &self.objects
    }

    #[must_use]
    pub fn names(&self) -> &NameArena {
        &self.names
    }

    /// Configured root records included in this snapshot.
    #[must_use]
    pub fn roots(&self) -> &[RootRecord] {
        &self.roots
    }

    /// Finds the root record whose root path entry is `root_path_id`.
    #[must_use]
    pub fn root_for_path_id(&self, root_path_id: PathId) -> Option<&RootRecord> {
        self.roots
            .iter()
            .find(|root| root.root_path_id == root_path_id)
    }

    /// Finds a root record by identifier.
    #[must_use]
    pub fn root(&self, root_id: RootId) -> Option<&RootRecord> {
        self.roots.iter().find(|root| root.root_id == root_id)
    }

    /// Filesystem identity table referenced by `ObjectMeta::fs_id`.
    #[must_use]
    pub fn fs_identities(&self) -> &[FilesystemIdentity] {
        &self.fs_identities
    }

    /// Counts live path entries.
    #[must_use]
    pub fn live_path_count(&self) -> usize {
        self.paths.live_count()
    }

    /// Reconstructs the full path bytes by walking parent links.
    ///
    /// For a root record whose path entry is referenced by a [`RootRecord`],
    /// the root path bytes come from the root record (they may exceed
    /// `NAME_MAX`). Otherwise the arena name of the top entry is used. Cycles
    /// and excessive depth are rejected so corrupt data cannot hang a query
    /// worker.
    pub fn reconstruct_path(&self, id: PathId, out: &mut Vec<u8>) -> Result<(), ReconstructError> {
        const MAX_DEPTH: usize = 4096;
        let mut chain: Vec<(PathId, &PathEntry)> = Vec::new();
        let mut current = Some(id);
        let mut depth = 0;
        while let Some(pid) = current {
            if depth > MAX_DEPTH {
                return Err(ReconstructError::TooDeep);
            }
            if chain.iter().any(|(seen, _)| *seen == pid) {
                return Err(ReconstructError::Cycle);
            }
            let entry = self.paths.get(pid).ok_or(ReconstructError::Missing(pid))?;
            chain.push((pid, entry));
            current = (entry.parent_id != PathId::NONE).then_some(entry.parent_id);
            depth += 1;
        }
        let (top_id, top_entry) = chain.last().ok_or(ReconstructError::Missing(id))?;
        out.clear();
        if let Some(root) = self.root_for_path_id(*top_id) {
            out.extend_from_slice(&root.path);
        } else {
            let name = self
                .names
                .get(top_entry.name_ref())
                .ok_or(ReconstructError::MissingName(*top_id))?;
            out.extend_from_slice(name);
        }
        for (pid, entry) in chain[..chain.len() - 1].iter().rev() {
            let name = self
                .names
                .get(entry.name_ref())
                .ok_or(ReconstructError::MissingName(*pid))?;
            if !name.is_empty() {
                if !out.is_empty() && !out.ends_with(b"/") {
                    out.push(b'/');
                }
                out.extend_from_slice(name);
            }
        }
        Ok(())
    }
}

/// Failure while reconstructing a path from parent links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconstructError {
    Missing(PathId),
    MissingName(PathId),
    Cycle,
    TooDeep,
}

impl std::fmt::Display for ReconstructError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(id) => write!(f, "missing path entry {id}"),
            Self::MissingName(id) => write!(f, "missing name for path entry {id}"),
            Self::Cycle => f.write_str("cycle in parent links"),
            Self::TooDeep => f.write_str("path depth exceeds guard"),
        }
    }
}

impl std::error::Error for ReconstructError {}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::{PathFlags, RootId};

    fn entry(
        parent: PathId,
        object: ObjectId,
        name_off: u32,
        name_len: u16,
        flags: PathFlags,
    ) -> PathEntry {
        PathEntry::new(parent, object, name_off, name_len, flags)
    }

    fn fixture() -> IndexSnapshot {
        let mut names = NameArena::new();
        let mut paths = PathTable::new();
        let objects = ObjectTable::new();

        let root = names.intern(b"/home/me").unwrap();
        let root_id = paths.push(entry(
            PathId::NONE,
            ObjectId(0),
            root.offset,
            root.len,
            PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
        ));

        let docs = names.intern(b"Documents").unwrap();
        let docs_id = paths.push(entry(
            root_id,
            ObjectId(1),
            docs.offset,
            docs.len,
            PathFlags::LIVE | PathFlags::KIND_DIR,
        ));

        let file = names.intern(b"report.pdf").unwrap();
        paths.push(entry(
            docs_id,
            ObjectId(2),
            file.offset,
            file.len,
            PathFlags::LIVE | PathFlags::KIND_FILE,
        ));

        IndexSnapshot::new(SnapshotVersion(7), paths, objects, names)
    }

    #[test]
    fn reconstructs_nested_path() {
        let snap = fixture();
        let mut out = Vec::new();
        snap.reconstruct_path(PathId(2), &mut out).unwrap();
        assert_eq!(out, b"/home/me/Documents/report.pdf");
    }

    #[test]
    fn root_record_supplies_long_root_path() {
        let mut names = NameArena::new();
        let mut paths = PathTable::new();
        let root_id = paths.push(entry(
            PathId::NONE,
            ObjectId(0),
            0,
            0,
            PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
        ));
        let child_name = names.intern(b"file.txt").unwrap();
        let child = paths.push(entry(
            root_id,
            ObjectId(1),
            child_name.offset,
            child_name.len,
            PathFlags::LIVE | PathFlags::KIND_FILE,
        ));
        let long_root = format!("/{}", "d".repeat(300)).into_bytes();
        let mut root = RootRecord::new(RootId(0), long_root.clone());
        root.root_path_id = root_id;
        let snap = IndexSnapshot::from_parts(SnapshotParts {
            version: SnapshotVersion(1),
            frame_seq: 0,
            index_epoch: 0,
            fold_version: 0,
            paths,
            objects: ObjectTable::new(),
            names,
            roots: vec![root],
            fs_identities: Vec::new(),
            next_path_id: 2,
            next_object_id: 1,
        });
        let mut out = Vec::new();
        snap.reconstruct_path(child, &mut out).unwrap();
        assert_eq!(out, format!("/{}/file.txt", "d".repeat(300)).into_bytes());
        snap.reconstruct_path(root_id, &mut out).unwrap();
        assert_eq!(out, long_root);
    }

    #[test]
    fn detects_cycle() {
        let mut names = NameArena::new();
        let n = names.intern(b"x").unwrap();
        let mut paths = PathTable::new();
        let a = paths.push(entry(
            PathId(1),
            ObjectId(0),
            n.offset,
            n.len,
            PathFlags::LIVE,
        ));
        paths.push(entry(a, ObjectId(0), n.offset, n.len, PathFlags::LIVE));
        let snap = IndexSnapshot::new(SnapshotVersion(1), paths, ObjectTable::new(), names);
        let mut out = Vec::new();
        assert_eq!(
            snap.reconstruct_path(a, &mut out),
            Err(ReconstructError::Cycle)
        );
    }

    #[test]
    fn detects_missing_parent() {
        let mut names = NameArena::new();
        let n = names.intern(b"x").unwrap();
        let mut paths = PathTable::new();
        paths.push(entry(
            PathId(42),
            ObjectId(0),
            n.offset,
            n.len,
            PathFlags::LIVE,
        ));
        let snap = IndexSnapshot::new(SnapshotVersion(1), paths, ObjectTable::new(), names);
        let mut out = Vec::new();
        assert_eq!(
            snap.reconstruct_path(PathId(0), &mut out),
            Err(ReconstructError::Missing(PathId(42)))
        );
    }

    #[test]
    fn root_prefix_has_no_double_slash() {
        let snap = fixture();
        let mut out = Vec::new();
        snap.reconstruct_path(PathId(0), &mut out).unwrap();
        assert_eq!(out, b"/home/me");
        let _ = RootId(0);
    }

    #[test]
    fn live_entry_filters_removed() {
        let mut names = NameArena::new();
        let n = names.intern(b"x").unwrap();
        let mut paths = PathTable::new();
        let id = paths.push(entry(
            PathId::NONE,
            ObjectId(0),
            n.offset,
            n.len,
            PathFlags::LIVE,
        ));
        let snap = IndexSnapshot::new(SnapshotVersion(1), paths, ObjectTable::new(), names);
        assert!(snap.live_entry(id).is_some());
        assert_eq!(snap.live_path_count(), 1);
        assert!(snap.live_entry(PathId(9)).is_none());
    }
}

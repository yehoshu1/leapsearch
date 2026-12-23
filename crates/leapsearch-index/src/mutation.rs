//! Mutation batches and the single-writer index.
//!
//! All index changes flow through [`IndexWriter::apply_batch`] as an atomic
//! [`MutationBatch`]: either every operation applies or the writer is restored
//! to its pre-batch state. Snapshots publish immutable chunk-shared views.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use leapsearch_types::{
    FileKind, FilesystemIdentity, ObjectId, ObjectMeta, PathEntry, PathFlags, PathId, RootId,
    RootRecord, ScannedRoot, SnapshotVersion, ValidField, dev_major_minor,
};

use crate::arena::{NameArena, NameError};
use crate::lookup::LookupMaps;
use crate::snapshot::{IndexSnapshot, SnapshotParts};
use crate::tables::{ObjectTable, PathTable};

/// Maximum accepted root path length.
pub const MAX_ROOT_PATH_LEN: usize = 64 * 1024;

/// One index mutation. IDs are explicit so journal replay is deterministic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationOp {
    /// Adds or replaces a root record.
    UpsertRoot { root: RootRecord },
    /// Removes a root record (its path subtree is removed separately).
    RemoveRoot { root_id: RootId },
    /// Appends object metadata; `object_id` must be the next object ID.
    PutObject {
        object_id: ObjectId,
        meta: ObjectMeta,
    },
    /// Appends a path entry; `path_id` must be the next path ID.
    AddPath {
        path_id: PathId,
        parent_id: PathId,
        object_id: ObjectId,
        name: Vec<u8>,
        flags: PathFlags,
    },
    /// Updates metadata of an existing object.
    UpdateObjectMeta {
        object_id: ObjectId,
        meta: ObjectMeta,
    },
    /// Changes an entry's parent directory and/or name.
    RenamePath {
        path_id: PathId,
        new_parent_id: PathId,
        new_name: Vec<u8>,
    },
    /// Removes a single leaf entry.
    RemovePath { path_id: PathId },
    /// Removes an entry and every indexed descendant.
    RemoveSubtree { path_id: PathId },
}

/// An ordered batch of operations applied atomically.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationBatch {
    pub ops: Vec<MutationOp>,
}

impl MutationBatch {
    #[must_use]
    pub const fn new() -> Self {
        Self { ops: Vec::new() }
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            ops: Vec::with_capacity(capacity),
        }
    }

    pub fn push(&mut self, op: MutationOp) {
        self.ops.push(op);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }
}

impl FromIterator<MutationOp> for MutationBatch {
    fn from_iter<T: IntoIterator<Item = MutationOp>>(iter: T) -> Self {
        Self {
            ops: iter.into_iter().collect(),
        }
    }
}

/// Index mutation failure. A failed batch leaves the writer unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexError {
    NonMonotonicPathId { expected: PathId, got: PathId },
    NonMonotonicObjectId { expected: ObjectId, got: ObjectId },
    MissingParent(PathId),
    ParentNotDirectory(PathId),
    MissingObject(ObjectId),
    MissingPath(PathId),
    MissingName(PathId),
    DuplicateName { parent: PathId, name: Vec<u8> },
    InvalidName { len: usize },
    InvalidNameByte,
    InvalidFlags,
    RootExists(RootId),
    MissingRoot(RootId),
    DuplicateRootPath { root_id: RootId, path_id: PathId },
    MissingRootPath(PathId),
    InvalidRootPath,
    RootPathAlreadyAssigned,
    RootRenameNotAllowed,
    RootRemoveNotAllowed,
    DirectoryNotEmpty(PathId),
    RenameCycle,
    InvalidScanParent { index: usize },
    InodeConflict { fs_id: u32, ino: u64 },
    VersionOverflow,
    IdSpaceExhausted,
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonMonotonicPathId { expected, got } => {
                write!(f, "expected next path id {expected}, got {got}")
            }
            Self::NonMonotonicObjectId { expected, got } => {
                write!(f, "expected next object id {expected}, got {got}")
            }
            Self::MissingParent(id) => write!(f, "missing parent directory {id}"),
            Self::ParentNotDirectory(id) => write!(f, "parent {id} is not a directory"),
            Self::MissingObject(id) => write!(f, "missing object {id}"),
            Self::MissingPath(id) => write!(f, "missing path entry {id}"),
            Self::MissingName(id) => write!(f, "missing name for path entry {id}"),
            Self::DuplicateName { parent, name } => {
                write!(
                    f,
                    "duplicate name {:?} under {parent}",
                    String::from_utf8_lossy(name)
                )
            }
            Self::InvalidName { len } => write!(f, "invalid file name of {len} bytes"),
            Self::InvalidNameByte => f.write_str("file name contains NUL or slash"),
            Self::InvalidFlags => f.write_str("path entry must be live"),
            Self::RootExists(id) => write!(f, "root {id} already exists"),
            Self::MissingRoot(id) => write!(f, "missing root {id}"),
            Self::DuplicateRootPath { root_id, path_id } => {
                write!(f, "root {root_id} reuses root path entry {path_id}")
            }
            Self::MissingRootPath(id) => write!(f, "missing root path entry {id}"),
            Self::InvalidRootPath => f.write_str("invalid root path"),
            Self::RootPathAlreadyAssigned => f.write_str("root path id is already assigned"),
            Self::RootRenameNotAllowed => f.write_str("root path entries cannot be renamed"),
            Self::RootRemoveNotAllowed => {
                f.write_str("root path entries must be removed with a subtree")
            }
            Self::DirectoryNotEmpty(id) => write!(f, "directory {id} still has children"),
            Self::RenameCycle => f.write_str("rename would create a directory cycle"),
            Self::InvalidScanParent { index } => {
                write!(f, "scan entry references invalid parent index {index}")
            }
            Self::InodeConflict { fs_id, ino } => {
                write!(
                    f,
                    "inode ({fs_id}, {ino}) is already mapped to another object"
                )
            }
            Self::VersionOverflow => f.write_str("snapshot version counter overflowed"),
            Self::IdSpaceExhausted => f.write_str("index ID space exhausted; rebuild required"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<NameError> for IndexError {
    fn from(err: NameError) -> Self {
        match err {
            NameError::Empty => Self::InvalidName { len: 0 },
            NameError::TooLong(len) => Self::InvalidName { len },
            NameError::OffsetOverflow => Self::IdSpaceExhausted,
        }
    }
}

/// Recorded map mutations used to roll a failed batch back.
#[derive(Default)]
struct Undo {
    path_keys: HashMap<(PathId, Vec<u8>), Option<PathId>>,
    children: HashMap<PathId, Option<Vec<PathId>>>,
    inodes: HashMap<(u32, u64), Option<ObjectId>>,
}

impl Undo {
    fn set_key(
        &mut self,
        map: &mut HashMap<(PathId, Vec<u8>), PathId>,
        key: (PathId, Vec<u8>),
        value: Option<PathId>,
    ) {
        self.path_keys
            .entry(key.clone())
            .or_insert_with(|| map.get(&key).copied());
        match value {
            Some(id) => {
                map.insert(key, id);
            }
            None => {
                map.remove(&key);
            }
        }
    }

    fn set_children(
        &mut self,
        map: &mut HashMap<PathId, Vec<PathId>>,
        parent: PathId,
        value: Vec<PathId>,
    ) {
        self.children
            .entry(parent)
            .or_insert_with(|| map.get(&parent).cloned());
        if value.is_empty() {
            map.remove(&parent);
        } else {
            map.insert(parent, value);
        }
    }

    /// Appends one child in place while recording the parent's original list
    /// only once (avoids quadratic cloning for large flat directories).
    fn push_child(
        &mut self,
        map: &mut HashMap<PathId, Vec<PathId>>,
        parent: PathId,
        child: PathId,
    ) {
        self.children
            .entry(parent)
            .or_insert_with(|| map.get(&parent).cloned());
        map.entry(parent).or_default().push(child);
    }

    fn set_inode(
        &mut self,
        map: &mut HashMap<(u32, u64), ObjectId>,
        key: (u32, u64),
        value: Option<ObjectId>,
    ) {
        self.inodes
            .entry(key)
            .or_insert_with(|| map.get(&key).copied());
        match value {
            Some(id) => {
                map.insert(key, id);
            }
            None => {
                map.remove(&key);
            }
        }
    }
}

struct RestorePoint {
    paths: PathTable,
    objects: ObjectTable,
    names: NameArena,
    roots: Vec<RootRecord>,
    fs_identities: Vec<FilesystemIdentity>,
    next_path_id: u32,
    next_object_id: u32,
}

/// Single-writer mutable index state.
#[derive(Debug, Clone)]
pub struct IndexWriter {
    version: SnapshotVersion,
    frame_seq: u64,
    index_epoch: u64,
    fold_version: u32,
    paths: PathTable,
    objects: ObjectTable,
    names: NameArena,
    roots: Vec<RootRecord>,
    fs_identities: Vec<FilesystemIdentity>,
    maps: LookupMaps,
    next_path_id: u32,
    next_object_id: u32,
}

impl Default for IndexWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexWriter {
    /// Creates an empty writer at version 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            version: SnapshotVersion(0),
            frame_seq: 0,
            index_epoch: 0,
            fold_version: 0,
            paths: PathTable::new(),
            objects: ObjectTable::new(),
            names: NameArena::new(),
            roots: Vec::new(),
            fs_identities: Vec::new(),
            maps: LookupMaps::new(),
            next_path_id: 0,
            next_object_id: 0,
        }
    }

    /// Rebuilds a writer from a snapshot (startup load or cache rebuild).
    #[must_use]
    pub fn from_snapshot(snapshot: &IndexSnapshot) -> Self {
        Self {
            version: snapshot.version(),
            frame_seq: snapshot.frame_seq(),
            index_epoch: snapshot.index_epoch(),
            fold_version: snapshot.fold_version(),
            paths: snapshot.paths().clone(),
            objects: snapshot.objects().clone(),
            names: snapshot.names().clone(),
            roots: snapshot.roots().to_vec(),
            fs_identities: snapshot.fs_identities().to_vec(),
            maps: LookupMaps::rebuild(snapshot.paths(), snapshot.objects(), snapshot.names()),
            next_path_id: snapshot.next_path_id(),
            next_object_id: snapshot.next_object_id(),
        }
    }

    /// Current snapshot version.
    #[must_use]
    pub const fn version(&self) -> SnapshotVersion {
        self.version
    }

    /// Last journal frame sequence recorded in the writer state.
    #[must_use]
    pub const fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// Records the journal frame sequence associated with the current state.
    pub fn set_frame_seq(&mut self, frame_seq: u64) {
        self.frame_seq = frame_seq;
    }

    /// Index epoch identifier.
    #[must_use]
    pub const fn index_epoch(&self) -> u64 {
        self.index_epoch
    }

    /// Sets the index epoch identifier (used by checkpoint/rebuild code).
    pub fn set_index_epoch(&mut self, epoch: u64) {
        self.index_epoch = epoch;
    }

    /// Folding policy version recorded in snapshots.
    #[must_use]
    pub const fn fold_version(&self) -> u32 {
        self.fold_version
    }

    /// Sets the folding policy version recorded in snapshots.
    pub fn set_fold_version(&mut self, fold_version: u32) {
        self.fold_version = fold_version;
    }

    /// Next path ID that will be allocated.
    #[must_use]
    pub const fn next_path_id(&self) -> u32 {
        self.next_path_id
    }

    /// Next object ID that will be allocated.
    #[must_use]
    pub const fn next_object_id(&self) -> u32 {
        self.next_object_id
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

    #[must_use]
    pub fn roots(&self) -> &[RootRecord] {
        &self.roots
    }

    #[must_use]
    pub fn fs_identities(&self) -> &[FilesystemIdentity] {
        &self.fs_identities
    }

    #[must_use]
    pub fn lookup(&self) -> &LookupMaps {
        &self.maps
    }

    /// Resolves a child entry by parent and raw name bytes.
    #[must_use]
    pub fn child(&self, parent: PathId, name: &[u8]) -> Option<PathId> {
        self.maps.child(parent, name)
    }

    /// Returns the indexed direct children of a directory.
    #[must_use]
    pub fn children_of(&self, parent: PathId) -> &[PathId] {
        self.maps.children_of(parent)
    }

    /// Applies one batch atomically and returns the new snapshot version.
    pub fn apply_batch(&mut self, batch: &MutationBatch) -> Result<SnapshotVersion, IndexError> {
        let before = RestorePoint {
            paths: self.paths.clone(),
            objects: self.objects.clone(),
            names: self.names.clone(),
            roots: self.roots.clone(),
            fs_identities: self.fs_identities.clone(),
            next_path_id: self.next_path_id,
            next_object_id: self.next_object_id,
        };
        let mut undo = Undo::default();
        for op in &batch.ops {
            if let Err(err) = self.apply_op(op, &mut undo) {
                self.restore(before, undo);
                return Err(err);
            }
        }
        let next = self
            .version
            .0
            .checked_add(1)
            .ok_or(IndexError::VersionOverflow)?;
        self.version = SnapshotVersion(next);
        Ok(self.version)
    }

    /// Publishes the current state as an immutable snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        Arc::new(IndexSnapshot::from_parts(SnapshotParts {
            version: self.version,
            frame_seq: self.frame_seq,
            index_epoch: self.index_epoch,
            fold_version: self.fold_version,
            paths: self.paths.clone(),
            objects: self.objects.clone(),
            names: self.names.clone(),
            roots: self.roots.clone(),
            fs_identities: self.fs_identities.clone(),
            next_path_id: self.next_path_id,
            next_object_id: self.next_object_id,
        }))
    }

    /// Plans a mutation batch that indexes a scanned root from scratch.
    ///
    /// The root record must have `root_path_id == PathId::NONE`; this method
    /// assigns IDs monotonically without mutating the writer so the batch can
    /// be journaled and applied atomically.
    pub fn plan_root_scan(
        &self,
        root: RootRecord,
        scanned: &ScannedRoot,
    ) -> Result<MutationBatch, IndexError> {
        self.plan_root_scan_inner(root, scanned, false)
    }

    /// Plans a batch that replaces an existing root's indexed subtree with a
    /// fresh scan.
    ///
    /// Removes the old root record and subtree, then appends the new root tree
    /// using fresh path IDs. Old objects remain available for inode
    /// deduplication. If no root with the same `root_id` exists this behaves
    /// like [`Self::plan_root_scan`].
    pub fn plan_root_replacement(
        &self,
        root: RootRecord,
        scanned: &ScannedRoot,
    ) -> Result<MutationBatch, IndexError> {
        self.plan_root_scan_inner(root, scanned, true)
    }

    fn plan_root_scan_inner(
        &self,
        root: RootRecord,
        scanned: &ScannedRoot,
        replace: bool,
    ) -> Result<MutationBatch, IndexError> {
        if root.root_id == RootId::NONE {
            return Err(IndexError::InvalidRootPath);
        }
        if root.root_path_id != PathId::NONE {
            return Err(IndexError::RootPathAlreadyAssigned);
        }
        validate_root_path(&root.path)?;
        if root.path != scanned.path {
            return Err(IndexError::InvalidRootPath);
        }
        let existing_root = self
            .roots
            .iter()
            .find(|r| r.root_id == root.root_id)
            .cloned();
        if existing_root.is_some() && !replace {
            return Err(IndexError::RootExists(root.root_id));
        }
        let needed = scanned.entries.len() as u64 + 1;
        if u64::from(self.next_path_id) + needed >= u64::from(PathId::NONE.0 - 1)
            || u64::from(self.next_object_id) + needed >= u64::from(ObjectId::NONE.0 - 1)
        {
            return Err(IndexError::IdSpaceExhausted);
        }

        let mut next_path = self.next_path_id;
        let mut next_object = self.next_object_id;
        let mut ops = Vec::with_capacity(scanned.entries.len() * 2 + 5);
        if let Some(old_root) = existing_root {
            if self
                .paths
                .get(old_root.root_path_id)
                .is_some_and(|e| e.flags.contains(PathFlags::LIVE))
            {
                ops.push(MutationOp::RemoveSubtree {
                    path_id: old_root.root_path_id,
                });
            }
            ops.push(MutationOp::RemoveRoot {
                root_id: old_root.root_id,
            });
        }
        let mut local_inodes: HashMap<(u64, u64), ObjectId> = HashMap::new();

        let root_object = plan_object(
            self,
            &scanned.root_meta,
            &mut local_inodes,
            &mut next_object,
            &mut ops,
        )?;
        let root_path_id = PathId(next_path);
        next_path += 1;
        ops.push(MutationOp::AddPath {
            path_id: root_path_id,
            parent_id: PathId::NONE,
            object_id: root_object,
            name: Vec::new(),
            flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | kind_flag(scanned.root_meta.kind),
        });
        let mut root_record = root;
        root_record.root_path_id = root_path_id;
        ops.push(MutationOp::UpsertRoot { root: root_record });

        let mut index_to_path: Vec<PathId> = Vec::with_capacity(scanned.entries.len());
        for (idx, entry) in scanned.entries.iter().enumerate() {
            let parent_id = match entry.parent {
                None => root_path_id,
                Some(parent_idx) => {
                    if parent_idx >= idx {
                        return Err(IndexError::InvalidScanParent { index: parent_idx });
                    }
                    index_to_path[parent_idx]
                }
            };
            let object_id = plan_object(
                self,
                &entry.meta,
                &mut local_inodes,
                &mut next_object,
                &mut ops,
            )?;
            let mut flags = PathFlags::LIVE | kind_flag(entry.meta.kind);
            if std::str::from_utf8(&entry.name).is_err() {
                flags = flags | PathFlags::NAME_INVALID_UTF8;
            }
            if entry.incomplete {
                flags = flags | PathFlags::META_INCOMPLETE;
            }
            let path_id = PathId(next_path);
            next_path += 1;
            index_to_path.push(path_id);
            ops.push(MutationOp::AddPath {
                path_id,
                parent_id,
                object_id,
                name: entry.name.clone(),
                flags,
            });
        }
        Ok(MutationBatch { ops })
    }

    fn restore(&mut self, before: RestorePoint, undo: Undo) {
        self.paths = before.paths;
        self.objects = before.objects;
        self.names = before.names;
        self.roots = before.roots;
        self.fs_identities = before.fs_identities;
        self.next_path_id = before.next_path_id;
        self.next_object_id = before.next_object_id;
        for (key, old) in undo.path_keys {
            match old {
                Some(id) => {
                    self.maps.path_by_key.insert(key, id);
                }
                None => {
                    self.maps.path_by_key.remove(&key);
                }
            }
        }
        for (parent, old) in undo.children {
            match old {
                Some(children) => {
                    self.maps.children.insert(parent, children);
                }
                None => {
                    self.maps.children.remove(&parent);
                }
            }
        }
        for (key, old) in undo.inodes {
            match old {
                Some(id) => {
                    self.maps.object_by_inode.insert(key, id);
                }
                None => {
                    self.maps.object_by_inode.remove(&key);
                }
            }
        }
    }

    fn apply_op(&mut self, op: &MutationOp, undo: &mut Undo) -> Result<(), IndexError> {
        match op {
            MutationOp::UpsertRoot { root } => self.op_upsert_root(root),
            MutationOp::RemoveRoot { root_id } => self.op_remove_root(*root_id),
            MutationOp::PutObject { object_id, meta } => {
                self.op_put_object(*object_id, *meta, undo)
            }
            MutationOp::AddPath {
                path_id,
                parent_id,
                object_id,
                name,
                flags,
            } => self.op_add_path(*path_id, *parent_id, *object_id, name, *flags, undo),
            MutationOp::UpdateObjectMeta { object_id, meta } => {
                self.op_update_object_meta(*object_id, *meta, undo)
            }
            MutationOp::RenamePath {
                path_id,
                new_parent_id,
                new_name,
            } => self.op_rename_path(*path_id, *new_parent_id, new_name, undo),
            MutationOp::RemovePath { path_id } => self.op_remove_path(*path_id, undo),
            MutationOp::RemoveSubtree { path_id } => self.op_remove_subtree(*path_id, undo),
        }
    }

    fn op_upsert_root(&mut self, root: &RootRecord) -> Result<(), IndexError> {
        if root.root_id == RootId::NONE {
            return Err(IndexError::InvalidRootPath);
        }
        validate_root_path(&root.path)?;
        if root.root_path_id == PathId::NONE {
            return Err(IndexError::MissingRootPath(root.root_path_id));
        }
        let entry = self
            .paths
            .get(root.root_path_id)
            .filter(|e| {
                e.flags.contains(PathFlags::LIVE)
                    && e.flags.contains(PathFlags::ROOT_RECORD)
                    && e.parent_id == PathId::NONE
            })
            .ok_or(IndexError::MissingRootPath(root.root_path_id))?;
        let _ = entry;
        if self
            .roots
            .iter()
            .any(|other| other.root_id != root.root_id && other.root_path_id == root.root_path_id)
        {
            return Err(IndexError::DuplicateRootPath {
                root_id: root.root_id,
                path_id: root.root_path_id,
            });
        }
        if let Some(pos) = self
            .roots
            .iter()
            .position(|existing| existing.root_id == root.root_id)
        {
            self.roots[pos] = root.clone();
        } else {
            self.roots.push(root.clone());
        }
        Ok(())
    }

    fn op_remove_root(&mut self, root_id: RootId) -> Result<(), IndexError> {
        let pos = self
            .roots
            .iter()
            .position(|root| root.root_id == root_id)
            .ok_or(IndexError::MissingRoot(root_id))?;
        self.roots.remove(pos);
        Ok(())
    }

    fn intern_fs_id(&mut self, dev: u64) -> u32 {
        if let Some(pos) = self.fs_identities.iter().position(|fs| fs.dev() == dev) {
            return u32::try_from(pos).expect("filesystem table below u32");
        }
        let (dev_major, dev_minor) = dev_major_minor(dev);
        let idx = u32::try_from(self.fs_identities.len()).expect("filesystem table below u32");
        self.fs_identities.push(FilesystemIdentity {
            dev_major,
            dev_minor,
            fs_type: Vec::new(),
        });
        idx
    }

    fn op_put_object(
        &mut self,
        object_id: ObjectId,
        meta: ObjectMeta,
        undo: &mut Undo,
    ) -> Result<(), IndexError> {
        let expected = ObjectId(self.next_object_id);
        if object_id != expected || self.next_object_id as usize != self.objects.len() {
            return Err(IndexError::NonMonotonicObjectId {
                expected,
                got: object_id,
            });
        }
        if object_id == ObjectId::NONE || self.next_object_id >= ObjectId::NONE.0 - 1 {
            return Err(IndexError::IdSpaceExhausted);
        }
        let mut meta = meta;
        let fs_id = self.intern_fs_id(meta.dev);
        meta.fs_id = fs_id;
        meta.validity = meta.validity | ValidField::FS_ID;
        if let Some(existing) = self.maps.object_by_inode(fs_id, meta.ino)
            && existing != object_id
        {
            return Err(IndexError::InodeConflict {
                fs_id,
                ino: meta.ino,
            });
        }
        let pushed = self.objects.push(meta);
        debug_assert_eq!(pushed, object_id);
        undo.set_inode(
            &mut self.maps.object_by_inode,
            (fs_id, meta.ino),
            Some(object_id),
        );
        self.next_object_id += 1;
        Ok(())
    }

    fn op_update_object_meta(
        &mut self,
        object_id: ObjectId,
        meta: ObjectMeta,
        undo: &mut Undo,
    ) -> Result<(), IndexError> {
        let old = *self
            .objects
            .get(object_id)
            .ok_or(IndexError::MissingObject(object_id))?;
        let mut meta = meta;
        let fs_id = self.intern_fs_id(meta.dev);
        meta.fs_id = fs_id;
        meta.validity = meta.validity | ValidField::FS_ID;
        let old_key = (old.fs_id, old.ino);
        let new_key = (meta.fs_id, meta.ino);
        if old_key != new_key && self.maps.object_by_inode(old_key.0, old_key.1) == Some(object_id)
        {
            undo.set_inode(&mut self.maps.object_by_inode, old_key, None);
        }
        if let Some(existing) = self.maps.object_by_inode(new_key.0, new_key.1)
            && existing != object_id
        {
            return Err(IndexError::InodeConflict {
                fs_id: new_key.0,
                ino: new_key.1,
            });
        }
        undo.set_inode(&mut self.maps.object_by_inode, new_key, Some(object_id));
        *self
            .objects
            .get_mut(object_id)
            .ok_or(IndexError::MissingObject(object_id))? = meta;
        Ok(())
    }

    fn op_add_path(
        &mut self,
        path_id: PathId,
        parent_id: PathId,
        object_id: ObjectId,
        name: &[u8],
        flags: PathFlags,
        undo: &mut Undo,
    ) -> Result<(), IndexError> {
        let expected = PathId(self.next_path_id);
        if path_id != expected || self.next_path_id as usize != self.paths.len() {
            return Err(IndexError::NonMonotonicPathId {
                expected,
                got: path_id,
            });
        }
        if path_id == PathId::NONE || self.next_path_id >= PathId::NONE.0 - 1 {
            return Err(IndexError::IdSpaceExhausted);
        }
        if !flags.contains(PathFlags::LIVE) {
            return Err(IndexError::InvalidFlags);
        }
        if object_id == ObjectId::NONE || self.objects.get(object_id).is_none() {
            return Err(IndexError::MissingObject(object_id));
        }
        let is_root = flags.contains(PathFlags::ROOT_RECORD);
        if is_root {
            if parent_id != PathId::NONE {
                return Err(IndexError::InvalidRootPath);
            }
            if !name.is_empty() {
                validate_name(name)?;
            }
        } else {
            validate_name(name)?;
            let parent = self
                .paths
                .get(parent_id)
                .filter(|e| e.flags.contains(PathFlags::LIVE))
                .ok_or(IndexError::MissingParent(parent_id))?;
            let parent_object = self.objects.get(parent.object_id);
            if !matches!(parent_object.map(|m| m.kind), Some(FileKind::Dir)) {
                return Err(IndexError::ParentNotDirectory(parent_id));
            }
            if self.maps.child(parent_id, name).is_some() {
                return Err(IndexError::DuplicateName {
                    parent: parent_id,
                    name: name.to_vec(),
                });
            }
        }
        let name_ref = if name.is_empty() {
            leapsearch_types::NameRef { offset: 0, len: 0 }
        } else {
            self.names.intern(name)?
        };
        let entry = PathEntry::new(parent_id, object_id, name_ref.offset, name_ref.len, flags);
        let pushed = self.paths.push(entry);
        debug_assert_eq!(pushed, path_id);
        if !is_root {
            undo.set_key(
                &mut self.maps.path_by_key,
                (parent_id, name.to_vec()),
                Some(path_id),
            );
            undo.push_child(&mut self.maps.children, parent_id, path_id);
        }
        self.next_path_id = path_id.0 + 1;
        Ok(())
    }

    fn op_rename_path(
        &mut self,
        path_id: PathId,
        new_parent_id: PathId,
        new_name: &[u8],
        undo: &mut Undo,
    ) -> Result<(), IndexError> {
        let entry = *self
            .paths
            .get(path_id)
            .filter(|e| e.flags.contains(PathFlags::LIVE))
            .ok_or(IndexError::MissingPath(path_id))?;
        if entry.flags.contains(PathFlags::ROOT_RECORD) || entry.parent_id == PathId::NONE {
            return Err(IndexError::RootRenameNotAllowed);
        }
        validate_name(new_name)?;
        let new_parent = self
            .paths
            .get(new_parent_id)
            .filter(|e| e.flags.contains(PathFlags::LIVE))
            .ok_or(IndexError::MissingParent(new_parent_id))?;
        let parent_object = self.objects.get(new_parent.object_id);
        if !matches!(parent_object.map(|m| m.kind), Some(FileKind::Dir)) {
            return Err(IndexError::ParentNotDirectory(new_parent_id));
        }
        // Walk the prospective ancestor chain to reject cycles.
        let mut cursor = new_parent_id;
        let mut hops = 0usize;
        loop {
            if cursor == path_id {
                return Err(IndexError::RenameCycle);
            }
            let Some(node) = self.paths.get(cursor) else {
                break;
            };
            if node.parent_id == PathId::NONE {
                break;
            }
            cursor = node.parent_id;
            hops += 1;
            if hops > 4096 {
                return Err(IndexError::RenameCycle);
            }
        }
        if let Some(existing) = self.maps.child(new_parent_id, new_name)
            && existing != path_id
        {
            return Err(IndexError::DuplicateName {
                parent: new_parent_id,
                name: new_name.to_vec(),
            });
        }
        let old_name = self
            .names
            .get(entry.name_ref())
            .ok_or(IndexError::MissingName(path_id))?
            .to_vec();
        let name_ref = self.names.intern(new_name)?;

        undo.set_key(
            &mut self.maps.path_by_key,
            (entry.parent_id, old_name),
            None,
        );
        let old_parent = entry.parent_id;
        let mut old_children = self.maps.children_of(old_parent).to_vec();
        old_children.retain(|id| *id != path_id);
        undo.set_children(&mut self.maps.children, old_parent, old_children);

        undo.set_key(
            &mut self.maps.path_by_key,
            (new_parent_id, new_name.to_vec()),
            Some(path_id),
        );
        let mut new_children = self.maps.children_of(new_parent_id).to_vec();
        new_children.push(path_id);
        undo.set_children(&mut self.maps.children, new_parent_id, new_children);

        let stored = self
            .paths
            .get_mut(path_id)
            .ok_or(IndexError::MissingPath(path_id))?;
        stored.parent_id = new_parent_id;
        stored.name_offset = name_ref.offset;
        stored.name_len = name_ref.len;
        Ok(())
    }

    fn remove_child_link(&mut self, undo: &mut Undo, parent: PathId, child: PathId) {
        let mut children = self.maps.children_of(parent).to_vec();
        children.retain(|id| *id != child);
        undo.set_children(&mut self.maps.children, parent, children);
    }

    fn op_remove_path(&mut self, path_id: PathId, undo: &mut Undo) -> Result<(), IndexError> {
        let entry = *self
            .paths
            .get(path_id)
            .filter(|e| e.flags.contains(PathFlags::LIVE))
            .ok_or(IndexError::MissingPath(path_id))?;
        if entry.flags.contains(PathFlags::ROOT_RECORD) || entry.parent_id == PathId::NONE {
            return Err(IndexError::RootRemoveNotAllowed);
        }
        if self
            .maps
            .children_of(path_id)
            .iter()
            .any(|child| self.is_live(*child))
        {
            return Err(IndexError::DirectoryNotEmpty(path_id));
        }
        let old_name = self
            .names
            .get(entry.name_ref())
            .ok_or(IndexError::MissingName(path_id))?
            .to_vec();
        undo.set_key(
            &mut self.maps.path_by_key,
            (entry.parent_id, old_name),
            None,
        );
        self.remove_child_link(undo, entry.parent_id, path_id);
        undo.set_children(&mut self.maps.children, path_id, Vec::new());
        self.paths.remove(path_id);
        Ok(())
    }

    fn op_remove_subtree(&mut self, path_id: PathId, undo: &mut Undo) -> Result<(), IndexError> {
        if !self.is_live(path_id) {
            return Err(IndexError::MissingPath(path_id));
        }
        let mut victims = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![path_id];
        while let Some(pid) = stack.pop() {
            if !seen.insert(pid) {
                continue;
            }
            let Some(entry) = self
                .paths
                .get(pid)
                .filter(|e| e.flags.contains(PathFlags::LIVE))
            else {
                continue;
            };
            let is_root =
                entry.flags.contains(PathFlags::ROOT_RECORD) || entry.parent_id == PathId::NONE;
            let name = if is_root {
                Vec::new()
            } else {
                self.names
                    .get(entry.name_ref())
                    .ok_or(IndexError::MissingName(pid))?
                    .to_vec()
            };
            victims.push((pid, entry.parent_id, name, is_root));
            for child in self.maps.children_of(pid) {
                if self.is_live(*child) {
                    stack.push(*child);
                }
            }
        }
        for (pid, parent, name, is_root) in victims {
            if !is_root {
                undo.set_key(&mut self.maps.path_by_key, (parent, name), None);
                self.remove_child_link(undo, parent, pid);
            }
            undo.set_children(&mut self.maps.children, pid, Vec::new());
            self.paths.remove(pid);
        }
        Ok(())
    }

    fn is_live(&self, id: PathId) -> bool {
        self.paths
            .get(id)
            .is_some_and(|e| e.flags.contains(PathFlags::LIVE))
    }
}

fn plan_object(
    writer: &IndexWriter,
    meta: &ObjectMeta,
    local_inodes: &mut HashMap<(u64, u64), ObjectId>,
    next_object: &mut u32,
    ops: &mut Vec<MutationOp>,
) -> Result<ObjectId, IndexError> {
    let key = (meta.dev, meta.ino);
    if let Some(id) = local_inodes.get(&key) {
        return Ok(*id);
    }
    if let Some(id) = writer
        .maps
        .object_for_dev_ino(&writer.fs_identities, meta.dev, meta.ino)
    {
        local_inodes.insert(key, id);
        if writer
            .objects
            .get(id)
            .is_some_and(|stored| !meta_equivalent(stored, meta))
        {
            ops.push(MutationOp::UpdateObjectMeta {
                object_id: id,
                meta: *meta,
            });
        }
        return Ok(id);
    }
    let id = ObjectId(*next_object);
    if *next_object >= ObjectId::NONE.0 - 1 {
        return Err(IndexError::IdSpaceExhausted);
    }
    *next_object += 1;
    ops.push(MutationOp::PutObject {
        object_id: id,
        meta: *meta,
    });
    local_inodes.insert(key, id);
    Ok(id)
}

/// Compares incoming metadata with stored metadata, ignoring the interned
/// filesystem ID that `PutObject`/`UpdateObjectMeta` fills in on apply.
fn meta_equivalent(stored: &ObjectMeta, incoming: &ObjectMeta) -> bool {
    let mut normalized = *incoming;
    normalized.fs_id = stored.fs_id;
    normalized.validity =
        ValidField::from_bits(normalized.validity.bits() | ValidField::FS_ID.bits());
    normalized == *stored
}

fn kind_flag(kind: FileKind) -> PathFlags {
    match kind {
        FileKind::File => PathFlags::KIND_FILE,
        FileKind::Dir => PathFlags::KIND_DIR,
        FileKind::Symlink => PathFlags::KIND_SYMLINK,
        FileKind::Other => PathFlags::KIND_OTHER,
    }
}

fn validate_name(name: &[u8]) -> Result<(), IndexError> {
    if name.is_empty() || name.len() > NameArena::MAX_NAME_LEN {
        return Err(IndexError::InvalidName { len: name.len() });
    }
    if name.contains(&0) || name.contains(&b'/') {
        return Err(IndexError::InvalidNameByte);
    }
    Ok(())
}

fn validate_root_path(path: &[u8]) -> Result<(), IndexError> {
    if path.is_empty() || path.len() > MAX_ROOT_PATH_LEN || path[0] != b'/' || path.contains(&0) {
        return Err(IndexError::InvalidRootPath);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::{ScanStats, ScannedEntry, ValidField};

    fn meta(kind: FileKind, ino: u64) -> ObjectMeta {
        ObjectMeta {
            dev: leapsearch_types::dev_from_major_minor(8, 1),
            ino,
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            nlink: 1,
            kind,
            _pad: [0; 3],
            size: 10,
            mtime: leapsearch_types::Timestamp { sec: 100, nsec: 0 },
            ctime: leapsearch_types::Timestamp { sec: 100, nsec: 0 },
            btime: leapsearch_types::Timestamp::default(),
            atime: leapsearch_types::Timestamp::default(),
            mount_id: 42,
            validity: ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::UID
                | ValidField::GID
                | ValidField::NLINK
                | ValidField::MOUNT_ID
                | ValidField::KIND
                | ValidField::MODE,
            fs_id: 0,
        }
    }

    fn scanned_fixture() -> ScannedRoot {
        ScannedRoot {
            path: b"/home/me".to_vec(),
            root_meta: meta(FileKind::Dir, 1),
            entries: vec![
                ScannedEntry {
                    name: b"Documents".to_vec(),
                    parent: None,
                    meta: meta(FileKind::Dir, 2),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"report.pdf".to_vec(),
                    parent: Some(0),
                    meta: meta(FileKind::File, 3),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"bad\xffname".to_vec(),
                    parent: None,
                    meta: meta(FileKind::File, 4),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"hardlink".to_vec(),
                    parent: None,
                    meta: meta(FileKind::File, 3),
                    incomplete: false,
                },
            ],
            stats: ScanStats::default(),
            cancelled: false,
        }
    }

    fn build_writer() -> IndexWriter {
        let mut writer = IndexWriter::new();
        let root = RootRecord::new(RootId(0), b"/home/me".to_vec());
        let batch = writer.plan_root_scan(root, &scanned_fixture()).unwrap();
        let version = writer.apply_batch(&batch).unwrap();
        assert_eq!(version, SnapshotVersion(1));
        writer
    }

    #[test]
    fn plans_and_applies_scan_with_hard_links_and_invalid_utf8() {
        let writer = build_writer();
        let snap = writer.snapshot();
        assert_eq!(snap.live_path_count(), 5);
        assert_eq!(snap.version(), SnapshotVersion(1));
        assert_eq!(snap.next_path_id(), 5);
        // root + 4 unique inodes (inode 3 shared by report.pdf and hardlink).
        assert_eq!(snap.next_object_id(), 4);
        assert_eq!(snap.objects().len(), 4);
        assert_eq!(snap.roots().len(), 1);
        assert_eq!(snap.fs_identities().len(), 1);

        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let report = writer.child(docs, b"report.pdf").unwrap();
        let hardlink = writer.child(PathId(0), b"hardlink").unwrap();
        let bad = writer.child(PathId(0), b"bad\xffname").unwrap();
        let report_entry = snap.entry(report).unwrap();
        let hard_entry = snap.entry(hardlink).unwrap();
        assert_eq!(report_entry.object_id, hard_entry.object_id);
        assert!(
            snap.entry(bad)
                .unwrap()
                .flags
                .contains(PathFlags::NAME_INVALID_UTF8)
        );
        let mut out = Vec::new();
        snap.reconstruct_path(report, &mut out).unwrap();
        assert_eq!(out, b"/home/me/Documents/report.pdf");
        snap.reconstruct_path(hardlink, &mut out).unwrap();
        assert_eq!(out, b"/home/me/hardlink");
        assert_eq!(
            snap.name_bytes(snap.entry(bad).unwrap()).unwrap(),
            b"bad\xffname"
        );
    }

    #[test]
    fn scan_snapshot_is_stable_while_writer_mutates() {
        let mut writer = build_writer();
        let snap = writer.snapshot();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let report = writer.child(docs, b"report.pdf").unwrap();
        let batch = MutationBatch {
            ops: vec![MutationOp::RenamePath {
                path_id: report,
                new_parent_id: PathId(0),
                new_name: b"renamed.pdf".to_vec(),
            }],
        };
        writer.apply_batch(&batch).unwrap();
        let new_snap = writer.snapshot();
        let mut old_out = Vec::new();
        let mut new_out = Vec::new();
        snap.reconstruct_path(report, &mut old_out).unwrap();
        new_snap.reconstruct_path(report, &mut new_out).unwrap();
        assert_eq!(old_out, b"/home/me/Documents/report.pdf");
        assert_eq!(new_out, b"/home/me/renamed.pdf");
        assert!(writer.child(docs, b"report.pdf").is_none());
        assert_eq!(writer.child(PathId(0), b"renamed.pdf"), Some(report));
    }

    #[test]
    fn rename_into_own_subtree_is_rejected_and_writer_unchanged() {
        let mut writer = build_writer();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let report = writer.child(docs, b"report.pdf").unwrap();
        let before = writer.snapshot();
        let batch = MutationBatch {
            ops: vec![MutationOp::RenamePath {
                path_id: docs,
                new_parent_id: docs,
                new_name: b"moved".to_vec(),
            }],
        };
        assert_eq!(writer.apply_batch(&batch), Err(IndexError::RenameCycle));
        assert_eq!(writer.version(), before.version());
        let after = writer.snapshot();
        assert_eq!(after.paths().len(), before.paths().len());
        assert_eq!(writer.child(PathId(0), b"Documents"), Some(docs));
        assert_eq!(writer.child(docs, b"report.pdf"), Some(report));
        assert_eq!(writer.objects().len(), before.objects().len());
    }

    #[test]
    fn failed_batch_is_atomic() {
        let mut writer = build_writer();
        let before_version = writer.version();
        let before_paths = writer.paths().len();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let bad = writer.child(PathId(0), b"bad\xffname").unwrap();
        let batch = MutationBatch {
            ops: vec![
                // Valid operation first...
                MutationOp::RemovePath { path_id: bad },
                // ...then an invalid duplicate rename.
                MutationOp::RenamePath {
                    path_id: writer.child(PathId(0), b"hardlink").unwrap(),
                    new_parent_id: docs,
                    new_name: b"report.pdf".to_vec(),
                },
            ],
        };
        assert_eq!(
            writer.apply_batch(&batch),
            Err(IndexError::DuplicateName {
                parent: docs,
                name: b"report.pdf".to_vec()
            })
        );
        assert_eq!(writer.version(), before_version);
        assert_eq!(writer.paths().len(), before_paths);
        assert!(writer.child(docs, b"report.pdf").is_some());
        assert!(writer.child(PathId(0), b"hardlink").is_some());
        assert_eq!(writer.child(PathId(0), b"bad\xffname"), Some(bad));
        assert_eq!(writer.lookup().path_by_key.len(), 4);
    }

    #[test]
    fn remove_subtree_removes_descendants_and_lookup() {
        let mut writer = build_writer();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let batch = MutationBatch {
            ops: vec![MutationOp::RemoveSubtree { path_id: docs }],
        };
        writer.apply_batch(&batch).unwrap();
        let snap = writer.snapshot();
        assert!(snap.entry(docs).unwrap().flags.bits() == 0);
        assert!(writer.child(PathId(0), b"Documents").is_none());
        assert!(writer.children_of(docs).is_empty());
        assert_eq!(snap.live_path_count(), 3);
        // Hard link survives as its own path entry.
        assert!(writer.child(PathId(0), b"hardlink").is_some());
    }

    #[test]
    fn removing_one_hard_link_keeps_shared_object() {
        let mut writer = build_writer();
        let hardlink = writer.child(PathId(0), b"hardlink").unwrap();
        writer
            .apply_batch(&MutationBatch {
                ops: vec![MutationOp::RemovePath { path_id: hardlink }],
            })
            .unwrap();
        let snap = writer.snapshot();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let report = writer.child(docs, b"report.pdf").unwrap();
        let object = snap.entry(report).unwrap().object_id;
        assert_eq!(snap.object(object).unwrap().ino, 3);
    }

    #[test]
    fn root_records_and_paths_roundtrip_through_from_snapshot() {
        let writer = build_writer();
        let snap = writer.snapshot();
        let rebuilt = IndexWriter::from_snapshot(&snap);
        assert_eq!(rebuilt.next_path_id(), writer.next_path_id());
        assert_eq!(rebuilt.next_object_id(), writer.next_object_id());
        assert_eq!(
            rebuilt.lookup().path_by_key.len(),
            writer.lookup().path_by_key.len()
        );
        let docs = rebuilt.child(PathId(0), b"Documents").unwrap();
        assert_eq!(rebuilt.child(docs, b"report.pdf").unwrap(), PathId(2));
        assert_eq!(rebuilt.roots(), writer.roots());
    }

    #[test]
    fn update_object_meta_updates_inode_mapping() {
        let mut writer = build_writer();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        let report = writer.child(docs, b"report.pdf").unwrap();
        let obj = writer.paths().get(report).unwrap().object_id;
        let mut new_meta = *writer.objects().get(obj).unwrap();
        new_meta.size = 999;
        writer
            .apply_batch(&MutationBatch {
                ops: vec![MutationOp::UpdateObjectMeta {
                    object_id: obj,
                    meta: new_meta,
                }],
            })
            .unwrap();
        assert_eq!(writer.objects().get(obj).unwrap().size, 999);
        assert_eq!(writer.snapshot().object(obj).unwrap().size, 999);
    }

    #[test]
    fn root_replacement_removes_stale_children_and_reuses_inodes() {
        let mut writer = build_writer();
        let docs = writer.child(PathId(0), b"Documents").unwrap();
        assert!(writer.child(docs, b"report.pdf").is_some());
        let old_hardlink_object = writer.snapshot().entry(PathId(4)).unwrap().object_id;
        let mut scanned = scanned_fixture();
        scanned
            .entries
            .retain(|e| e.parent.is_none() && e.name != b"Documents");
        scanned.entries.push(ScannedEntry {
            name: b"new.txt".to_vec(),
            parent: None,
            meta: meta(FileKind::File, 77),
            incomplete: false,
        });
        let root = RootRecord::new(RootId(0), b"/home/me".to_vec());
        let batch = writer.plan_root_replacement(root, &scanned).unwrap();
        writer.apply_batch(&batch).unwrap();
        let snap = writer.snapshot();
        let new_root_path = snap.roots()[0].root_path_id;
        assert_ne!(new_root_path, PathId(0));
        assert!(snap.entry(PathId(0)).unwrap().flags.bits() == 0);
        assert!(writer.child(PathId(0), b"Documents").is_none());
        assert!(writer.child(new_root_path, b"Documents").is_none());
        let file = writer.child(new_root_path, b"new.txt").unwrap();
        assert!(snap.live_entry(file).is_some());
        let hard = writer.child(new_root_path, b"hardlink").unwrap();
        assert_eq!(snap.entry(hard).unwrap().object_id, old_hardlink_object);
        assert_eq!(snap.live_path_count(), 4);
        assert_eq!(snap.objects().len(), 5);
    }
}

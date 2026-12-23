//! Chunked, copy-on-write dense tables for path entries and object metadata.
//!
//! Tables are split into fixed-size chunks stored behind `Arc`. A snapshot
//! clones only the chunk pointer list (cheap); the writer mutates the chunks
//! it touches through `Arc::make_mut`, so unchanged chunks stay shared with
//! earlier snapshots.

use std::sync::Arc;

use leapsearch_types::{ObjectId, ObjectMeta, PathEntry, PathFlags, PathId};

/// Number of records per chunk for the path table.
pub const PATH_CHUNK_ENTRIES: usize = 65_536;
/// Number of records per chunk for the object table.
pub const OBJECT_CHUNK_ENTRIES: usize = 65_536;

/// A dense vector split into immutable shared chunks.
#[derive(Debug, Clone)]
pub struct ChunkedVec<T> {
    chunks: Vec<Arc<Vec<T>>>,
    len: usize,
}

impl<T: Clone> Default for ChunkedVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> ChunkedVec<T> {
    /// Creates an empty chunked vector.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    /// Number of stored elements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no elements are stored.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of chunks currently allocated.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Returns a shared reference to the element at `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&T> {
        if index >= self.len {
            return None;
        }
        let chunk = index / chunk_len();
        let offset = index % chunk_len();
        self.chunks.get(chunk)?.get(offset)
    }

    /// Returns a mutable reference, cloning only the chunk that contains
    /// `index` if it is shared with a snapshot.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index >= self.len {
            return None;
        }
        let chunk = index / chunk_len();
        let offset = index % chunk_len();
        let slot = self.chunks.get_mut(chunk)?;
        Arc::make_mut(slot).get_mut(offset)
    }

    /// Appends an element, cloning only the last chunk if it is shared.
    pub fn push(&mut self, value: T) {
        let chunk_len = chunk_len();
        if self.len.is_multiple_of(chunk_len) {
            self.chunks.push(Arc::new(vec![value]));
        } else {
            let last = self
                .chunks
                .last_mut()
                .expect("non-empty length implies at least one chunk");
            Arc::make_mut(last).push(value);
        }
        self.len += 1;
    }

    /// Iterates over all elements in index order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }

    /// Shared chunk list (used by persistence for validation/diagnostics).
    #[must_use]
    pub fn chunks(&self) -> &[Arc<Vec<T>>] {
        &self.chunks
    }
}

/// Records per chunk shared by the path and object tables.
const CHUNK_ENTRIES: usize = 65_536;

const _: () = assert!(PATH_CHUNK_ENTRIES == CHUNK_ENTRIES);
const _: () = assert!(OBJECT_CHUNK_ENTRIES == CHUNK_ENTRIES);

fn chunk_len() -> usize {
    CHUNK_ENTRIES
}

/// Dense table of path entries indexed by [`PathId`].
#[derive(Debug, Default, Clone)]
pub struct PathTable {
    entries: ChunkedVec<PathEntry>,
}

impl PathTable {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: ChunkedVec::new(),
        }
    }

    /// Appends an entry and returns its ID.
    ///
    /// # Panics
    ///
    /// Panics if the table has reached `u32::MAX - 1` entries; the index
    /// coordinator must rebuild into a new epoch before that point.
    pub fn push(&mut self, entry: PathEntry) -> PathId {
        let id = PathId(u32::try_from(self.entries.len()).expect("path table below ID limit"));
        assert_ne!(id, PathId::NONE, "path table exhausted its ID space");
        self.entries.push(entry);
        id
    }

    #[must_use]
    pub fn get(&self, id: PathId) -> Option<&PathEntry> {
        self.entries.get(id.0 as usize)
    }

    pub fn get_mut(&mut self, id: PathId) -> Option<&mut PathEntry> {
        self.entries.get_mut(id.0 as usize)
    }

    /// Marks `id` removed. Slots are not reused in this epoch.
    pub fn remove(&mut self, id: PathId) -> Option<PathEntry> {
        let entry = self.entries.get_mut(id.0 as usize)?;
        let old = *entry;
        entry.flags = PathFlags::EMPTY;
        Some(old)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn live_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.flags.contains(PathFlags::LIVE))
            .count()
    }

    /// Iterates over all slots, including removed ones.
    pub fn iter(&self) -> impl Iterator<Item = (PathId, &PathEntry)> {
        self.entries
            .iter()
            .enumerate()
            .map(|(idx, e)| (PathId(u32::try_from(idx).expect("table below ID limit")), e))
    }

    /// Iterates over live entries only.
    pub fn iter_live(&self) -> impl Iterator<Item = (PathId, &PathEntry)> {
        self.iter()
            .filter(|(_, e)| e.flags.contains(PathFlags::LIVE))
    }

    #[must_use]
    pub fn chunks(&self) -> &[Arc<Vec<PathEntry>>] {
        self.entries.chunks()
    }
}

/// Dense table of object metadata indexed by [`ObjectId`].
#[derive(Debug, Default, Clone)]
pub struct ObjectTable {
    objects: ChunkedVec<ObjectMeta>,
}

impl ObjectTable {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            objects: ChunkedVec::new(),
        }
    }

    /// Appends metadata and returns its ID.
    ///
    /// # Panics
    ///
    /// Panics if the table has reached `u32::MAX - 1` objects.
    pub fn push(&mut self, meta: ObjectMeta) -> ObjectId {
        let id = ObjectId(u32::try_from(self.objects.len()).expect("object table below ID limit"));
        assert_ne!(id, ObjectId::NONE, "object table exhausted its ID space");
        self.objects.push(meta);
        id
    }

    #[must_use]
    pub fn get(&self, id: ObjectId) -> Option<&ObjectMeta> {
        self.objects.get(id.0 as usize)
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Option<&mut ObjectMeta> {
        self.objects.get_mut(id.0 as usize)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Iterates over all object metadata records in ID order.
    pub fn iter(&self) -> impl Iterator<Item = (ObjectId, &ObjectMeta)> {
        self.objects.iter().enumerate().map(|(idx, m)| {
            (
                ObjectId(u32::try_from(idx).expect("table below ID limit")),
                m,
            )
        })
    }

    #[must_use]
    pub fn chunks(&self) -> &[Arc<Vec<ObjectMeta>>] {
        self.objects.chunks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_table_roundtrip_and_remove() {
        let mut t = PathTable::new();
        let e = PathEntry::new(PathId::NONE, ObjectId(7), 0, 3, PathFlags::LIVE);
        let id = t.push(e);
        assert_eq!(t.get(id), Some(&e));
        assert_eq!(t.live_count(), 1);
        assert_eq!(t.remove(id), Some(e));
        assert_eq!(t.live_count(), 0);
        assert_eq!(t.get_mut(id).map(|e| e.flags), Some(PathFlags::EMPTY));
        assert!(t.get(PathId(u32::MAX)).is_none());
    }

    #[test]
    fn object_table_roundtrip() {
        let mut t = ObjectTable::new();
        let meta = ObjectMeta::default();
        let id = t.push(meta);
        assert_eq!(t.get(id), Some(&meta));
        assert_eq!(t.len(), 1);
        assert!(!t.is_empty());
    }

    #[test]
    fn chunks_are_shared_until_mutated() {
        // Force a small chunk boundary through the generic ChunkedVec with a
        // reduced capacity is not configurable, so validate sharing by
        // inspecting pointer identity across clones at any length.
        let mut t = PathTable::new();
        for i in 0..10 {
            t.push(PathEntry::new(
                PathId::NONE,
                ObjectId(i),
                0,
                1,
                PathFlags::LIVE,
            ));
        }
        let snap = t.clone();
        assert_eq!(snap.chunks().len(), 1);
        assert!(Arc::ptr_eq(&snap.chunks()[0], &t.chunks()[0]));
        t.push(PathEntry::new(
            PathId::NONE,
            ObjectId(99),
            0,
            1,
            PathFlags::LIVE,
        ));
        let snap_chunk = Arc::clone(&snap.chunks()[0]);
        let live_chunk = Arc::clone(&t.chunks()[0]);
        assert!(!Arc::ptr_eq(&snap_chunk, &live_chunk));
        assert_eq!(snap.len(), 10);
        assert_eq!(t.len(), 11);
    }

    #[test]
    fn iterators_cover_every_slot() {
        let mut t = PathTable::new();
        let a = t.push(PathEntry::new(
            PathId::NONE,
            ObjectId(0),
            0,
            1,
            PathFlags::LIVE,
        ));
        let b = t.push(PathEntry::new(
            PathId::NONE,
            ObjectId(1),
            0,
            1,
            PathFlags::LIVE,
        ));
        assert_eq!(t.iter().count(), 2);
        assert_eq!(t.iter_live().count(), 2);
        t.remove(a);
        assert_eq!(t.iter().count(), 2);
        assert_eq!(t.iter_live().count(), 1);
        assert_eq!(t.iter_live().next().map(|(id, _)| id), Some(b));
    }
}

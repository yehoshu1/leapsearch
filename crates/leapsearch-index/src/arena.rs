//! Chunked byte arena for raw filenames.
//!
//! Names are stored exactly as the filesystem returned them: no UTF-8
//! conversion, no truncation, explicit lengths. The arena is a list of
//! immutable shared chunks (1 MiB by default) so snapshots share unchanged
//! chunks with the writer; interned offsets are stable for the arena's life.

use std::fmt;
use std::sync::Arc;

use leapsearch_types::NameRef;

/// Default chunk size for the name arena (1 MiB).
pub const NAME_CHUNK_BYTES: usize = 1 << 20;

/// Error returned when a name cannot be stored in the arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    /// Empty names are not valid directory entries.
    Empty,
    /// Linux `NAME_MAX` is 255 bytes.
    TooLong(usize),
    /// The arena exceeded the 32-bit offset space.
    OffsetOverflow,
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty filename"),
            Self::TooLong(len) => write!(f, "filename of {len} bytes exceeds NAME_MAX (255)"),
            Self::OffsetOverflow => f.write_str("name arena exhausted its 32-bit offset space"),
        }
    }
}

impl std::error::Error for NameError {}

/// Append-only, chunked arena of raw filename bytes.
#[derive(Debug, Clone)]
pub struct NameArena {
    chunks: Vec<Arc<Vec<u8>>>,
    /// Byte offset where each chunk starts in the logical arena address space.
    starts: Vec<u32>,
    total: u32,
    count: usize,
    chunk_bytes: usize,
}

impl Default for NameArena {
    fn default() -> Self {
        Self::new()
    }
}

impl NameArena {
    /// Maximum supported filename length.
    pub const MAX_NAME_LEN: usize = 255;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            starts: Vec::new(),
            total: 0,
            count: 0,
            chunk_bytes: NAME_CHUNK_BYTES,
        }
    }

    /// Creates an arena that rotates chunks at `chunk_bytes` (test hook).
    #[must_use]
    pub fn with_chunk_bytes(chunk_bytes: usize) -> Self {
        Self {
            chunks: Vec::new(),
            starts: Vec::new(),
            total: 0,
            count: 0,
            chunk_bytes: chunk_bytes.max(Self::MAX_NAME_LEN),
        }
    }

    /// Reconstructs an arena from previously serialized chunks.
    ///
    /// Chunks must be non-empty; the total size must fit the 32-bit offset
    /// space. The informational name count is reset to 0.
    pub fn from_chunks(chunks: Vec<Vec<u8>>) -> Result<Self, NameError> {
        let mut arena = Self::new();
        let mut total: u32 = 0;
        for chunk in chunks {
            if chunk.is_empty() {
                continue;
            }
            let len = u32::try_from(chunk.len()).map_err(|_| NameError::OffsetOverflow)?;
            total = total.checked_add(len).ok_or(NameError::OffsetOverflow)?;
            arena.starts.push(arena.total);
            arena.total = total;
            arena.chunks.push(Arc::new(chunk));
        }
        Ok(arena)
    }

    /// Appends `name` and returns its reference.
    pub fn intern(&mut self, name: &[u8]) -> Result<NameRef, NameError> {
        if name.is_empty() {
            return Err(NameError::Empty);
        }
        if name.len() > Self::MAX_NAME_LEN {
            return Err(NameError::TooLong(name.len()));
        }
        let len = u16::try_from(name.len()).expect("len <= NAME_MAX fits u16");
        let new_total = self
            .total
            .checked_add(len as u32)
            .ok_or(NameError::OffsetOverflow)?;
        let needs_chunk = match self.chunks.last() {
            None => true,
            Some(last) => {
                last.len() >= self.chunk_bytes
                    || self.chunk_bytes.saturating_sub(last.len()) < name.len()
            }
        };
        let offset = self.total;
        if needs_chunk {
            self.starts.push(offset);
            let mut chunk = Vec::with_capacity(name.len().max(64));
            chunk.extend_from_slice(name);
            self.chunks.push(Arc::new(chunk));
        } else {
            let last = self.chunks.last_mut().expect("checked above");
            Arc::make_mut(last).extend_from_slice(name);
        }
        self.total = new_total;
        self.count += 1;
        Ok(NameRef { offset, len })
    }

    /// Returns the bytes referenced by `name`, or `None` if out of bounds.
    ///
    /// Zero-length references return an empty slice; they are used for root
    /// path records, whose full path lives in the root record instead.
    #[must_use]
    pub fn get(&self, name: NameRef) -> Option<&[u8]> {
        if name.len == 0 {
            return Some(&[]);
        }
        let offset = name.offset;
        if offset >= self.total {
            return None;
        }
        let idx = self
            .starts
            .partition_point(|&s| s <= offset)
            .checked_sub(1)?;
        let chunk = self.chunks.get(idx)?;
        let local = (offset - self.starts[idx]) as usize;
        let end = local.checked_add(name.len as usize)?;
        chunk.get(local..end)
    }

    /// Total bytes stored in the arena.
    #[must_use]
    pub fn len_bytes(&self) -> usize {
        self.total as usize
    }

    /// Number of names interned into this arena instance.
    ///
    /// Informational only: arenas reconstructed from a snapshot do not carry
    /// the original count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the arena is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Shared chunk storage, used by snapshot serialization.
    #[must_use]
    pub fn chunks(&self) -> &[Arc<Vec<u8>>] {
        &self.chunks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_reads_raw_bytes() {
        let mut arena = NameArena::new();
        let a = arena.intern(b"plain.txt").unwrap();
        let b = arena.intern(b"caf\xc3\xa9").unwrap();
        let c = arena.intern(b"bad\xffname").unwrap();
        assert_eq!(arena.get(a), Some(&b"plain.txt"[..]));
        assert_eq!(arena.get(b), Some(&b"caf\xc3\xa9"[..]));
        assert_eq!(arena.get(c), Some(&b"bad\xffname"[..]));
        assert_eq!(arena.len_bytes(), 9 + 5 + 8);
        assert_eq!(arena.len(), 3);
    }

    #[test]
    fn rejects_empty_and_oversized_names() {
        let mut arena = NameArena::new();
        assert_eq!(arena.intern(b""), Err(NameError::Empty));
        let long = vec![b'x'; 256];
        assert_eq!(arena.intern(&long), Err(NameError::TooLong(256)));
        assert_eq!(arena.len_bytes(), 0);
    }

    #[test]
    fn out_of_bounds_reference_returns_none() {
        let mut arena = NameArena::new();
        let a = arena.intern(b"abc").unwrap();
        assert!(
            arena
                .get(NameRef {
                    offset: a.offset,
                    len: 4
                })
                .is_none()
        );
        assert!(arena.get(NameRef { offset: 99, len: 1 }).is_none());
    }

    #[test]
    fn max_length_name_is_accepted() {
        let mut arena = NameArena::new();
        let name = vec![b'x'; NameArena::MAX_NAME_LEN];
        let r = arena.intern(&name).unwrap();
        assert_eq!(arena.get(r).unwrap().len(), NameArena::MAX_NAME_LEN);
    }

    #[test]
    fn chunks_rotate_and_keep_offsets_readable() {
        // 300-byte chunks force rotation for large names and mixtures.
        let mut arena = NameArena::with_chunk_bytes(300);
        let long = vec![b'A'; 255];
        let r1 = arena.intern(&long).unwrap();
        let r2 = arena.intern(b"short").unwrap();
        let r3 = arena.intern(&[b'B'; 200]).unwrap();
        let r4 = arena.intern(b"tail").unwrap();
        assert_eq!(r1.offset, 0);
        assert_eq!(r2.offset, 255);
        assert_eq!(r3.offset, 260);
        assert_eq!(r4.offset, 460);
        assert_eq!(arena.chunks().len(), 2);
        assert_eq!(arena.get(r1).unwrap(), &long[..]);
        assert_eq!(arena.get(r2).unwrap(), b"short");
        assert_eq!(arena.get(r3).unwrap(), &[b'B'; 200][..]);
        assert_eq!(arena.get(r4).unwrap(), b"tail");
        assert_eq!(arena.len_bytes(), 464);
    }

    #[test]
    fn clones_share_chunks_until_mutated() {
        let mut arena = NameArena::new();
        let a = arena.intern(b"one").unwrap();
        let snapshot = arena.clone();
        assert!(Arc::ptr_eq(&arena.chunks()[0], &snapshot.chunks()[0]));
        let b = arena.intern(b"two").unwrap();
        assert_eq!(snapshot.get(b), None);
        assert_eq!(snapshot.get(a), Some(&b"one"[..]));
        assert_eq!(arena.get(b), Some(&b"two"[..]));
    }

    #[test]
    fn intern_after_oversized_loaded_chunk_rotates_safely() {
        // Persisted/decode arenas may arrive as one chunk larger than the
        // normal rotation size; appending must not underflow.
        let mut arena = NameArena::from_chunks(vec![vec![b'a'; NAME_CHUNK_BYTES + 10]]).unwrap();
        let name_ref = arena.intern(b"new.txt").unwrap();
        assert_eq!(arena.get(name_ref), Some(b"new.txt".as_slice()));
        let next = arena.intern(b"second.txt").unwrap();
        assert_eq!(arena.get(next), Some(b"second.txt".as_slice()));
    }

    #[test]
    fn from_chunks_roundtrips() {
        let mut arena = NameArena::with_chunk_bytes(300);
        let long = vec![b'A'; 255];
        let r1 = arena.intern(&long).unwrap();
        let r2 = arena.intern(b"hello").unwrap();
        let chunk_vecs: Vec<Vec<u8>> = arena.chunks().iter().map(|c| (**c).clone()).collect();
        let restored = NameArena::from_chunks(chunk_vecs).unwrap();
        assert_eq!(restored.get(r1).unwrap(), &long[..]);
        assert_eq!(restored.get(r2).unwrap(), b"hello");
        assert_eq!(restored.len_bytes(), arena.len_bytes());
    }
}

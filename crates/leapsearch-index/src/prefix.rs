//! Sorted folded key index supporting binary-search prefix ranges.

use leapsearch_types::PathId;

use crate::postings::PostingList;

/// Sorted table of `(key, PathId)` pairs ordered by key then path ID.
#[derive(Debug, Clone, Default)]
pub struct PrefixIndex {
    keys: Vec<(Vec<u8>, PathId)>,
}

impl PrefixIndex {
    /// Builds an index from `(key, PathId)` pairs.
    #[must_use]
    pub fn build<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (Vec<u8>, PathId)>,
    {
        let mut keys: Vec<(Vec<u8>, PathId)> = entries.into_iter().collect();
        keys.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Self { keys }
    }

    /// Number of stored keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the index is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Iterates over stored `(key, PathId)` pairs in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], PathId)> {
        self.keys.iter().map(|(key, id)| (key.as_slice(), *id))
    }

    /// Returns all path IDs whose key starts with `prefix`.
    #[must_use]
    pub fn range_prefix(&self, prefix: &[u8]) -> PostingList {
        let start = self
            .keys
            .partition_point(|(key, _)| key.as_slice() < prefix);
        if start >= self.keys.len() || !self.keys[start].0.starts_with(prefix) {
            return PostingList::new();
        }
        let rest = &self.keys[start..];
        let count = rest.partition_point(|(key, _)| key.as_slice().starts_with(prefix));
        let ids: Vec<PathId> = rest[..count].iter().map(|(_, id)| *id).collect();
        PostingList::from_unsorted(ids)
    }

    /// Returns the path IDs with a key exactly equal to `key`.
    #[must_use]
    pub fn range_exact(&self, key: &[u8]) -> PostingList {
        let start = self
            .keys
            .partition_point(|(stored, _)| stored.as_slice() < key);
        if start >= self.keys.len() || self.keys[start].0.as_slice() != key {
            return PostingList::new();
        }
        let rest = &self.keys[start..];
        let count = rest.partition_point(|(stored, _)| stored.as_slice() == key);
        let ids: Vec<PathId> = rest[..count].iter().map(|(_, id)| *id).collect();
        PostingList::from_unsorted(ids)
    }

    /// Total number of bytes stored in keys (diagnostics).
    #[must_use]
    pub fn key_bytes(&self) -> usize {
        self.keys.iter().map(|(key, _)| key.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PrefixIndex {
        PrefixIndex::build(vec![
            (b"beta".to_vec(), PathId(2)),
            (b"alpha".to_vec(), PathId(3)),
            (b"al".to_vec(), PathId(8)),
            (b"alpha".to_vec(), PathId(1)),
            (b"b".to_vec(), PathId(0)),
            (b"alp".to_vec(), PathId(5)),
        ])
    }

    #[test]
    fn range_prefix_returns_sorted_ids() {
        let idx = fixture();
        assert_eq!(idx.len(), 6);
        assert!(!idx.is_empty());
        assert_eq!(
            idx.range_prefix(b"alp").as_slice(),
            &[PathId(1), PathId(3), PathId(5)]
        );
        assert_eq!(idx.range_prefix(b"b").as_slice(), &[PathId(0), PathId(2)]);
        assert_eq!(idx.range_prefix(b"zzz").len(), 0);
        assert_eq!(idx.range_prefix(b"alphab").len(), 0);
    }

    #[test]
    fn range_exact_requires_full_key_match() {
        let idx = fixture();
        assert_eq!(
            idx.range_exact(b"alpha").as_slice(),
            &[PathId(1), PathId(3)]
        );
        assert!(idx.range_exact(b"alph").is_empty());
        assert_eq!(idx.key_bytes(), 4 + 5 + 2 + 5 + 1 + 3);
        assert_eq!(idx.iter().count(), 6);
    }

    #[test]
    fn empty_prefix_matches_all() {
        let idx = fixture();
        assert_eq!(idx.range_prefix(b"").len(), 6);
        assert!(
            PrefixIndex::build(Vec::<(Vec<u8>, PathId)>::new())
                .range_prefix(b"a")
                .is_empty()
        );
    }
}

//! Trigram inverted index over folded name or path bytes.

use std::collections::HashMap;

use leapsearch_types::PathId;

use crate::postings::PostingList;

/// Maps byte trigrams to sorted posting lists.
#[derive(Debug, Clone, Default)]
pub struct TrigramIndex {
    map: HashMap<[u8; 3], PostingList>,
}

impl TrigramIndex {
    /// Creates an empty trigram index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds an index from `(PathId, bytes)` pairs.
    #[must_use]
    pub fn build<I, B>(entries: I) -> Self
    where
        I: IntoIterator<Item = (PathId, B)>,
        B: AsRef<[u8]>,
    {
        let mut builder: HashMap<[u8; 3], Vec<PathId>> = HashMap::new();
        for (id, bytes) in entries {
            add_trigrams(&mut builder, id, bytes.as_ref());
        }
        let map = builder
            .into_iter()
            .map(|(tri, ids)| (tri, PostingList::from_unsorted(ids)))
            .collect();
        Self { map }
    }

    /// Adds all trigrams of `bytes` for `id`.
    pub fn add_bytes(&mut self, id: PathId, bytes: &[u8]) {
        let mut builder = std::mem::take(&mut self.map)
            .into_iter()
            .map(|(tri, list)| (tri, list.into_vec()))
            .collect::<HashMap<_, _>>();
        add_trigrams(&mut builder, id, bytes);
        self.map = builder
            .into_iter()
            .map(|(tri, ids)| (tri, PostingList::from_unsorted(ids)))
            .collect();
    }

    /// Number of distinct trigrams.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the index is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Posting list for one trigram, if present.
    #[must_use]
    pub fn posting(&self, trigram: [u8; 3]) -> Option<&PostingList> {
        self.map.get(&trigram)
    }

    /// Candidate path IDs containing every trigram of `bytes`.
    ///
    /// Returns `None` when `bytes` has fewer than three bytes so callers know
    /// to fall back to a bounded scan. Returns `Some(empty)` when a trigram is
    /// absent. Callers must still verify exact matches.
    #[must_use]
    pub fn candidates(&self, bytes: &[u8]) -> Option<PostingList> {
        if bytes.len() < 3 {
            return None;
        }
        let mut lists: Vec<&PostingList> = Vec::with_capacity(bytes.len() - 2);
        for window in bytes.windows(3) {
            let tri = [window[0], window[1], window[2]];
            match self.map.get(&tri) {
                Some(list) => lists.push(list),
                None => return Some(PostingList::new()),
            }
        }
        Some(PostingList::intersect_all(&lists))
    }
}

fn add_trigrams(map: &mut HashMap<[u8; 3], Vec<PathId>>, id: PathId, bytes: &[u8]) {
    if bytes.len() < 3 {
        return;
    }
    for window in bytes.windows(3) {
        let tri = [window[0], window[1], window[2]];
        map.entry(tri).or_default().push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> TrigramIndex {
        TrigramIndex::build([
            (PathId(4), b"foobar".as_slice()),
            (PathId(1), b"foo".as_slice()),
            (PathId(9), b"barfoo".as_slice()),
            (PathId(2), b"ab".as_slice()),
        ])
    }

    #[test]
    fn candidates_intersect_trigrams() {
        let idx = fixture();
        assert_eq!(
            idx.candidates(b"foo").map(|p| p.into_vec()),
            Some(vec![PathId(1), PathId(4), PathId(9)])
        );
        assert_eq!(
            idx.candidates(b"bar").map(|p| p.into_vec()),
            Some(vec![PathId(4), PathId(9)])
        );
        // "foobar" contains both foo and bar.
        assert_eq!(
            idx.candidates(b"foob").map(|p| p.into_vec()),
            Some(vec![PathId(4)])
        );
        // Missing trigram yields an empty candidate set.
        assert_eq!(
            idx.candidates(b"zzz").map(|p| p.into_vec()),
            Some(Vec::new())
        );
        // Trigram overlap spanning words is not a false negative at candidate
        // stage: "oob" only exists in foobar.
        assert_eq!(
            idx.candidates(b"oob").map(|p| p.into_vec()),
            Some(vec![PathId(4)])
        );
    }

    #[test]
    fn short_patterns_fall_back() {
        let idx = fixture();
        assert!(idx.candidates(b"fo").is_none());
        assert!(idx.candidates(b"").is_none());
        assert!(!idx.is_empty());
        assert_eq!(idx.posting(*b"foo").map(|p| p.len()), Some(3));
        assert!(idx.posting(*b"zzz").is_none());
    }

    #[test]
    fn repeated_trigrams_are_deduplicated() {
        let idx = TrigramIndex::build([(PathId(3), b"aaaa".as_slice())]);
        assert_eq!(
            idx.candidates(b"aaa").map(|p| p.into_vec()),
            Some(vec![PathId(3)])
        );
        assert_eq!(idx.len(), 1);
    }
}

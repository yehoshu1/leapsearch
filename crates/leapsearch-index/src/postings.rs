//! Sorted posting lists of [`PathId`]s with intersection/union helpers.

use leapsearch_types::PathId;

/// A sorted, duplicate-free list of path IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct PostingList {
    ids: Vec<PathId>,
}

impl PostingList {
    /// Creates an empty posting list.
    #[must_use]
    pub const fn new() -> Self {
        Self { ids: Vec::new() }
    }

    /// Builds a posting list from IDs, sorting and deduplicating them.
    #[must_use]
    pub fn from_sorted(mut ids: Vec<PathId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self { ids }
    }

    /// Builds a posting list from unsorted IDs, sorting and deduplicating.
    #[must_use]
    pub fn from_unsorted(ids: Vec<PathId>) -> Self {
        Self::from_sorted(ids)
    }

    /// Number of IDs in the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether the list contains no IDs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Iterates over IDs in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = PathId> + '_ {
        self.ids.iter().copied()
    }

    /// Borrows the sorted IDs as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[PathId] {
        &self.ids
    }

    /// Consumes the list and returns the underlying vector.
    #[must_use]
    pub fn into_vec(self) -> Vec<PathId> {
        self.ids
    }

    /// Binary-search membership check.
    #[must_use]
    pub fn contains(&self, id: PathId) -> bool {
        self.ids.binary_search(&id).is_ok()
    }

    /// Set union with another sorted posting list.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.ids.len() + other.ids.len());
        let (mut i, mut j) = (0, 0);
        while i < self.ids.len() && j < other.ids.len() {
            match self.ids[i].cmp(&other.ids[j]) {
                std::cmp::Ordering::Less => {
                    out.push(self.ids[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    out.push(other.ids[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    out.push(self.ids[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&self.ids[i..]);
        out.extend_from_slice(&other.ids[j..]);
        Self { ids: out }
    }

    /// Set intersection with another sorted posting list.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.ids.len().min(other.ids.len()));
        let (mut i, mut j) = (0, 0);
        while i < self.ids.len() && j < other.ids.len() {
            match self.ids[i].cmp(&other.ids[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    out.push(self.ids[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        Self { ids: out }
    }

    /// Intersects several posting lists, starting with the smallest.
    #[must_use]
    pub fn intersect_all(lists: &[&Self]) -> Self {
        let Some((first, rest)) = lists.split_first() else {
            return Self::new();
        };
        let mut ordered: Vec<&Self> = Vec::with_capacity(lists.len());
        ordered.push(first);
        ordered.extend_from_slice(rest);
        ordered.sort_by_key(|list| list.len());
        let mut acc = ordered[0].clone();
        for list in &ordered[1..] {
            if acc.is_empty() {
                break;
            }
            acc = acc.intersect(list);
        }
        acc
    }
}

impl FromIterator<PathId> for PostingList {
    fn from_iter<T: IntoIterator<Item = PathId>>(iter: T) -> Self {
        Self::from_unsorted(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(ids: &[u32]) -> PostingList {
        PostingList::from_sorted(ids.iter().map(|id| PathId(*id)).collect())
    }

    #[test]
    fn sorts_dedups_and_searches() {
        let p = PostingList::from_unsorted(vec![PathId(3), PathId(1), PathId(3), PathId(2)]);
        assert_eq!(p.as_slice(), &[PathId(1), PathId(2), PathId(3)]);
        assert_eq!(p.len(), 3);
        assert!(p.contains(PathId(2)));
        assert!(!p.contains(PathId(4)));
        assert!(!p.is_empty());
        assert!(PostingList::new().is_empty());
    }

    #[test]
    fn union_and_intersection() {
        let a = list(&[1, 3, 5, 7]);
        let b = list(&[2, 3, 6, 7, 9]);
        assert_eq!(
            a.union(&b).as_slice(),
            list(&[1, 2, 3, 5, 6, 7, 9]).as_slice()
        );
        assert_eq!(a.intersect(&b).as_slice(), list(&[3, 7]).as_slice());
        assert!(a.intersect(&list(&[100])).is_empty());
        assert_eq!(a.union(&PostingList::new()), a);
    }

    #[test]
    fn intersect_all_uses_smallest_first() {
        let a = list(&[1, 2, 3, 4, 5]);
        let b = list(&[2, 4]);
        let c = list(&[4, 5, 6]);
        assert_eq!(
            PostingList::intersect_all(&[&a, &b, &c]).as_slice(),
            &[PathId(4)]
        );
        assert!(PostingList::intersect_all(&[]).is_empty());
        let empty = PostingList::new();
        assert!(PostingList::intersect_all(&[&a, &empty]).is_empty());
    }

    #[test]
    fn collects_into_sorted_list() {
        let p: PostingList = [PathId(5), PathId(1), PathId(5)].into_iter().collect();
        assert_eq!(p.as_slice(), &[PathId(1), PathId(5)]);
        assert_eq!(p.iter().collect::<Vec<_>>(), vec![PathId(1), PathId(5)]);
        let v = p.clone().into_vec();
        assert_eq!(v.len(), 2);
    }
}

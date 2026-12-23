//! Sorted numeric columns for range/equality filters.
//!
//! Values are stored as `i128` so they cover `u64` sizes, nanosecond
//! timestamps and `u32` uid/gid values without loss.

use std::ops::Bound;

use leapsearch_types::PathId;

use crate::postings::PostingList;

/// Sorted `(value, PathId)` table ordered by value then path ID.
#[derive(Debug, Clone, Default)]
pub struct SortedColumn {
    entries: Vec<(i128, PathId)>,
}

impl SortedColumn {
    /// Builds a column from `(value, PathId)` pairs.
    #[must_use]
    pub fn build<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (i128, PathId)>,
    {
        let mut entries: Vec<(i128, PathId)> = entries.into_iter().collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Self { entries }
    }

    /// Number of rows in the column.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the column has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over `(value, PathId)` pairs in ascending value order.
    pub fn iter(&self) -> impl Iterator<Item = (i128, PathId)> + '_ {
        self.entries.iter().copied()
    }

    /// Returns PathIds whose value lies within the given bounds.
    #[must_use]
    pub fn range(&self, lo: Bound<i128>, hi: Bound<i128>) -> PostingList {
        let start = match lo {
            Bound::Unbounded => 0,
            Bound::Included(v) => self.entries.partition_point(|(value, _)| *value < v),
            Bound::Excluded(v) => self.entries.partition_point(|(value, _)| *value <= v),
        };
        let end = match hi {
            Bound::Unbounded => self.entries.len(),
            Bound::Included(v) => self.entries.partition_point(|(value, _)| *value <= v),
            Bound::Excluded(v) => self.entries.partition_point(|(value, _)| *value < v),
        };
        if start >= end || start >= self.entries.len() {
            return PostingList::new();
        }
        let end = end.min(self.entries.len());
        let ids: Vec<PathId> = self.entries[start..end].iter().map(|(_, id)| *id).collect();
        PostingList::from_unsorted(ids)
    }

    /// Returns PathIds with a value equal to `value`.
    #[must_use]
    pub fn eq(&self, value: i128) -> PostingList {
        self.range(Bound::Included(value), Bound::Included(value))
    }

    /// Returns PathIds with a value greater than `value`.
    #[must_use]
    pub fn gt(&self, value: i128) -> PostingList {
        self.range(Bound::Excluded(value), Bound::Unbounded)
    }

    /// Returns PathIds with a value greater than or equal to `value`.
    #[must_use]
    pub fn ge(&self, value: i128) -> PostingList {
        self.range(Bound::Included(value), Bound::Unbounded)
    }

    /// Returns PathIds with a value less than `value`.
    #[must_use]
    pub fn lt(&self, value: i128) -> PostingList {
        self.range(Bound::Unbounded, Bound::Excluded(value))
    }

    /// Returns PathIds with a value less than or equal to `value`.
    #[must_use]
    pub fn le(&self, value: i128) -> PostingList {
        self.range(Bound::Unbounded, Bound::Included(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> SortedColumn {
        SortedColumn::build([
            (30, PathId(2)),
            (10, PathId(5)),
            (20, PathId(1)),
            (10, PathId(3)),
            (20, PathId(8)),
            (-5, PathId(0)),
        ])
    }

    #[test]
    fn builds_in_value_order() {
        let col = fixture();
        assert_eq!(col.len(), 6);
        assert!(!col.is_empty());
        let vals: Vec<i128> = col.iter().map(|(v, _)| v).collect();
        assert_eq!(vals, vec![-5, 10, 10, 20, 20, 30]);
    }

    #[test]
    fn equality_and_comparisons() {
        let col = fixture();
        assert_eq!(col.eq(10).as_slice(), &[PathId(3), PathId(5)]);
        assert_eq!(col.gt(20).as_slice(), &[PathId(2)]);
        assert_eq!(col.ge(20).as_slice(), &[PathId(1), PathId(2), PathId(8)]);
        assert_eq!(col.lt(10).as_slice(), &[PathId(0)]);
        assert_eq!(col.le(10).as_slice(), &[PathId(0), PathId(3), PathId(5)]);
    }

    #[test]
    fn ranges_support_inclusive_exclusive_and_open_bounds() {
        let col = fixture();
        assert_eq!(
            col.range(Bound::Included(10), Bound::Included(20))
                .as_slice(),
            &[PathId(1), PathId(3), PathId(5), PathId(8)]
        );
        assert_eq!(
            col.range(Bound::Excluded(10), Bound::Excluded(30))
                .as_slice(),
            &[PathId(1), PathId(8)]
        );
        assert_eq!(
            col.range(Bound::Unbounded, Bound::Excluded(10)).as_slice(),
            &[PathId(0)]
        );
        assert_eq!(
            col.range(Bound::Included(25), Bound::Unbounded).as_slice(),
            &[PathId(2)]
        );
        assert!(col.range(Bound::Included(100), Bound::Unbounded).is_empty());
        assert!(
            col.range(Bound::Included(50), Bound::Included(10))
                .is_empty()
        );
        assert!(SortedColumn::default().eq(0).is_empty());
    }

    #[test]
    fn negative_and_large_values_work() {
        let col = SortedColumn::build([(i128::from(u64::MAX), PathId(1)), (-1, PathId(2))]);
        assert_eq!(col.ge(i128::from(u64::MAX)).as_slice(), &[PathId(1)]);
        assert_eq!(col.lt(0).as_slice(), &[PathId(2)]);
    }
}

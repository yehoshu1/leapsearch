//! Watch-descriptor table for one inotify instance.
//!
//! The kernel identifies watches by a small `i32` descriptor. After a watch is
//! removed (`IN_IGNORED`) the descriptor may be handed out again for a
//! different directory, so every entry carries a generation that advances on
//! each (re)insert. Consumers can use the generation to detect stale events
//! that were decoded from the old watch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One directory watched by an inotify instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEntry {
    /// Directory path the watch was installed for, as given to the kernel.
    pub path: PathBuf,
    /// Monotonic generation assigned when this descriptor was (re)armed.
    pub generation: u64,
}

/// Maps inotify watch descriptors to the directory they watch.
#[derive(Debug, Default)]
pub struct WatchTable {
    entries: HashMap<i32, WatchEntry>,
    last_generation: u64,
}

impl WatchTable {
    /// Creates an empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a watch, replacing any previous entry for `wd`.
    ///
    /// Returns the fresh generation assigned to the entry.
    pub fn insert(&mut self, wd: i32, path: impl Into<PathBuf>) -> u64 {
        self.last_generation += 1;
        let generation = self.last_generation;
        self.entries.insert(
            wd,
            WatchEntry {
                path: path.into(),
                generation,
            },
        );
        generation
    }

    /// Removes and returns the entry for `wd`, if any.
    pub fn remove(&mut self, wd: i32) -> Option<WatchEntry> {
        self.entries.remove(&wd)
    }

    /// Looks up the entry for `wd`.
    pub fn get(&self, wd: i32) -> Option<&WatchEntry> {
        self.entries.get(&wd)
    }

    /// Returns whether `wd` currently has an entry.
    pub fn contains(&self, wd: i32) -> bool {
        self.entries.contains_key(&wd)
    }

    /// Finds the descriptor currently watching `path`.
    ///
    /// A linear scan: the prototype keeps few watches per root, and paths are
    /// only looked up on setup and in tests.
    pub fn find_by_path(&self, path: &Path) -> Option<i32> {
        self.entries
            .iter()
            .find_map(|(&wd, entry)| (entry.path == path).then_some(wd))
    }

    /// Number of watched directories.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns whether no directory is watched.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over `(watch descriptor, entry)` pairs in unspecified order.
    pub fn iter(&self) -> impl Iterator<Item = (i32, &WatchEntry)> {
        self.entries.iter().map(|(&wd, entry)| (wd, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_lookup_by_descriptor_and_path() {
        let mut table = WatchTable::new();
        let generation = table.insert(3, "/watch/a");
        assert_eq!(table.get(3).unwrap().path, Path::new("/watch/a"));
        assert_eq!(table.get(3).unwrap().generation, generation);
        assert_eq!(table.find_by_path(Path::new("/watch/a")), Some(3));
        assert_eq!(table.find_by_path(Path::new("/watch/b")), None);
        assert_eq!(table.len(), 1);
        assert!(!table.is_empty());
    }

    #[test]
    fn reused_descriptor_gets_a_new_generation() {
        let mut table = WatchTable::new();
        let first = table.insert(7, "/old");
        assert_eq!(table.remove(7).unwrap().path, Path::new("/old"));
        assert!(table.is_empty());

        // The kernel can hand the same descriptor out again after IN_IGNORED.
        let second = table.insert(7, "/new");
        assert!(
            second > first,
            "generation must advance on reuse: {first} -> {second}"
        );
        assert_eq!(table.get(7).unwrap().path, Path::new("/new"));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn replacing_without_removal_advances_generation() {
        let mut table = WatchTable::new();
        let first = table.insert(5, "/a");
        let second = table.insert(5, "/b");
        assert!(second > first);
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(5).unwrap().path, Path::new("/b"));
        assert_eq!(table.find_by_path(Path::new("/a")), None);
    }

    #[test]
    fn removal_is_reported_and_idempotent() {
        let mut table = WatchTable::new();
        table.insert(1, "/a");
        assert!(table.remove(1).is_some());
        assert!(table.remove(1).is_none());
        assert!(table.get(1).is_none());
        assert!(table.is_empty());
    }

    #[test]
    fn iterates_every_watch() {
        let mut table = WatchTable::new();
        table.insert(1, "/a");
        table.insert(2, "/b");
        let mut paths: Vec<_> = table.iter().map(|(_, entry)| entry.path.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
    }
}

//! Coalescing decoded events into at most one index operation per path.
//!
//! Two independent pieces:
//! - [`RenamePairer`] joins `MovedFrom`/`MovedTo` records that share a cookie
//!   inside one event batch, falling back to delete/create when unmatched.
//! - [`DirtySet`] folds repeated per-path events to their net effect.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// A path-level operation produced by coalescing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coalesced {
    /// A path appeared (used for an unmatched `MovedTo`).
    Create(PathBuf),
    /// A path was created or changed and must be (re)indexed.
    Upsert(PathBuf),
    /// A path disappeared (used for an unmatched `MovedFrom`).
    Delete(PathBuf),
    /// A path was renamed; both ends are known from the cookie.
    Rename { from: PathBuf, to: PathBuf },
    /// Only metadata changed.
    Attrib(PathBuf),
}

/// Pairs rename halves from one event batch by their cookie.
///
/// Callers feed every move event of a batch, then [`Self::finish`]. A
/// `MovedFrom` without a matching `MovedTo` in the same batch becomes
/// [`Coalesced::Delete`] and an unmatched `MovedTo` becomes
/// [`Coalesced::Create`]: the pairer never guesses across batches.
#[derive(Debug, Default)]
pub struct RenamePairer {
    from: BTreeMap<u32, PathBuf>,
    to: BTreeMap<u32, PathBuf>,
    paired: Vec<Coalesced>,
}

impl RenamePairer {
    /// Creates an empty pairer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a `MovedFrom` half. A zero cookie cannot be paired and is
    /// reported immediately as a delete.
    pub fn moved_from(&mut self, cookie: u32, path: PathBuf) {
        if cookie == 0 {
            self.paired.push(Coalesced::Delete(path));
            return;
        }
        if let Some(to) = self.to.remove(&cookie) {
            self.paired.push(Coalesced::Rename { from: path, to });
        } else if let Some(previous) = self.from.insert(cookie, path) {
            // Duplicate cookie: never guess which source is real.
            self.paired.push(Coalesced::Delete(previous));
        }
    }

    /// Records a `MovedTo` half. A zero cookie cannot be paired and is
    /// reported immediately as a create.
    pub fn moved_to(&mut self, cookie: u32, path: PathBuf) {
        if cookie == 0 {
            self.paired.push(Coalesced::Create(path));
            return;
        }
        if let Some(from) = self.from.remove(&cookie) {
            self.paired.push(Coalesced::Rename { from, to: path });
        } else if let Some(previous) = self.to.insert(cookie, path) {
            // Duplicate cookie: never guess which destination is real.
            self.paired.push(Coalesced::Create(previous));
        }
    }

    /// Completes the batch: returns paired renames, then unmatched halves as
    /// deletes and creates (ordered by cookie for determinism).
    pub fn finish(&mut self) -> Vec<Coalesced> {
        let mut out = std::mem::take(&mut self.paired);
        for (_, path) in std::mem::take(&mut self.from) {
            out.push(Coalesced::Delete(path));
        }
        for (_, path) in std::mem::take(&mut self.to) {
            out.push(Coalesced::Create(path));
        }
        out
    }
}

/// A per-path event fed into [`DirtySet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathEvent {
    /// The path was created.
    Create(PathBuf),
    /// The path's contents changed.
    Modify(PathBuf),
    /// A writer closed the path.
    CloseWrite(PathBuf),
    /// The path's metadata changed.
    Attrib(PathBuf),
    /// The path was deleted.
    Delete(PathBuf),
}

/// Net effect of the events seen for one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Metadata changed only.
    Attrib,
    /// Created in this batch; a later delete cancels it out.
    Created,
    /// Must be reindexed.
    Upsert,
    /// Gone.
    Delete,
}

/// Folds repeated events per path into one net operation.
///
/// Example transitions:
/// - `Create + Modify + CloseWrite` -> one `Upsert`
/// - `Create + Delete` -> nothing (the path did not survive the batch)
/// - `Delete + Create` -> `Upsert`
/// - `Attrib` stays `Attrib` unless a stronger operation arrives
#[derive(Debug, Default)]
pub struct DirtySet {
    entries: BTreeMap<PathBuf, State>,
}

impl DirtySet {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Folds one event into the set.
    pub fn apply(&mut self, event: PathEvent) {
        match event {
            PathEvent::Create(path) => self.transition(path, State::Created),
            PathEvent::Modify(path) | PathEvent::CloseWrite(path) => {
                self.transition(path, State::Upsert)
            }
            PathEvent::Attrib(path) => self.transition(path, State::Attrib),
            PathEvent::Delete(path) => self.transition(path, State::Delete),
        }
    }

    fn transition(&mut self, path: PathBuf, incoming: State) {
        use std::collections::btree_map::Entry;
        match self.entries.entry(path) {
            Entry::Vacant(vacant) => {
                vacant.insert(incoming);
            }
            Entry::Occupied(mut occupied) => {
                let current = *occupied.get();
                let next = match (current, incoming) {
                    // A path created and deleted within the batch never
                    // existed from the index's point of view.
                    (State::Created, State::Delete) => {
                        occupied.remove();
                        return;
                    }
                    // Delete followed by Create is a fresh upsert.
                    (State::Delete, State::Created) => State::Upsert,
                    // A modify or attrib after delete cannot resurrect the
                    // path; keep the delete until an explicit create arrives.
                    (State::Delete, _) => State::Delete,
                    (_, State::Delete) => State::Delete,
                    // A create after the path was already known is a
                    // reindex, not a newly created path.
                    (State::Attrib | State::Upsert, State::Created) => State::Upsert,
                    (State::Created, State::Created) => State::Created,
                    // Attrib is the weakest operation.
                    (State::Attrib, State::Attrib) => State::Attrib,
                    (_, State::Attrib) => current,
                    (_, State::Upsert) => State::Upsert,
                };
                occupied.insert(next);
            }
        }
    }

    /// Empties the set and returns its net operations, ordered by path.
    ///
    /// A path created and never deleted is reported as [`Coalesced::Upsert`].
    pub fn drain(&mut self) -> Vec<Coalesced> {
        std::mem::take(&mut self.entries)
            .into_iter()
            .map(|(path, state)| match state {
                State::Attrib => Coalesced::Attrib(path),
                State::Created | State::Upsert => Coalesced::Upsert(path),
                State::Delete => Coalesced::Delete(path),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn create_modify_close_collapses_to_one_upsert() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Create(path("/a")));
        dirty.apply(PathEvent::Modify(path("/a")));
        dirty.apply(PathEvent::CloseWrite(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Upsert(path("/a"))]);
        assert!(dirty.drain().is_empty());
    }

    #[test]
    fn create_then_delete_collapses_to_nothing() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Create(path("/a")));
        dirty.apply(PathEvent::Delete(path("/a")));
        assert!(dirty.drain().is_empty());
    }

    #[test]
    fn delete_then_create_is_an_upsert() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Delete(path("/a")));
        dirty.apply(PathEvent::Create(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Upsert(path("/a"))]);
    }

    #[test]
    fn attrib_stays_attrib_unless_a_stronger_op_arrives() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Attrib(path("/a")));
        dirty.apply(PathEvent::Attrib(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Attrib(path("/a"))]);

        dirty.apply(PathEvent::Attrib(path("/b")));
        dirty.apply(PathEvent::Modify(path("/b")));
        assert_eq!(dirty.drain(), vec![Coalesced::Upsert(path("/b"))]);

        dirty.apply(PathEvent::Attrib(path("/c")));
        dirty.apply(PathEvent::Delete(path("/c")));
        assert_eq!(dirty.drain(), vec![Coalesced::Delete(path("/c"))]);
    }

    #[test]
    fn modify_after_delete_does_not_resurrect() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Delete(path("/a")));
        dirty.apply(PathEvent::Modify(path("/a")));
        dirty.apply(PathEvent::CloseWrite(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Delete(path("/a"))]);
    }

    #[test]
    fn delete_create_delete_ends_deleted() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Delete(path("/a")));
        dirty.apply(PathEvent::Create(path("/a")));
        dirty.apply(PathEvent::Delete(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Delete(path("/a"))]);
    }

    #[test]
    fn paths_are_independent_and_ordered() {
        let mut dirty = DirtySet::new();
        dirty.apply(PathEvent::Create(path("/b")));
        dirty.apply(PathEvent::Create(path("/a")));
        dirty.apply(PathEvent::Delete(path("/a")));
        assert_eq!(dirty.drain(), vec![Coalesced::Upsert(path("/b"))]);
    }

    #[test]
    fn rename_halves_pair_by_cookie() {
        let mut pairer = RenamePairer::new();
        pairer.moved_from(7, path("/old"));
        pairer.moved_to(7, path("/new"));
        assert_eq!(
            pairer.finish(),
            vec![Coalesced::Rename {
                from: path("/old"),
                to: path("/new"),
            }]
        );
    }

    #[test]
    fn rename_halves_pair_regardless_of_arrival_order() {
        let mut pairer = RenamePairer::new();
        pairer.moved_to(9, path("/new"));
        pairer.moved_from(9, path("/old"));
        assert_eq!(
            pairer.finish(),
            vec![Coalesced::Rename {
                from: path("/old"),
                to: path("/new"),
            }]
        );
    }

    #[test]
    fn unmatched_halves_fall_back_to_delete_and_create() {
        let mut pairer = RenamePairer::new();
        pairer.moved_from(1, path("/gone"));
        pairer.moved_to(2, path("/arrived"));
        let mut out = pairer.finish();
        out.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(
            out,
            vec![
                Coalesced::Create(path("/arrived")),
                Coalesced::Delete(path("/gone")),
            ]
        );
    }

    #[test]
    fn zero_cookie_is_never_paired() {
        let mut pairer = RenamePairer::new();
        pairer.moved_from(0, path("/a"));
        pairer.moved_to(0, path("/b"));
        assert_eq!(
            pairer.finish(),
            vec![Coalesced::Delete(path("/a")), Coalesced::Create(path("/b"))]
        );
    }

    #[test]
    fn duplicate_cookie_does_not_guess() {
        let mut pairer = RenamePairer::new();
        pairer.moved_from(5, path("/first"));
        pairer.moved_from(5, path("/second"));
        pairer.moved_to(5, path("/dest"));
        assert_eq!(
            pairer.finish(),
            vec![
                Coalesced::Delete(path("/first")),
                Coalesced::Rename {
                    from: path("/second"),
                    to: path("/dest"),
                },
            ]
        );
    }

    #[test]
    fn independent_pairs_are_all_reported() {
        let mut pairer = RenamePairer::new();
        pairer.moved_from(1, path("/a"));
        pairer.moved_from(2, path("/b"));
        pairer.moved_to(2, path("/b2"));
        pairer.moved_to(1, path("/a2"));
        assert_eq!(
            pairer.finish(),
            vec![
                Coalesced::Rename {
                    from: path("/b"),
                    to: path("/b2"),
                },
                Coalesced::Rename {
                    from: path("/a"),
                    to: path("/a2"),
                },
            ]
        );
    }
}

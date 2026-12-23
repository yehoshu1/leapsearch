//! End-to-end prototype test for the per-root inotify monitor.
//!
//! Kernel queue overflow is not forced here: it needs a privileged change to
//! `fs.inotify.max_queued_events`, and the decoder already covers a synthetic
//! overflow event in its unit tests. To try it manually, lower the limit
//! (`sudo sysctl fs.inotify.max_queued_events=16`), generate many events
//! without reading, and observe `EventKind::QueueOverflow` with `wd == -1`.
//!
//! Every wait is bounded by a deadline, and watches are released when
//! `InotifyRoot` is dropped, so the tests neither hang nor leak.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use leapsearch_monitor::coalesce::{Coalesced, DirtySet, PathEvent, RenamePairer};
use leapsearch_monitor::event::{DecodedEvent, EventKind};
use leapsearch_monitor::inotify::{InotifyRoot, default_watch_mask};
use leapsearch_monitor::watch_table::WatchTable;
use tempfile::TempDir;

/// Upper bound for any single wait.
const DEADLINE: Duration = Duration::from_secs(5);
/// How long one `read_events` call blocks before the loop checks its deadline.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// A temp tree plus an inotify instance watching it.
struct Fixture {
    // Declared first so the descriptor (and its watches) closes before the
    // temp directory is removed.
    monitor: InotifyRoot,
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("create temp dir");
        let monitor = InotifyRoot::new(dir.path()).expect("create inotify root");
        Self { monitor, dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Installs recursive watches on the whole temp tree.
    fn watch_recursively(&mut self) {
        let root = self.root().to_path_buf();
        self.monitor.add_watch_recursive(&root).unwrap();
    }

    fn read(&mut self, timeout: Duration) -> Vec<DecodedEvent> {
        self.monitor
            .read_events(timeout)
            .expect("read inotify events")
    }

    /// Reads events until `done` accepts everything seen so far, or panics
    /// after [`DEADLINE`]. Never assumes one kernel event per operation.
    fn wait_for(&mut self, mut done: impl FnMut(&[DecodedEvent]) -> bool) -> Vec<DecodedEvent> {
        let deadline = Instant::now() + DEADLINE;
        let mut events = Vec::new();
        while Instant::now() < deadline {
            events.extend(self.read(READ_TIMEOUT));
            if done(&events) {
                return events;
            }
        }
        panic!("timed out waiting for events; collected: {events:#?}");
    }
}

/// Resolves an event's entry name against the directory of its watch.
fn event_path(table: &WatchTable, event: &DecodedEvent) -> Option<PathBuf> {
    let name = event.name.as_deref()?;
    let mut path = table.get(event.wd)?.path.clone();
    path.push(OsStr::from_bytes(name));
    Some(path)
}

/// Net dirty-set outcome for the non-move events in `events`.
fn dirty_outcomes(table: &WatchTable, events: &[DecodedEvent]) -> Vec<Coalesced> {
    let mut dirty = DirtySet::new();
    for event in events {
        let Some(path) = event_path(table, event) else {
            continue;
        };
        match event.kind {
            EventKind::Create => dirty.apply(PathEvent::Create(path)),
            EventKind::Modify => dirty.apply(PathEvent::Modify(path)),
            EventKind::CloseWrite => dirty.apply(PathEvent::CloseWrite(path)),
            EventKind::Attrib => dirty.apply(PathEvent::Attrib(path)),
            EventKind::Delete => dirty.apply(PathEvent::Delete(path)),
            _ => {}
        }
    }
    dirty.drain()
}

/// Rename-pairing outcome for the move events in `events`.
fn rename_outcomes(table: &WatchTable, events: &[DecodedEvent]) -> Vec<Coalesced> {
    let mut pairer = RenamePairer::new();
    for event in events {
        let Some(path) = event_path(table, event) else {
            continue;
        };
        match event.kind {
            EventKind::MovedFrom { cookie } => pairer.moved_from(cookie, path),
            EventKind::MovedTo { cookie } => pairer.moved_to(cookie, path),
            _ => {}
        }
    }
    pairer.finish()
}

/// Drains the events produced by setting up a file, so later assertions only
/// see the operation under test.
fn drain_setup(fixture: &mut Fixture, path: &Path) {
    let name = path.file_name().unwrap().as_bytes().to_vec();
    fixture.wait_for(|events| {
        events.iter().any(|event| {
            matches!(event.kind, EventKind::CloseWrite) && event.name.as_deref() == Some(&name)
        })
    });
}

#[test]
fn recursive_watch_covers_real_directories_only() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::create_dir(root.join("c")).unwrap();
    symlink(root.join("a"), root.join("link")).unwrap();

    let mut monitor = InotifyRoot::new(root).unwrap();
    monitor.add_watch_recursive(root).unwrap();

    let watched: Vec<PathBuf> = monitor.watched_dirs().map(Path::to_path_buf).collect();
    assert_eq!(watched.len(), 4, "root, a, a/b, c: {watched:?}");
    for expected in [
        root.to_path_buf(),
        root.join("a"),
        root.join("a/b"),
        root.join("c"),
    ] {
        assert!(
            watched.contains(&expected),
            "missing {expected:?} in {watched:?}"
        );
    }
    assert!(
        !watched.contains(&root.join("link")),
        "symlinked directory must be skipped: {watched:?}"
    );
}

#[test]
fn create_modify_close_coalesce_to_one_upsert() {
    let mut fixture = Fixture::new();
    fixture.watch_recursively();

    let file = fixture.root().join("notes.txt");
    fs::write(&file, b"hello").unwrap();
    let events = fixture.wait_for(|events| {
        events.iter().any(|event| {
            matches!(event.kind, EventKind::CloseWrite)
                && event.name.as_deref() == Some(b"notes.txt")
        })
    });

    assert_eq!(
        dirty_outcomes(fixture.monitor.watch_table(), &events),
        vec![Coalesced::Upsert(file)]
    );
}

#[test]
fn delete_file_coalesces_to_delete() {
    let mut fixture = Fixture::new();
    fixture.watch_recursively();

    let file = fixture.root().join("doomed.txt");
    fs::write(&file, b"x").unwrap();
    drain_setup(&mut fixture, &file);
    fs::remove_file(&file).unwrap();

    let events = fixture.wait_for(|events| {
        events.iter().any(|event| {
            matches!(event.kind, EventKind::Delete) && event.name.as_deref() == Some(b"doomed.txt")
        })
    });
    assert_eq!(
        dirty_outcomes(fixture.monitor.watch_table(), &events),
        vec![Coalesced::Delete(file)]
    );
}

#[test]
fn rename_within_tree_pairs_cookie() {
    let mut fixture = Fixture::new();
    fixture.watch_recursively();

    let from = fixture.root().join("from.txt");
    let to = fixture.root().join("to.txt");
    fs::write(&from, b"x").unwrap();
    drain_setup(&mut fixture, &from);
    fs::rename(&from, &to).unwrap();

    let events = fixture.wait_for(|events| {
        let has_from = events
            .iter()
            .any(|event| matches!(event.kind, EventKind::MovedFrom { .. }));
        let has_to = events
            .iter()
            .any(|event| matches!(event.kind, EventKind::MovedTo { .. }));
        has_from && has_to
    });

    assert_eq!(
        rename_outcomes(fixture.monitor.watch_table(), &events),
        vec![Coalesced::Rename { from, to }]
    );
}

#[test]
fn rename_out_of_tree_becomes_delete() {
    let outside = TempDir::new().unwrap();
    let mut fixture = Fixture::new();
    fixture.watch_recursively();

    let from = fixture.root().join("leaving.txt");
    fs::write(&from, b"x").unwrap();
    drain_setup(&mut fixture, &from);
    fs::rename(&from, outside.path().join("leaving.txt")).unwrap();

    // Only IN_MOVED_FROM arrives on this descriptor: the destination is not
    // watched, so the pair stays unmatched.
    let events = fixture.wait_for(|events| {
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::MovedFrom { .. }))
    });
    assert_eq!(
        rename_outcomes(fixture.monitor.watch_table(), &events),
        vec![Coalesced::Delete(from)]
    );
}

#[test]
fn renamed_directory_keeps_its_watch_and_deletion_removes_it() {
    let mut fixture = Fixture::new();
    let dir = fixture.root().join("dir");
    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fixture.watch_recursively();

    let sub_wd = fixture
        .monitor
        .watch_table()
        .find_by_path(&sub)
        .expect("watch for sub");

    // Moving a watched directory within the root: the watch follows the
    // inode, and the parent watch reports the paired rename.
    let renamed = fixture.root().join("dir2");
    fs::rename(&dir, &renamed).unwrap();
    let events = fixture.wait_for(|events| {
        let has_from = events
            .iter()
            .any(|event| matches!(event.kind, EventKind::MovedFrom { .. }));
        let has_to = events
            .iter()
            .any(|event| matches!(event.kind, EventKind::MovedTo { .. }));
        has_from && has_to
    });
    assert_eq!(
        rename_outcomes(fixture.monitor.watch_table(), &events),
        vec![Coalesced::Rename {
            from: dir.clone(),
            to: renamed.clone(),
        }]
    );
    assert!(
        fixture.monitor.watch_table().contains(sub_wd),
        "the watch follows the moved directory"
    );

    // Deleting the moved subtree ends every watch inside it.
    fs::remove_dir_all(&renamed).unwrap();
    fixture.wait_for(|events| {
        events
            .iter()
            .any(|event| event.wd == sub_wd && matches!(event.kind, EventKind::Ignored))
    });
    assert!(
        !fixture.monitor.watch_table().contains(sub_wd),
        "watch must be dropped after IN_IGNORED"
    );
    assert!(
        !fixture.monitor.watched_dirs().any(|path| path == sub),
        "stale path must be gone from the table"
    );
}

#[test]
fn new_subdirectory_is_watched_before_it_is_populated() {
    let mut fixture = Fixture::new();
    fixture.watch_recursively();

    let new_dir = fixture.root().join("newdir");
    fs::create_dir(&new_dir).unwrap();
    let creation = fixture.wait_for(|events| {
        events.iter().any(|event| {
            matches!(event.kind, EventKind::Create) && event.name.as_deref() == Some(b"newdir")
        })
    });
    assert_eq!(
        dirty_outcomes(fixture.monitor.watch_table(), &creation),
        vec![Coalesced::Upsert(new_dir.clone())]
    );

    // The coordinator installs the watch before enumerating, so nothing
    // created inside is missed.
    fixture
        .monitor
        .add_watch(&new_dir, default_watch_mask())
        .unwrap();
    let new_dir_wd = fixture
        .monitor
        .watch_table()
        .find_by_path(&new_dir)
        .expect("watch for new directory");

    let child = new_dir.join("child.txt");
    fs::write(&child, b"x").unwrap();
    let events = fixture.wait_for(|events| {
        events.iter().any(|event| {
            event.wd == new_dir_wd
                && matches!(event.kind, EventKind::CloseWrite)
                && event.name.as_deref() == Some(b"child.txt")
        })
    });
    let child_events: Vec<_> = events
        .into_iter()
        .filter(|event| event.wd == new_dir_wd)
        .collect();
    assert_eq!(
        dirty_outcomes(fixture.monitor.watch_table(), &child_events),
        vec![Coalesced::Upsert(child)]
    );
}

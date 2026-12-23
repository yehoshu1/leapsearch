//! Live monitoring and reconciliation tests.
//!
//! These tests exercise real inotify watches on temporary trees: individual
//! event handling converges to a fresh reference traversal, overflow and
//! watch-failure signals degrade coverage and schedule reconciliation,
//! unmount/remount recovers, and crashing after event processing recovers
//! through the journal.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use leapsearch_app::config::{AppConfig, MetadataPolicy, RootConfig};
use leapsearch_app::coordinator::Coordinator;
use leapsearch_app::runtime::RootManager;
use leapsearch_app::status::RootCoverage;
use leapsearch_fs::scan::scan_root;
use leapsearch_types::{CancelToken, FileKind, ObjectId, PathFlags, RootId};

fn config_for_root(root: &Path) -> AppConfig {
    let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
    config.roots = vec![RootConfig::from_raw_path(
        0,
        root.as_os_str().as_encoded_bytes(),
        &[],
    )];
    config
}

fn root_path_config(root: &Path) -> RootConfig {
    RootConfig::from_raw_path(0, root.as_os_str().as_encoded_bytes(), &[])
}

fn join_bytes(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = dir.to_vec();
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::File::create(path).unwrap();
    file.write_all(bytes).unwrap();
}

type RefEntry = (FileKind, u64, u64);

fn reference_entries(root: &Path) -> BTreeMap<Vec<u8>, RefEntry> {
    let cfg = root_path_config(root);
    let options = cfg.scan_options(b"/home/test").unwrap();
    let cancel = CancelToken::new();
    let mut scanned = scan_root(root, &options, &mut |_| {}, &cancel).unwrap();
    let config = config_for_root(root);
    MetadataPolicy::from_settings(&config.indexes).apply_to_scanned(&mut scanned);
    let mut abs_paths: Vec<Vec<u8>> = Vec::with_capacity(scanned.entries.len());
    let mut out = BTreeMap::new();
    for (idx, entry) in scanned.entries.iter().enumerate() {
        let base = match entry.parent {
            None => scanned.path.clone(),
            Some(parent) => abs_paths[parent].clone(),
        };
        let path = join_bytes(&base, &entry.name);
        abs_paths.push(path.clone());
        out.insert(path, (entry.meta.kind, entry.meta.ino, entry.meta.size));
        let _ = idx;
    }
    out
}

fn index_entries(coordinator: &Coordinator) -> BTreeMap<Vec<u8>, (FileKind, u64, u64, ObjectId)> {
    let snapshot = coordinator.snapshot();
    let mut out = BTreeMap::new();
    for (id, entry) in snapshot.paths().iter_live() {
        if entry.flags.contains(PathFlags::ROOT_RECORD) {
            continue;
        }
        let mut path = Vec::new();
        snapshot.reconstruct_path(id, &mut path).unwrap();
        let meta = snapshot.object(entry.object_id).unwrap();
        out.insert(path, (meta.kind, meta.ino, meta.size, entry.object_id));
    }
    out
}

fn converged(coordinator: &Coordinator, root: &Path) -> bool {
    let reference = reference_entries(root);
    let indexed = index_entries(coordinator);
    if reference.len() != indexed.len() {
        return false;
    }
    reference.iter().all(|(path, (kind, ino, size))| {
        indexed
            .get(path)
            .is_some_and(|(ik, iino, isize, _)| ik == kind && iino == ino && isize == size)
    })
}

fn pump_until_converged(coordinator: &mut Coordinator, root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        coordinator.poll_all(Duration::from_millis(15)).unwrap();
        coordinator.tick(Instant::now());
        if converged(coordinator, root) {
            // Drain any final queued events, then confirm stability.
            let _ = coordinator.poll_all(Duration::from_millis(5));
            if converged(coordinator, root) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let reference = reference_entries(root);
    let indexed = index_entries(coordinator);
    for (path, meta) in &reference {
        match indexed.get(path) {
            None => eprintln!("missing: {} {:?}", String::from_utf8_lossy(path), meta),
            Some(found) => {
                if (found.0, found.1, found.2) != *meta {
                    eprintln!(
                        "mismatch: {} ref={:?} idx={:?}",
                        String::from_utf8_lossy(path),
                        meta,
                        (found.0, found.1, found.2)
                    );
                }
            }
        }
    }
    for path in indexed.keys() {
        if !reference.contains_key(path) {
            eprintln!("extra: {}", String::from_utf8_lossy(path));
        }
    }
    false
}

#[test]
fn event_convergence_against_reference_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("dir_a")).unwrap();
    fs::create_dir_all(root.join("dir_b")).unwrap();
    write_file(&root.join("dir_a/file1.txt"), b"one");
    write_file(&root.join("dir_b/keep.txt"), b"keep");
    let outside = temp.path().join("outside_tree");
    fs::create_dir_all(outside.join("sub")).unwrap();
    write_file(&outside.join("sub/out.txt"), b"outside");

    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let manager = RootManager::new(config, home).unwrap();
    let mut coordinator = Coordinator::new(manager);
    coordinator.set_reconcile_intervals(Duration::from_secs(5), Duration::from_millis(100));
    let outcome = coordinator.reconcile_root(RootId(0)).unwrap();
    assert!(!outcome.offline && !outcome.partial);
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
    assert!(converged(&coordinator, &root));

    // Create, modify, nested create, rename file, rename directory, delete.
    write_file(&root.join("dir_a/new.txt"), b"new");
    write_file(
        &root.join("dir_a/file1.txt"),
        b"modified contents with more bytes",
    );
    fs::create_dir_all(root.join("dir_a/nested/deep")).unwrap();
    write_file(&root.join("dir_a/nested/deep/inner.txt"), b"inner");
    fs::rename(root.join("dir_a/new.txt"), root.join("dir_a/renamed.txt")).unwrap();
    fs::rename(root.join("dir_a/nested"), root.join("dir_b/moved_nested")).unwrap();
    fs::remove_file(root.join("dir_b/keep.txt")).unwrap();
    assert!(
        pump_until_converged(&mut coordinator, &root),
        "initial create/modify/rename/delete events should converge"
    );

    // Move a populated directory in from outside, then move one back out.
    fs::rename(&outside, root.join("incoming")).unwrap();
    let moved_out = temp.path().join("moved_out");
    fs::rename(root.join("dir_b/moved_nested"), &moved_out).unwrap();
    assert!(
        pump_until_converged(&mut coordinator, &root),
        "moved-in populated dir and moved-out dir should converge"
    );
    // A file inside the moved-in directory is indexed.
    let incoming_file = join_bytes(
        &join_bytes(
            &join_bytes(root.as_os_str().as_encoded_bytes(), b"incoming"),
            b"sub",
        ),
        b"out.txt",
    );
    assert!(index_entries(&coordinator).contains_key(&incoming_file));

    // Hard links share one object; removing one link keeps the other.
    fs::hard_link(root.join("incoming/sub/out.txt"), root.join("hard.txt")).unwrap();
    assert!(pump_until_converged(&mut coordinator, &root));
    {
        let indexed = index_entries(&coordinator);
        let original = indexed.get(&incoming_file).unwrap().3;
        let hard = indexed
            .get(&join_bytes(
                root.as_os_str().as_encoded_bytes(),
                b"hard.txt",
            ))
            .unwrap()
            .3;
        assert_eq!(original, hard, "hard links must share the object ID");
    }
    fs::remove_file(root.join("hard.txt")).unwrap();
    assert!(pump_until_converged(&mut coordinator, &root));

    // Symlinks are indexed but symlinked directories are never followed.
    symlink("incoming", root.join("link_dir")).unwrap();
    symlink("dir_a/renamed.txt", root.join("link_file")).unwrap();
    assert!(pump_until_converged(&mut coordinator, &root));
    {
        let snapshot = coordinator.snapshot();
        let root_record = snapshot.root(RootId(0)).unwrap();
        let link_dir_name = b"link_dir";
        let link_dir = coordinator
            .manager()
            .writer()
            .child(root_record.root_path_id, link_dir_name)
            .unwrap();
        let entry = snapshot.live_entry(link_dir).unwrap();
        let meta = snapshot.object(entry.object_id).unwrap();
        assert_eq!(meta.kind, FileKind::Symlink);
        assert!(
            coordinator
                .manager()
                .writer()
                .children_of(link_dir)
                .is_empty()
        );
    }

    let status = coordinator.manager().status(RootId(0)).unwrap().clone();
    assert_eq!(status.coverage, RootCoverage::IndexedAndMonitored);
    assert_eq!(status.errors, 0);
    assert_eq!(status.skipped_mounts, 0);
}

#[test]
fn overflow_watch_failure_and_remount_transitions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("sub")).unwrap();
    write_file(&root.join("a.txt"), b"a");
    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let manager = RootManager::new(config.clone(), home.clone()).unwrap();
    let mut coordinator = Coordinator::new(manager);
    coordinator.set_reconcile_intervals(Duration::from_secs(5), Duration::from_millis(20));
    coordinator.reconcile_root(RootId(0)).unwrap();

    // Queue overflow: prior snapshot stays searchable, coverage degrades, and
    // scheduled reconciliation picks up the change.
    write_file(&root.join("b.txt"), b"b");
    coordinator.handle_overflow(RootId(0)).unwrap();
    {
        let status = coordinator.manager().status(RootId(0)).unwrap();
        assert_eq!(status.coverage, RootCoverage::ReconciliationRequired);
        assert!(status.detail.as_deref().unwrap_or("").contains("overflow"));
        let snapshot = coordinator.snapshot();
        assert_eq!(snapshot.live_path_count(), 3, "old snapshot remains intact");
    }
    coordinator
        .tick(Instant::now() + Duration::from_secs(1))
        .into_iter()
        .for_each(|(_, result)| {
            let outcome = result.unwrap();
            assert_eq!(outcome.root_id, RootId(0));
        });
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
    assert!(converged(&coordinator, &root));

    // Watch failure marks partial coverage and schedules reconciliation.
    coordinator.handle_watch_failure(RootId(0), &root.join("sub"));
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::PartiallyMonitored
    );
    coordinator
        .tick(Instant::now() + Duration::from_secs(1))
        .into_iter()
        .for_each(|(_, result)| {
            result.unwrap();
        });
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );

    // Unmount/remount: root disappears (offline), changes occur, then root
    // returns and reconciliation converges.
    let moved = temp.path().join("root_moved");
    fs::rename(&root, &moved).unwrap();
    let offline = coordinator.reconcile_root(RootId(0)).unwrap();
    assert!(offline.offline);
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::Offline
    );
    write_file(&moved.join("during_offline.txt"), b"offline");
    fs::rename(&moved, &root).unwrap();
    let recovered = coordinator.reconcile_root(RootId(0)).unwrap();
    assert!(!recovered.offline && !recovered.partial);
    assert_eq!(
        coordinator.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
    assert!(index_entries(&coordinator).contains_key(&join_bytes(
        root.as_os_str().as_encoded_bytes(),
        b"during_offline.txt"
    )));
}

#[test]
fn root_identity_change_clears_stale_watches_and_reindexes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("old.txt"), b"old");
    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let manager = RootManager::new(config, home).unwrap();
    let mut coordinator = Coordinator::new(manager);
    coordinator.reconcile_root(RootId(0)).unwrap();
    assert!(converged(&coordinator, &root));

    // Replace the root directory with a new inode (mount/remount analogue).
    let old_root = temp.path().join("root_old_inode");
    fs::rename(&root, &old_root).unwrap();
    fs::create_dir(&root).unwrap();
    write_file(&root.join("new.txt"), b"new identity");
    let outcome = coordinator.reconcile_root(RootId(0)).unwrap();
    assert!(!outcome.offline && !outcome.partial);
    assert!(converged(&coordinator, &root));
    let indexed = index_entries(&coordinator);
    assert!(indexed.contains_key(&join_bytes(root.as_os_str().as_encoded_bytes(), b"new.txt")));
    assert!(!indexed.contains_key(&join_bytes(root.as_os_str().as_encoded_bytes(), b"old.txt")));

    // Changes inside the detached old tree no longer affect the index.
    write_file(&old_root.join("ghost.txt"), b"ghost");
    let _ = coordinator.poll_all(Duration::from_millis(10));
    assert!(converged(&coordinator, &root));
}

#[test]
fn crash_after_event_processing_recovers_from_journal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let cache = temp.path().join("cache");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("initial.txt"), b"initial");

    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let manager = RootManager::new(config.clone(), home.clone()).unwrap();
    let mut coordinator = Coordinator::new(manager);
    coordinator.enable_cache(&cache, false).unwrap();
    coordinator.reconcile_root(RootId(0)).unwrap();
    coordinator.checkpoint().unwrap();
    assert!(converged(&coordinator, &root));

    // Apply an event, append its journal frame, then drop the coordinator
    // without a checkpoint to simulate a crash.
    write_file(&root.join("crash.txt"), b"crash data");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut indexed = false;
    while Instant::now() < deadline {
        coordinator.poll_all(Duration::from_millis(20)).unwrap();
        if index_entries(&coordinator).contains_key(&join_bytes(
            root.as_os_str().as_encoded_bytes(),
            b"crash.txt",
        )) {
            indexed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(indexed, "event should be indexed before crash");
    drop(coordinator);

    let (mut recovered, report) = Coordinator::open_recovered(&cache, config, home).unwrap();
    assert!(report.had_snapshot);
    assert!(report.replayed_frames >= 1, "journal frame should replay");
    assert_eq!(
        recovered.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::ReconciliationRequired
    );
    assert!(index_entries(&recovered).contains_key(&join_bytes(
        root.as_os_str().as_encoded_bytes(),
        b"crash.txt"
    )));
    assert!(converged(&recovered, &root));

    // Reconciliation after recovery restores full coverage and monitoring.
    let outcome = recovered.reconcile_root(RootId(0)).unwrap();
    assert!(!outcome.offline && !outcome.partial);
    assert_eq!(
        recovered.manager().status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
    assert!(converged(&recovered, &root));
}

#[test]
fn permission_denied_directory_reports_partial_coverage() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("locked")).unwrap();
    write_file(&root.join("locked/secret.txt"), b"secret");
    write_file(&root.join("open.txt"), b"open");
    let locked = root.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let manager = RootManager::new(config, home).unwrap();
    let mut coordinator = Coordinator::new(manager);
    let outcome = coordinator.reconcile_root(RootId(0)).unwrap();
    // Restore permissions before assertions can panic.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(outcome.partial);
    let status = coordinator.manager().status(RootId(0)).unwrap();
    assert_eq!(status.coverage, RootCoverage::PartiallyMonitored);
    assert!(status.errors >= 1);
    assert!(index_entries(&coordinator).contains_key(&join_bytes(
        root.as_os_str().as_encoded_bytes(),
        b"open.txt"
    )));
}

// Keeps OsString extension import referenced for raw-byte fixture paths.
#[allow(dead_code)]
fn _raw_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

//! Fixture tests for scanning and root indexing.
//!
//! Each test builds a real temporary filesystem tree, scans it through the
//! root manager (or scanner policy), and verifies path reconstruction,
//! hard-link sharing, symlink policy, raw non-UTF-8 names, permission-denied
//! directories, cancellation/progress, and mount-boundary policy.

use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::Write as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use leapsearch_app::config::{AppConfig, RootConfig, from_toml, to_toml};
use leapsearch_app::reconcile::root_record_from_config;
use leapsearch_app::runtime::RootManager;
use leapsearch_app::status::RootCoverage;
use leapsearch_fs::scan::{ScanOptions, scan_root};
use leapsearch_index::{MutationBatch, MutationOp};
use leapsearch_types::{CancelToken, FileKind, PathFlags, PathId, RootId, ScanStats, ValidField};

fn write_file(path: &Path, bytes: &[u8]) {
    let mut file = File::create(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn config_for_root(home: &Path, root_path: &[u8], exclusions: Vec<String>) -> AppConfig {
    let mut config = AppConfig::default_with_home(home.as_os_str().as_encoded_bytes()).unwrap();
    config.roots = vec![RootConfig::from_raw_path(0, root_path, &exclusions)];
    config
}

fn manager_for_root(home: &Path, root_path: &[u8]) -> RootManager {
    let config = config_for_root(home, root_path, Vec::new());
    RootManager::new(config, home.as_os_str().as_encoded_bytes().to_vec()).unwrap()
}

fn reconstruct(manager: &RootManager, id: PathId) -> Vec<u8> {
    let snapshot = manager.snapshot();
    let mut out = Vec::new();
    snapshot.reconstruct_path(id, &mut out).unwrap();
    out
}

fn lookup(manager: &RootManager, root_path_id: PathId, parts: &[&[u8]]) -> PathId {
    let mut current = root_path_id;
    for part in parts {
        current = manager.child(current, part).unwrap_or_else(|| {
            panic!("missing path component {:?}", String::from_utf8_lossy(part))
        });
    }
    current
}

fn root_path_id(manager: &RootManager, root_id: RootId) -> PathId {
    manager
        .writer()
        .roots()
        .iter()
        .find(|record| record.root_id == root_id)
        .unwrap()
        .root_path_id
}

struct RestorePermissions {
    path: PathBuf,
    mode: u32,
}

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, Permissions::from_mode(self.mode));
    }
}

#[test]
fn fixture_indexes_and_reconstructs_tree_hardlinks_symlinks_and_invalid_utf8() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("dir1/deeper")).unwrap();
    write_file(&root.join("alpha.txt"), b"alpha");
    write_file(&root.join("dir1/nested.txt"), b"nested");
    write_file(&root.join("dir1/deeper/inner.txt"), b"inner");
    write_file(&root.join(".hidden.txt"), b"hidden");
    fs::hard_link(root.join("dir1/nested.txt"), root.join("dir1/hardlink.txt")).unwrap();
    symlink("dir1", root.join("link_to_dir")).unwrap();
    symlink("alpha.txt", root.join("link_to_file")).unwrap();

    let bad_name = b"bad\xffname.txt".to_vec();
    let bad_file = root.join(OsString::from_vec(bad_name.clone()));
    write_file(&bad_file, b"invalid utf8 name");

    let root_bytes = root.as_os_str().as_encoded_bytes().to_vec();
    let link_dir_name = "link_to_dir";
    assert!(!root_bytes.is_empty());

    let mut manager = manager_for_root(temp.path(), &root_bytes);
    let cancel = CancelToken::new();
    let mut progress_events: Vec<(RootId, ScanStats)> = Vec::new();
    let mut progress = |root_id: RootId, stats: &ScanStats| {
        progress_events.push((root_id, *stats));
    };
    let summary = manager
        .scan_root(RootId(0), &cancel, &mut progress)
        .unwrap();
    assert!(!summary.cancelled);
    assert_eq!(summary.root_id, RootId(0));
    assert_eq!(
        summary.snapshot_version,
        Some(leapsearch_types::SnapshotVersion(1))
    );
    assert_eq!(summary.entries_indexed, 11, "root record + 10 entries");
    assert_eq!(summary.stats.dirs_visited, 3);
    assert_eq!(summary.stats.symlinks, 2);
    assert_eq!(summary.stats.errors, 0);
    assert_eq!(summary.stats.skipped_mounts, 0);
    assert!(progress_events.len() >= 3);
    assert!(progress_events.iter().all(|(id, _)| *id == RootId(0)));
    let mut previous = ScanStats::default();
    for (_, stats) in &progress_events {
        assert!(stats.dirs_visited >= previous.dirs_visited);
        assert!(stats.entries_seen >= previous.entries_seen);
        previous = *stats;
    }

    let snapshot = manager.snapshot();
    assert_eq!(snapshot.version().0, 1);
    assert_eq!(snapshot.live_path_count(), 11);
    assert_eq!(snapshot.roots().len(), 1);
    let root_id = root_path_id(&manager, RootId(0));
    let root_record = &snapshot.roots()[0];
    assert_eq!(root_record.root_id, RootId(0));
    assert_eq!(root_record.path, root_bytes);
    assert_eq!(root_record.root_path_id, root_id);
    assert_eq!(root_record.exclusions, Vec::<Vec<u8>>::new());

    assert_eq!(reconstruct(&manager, root_id), root_bytes);

    // Every ordinary path reconstructs from raw names.
    let alpha = lookup(&manager, root_id, &[b"alpha.txt"]);
    assert_eq!(
        reconstruct(&manager, alpha),
        join(&root_bytes, b"alpha.txt")
    );
    let dir1 = lookup(&manager, root_id, &[b"dir1"]);
    assert_eq!(reconstruct(&manager, dir1), join(&root_bytes, b"dir1"));
    let nested = lookup(&manager, root_id, &[b"dir1", b"nested.txt"]);
    assert_eq!(
        reconstruct(&manager, nested),
        join(&join(&root_bytes, b"dir1"), b"nested.txt")
    );
    let deeper = lookup(&manager, root_id, &[b"dir1", b"deeper"]);
    let inner = lookup(&manager, root_id, &[b"dir1", b"deeper", b"inner.txt"]);
    assert_eq!(
        reconstruct(&manager, deeper),
        join(&join(&root_bytes, b"dir1"), b"deeper")
    );
    assert_eq!(
        reconstruct(&manager, inner),
        join(&join(&join(&root_bytes, b"dir1"), b"deeper"), b"inner.txt")
    );
    assert!(manager.child(root_id, b".hidden.txt").is_some());

    // Hard links share one object record.
    let hardlink = lookup(&manager, root_id, &[b"dir1", b"hardlink.txt"]);
    let nested_entry = snapshot.live_entry(nested).unwrap();
    let hardlink_entry = snapshot.live_entry(hardlink).unwrap();
    assert_eq!(nested_entry.object_id, hardlink_entry.object_id);
    let shared = snapshot.object(nested_entry.object_id).unwrap();
    assert_eq!(shared.kind, FileKind::File);
    assert_eq!(
        shared.ino,
        fs::metadata(root.join("dir1/nested.txt")).unwrap().ino()
    );
    assert!(shared.has(ValidField::KIND));
    assert!(shared.has(ValidField::FS_ID));

    // Symlinks are indexed as symlinks and never descended into.
    let link_dir = lookup(&manager, root_id, &[link_dir_name.as_bytes()]);
    let link_dir_entry = snapshot.live_entry(link_dir).unwrap();
    let link_dir_object = snapshot.object(link_dir_entry.object_id).unwrap();
    assert_eq!(link_dir_object.kind, FileKind::Symlink);
    assert!(
        snapshot
            .entry(link_dir)
            .unwrap()
            .flags
            .contains(PathFlags::KIND_SYMLINK)
    );
    assert!(manager.writer().children_of(link_dir).is_empty());
    assert_eq!(
        reconstruct(&manager, link_dir),
        join(&root_bytes, link_dir_name.as_bytes())
    );
    assert!(manager.child(link_dir, b"nested.txt").is_none());
    let link_file = lookup(&manager, root_id, &[b"link_to_file"]);
    assert_eq!(
        snapshot
            .object(snapshot.live_entry(link_file).unwrap().object_id)
            .unwrap()
            .kind,
        FileKind::Symlink
    );

    // Invalid UTF-8 filename bytes are preserved verbatim.
    let bad = lookup(&manager, root_id, &[bad_name.as_slice()]);
    let bad_entry = snapshot.live_entry(bad).unwrap();
    assert!(bad_entry.flags.contains(PathFlags::NAME_INVALID_UTF8));
    assert_eq!(snapshot.name_bytes(bad_entry).unwrap(), bad_name.as_slice());
    assert_eq!(reconstruct(&manager, bad), join(&root_bytes, &bad_name));
    assert!(!nested_entry.flags.contains(PathFlags::NAME_INVALID_UTF8));

    let status = manager.status(RootId(0)).unwrap();
    assert_eq!(status.coverage, RootCoverage::IndexedAndMonitored);
    assert_eq!(status.entries_indexed, 11);
    let engine = manager.engine_status();
    assert_eq!(engine.snapshot_version.0, 1);
    assert_eq!(engine.roots.len(), 1);

    // Removing one hard link leaves the other link and shared object intact.
    let batch = MutationBatch {
        ops: vec![MutationOp::RemovePath { path_id: hardlink }],
    };
    assert_eq!(manager.commit_batch(&batch).unwrap().0, 2);
    let after_remove = manager.snapshot();
    assert!(after_remove.live_entry(hardlink).is_none());
    let nested_after = after_remove.live_entry(nested).unwrap();
    assert_eq!(nested_after.object_id, nested_entry.object_id);
    assert_eq!(
        after_remove.object(nested_after.object_id).unwrap().ino,
        shared.ino
    );
    assert_eq!(
        reconstruct(&manager, nested),
        join(&join(&root_bytes, b"dir1"), b"nested.txt")
    );
}

#[test]
fn rescan_replaces_root_atomically_and_preserves_old_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    write_file(&root.join("old.txt"), b"old");
    let root_bytes = root.as_os_str().as_encoded_bytes().to_vec();
    let mut manager = manager_for_root(temp.path(), &root_bytes);
    let cancel = CancelToken::new();
    manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    let old_snapshot = manager.snapshot();
    let old_root_path = root_path_id(&manager, RootId(0));
    let old_entry = lookup(&manager, old_root_path, &[b"old.txt"]);

    fs::remove_file(root.join("old.txt")).unwrap();
    write_file(&root.join("new.txt"), b"new");
    let summary = manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    assert_eq!(summary.snapshot_version.map(|v| v.0), Some(2));
    let new_root_path = root_path_id(&manager, RootId(0));
    assert_ne!(new_root_path, old_root_path);
    let new_snapshot = manager.snapshot();
    assert!(new_snapshot.live_entry(old_root_path).is_none());
    assert!(new_snapshot.live_entry(old_entry).is_none());
    assert!(manager.child(new_root_path, b"old.txt").is_none());
    let new_entry = lookup(&manager, new_root_path, &[b"new.txt"]);
    assert!(new_snapshot.live_entry(new_entry).is_some());
    assert_eq!(new_snapshot.live_path_count(), 2);
    assert_eq!(new_snapshot.roots().len(), 1);

    // The old snapshot still reconstructs the old tree, proving immutability.
    let mut old_path = Vec::new();
    old_snapshot
        .reconstruct_path(old_entry, &mut old_path)
        .unwrap();
    assert_eq!(old_path, join(&root_bytes, b"old.txt"));
    assert!(old_snapshot.live_entry(old_entry).is_some());
    assert!(new_snapshot.live_entry(old_entry).is_none());
}

#[test]
fn long_root_path_over_255_bytes_and_non_utf8_root_path() {
    let temp = tempfile::tempdir().unwrap();

    // Root absolute path longer than NAME_MAX, stored in the root record.
    let long_root = temp.path().join("a".repeat(120)).join("b".repeat(120));
    fs::create_dir_all(&long_root).unwrap();
    write_file(&long_root.join("inside.txt"), b"inside");
    let long_bytes = long_root.as_os_str().as_encoded_bytes().to_vec();
    assert!(long_bytes.len() > 255);
    let mut manager = manager_for_root(temp.path(), &long_bytes);
    let cancel = CancelToken::new();
    manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    let root_id = root_path_id(&manager, RootId(0));
    assert_eq!(reconstruct(&manager, root_id), long_bytes);
    let inside = lookup(&manager, root_id, &[b"inside.txt"]);
    assert_eq!(
        reconstruct(&manager, inside),
        join(&long_bytes, b"inside.txt")
    );

    // Root path containing non-UTF-8 bytes round-trips through path_hex.
    let raw_name = b"rawroot\xff".to_vec();
    let raw_root = temp.path().join(OsString::from_vec(raw_name.clone()));
    fs::create_dir(&raw_root).unwrap();
    write_file(&raw_root.join("x.txt"), b"x");
    let raw_root_bytes = raw_root.as_os_str().as_encoded_bytes().to_vec();
    assert!(std::str::from_utf8(&raw_root_bytes).is_err());

    let mut config = config_for_root(temp.path(), &raw_root_bytes, Vec::new());
    assert!(config.roots[0].path.is_none());
    assert!(config.roots[0].path_hex.is_some());
    let encoded = to_toml(&config).unwrap();
    let decoded = from_toml(&encoded).unwrap();
    assert_eq!(decoded.roots[0].raw_path().unwrap(), raw_root_bytes);
    config = decoded;
    let mut manager =
        RootManager::new(config, temp.path().as_os_str().as_encoded_bytes().to_vec()).unwrap();
    manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    let root_id = root_path_id(&manager, RootId(0));
    assert_eq!(reconstruct(&manager, root_id), raw_root_bytes);
    assert_eq!(manager.snapshot().roots()[0].path, raw_root_bytes);
    let child = lookup(&manager, root_id, &[b"x.txt"]);
    assert_eq!(
        reconstruct(&manager, child),
        join(&raw_root_bytes, b"x.txt")
    );
}

#[test]
fn permission_denied_directory_is_indexed_incomplete_and_siblings_continue() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("locked")).unwrap();
    fs::create_dir_all(root.join("sibling")).unwrap();
    write_file(&root.join("ok.txt"), b"ok");
    write_file(&root.join("locked/secret.txt"), b"secret");
    write_file(&root.join("sibling/after.txt"), b"after");

    let locked = root.join("locked");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePermissions {
        path: locked.clone(),
        mode: 0o755,
    };
    if rustix::process::geteuid().is_root() {
        return;
    }

    let root_bytes = root.as_os_str().as_encoded_bytes().to_vec();
    let mut manager = manager_for_root(temp.path(), &root_bytes);
    let cancel = CancelToken::new();
    let summary = manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    assert!(!summary.cancelled);
    assert!(summary.stats.errors >= 1);

    let root_id = root_path_id(&manager, RootId(0));
    assert_eq!(
        reconstruct(&manager, lookup(&manager, root_id, &[b"ok.txt"])),
        join(&root_bytes, b"ok.txt")
    );
    assert_eq!(
        reconstruct(
            &manager,
            lookup(&manager, root_id, &[b"sibling", b"after.txt"])
        ),
        join(&join(&root_bytes, b"sibling"), b"after.txt")
    );
    let locked_id = lookup(&manager, root_id, &[b"locked"]);
    let snapshot = manager.snapshot();
    let entry = snapshot.live_entry(locked_id).unwrap();
    assert!(entry.flags.contains(PathFlags::META_INCOMPLETE));
    assert!(manager.writer().children_of(locked_id).is_empty());
    let status = manager.status(RootId(0)).unwrap();
    assert_eq!(status.coverage, RootCoverage::PartiallyMonitored);
    assert!(status.entries_indexed >= 3);
    assert_eq!(status.errors, summary.stats.errors);
}

#[test]
fn cancelled_scans_do_not_commit_partial_results_and_progress_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    for name in ["one", "two", "three", "four"] {
        fs::create_dir_all(root.join(name)).unwrap();
        write_file(&root.join(name).join("file.txt"), b"data");
    }
    let root_bytes = root.as_os_str().as_encoded_bytes().to_vec();
    let mut manager = manager_for_root(temp.path(), &root_bytes);

    // Pre-cancelled token stops before enumeration; nothing is committed.
    let pre_cancelled = CancelToken::new();
    pre_cancelled.cancel();
    let mut pre_events = 0usize;
    let summary = manager
        .scan_root(RootId(0), &pre_cancelled, &mut |_, _| pre_events += 1)
        .unwrap();
    assert!(summary.cancelled);
    assert_eq!(summary.snapshot_version, None);
    assert_eq!(summary.root_path_id, None);
    assert_eq!(
        pre_events, 1,
        "progress is emitted once before cancellation"
    );
    assert_eq!(manager.snapshot().live_path_count(), 0);
    assert!(manager.writer().roots().is_empty());
    let status = manager.status(RootId(0)).unwrap();
    assert!(status.cancelled);
    assert_eq!(status.coverage, RootCoverage::Indexing);

    // Cancel from inside the progress callback after a directory completes.
    let cancel = CancelToken::new();
    let mut observed: Vec<ScanStats> = Vec::new();
    let mut progress = |_: RootId, stats: &ScanStats| {
        observed.push(*stats);
        if stats.dirs_visited >= 2 {
            cancel.cancel();
        }
    };
    let summary = manager
        .scan_root(RootId(0), &cancel, &mut progress)
        .unwrap();
    assert!(summary.cancelled);
    assert_eq!(summary.snapshot_version, None);
    assert!(observed.len() >= 2);
    for pair in observed.windows(2) {
        assert!(pair[1].dirs_visited >= pair[0].dirs_visited);
        assert!(pair[1].entries_seen >= pair[0].entries_seen);
    }
    assert!(observed.last().unwrap().entries_seen > 0);
    assert_eq!(manager.snapshot().live_path_count(), 0);
    assert!(manager.writer().roots().is_empty());

    // A fresh token completes the scan and commits the whole tree.
    let fresh = CancelToken::new();
    let mut completed_events = 0usize;
    let summary = manager
        .scan_root(RootId(0), &fresh, &mut |_, _| completed_events += 1)
        .unwrap();
    assert!(!summary.cancelled);
    assert!(summary.snapshot_version.is_some());
    assert_eq!(
        completed_events, 6,
        "initial + root + four child directories"
    );
    assert_eq!(summary.stats.dirs_visited, 5);
    assert_eq!(summary.entries_indexed, 9, "root + 4 dirs + 4 files");
    assert_eq!(manager.snapshot().live_path_count(), 9);
    assert_eq!(
        manager.status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
}

#[test]
fn non_cross_mount_policy_skips_nested_mounts_when_configured() {
    let mount_root = Path::new("/dev");
    let nested_mount = Path::new("/dev/shm");
    if !nested_mount.is_dir() {
        return;
    }
    let root_meta = fs::metadata(mount_root).unwrap();
    let nested_meta = fs::metadata(nested_mount).unwrap();
    if root_meta.dev() == nested_meta.dev() {
        // The test environment does not provide a nested mount under /dev.
        return;
    }

    let root_cfg = RootConfig::from_raw_path(0, b"/dev", &[]);
    let exclusions = root_record_from_config(&root_cfg, b"/home/test").unwrap().1;
    let mut options = ScanOptions {
        cross_mounts: false,
        follow_symlinks: false,
        include_hidden: true,
        exclusions,
        max_depth: 8,
        include_only_files: Vec::new(),
        exclude_files: Default::default(),
    };
    let cancel = CancelToken::new();
    let scanned = scan_root(mount_root, &options, &mut |_| {}, &cancel).unwrap();
    assert!(!scanned.cancelled);
    assert!(scanned.stats.skipped_mounts >= 1);
    let shm_index = scanned
        .entries
        .iter()
        .position(|entry| entry.name == b"shm")
        .expect("/dev/shm entry is present");
    assert!(scanned.entries[shm_index].incomplete);
    assert!(
        scanned
            .entries
            .iter()
            .all(|entry| entry.parent != Some(shm_index)),
        "non-cross-mount scan must not descend into /dev/shm"
    );

    // With cross_mounts enabled the nested mount is opened and descended.
    options.cross_mounts = true;
    let with_cross = scan_root(mount_root, &options, &mut |_| {}, &cancel).unwrap();
    let shm_cross = with_cross
        .entries
        .iter()
        .position(|entry| entry.name == b"shm")
        .expect("/dev/shm entry is present");
    assert!(!with_cross.entries[shm_cross].incomplete);
    assert!(with_cross.stats.dirs_visited > scanned.stats.dirs_visited);
}

fn join(base: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len() + 1 + name.len());
    out.extend_from_slice(base);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

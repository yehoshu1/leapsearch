//! Integration tests: checkpoint, recovery, and root reconciliation.
//!
//! These tests connect the persistence crate's two-slot checkpoint and
//! startup loader with the app root manager so a recovered writer continues
//! from the loaded snapshot and reports reconciliation until roots are
//! rescanned.

use std::fs;
use std::path::Path;

use leapsearch_app::config::{AppConfig, RootConfig};
use leapsearch_app::runtime::RootManager;
use leapsearch_app::status::RootCoverage;
use leapsearch_persist::{
    NoFaults, load_latest, reset_cache, snapshot_a_path, snapshot_b_path, write_checkpoint,
};
use leapsearch_types::{CancelToken, RootId, SnapshotVersion};

fn config_for_root(root: &Path) -> AppConfig {
    let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
    config.roots = vec![RootConfig::from_raw_path(
        0,
        root.as_os_str().as_encoded_bytes(),
        &[],
    )];
    config
}

#[test]
fn recovered_root_manager_preserves_snapshot_and_rescans_on_top_of_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let cache = temp.path().join("cache");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("one.txt"), b"one").unwrap();

    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let mut manager = RootManager::new(config.clone(), home.clone()).unwrap();
    let cancel = CancelToken::new();
    let summary = manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    let version = summary.snapshot_version.unwrap();
    assert_eq!(version, SnapshotVersion(1));

    let snapshot = manager.snapshot();
    let outcome = write_checkpoint(&cache, &snapshot, snapshot.frame_seq(), &NoFaults).unwrap();
    assert!(outcome.bytes_written > 0);

    let report = load_latest(&cache, snapshot.fold_version()).unwrap();
    assert!(report.had_snapshot);
    assert!(!report.reconciliation_required);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.writer.version(), version);
    assert_eq!(report.snapshot.live_path_count(), 2);

    let mut recovered = RootManager::with_writer(config, home, report.writer).unwrap();
    assert_eq!(
        recovered.status(RootId(0)).unwrap().coverage,
        RootCoverage::ReconciliationRequired
    );
    assert_eq!(recovered.snapshot().version(), version);
    assert_eq!(recovered.snapshot().live_path_count(), 2);

    // Reconciliation on the recovered writer replaces the loaded root subtree.
    fs::remove_file(root.join("one.txt")).unwrap();
    fs::write(root.join("two.txt"), b"two").unwrap();
    let rescanned = recovered
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    assert_eq!(rescanned.snapshot_version, Some(SnapshotVersion(2)));
    assert_eq!(recovered.snapshot().live_path_count(), 2);
    assert_eq!(
        recovered.status(RootId(0)).unwrap().coverage,
        RootCoverage::IndexedAndMonitored
    );
    let root_path_id = recovered.writer().roots()[0].root_path_id;
    assert!(recovered.child(root_path_id, b"one.txt").is_none());
    assert!(recovered.child(root_path_id, b"two.txt").is_some());

    // A second checkpoint alternates to the other slot.
    let snapshot = recovered.snapshot();
    let second = write_checkpoint(&cache, &snapshot, snapshot.frame_seq(), &NoFaults).unwrap();
    assert_ne!(second.slot, outcome.slot);
    assert!(snapshot_a_path(&cache).exists());
    assert!(snapshot_b_path(&cache).exists());
}

#[test]
fn reset_cache_returns_startup_to_empty_reconciliation_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let cache = temp.path().join("cache");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file.txt"), b"data").unwrap();

    let config = config_for_root(&root);
    let home = b"/home/test".to_vec();
    let mut manager = RootManager::new(config, home).unwrap();
    let cancel = CancelToken::new();
    manager
        .scan_root(RootId(0), &cancel, &mut |_, _| {})
        .unwrap();
    let snapshot = manager.snapshot();
    write_checkpoint(&cache, &snapshot, snapshot.frame_seq(), &NoFaults).unwrap();
    assert!(snapshot_a_path(&cache).exists());

    reset_cache(&cache).unwrap();
    assert!(!snapshot_a_path(&cache).exists());
    assert!(!snapshot_b_path(&cache).exists());

    let report = load_latest(&cache, snapshot.fold_version()).unwrap();
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
    assert_eq!(report.writer.version(), SnapshotVersion(0));
    assert_eq!(report.snapshot.live_path_count(), 0);
}

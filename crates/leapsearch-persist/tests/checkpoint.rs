mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{
    FaultAt, apply_batch, base_snapshot, has_entry, replay_batch, setup_cache_with_replay_frames,
    write_initial_checkpoint,
};
use leapsearch_persist::format::PersistError;
use leapsearch_persist::journal::{JournalHeader, decode_header};
use leapsearch_persist::recover::{
    FaultPoint, NoFaults, SnapshotSlot, journal_path, load_latest, snapshot_a_path,
    snapshot_b_path, snapshot_tmp_path, write_checkpoint,
};
use leapsearch_persist::snapshot::{decode_snapshot, encode_snapshot};
use leapsearch_types::PathId;

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn journal_base(cache_dir: &Path) -> u64 {
    let bytes = fs::read(journal_path(cache_dir)).unwrap();
    decode_header(&bytes).unwrap().base_frame_seq
}

#[test]
fn checkpoint_alternates_slots_and_resets_journal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    fs::create_dir(&cache).unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();

    let snap1 = base_snapshot(1);
    let out1 = write_checkpoint(&cache, &snap1, 1, &NoFaults).unwrap();
    assert_eq!(out1.slot, SnapshotSlot::A);
    assert_eq!(out1.frame_seq, 1);
    assert_eq!(
        out1.bytes_written,
        fs::metadata(snapshot_a_path(&cache)).unwrap().len()
    );
    assert!(!snapshot_tmp_path(&cache).exists());
    assert_eq!(mode_of(&cache), 0o700);
    assert_eq!(mode_of(&snapshot_a_path(&cache)), 0o600);
    assert_eq!(mode_of(&journal_path(&cache)), 0o600);
    let journal = fs::read(journal_path(&cache)).unwrap();
    assert_eq!(journal.len(), 24);
    assert_eq!(
        decode_header(&journal).unwrap(),
        JournalHeader {
            version: 2,
            base_frame_seq: 2
        }
    );
    let a_snapshot = fs::read(snapshot_a_path(&cache)).unwrap();
    assert_eq!(decode_snapshot(&a_snapshot).unwrap().frame_seq(), 1);

    let snap2 = apply_batch(&snap1, &replay_batch(0), 2);
    let out2 = write_checkpoint(&cache, &snap2, 2, &NoFaults).unwrap();
    assert_eq!(out2.slot, SnapshotSlot::B);
    assert_eq!(out2.frame_seq, 2);
    assert!(!snapshot_tmp_path(&cache).exists());
    // Slot A remains untouched while B is active.
    assert_eq!(fs::read(snapshot_a_path(&cache)).unwrap(), a_snapshot);
    let b_snapshot = fs::read(snapshot_b_path(&cache)).unwrap();
    assert_eq!(decode_snapshot(&b_snapshot).unwrap().frame_seq(), 2);
    assert_eq!(journal_base(&cache), 3);

    let snap3 = apply_batch(&snap2, &replay_batch(1), 3);
    let out3 = write_checkpoint(&cache, &snap3, 3, &NoFaults).unwrap();
    assert_eq!(out3.slot, SnapshotSlot::A);
    assert_eq!(out3.frame_seq, 3);
    assert!(!snapshot_tmp_path(&cache).exists());
    // Slot B is still the previous checkpoint (not overwritten by writing A).
    assert_eq!(fs::read(snapshot_b_path(&cache)).unwrap(), b_snapshot);
    let a_latest = fs::read(snapshot_a_path(&cache)).unwrap();
    assert_ne!(a_latest, a_snapshot);
    assert_eq!(decode_snapshot(&a_latest).unwrap().frame_seq(), 3);
    assert_eq!(journal_base(&cache), 4);

    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A));
    assert!(report.had_snapshot);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 3);
    assert!(!report.reconciliation_required);
    assert!(!report.journal_corrupt);
    assert!(!report.journal_gap);
    assert!(has_entry(&report.snapshot, PathId(0), b"a.txt"));
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed2.txt"));
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed3.txt"));
}

#[test]
fn checkpoint_frame_seq_override_and_journal_reset_base() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    // The snapshot carries a different frame_seq; the explicit one must win.
    let snapshot = base_snapshot(99);
    let outcome = write_checkpoint(&cache, &snapshot, 5, &NoFaults).unwrap();
    assert_eq!(outcome.frame_seq, 5);
    assert_eq!(outcome.slot, SnapshotSlot::A);
    assert_eq!(
        outcome.bytes_written,
        fs::metadata(snapshot_a_path(&cache)).unwrap().len()
    );
    let decoded = decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap()).unwrap();
    assert_eq!(decoded.frame_seq(), 5);
    assert_eq!(decoded.version(), snapshot.version());
    assert_eq!(journal_base(&cache), 6);
}

fn write_encoded(path: &Path, snapshot: &leapsearch_index::IndexSnapshot) {
    fs::write(path, encode_snapshot(snapshot).unwrap()).unwrap();
}

#[test]
fn checkpoint_chooses_inactive_slot() {
    // Only snapshot.b valid -> write snapshot.a.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        write_encoded(&snapshot_b_path(&cache), &base_snapshot(5));
        let outcome = write_checkpoint(&cache, &base_snapshot(6), 6, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::A);
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            6
        );
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_b_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            5
        );
    }
    // Only snapshot.a valid, snapshot.b corrupt -> overwrite snapshot.b.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        write_encoded(&snapshot_a_path(&cache), &base_snapshot(5));
        fs::write(snapshot_b_path(&cache), b"garbage").unwrap();
        let outcome = write_checkpoint(&cache, &base_snapshot(6), 6, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::B);
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_b_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            6
        );
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            5
        );
    }
    // Both valid, B newer -> write A.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        write_encoded(&snapshot_a_path(&cache), &base_snapshot(5));
        write_encoded(&snapshot_b_path(&cache), &base_snapshot(7));
        let outcome = write_checkpoint(&cache, &base_snapshot(8), 8, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::A);
    }
    // Both valid, A newer -> write B.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        write_encoded(&snapshot_a_path(&cache), &base_snapshot(7));
        write_encoded(&snapshot_b_path(&cache), &base_snapshot(5));
        let outcome = write_checkpoint(&cache, &base_snapshot(8), 8, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::B);
    }
    // Tie on frame_seq prefers A as active -> write B.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        write_encoded(&snapshot_a_path(&cache), &base_snapshot(5));
        write_encoded(&snapshot_b_path(&cache), &base_snapshot(5));
        let outcome = write_checkpoint(&cache, &base_snapshot(6), 6, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::B);
    }
    // Both corrupt -> target A.
    {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(snapshot_a_path(&cache), b"junk").unwrap();
        fs::write(snapshot_b_path(&cache), b"junk").unwrap();
        let outcome = write_checkpoint(&cache, &base_snapshot(2), 2, &NoFaults).unwrap();
        assert_eq!(outcome.slot, SnapshotSlot::A);
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            2
        );
    }
}

#[test]
fn faults_before_rename_leave_old_state_intact() {
    let before_rename = [
        FaultPoint::BeforeWrite,
        FaultPoint::AfterWrite,
        FaultPoint::BeforeFsyncFile,
        FaultPoint::AfterFsyncFile,
        FaultPoint::BeforeRename,
    ];
    for point in before_rename {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        setup_cache_with_replay_frames(&cache);
        let old_a = fs::read(snapshot_a_path(&cache)).unwrap();
        let old_journal = fs::read(journal_path(&cache)).unwrap();

        let new_snapshot = apply_batch(&base_snapshot(1), &replay_batch(0), 2);
        let err = write_checkpoint(&cache, &new_snapshot, 2, &FaultAt(point)).unwrap_err();
        assert!(
            matches!(err, PersistError::InjectedFault(p) if p == point),
            "unexpected error for {point:?}: {err}"
        );
        assert!(
            !snapshot_tmp_path(&cache).exists(),
            "tmp left for {point:?}"
        );
        assert!(
            !snapshot_b_path(&cache).exists(),
            "new slot written for {point:?}"
        );
        assert_eq!(fs::read(snapshot_a_path(&cache)).unwrap(), old_a);
        assert_eq!(fs::read(journal_path(&cache)).unwrap(), old_journal);

        let report = load_latest(&cache, 1).unwrap();
        assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A));
        assert_eq!(report.replayed_frames, 3);
        assert_eq!(report.snapshot.frame_seq(), 4);
        assert!(!report.reconciliation_required, "{point:?}");
        for name in [
            &b"a.txt"[..],
            b"bad\xff",
            b"replayed1.txt",
            b"replayed2.txt",
            b"replayed3.txt",
        ] {
            assert!(
                has_entry(&report.snapshot, PathId(0), name),
                "missing {name:?} after {point:?}"
            );
        }
    }
}

#[test]
fn faults_after_rename_recover_new_snapshot_and_skip_old_frames() {
    let before_reset = [
        FaultPoint::AfterRename,
        FaultPoint::BeforeDirFsync,
        FaultPoint::AfterDirFsync,
        FaultPoint::BeforeJournalReset,
    ];
    for point in before_reset {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        setup_cache_with_replay_frames(&cache);
        let old_a = fs::read(snapshot_a_path(&cache)).unwrap();
        let old_journal = fs::read(journal_path(&cache)).unwrap();

        let new_snapshot = apply_batch(&base_snapshot(1), &replay_batch(0), 2);
        let err = write_checkpoint(&cache, &new_snapshot, 2, &FaultAt(point)).unwrap_err();
        assert!(matches!(err, PersistError::InjectedFault(p) if p == point));
        assert!(!snapshot_tmp_path(&cache).exists());
        assert_eq!(fs::read(snapshot_a_path(&cache)).unwrap(), old_a);
        assert_eq!(fs::read(journal_path(&cache)).unwrap(), old_journal);
        assert_eq!(
            decode_snapshot(&fs::read(snapshot_b_path(&cache)).unwrap())
                .unwrap()
                .frame_seq(),
            2
        );

        let report = load_latest(&cache, 1).unwrap();
        assert_eq!(report.snapshot_slot, Some(SnapshotSlot::B), "{point:?}");
        // Frame 2 is already included in the new snapshot and must be skipped;
        // frames 3 and 4 are replayed on top of it.
        assert_eq!(report.replayed_frames, 2, "{point:?}");
        assert_eq!(report.snapshot.frame_seq(), 4);
        assert!(!report.journal_corrupt);
        assert!(!report.journal_gap);
        assert_eq!(report.skipped_tail_bytes, 0);
        assert!(!report.reconciliation_required);
        // Frame 2 was not replayed (would have failed on duplicate object/path ids).
        assert_eq!(report.snapshot.next_path_id(), 6);
        assert_eq!(report.snapshot.next_object_id(), 6);
        for name in [
            &b"a.txt"[..],
            b"bad\xff",
            b"replayed1.txt",
            b"replayed2.txt",
            b"replayed3.txt",
        ] {
            assert!(
                has_entry(&report.snapshot, PathId(0), name),
                "{point:?} {name:?}"
            );
        }
    }
}

#[test]
fn fault_after_journal_reset_keeps_new_snapshot_and_fresh_journal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    setup_cache_with_replay_frames(&cache);
    let old_a = fs::read(snapshot_a_path(&cache)).unwrap();

    let new_snapshot = apply_batch(&base_snapshot(1), &replay_batch(0), 2);
    let err = write_checkpoint(
        &cache,
        &new_snapshot,
        2,
        &FaultAt(FaultPoint::AfterJournalReset),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        PersistError::InjectedFault(FaultPoint::AfterJournalReset)
    ));
    assert!(!snapshot_tmp_path(&cache).exists());
    assert_eq!(fs::read(snapshot_a_path(&cache)).unwrap(), old_a);
    assert_eq!(journal_base(&cache), 3);
    assert_eq!(fs::read(journal_path(&cache)).unwrap().len(), 24);

    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::B));
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 2);
    assert!(!report.reconciliation_required);
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed2.txt"));
}

#[test]
fn initial_checkpoint_uses_slot_a() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("nested").join("cache");
    write_initial_checkpoint(&cache);
    assert!(snapshot_a_path(&cache).exists());
    assert!(!snapshot_b_path(&cache).exists());
    assert!(!snapshot_tmp_path(&cache).exists());
    assert_eq!(mode_of(&cache), 0o700);
    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A));
    assert_eq!(report.snapshot.frame_seq(), 1);
    assert!(report.quarantined.is_empty());
}

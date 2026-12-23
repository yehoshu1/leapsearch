mod common;

use std::fs;
use std::process::Command;

use common::{
    append_frames, apply_batch, base_snapshot, has_entry, path_bytes_for, replay_batch,
    replay_batches, setup_cache_with_replay_frames, write_initial_checkpoint,
};
use leapsearch_persist::format::{PersistError, crc32c};
use leapsearch_persist::journal::{
    JournalHeader, JournalWriter, decode_header, encode_frame, encode_header,
};
use leapsearch_persist::recover::{
    FaultPoint, RecoveryReport, SnapshotSlot, journal_path, load_latest, reset_cache,
    snapshot_a_path, snapshot_b_path, snapshot_tmp_path,
};
use leapsearch_persist::snapshot::{decode_snapshot, encode_snapshot};
use leapsearch_types::PathId;

fn crash_bin() -> &'static str {
    env!("CARGO_BIN_EXE_persist_crash")
}

fn run_crash(
    cache: &std::path::Path,
    mode: &str,
    point: Option<FaultPoint>,
) -> std::process::ExitStatus {
    let mut cmd = Command::new(crash_bin());
    cmd.arg(cache).arg(mode);
    if let Some(point) = point {
        cmd.arg(format!("{point:?}"));
    }
    cmd.status().expect("spawn persist_crash")
}

fn assert_base_entries(report: &RecoveryReport) {
    for name in [&b"a.txt"[..], b"bad\xff"] {
        assert!(
            has_entry(&report.snapshot, PathId(0), name),
            "missing base entry {name:?}"
        );
    }
    assert_eq!(
        path_bytes_for(&report.snapshot, PathId(0), b"a.txt").unwrap(),
        b"/home/test/a.txt"
    );
    assert_eq!(
        path_bytes_for(&report.snapshot, PathId(0), b"bad\xff").unwrap(),
        b"/home/test/bad\xff"
    );
}

fn assert_replayed_entries(report: &RecoveryReport) {
    for k in 0..3 {
        let name = format!("replayed{}.txt", k + 1).into_bytes();
        assert!(
            has_entry(&report.snapshot, PathId(0), &name),
            "missing replayed entry {name:?}"
        );
        let expected = format!("/home/test/replayed{}.txt", k + 1).into_bytes();
        assert_eq!(
            path_bytes_for(&report.snapshot, PathId(0), &name).unwrap(),
            expected
        );
    }
}

#[test]
fn checkpoint_binary_succeeds_without_a_fault_point() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let status = run_crash(&cache, "checkpoint", None);
    assert!(status.success(), "exit status: {status:?}");
    assert!(snapshot_a_path(&cache).exists());
    assert!(!snapshot_b_path(&cache).exists());
    assert!(!snapshot_tmp_path(&cache).exists());
    assert_eq!(
        decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap())
            .unwrap()
            .frame_seq(),
        1
    );
    assert_eq!(
        decode_header(&fs::read(journal_path(&cache)).unwrap()).unwrap(),
        JournalHeader {
            version: 2,
            base_frame_seq: 2
        }
    );
    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A));
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 1);
    assert!(!report.reconciliation_required);
    assert_base_entries(&report);
}

#[test]
fn abort_at_every_fault_point_recovers_consistently() {
    for point in FaultPoint::ALL {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        setup_cache_with_replay_frames(&cache);

        let status = run_crash(&cache, "checkpoint", Some(point));
        assert!(
            !status.success(),
            "child unexpectedly succeeded at {point:?}: {status:?}"
        );

        let report = load_latest(&cache, 1)
            .unwrap_or_else(|err| panic!("load_latest failed after abort at {point:?}: {err}"));

        // Until the journal is reset, slot A remains the selected snapshot and
        // frames 2..4 replay on top of it. A crash after the reset leaves the
        // fresh snapshot and empty journal.
        let expected_replay = if point == FaultPoint::AfterJournalReset {
            0
        } else {
            3
        };
        assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A), "{point:?}");
        assert!(report.had_snapshot, "{point:?}");
        assert_eq!(report.replayed_frames, expected_replay, "{point:?}");
        assert_eq!(
            report.snapshot.frame_seq(),
            1 + expected_replay,
            "{point:?}"
        );
        assert!(!report.journal_corrupt, "{point:?}");
        assert!(!report.journal_gap, "{point:?}");
        assert_eq!(report.skipped_tail_bytes, 0, "{point:?}");
        assert!(!report.reconciliation_required, "{point:?}");
        assert_base_entries(&report);
        if expected_replay == 3 {
            assert_replayed_entries(&report);
        } else {
            assert!(!has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
        }

        if matches!(
            point,
            FaultPoint::AfterRename
                | FaultPoint::BeforeDirFsync
                | FaultPoint::AfterDirFsync
                | FaultPoint::BeforeJournalReset
                | FaultPoint::AfterJournalReset
        ) {
            // Rename happened before the abort, so the inactive slot B holds
            // the new snapshot and the temporary file is gone.
            assert!(!snapshot_tmp_path(&cache).exists(), "{point:?}");
            assert_eq!(
                decode_snapshot(&fs::read(snapshot_b_path(&cache)).unwrap())
                    .unwrap()
                    .frame_seq(),
                1,
                "{point:?}"
            );
        } else {
            // Crashed before publication: the old slot A is intact.
            assert_eq!(
                decode_snapshot(&fs::read(snapshot_a_path(&cache)).unwrap())
                    .unwrap()
                    .frame_seq(),
                1,
                "{point:?}"
            );
        }
    }
}

#[test]
fn append_then_abort_replays_complete_frames() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    write_initial_checkpoint(&cache);

    let status = run_crash(&cache, "append_then_abort", None);
    assert!(!status.success(), "child must abort: {status:?}");

    let journal_bytes = fs::read(journal_path(&cache)).unwrap();
    assert!(journal_bytes.len() > 24);
    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::A));
    assert_eq!(report.replayed_frames, 3);
    assert_eq!(report.snapshot.frame_seq(), 4);
    assert!(!report.journal_corrupt);
    assert!(!report.journal_gap);
    assert_eq!(report.skipped_tail_bytes, 0);
    assert!(!report.reconciliation_required);
    assert_base_entries(&report);
    assert_replayed_entries(&report);
}

#[test]
fn truncated_journal_tail_applies_only_complete_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    setup_cache_with_replay_frames(&cache);
    let originals = fs::read(journal_path(&cache)).unwrap();
    let f2 = encode_frame(2, &replay_batch(0)).unwrap().len();
    let f3 = encode_frame(3, &replay_batch(1)).unwrap().len();
    let f4 = encode_frame(4, &replay_batch(2)).unwrap().len();
    assert_eq!(originals.len(), 24 + f2 + f3 + f4);

    // (truncated length, expected frames replayed)
    let cases = [
        (0, 0),
        (1, 0),
        (23, 0),
        (24, 0),
        (25, 0),
        (24 + f2 - 1, 0),
        (24 + f2, 1),
        (24 + f2 + 1, 1),
        (24 + f2 + 12, 1),
        (24 + f2 + 23, 1),
        (24 + f2 + f3 - 1, 1),
        (24 + f2 + f3, 2),
        (24 + f2 + f3 + 1, 2),
        (24 + f2 + f3 + 23, 2),
        (24 + f2 + f3 + f4 - 1, 2),
    ];
    for (len, expected_frames) in cases {
        fs::write(journal_path(&cache), &originals[..len]).unwrap();
        let report = load_latest(&cache, 1)
            .unwrap_or_else(|err| panic!("load_latest failed for truncation at {len}: {err}"));
        let expected_frame_seq = 1 + expected_frames as u64;
        assert_eq!(
            report.replayed_frames, expected_frames as u64,
            "truncation at {len}"
        );
        assert_eq!(
            report.snapshot.frame_seq(),
            expected_frame_seq,
            "truncation at {len}"
        );
        if len == 0 {
            // An empty file is indistinguishable from a freshly reset journal.
            assert!(!report.journal_corrupt, "truncation at {len}");
            assert_eq!(report.skipped_tail_bytes, 0, "truncation at {len}");
            assert!(!report.reconciliation_required, "truncation at {len}");
        } else if len < 24 {
            assert!(report.journal_corrupt, "truncation at {len}");
            assert_eq!(report.skipped_tail_bytes, len, "truncation at {len}");
            assert!(report.reconciliation_required, "truncation at {len}");
        } else {
            assert!(!report.journal_corrupt, "truncation at {len}");
            assert_eq!(
                report.skipped_tail_bytes,
                len - (24
                    + match expected_frames {
                        0 => 0,
                        1 => f2,
                        2 => f2 + f3,
                        _ => f2 + f3 + f4,
                    }),
                "truncation at {len}"
            );
            assert_eq!(
                report.reconciliation_required,
                len > 24 && report.skipped_tail_bytes > 0,
                "truncation at {len}"
            );
        }
        assert_base_entries(&report);
        for k in 0..expected_frames {
            let name = format!("replayed{}.txt", k + 1).into_bytes();
            assert!(
                has_entry(&report.snapshot, PathId(0), &name),
                "missing {name:?} at truncation {len}"
            );
        }
        if expected_frames < 3 {
            let name = format!("replayed{}.txt", expected_frames + 1).into_bytes();
            assert!(
                !has_entry(&report.snapshot, PathId(0), &name),
                "unexpected {name:?} at truncation {len}"
            );
        }
    }
}

#[test]
fn corrupt_journal_frame_stops_at_valid_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    setup_cache_with_replay_frames(&cache);
    let clean = fs::read(journal_path(&cache)).unwrap();
    let f2 = encode_frame(2, &replay_batch(0)).unwrap().len();
    let f3 = encode_frame(3, &replay_batch(1)).unwrap().len();
    let f4 = encode_frame(4, &replay_batch(2)).unwrap().len();
    let frame3_start = 24 + f2;

    // Flip a byte in frame 3's payload: frame 2 applies, frames 3 and 4 do not.
    let mut flipped = clean.clone();
    flipped[frame3_start + 24] ^= 0xFF;
    fs::write(journal_path(&cache), &flipped).unwrap();
    let report = load_latest(&cache, 1).unwrap();
    assert!(report.journal_corrupt);
    assert!(!report.journal_gap);
    assert_eq!(report.replayed_frames, 1);
    assert_eq!(report.snapshot.frame_seq(), 2);
    assert_eq!(report.skipped_tail_bytes, f3 + f4);
    assert!(report.reconciliation_required);
    assert_base_entries(&report);
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed2.txt"));
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed3.txt"));

    // A flipped header byte discards the whole journal.
    let mut bad_header = clean.clone();
    bad_header[12] ^= 0x01;
    fs::write(journal_path(&cache), &bad_header).unwrap();
    let report = load_latest(&cache, 1).unwrap();
    assert!(report.journal_corrupt);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 1);
    assert_eq!(report.skipped_tail_bytes, bad_header.len());
    assert!(report.reconciliation_required);
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
}

#[test]
fn journal_frame_that_fails_to_apply_stops_replay() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    write_initial_checkpoint(&cache);
    // Framing and CRCs are valid, but the second frame reuses object/path IDs
    // already consumed by the first and therefore fails semantic application.
    append_frames(&cache, 2, &[replay_batch(0), replay_batch(0)]);

    let report = load_latest(&cache, 1).unwrap();
    assert!(report.journal_corrupt);
    assert!(!report.journal_gap);
    assert_eq!(report.replayed_frames, 1);
    assert_eq!(report.snapshot.frame_seq(), 2);
    assert_eq!(report.skipped_tail_bytes, 0);
    assert!(report.reconciliation_required);
    assert_base_entries(&report);
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed2.txt"));
}

#[test]
fn empty_cache_yields_empty_index_requiring_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let report = load_latest(dir.path(), 1).unwrap();
    assert!(report.snapshot_slot.is_none());
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
    assert!(!report.journal_corrupt);
    assert!(!report.journal_gap);
    assert!(!report.fold_version_mismatch);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.skipped_tail_bytes, 0);
    assert_eq!(report.snapshot.frame_seq(), 0);
    assert_eq!(report.snapshot.fold_version(), 1);
    assert_eq!(report.snapshot.next_path_id(), 0);
    assert_eq!(report.snapshot.next_object_id(), 0);
    assert!(report.snapshot.paths().is_empty());
    assert!(report.snapshot.objects().is_empty());
    assert!(report.snapshot.roots().is_empty());
    assert!(report.quarantined.is_empty());

    // A missing cache directory behaves the same way (no snapshot found).
    let missing = dir.path().join("does-not-exist");
    let report = load_latest(&missing, 1).unwrap();
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
}

#[test]
fn corrupt_slots_are_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(snapshot_a_path(&cache), b"not a snapshot").unwrap();
    fs::write(snapshot_b_path(&cache), b"also not a snapshot").unwrap();

    let report = load_latest(&cache, 1).unwrap();
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
    assert!(report.snapshot_slot.is_none());
    assert!(report.snapshot.paths().is_empty());
    let a_quarantine = cache.join("snapshot.a.corrupt");
    let b_quarantine = cache.join("snapshot.b.corrupt");
    assert_eq!(
        report.quarantined,
        vec![a_quarantine.clone(), b_quarantine.clone()]
    );
    assert_eq!(fs::read(&a_quarantine).unwrap(), b"not a snapshot");
    assert_eq!(fs::read(&b_quarantine).unwrap(), b"also not a snapshot");
    assert!(!snapshot_a_path(&cache).exists());
    assert!(!snapshot_b_path(&cache).exists());
}

#[test]
fn valid_slot_loads_while_corrupt_slot_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    write_initial_checkpoint(&cache); // snapshot.a valid, frame_seq 1
    let snapshot_b = apply_batch(&base_snapshot(1), &replay_batch(0), 2);
    fs::write(
        snapshot_b_path(&cache),
        encode_snapshot(&snapshot_b).unwrap(),
    )
    .unwrap();
    // Corrupt slot A; slot B (frame_seq 2) is newer and valid.
    fs::write(snapshot_a_path(&cache), b"garbage").unwrap();

    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::B));
    assert!(report.had_snapshot);
    assert_eq!(report.snapshot.frame_seq(), 2);
    assert!(!report.reconciliation_required);
    assert_eq!(report.quarantined, vec![cache.join("snapshot.a.corrupt")]);
    assert!(cache.join("snapshot.a.corrupt").exists());
    assert_base_entries(&report);
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
}

#[test]
fn unsupported_snapshot_version_is_quarantined_as_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    fs::create_dir_all(&cache).unwrap();
    let mut encoded = encode_snapshot(&base_snapshot(1)).unwrap();
    // Patch format version (bytes 8..12) and repair the header CRC.
    encoded[8..12].copy_from_slice(&99u32.to_le_bytes());
    let header_crc = crc32c(&encoded[..68]);
    encoded[68..72].copy_from_slice(&header_crc.to_le_bytes());
    fs::write(snapshot_a_path(&cache), &encoded).unwrap();

    let report = load_latest(&cache, 1).unwrap();
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
    assert_eq!(
        report.quarantined,
        vec![cache.join("snapshot.a.unsupported")]
    );
    let quarantined = fs::read(cache.join("snapshot.a.unsupported")).unwrap();
    assert_eq!(quarantined, encoded);
    assert!(!snapshot_a_path(&cache).exists());

    // Quarantine the unsupported slot while still loading a valid B slot.
    let valid = encode_snapshot(&base_snapshot(3)).unwrap();
    fs::write(snapshot_b_path(&cache), &valid).unwrap();
    fs::write(snapshot_a_path(&cache), &encoded).unwrap();
    let report = load_latest(&cache, 1).unwrap();
    assert_eq!(report.snapshot_slot, Some(SnapshotSlot::B));
    assert!(report.had_snapshot);
    assert_eq!(report.snapshot.frame_seq(), 3);
    assert_eq!(
        report.quarantined,
        vec![cache.join("snapshot.a.unsupported")]
    );
    assert!(cache.join("snapshot.a.unsupported").exists());
}

#[test]
fn fold_version_mismatch_is_flagged_and_updated() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let original = setup_cache_with_replay_frames(&cache);
    assert_eq!(original.fold_version(), 1);

    let matching = load_latest(&cache, 1).unwrap();
    assert!(!matching.fold_version_mismatch);
    assert_eq!(matching.snapshot.fold_version(), 1);

    let report = load_latest(&cache, 7).unwrap();
    assert!(report.fold_version_mismatch);
    assert_eq!(report.snapshot.fold_version(), 7);
    assert_eq!(report.writer.fold_version(), 7);
    assert!(!report.reconciliation_required);
    assert_eq!(report.replayed_frames, 3);
    assert_base_entries(&report);
    assert_replayed_entries(&report);
}

#[test]
fn journal_gap_skips_frames_and_requires_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    write_initial_checkpoint(&cache);

    // Header base 5 against snapshot frame_seq 1 is a gap even with no frames.
    {
        let mut writer = JournalWriter::create(&journal_path(&cache), 5).unwrap();
        assert_eq!(writer.append_frame(&replay_batch(0)).unwrap(), 5);
        writer.sync_all().unwrap();
    }
    let report = load_latest(&cache, 1).unwrap();
    assert!(report.journal_gap);
    assert!(!report.journal_corrupt);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 1);
    assert!(report.reconciliation_required);
    assert_base_entries(&report);
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));

    // Header base 2 but the first frame is sequence 4: the gap stops replay.
    {
        let mut bytes = encode_header(2);
        bytes.extend_from_slice(&encode_frame(4, &replay_batches()[0]).unwrap());
        fs::write(journal_path(&cache), bytes).unwrap();
    }
    let report = load_latest(&cache, 1).unwrap();
    assert!(report.journal_gap);
    assert!(!report.journal_corrupt);
    assert_eq!(report.replayed_frames, 0);
    assert_eq!(report.snapshot.frame_seq(), 1);
    assert!(report.reconciliation_required);
    assert!(!has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));

    // Subsequent valid frames are contiguous again and replay cleanly.
    fs::write(journal_path(&cache), encode_header(2)).unwrap();
    append_frames(&cache, 2, &[replay_batch(0)]);
    let report = load_latest(&cache, 1).unwrap();
    assert!(!report.journal_gap);
    assert!(!report.journal_corrupt);
    assert_eq!(report.replayed_frames, 1);
    assert_eq!(report.snapshot.frame_seq(), 2);
    assert!(!report.reconciliation_required);
    assert!(has_entry(&report.snapshot, PathId(0), b"replayed1.txt"));
}

#[test]
fn reset_cache_removes_only_known_cache_files() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    setup_cache_with_replay_frames(&cache);
    fs::write(snapshot_b_path(&cache), b"stale b").unwrap();
    fs::write(snapshot_tmp_path(&cache), b"stale tmp").unwrap();
    let keep = cache.join("config.toml");
    fs::write(&keep, b"keep = true\n").unwrap();
    let unrelated = cache.join("other.bin");
    fs::write(&unrelated, b"unrelated").unwrap();

    reset_cache(&cache).unwrap();
    assert!(!snapshot_a_path(&cache).exists());
    assert!(!snapshot_b_path(&cache).exists());
    assert!(!snapshot_tmp_path(&cache).exists());
    assert!(!journal_path(&cache).exists());
    assert_eq!(fs::read(&keep).unwrap(), b"keep = true\n");
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");

    // Idempotent, including when nothing exists at all.
    reset_cache(&cache).unwrap();
    let missing = dir.path().join("missing");
    reset_cache(&missing).unwrap();

    // After reset the cache loads as an empty, unreconciled index.
    let report = load_latest(&cache, 1).unwrap();
    assert!(!report.had_snapshot);
    assert!(report.reconciliation_required);
    assert!(report.snapshot.paths().is_empty());
}

#[test]
fn persist_error_is_exposed_for_injection() {
    let err = PersistError::InjectedFault(FaultPoint::BeforeWrite);
    assert!(err.is_injected());
    assert!(err.to_string().contains("BeforeWrite"));
    let _ = base_snapshot(1);
}

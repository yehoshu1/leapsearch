//! Atomic two-slot checkpoints and startup crash recovery.
//!
//! `snapshot.a` and `snapshot.b` alternate so the newest valid snapshot is
//! never overwritten in place. A checkpoint writes `snapshot.tmp`, fsyncs it,
//! renames it into the inactive slot, fsyncs the cache directory and only
//! then resets `journal.log` to continue after the snapshot's frame sequence.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use leapsearch_index::{IndexSnapshot, IndexWriter};

use crate::format::PersistError;
use crate::journal::{encode_header, read_journal};
use crate::snapshot::{decode_snapshot, encode_snapshot_at};

/// Points at which a test fault injector can interrupt persistence work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPoint {
    /// Before writing the temporary snapshot file.
    BeforeWrite,
    /// After writing the temporary snapshot file.
    AfterWrite,
    /// Before fsyncing the temporary snapshot file.
    BeforeFsyncFile,
    /// After fsyncing the temporary snapshot file.
    AfterFsyncFile,
    /// Before renaming the temporary file into the inactive slot.
    BeforeRename,
    /// After renaming the temporary file into the inactive slot.
    AfterRename,
    /// Before fsyncing the cache directory.
    BeforeDirFsync,
    /// After fsyncing the cache directory.
    AfterDirFsync,
    /// Before resetting the journal after the checkpoint is durable.
    BeforeJournalReset,
    /// After resetting the journal.
    AfterJournalReset,
}

impl FaultPoint {
    /// Every injection point in protocol order.
    pub const ALL: [Self; 10] = [
        Self::BeforeWrite,
        Self::AfterWrite,
        Self::BeforeFsyncFile,
        Self::AfterFsyncFile,
        Self::BeforeRename,
        Self::AfterRename,
        Self::BeforeDirFsync,
        Self::AfterDirFsync,
        Self::BeforeJournalReset,
        Self::AfterJournalReset,
    ];
}

impl fmt::Display for FaultPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Hook invoked at each durability boundary of [`write_checkpoint`].
pub trait FaultInjector {
    /// Returns an error to abort the current operation at `point`.
    fn check(&self, point: FaultPoint) -> Result<(), PersistError>;
}

/// Injector that never fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoFaults;

impl FaultInjector for NoFaults {
    fn check(&self, _point: FaultPoint) -> Result<(), PersistError> {
        Ok(())
    }
}

/// Which snapshot slot a checkpoint wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSlot {
    /// `snapshot.a`
    A,
    /// `snapshot.b`
    B,
}

impl SnapshotSlot {
    /// File name of the slot under the cache directory.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "snapshot.a",
            Self::B => "snapshot.b",
        }
    }

    /// The other slot.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

impl fmt::Display for SnapshotSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Path of snapshot slot A.
#[must_use]
pub fn snapshot_a_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(SnapshotSlot::A.as_str())
}

/// Path of snapshot slot B.
#[must_use]
pub fn snapshot_b_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(SnapshotSlot::B.as_str())
}

/// Path of the temporary checkpoint file.
#[must_use]
pub fn snapshot_tmp_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("snapshot.tmp")
}

/// Path of the journal file.
#[must_use]
pub fn journal_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("journal.log")
}

/// Path of `slot` under `cache_dir`.
#[must_use]
pub fn snapshot_slot_path(cache_dir: &Path, slot: SnapshotSlot) -> PathBuf {
    cache_dir.join(slot.as_str())
}

/// Result of a successful checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointOutcome {
    /// Slot the new snapshot was moved into.
    pub slot: SnapshotSlot,
    /// Snapshot frame sequence written.
    pub frame_seq: u64,
    /// Snapshot file size in bytes.
    pub bytes_written: u64,
}

/// Summary of startup recovery.
#[derive(Debug)]
pub struct RecoveryReport {
    /// Writer loaded from the newest valid snapshot and replayed journal.
    pub writer: IndexWriter,
    /// Snapshot published by `writer` after replay.
    pub snapshot: Arc<IndexSnapshot>,
    /// Slot the loaded snapshot came from, if any was valid.
    pub snapshot_slot: Option<SnapshotSlot>,
    /// Complete journal frames applied on top of the snapshot.
    pub replayed_frames: u64,
    /// Bytes after the last valid complete journal frame.
    pub skipped_tail_bytes: usize,
    /// Journal header/frame corruption was detected.
    pub journal_corrupt: bool,
    /// Journal replay could not start contiguously from the snapshot.
    pub journal_gap: bool,
    /// Whether a valid snapshot was found.
    pub had_snapshot: bool,
    /// Filesystem reconciliation is required before trusting the index fully.
    pub reconciliation_required: bool,
    /// The snapshot was built with a different folding policy version.
    pub fold_version_mismatch: bool,
    /// Corrupt/unsupported cache files renamed aside (full paths).
    pub quarantined: Vec<PathBuf>,
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn read_slot_frame_seq(cache_dir: &Path, slot: SnapshotSlot) -> Option<u64> {
    let bytes = std::fs::read(snapshot_slot_path(cache_dir, slot)).ok()?;
    decode_snapshot(&bytes).ok().map(|snap| snap.frame_seq())
}

fn choose_checkpoint_slot(cache_dir: &Path) -> SnapshotSlot {
    let a = read_slot_frame_seq(cache_dir, SnapshotSlot::A);
    let b = read_slot_frame_seq(cache_dir, SnapshotSlot::B);
    match (a, b) {
        (None, None) => SnapshotSlot::A,
        (Some(_), None) => SnapshotSlot::B,
        (None, Some(_)) => SnapshotSlot::A,
        (Some(frame_a), Some(frame_b)) => {
            // Higher frame sequence is the active slot; ties prefer A.
            if frame_a >= frame_b {
                SnapshotSlot::B
            } else {
                SnapshotSlot::A
            }
        }
    }
}

/// Writes a checkpoint for `snapshot` at journal boundary `frame_seq`.
///
/// Steps: encode, write `snapshot.tmp` (0600), fsync file, pick the inactive
/// slot, rename, fsync cache directory, then reset `journal.log` with
/// `base_frame_seq = frame_seq + 1`.
pub fn write_checkpoint(
    cache_dir: &Path,
    snapshot: &IndexSnapshot,
    frame_seq: u64,
    faults: &dyn FaultInjector,
) -> Result<CheckpointOutcome, PersistError> {
    ensure_private_dir(cache_dir)?;
    let base_frame_seq = frame_seq
        .checked_add(1)
        .ok_or(PersistError::LimitExceeded("frame sequence overflow"))?;
    let encoded = encode_snapshot_at(snapshot, frame_seq)?;
    let tmp_path = snapshot_tmp_path(cache_dir);

    let write_result: Result<SnapshotSlot, PersistError> = (|| {
        faults.check(FaultPoint::BeforeWrite)?;
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(&encoded)?;
        faults.check(FaultPoint::AfterWrite)?;
        faults.check(FaultPoint::BeforeFsyncFile)?;
        file.sync_all()?;
        faults.check(FaultPoint::AfterFsyncFile)?;
        drop(file);

        let target = choose_checkpoint_slot(cache_dir);
        faults.check(FaultPoint::BeforeRename)?;
        std::fs::rename(&tmp_path, snapshot_slot_path(cache_dir, target))?;
        faults.check(FaultPoint::AfterRename)?;
        Ok(target)
    })();
    let slot = match write_result {
        Ok(slot) => slot,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    let dir_result: Result<(), PersistError> = (|| {
        let dir = File::open(cache_dir)?;
        faults.check(FaultPoint::BeforeDirFsync)?;
        dir.sync_all()?;
        faults.check(FaultPoint::AfterDirFsync)?;
        Ok(())
    })();
    dir_result?;

    let reset_result: Result<(), PersistError> = (|| {
        faults.check(FaultPoint::BeforeJournalReset)?;
        let mut journal = create_private_file(&journal_path(cache_dir))?;
        journal.write_all(&encode_header(base_frame_seq))?;
        journal.sync_all()?;
        drop(journal);
        faults.check(FaultPoint::AfterJournalReset)?;
        Ok(())
    })();
    reset_result?;

    Ok(CheckpointOutcome {
        slot,
        frame_seq,
        bytes_written: u64::try_from(encoded.len())
            .map_err(|_| PersistError::LimitExceeded("snapshot size"))?,
    })
}

fn quarantine(
    path: &Path,
    suffix: &str,
    quarantined: &mut Vec<PathBuf>,
) -> Result<(), PersistError> {
    let mut target = path.as_os_str().to_os_string();
    target.push(suffix);
    let target = PathBuf::from(target);
    std::fs::rename(path, &target)?;
    quarantined.push(target);
    Ok(())
}

/// Loads the newest valid snapshot and replays contiguous journal frames.
///
/// Corrupt slots are renamed to `<name>.corrupt`; slots written by an
/// unsupported format version are renamed to `<name>.unsupported`. With no
/// valid snapshot an empty writer is returned and reconciliation is required.
pub fn load_latest(cache_dir: &Path, fold_version: u32) -> Result<RecoveryReport, PersistError> {
    let mut valid: Vec<(SnapshotSlot, IndexSnapshot)> = Vec::new();
    let mut quarantined: Vec<PathBuf> = Vec::new();
    for slot in [SnapshotSlot::A, SnapshotSlot::B] {
        let path = snapshot_slot_path(cache_dir, slot);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(PersistError::Io(err)),
        };
        match decode_snapshot(&bytes) {
            Ok(snapshot) => valid.push((slot, snapshot)),
            Err(PersistError::UnsupportedVersion { .. }) => {
                quarantine(&path, ".unsupported", &mut quarantined)?;
            }
            Err(_) => {
                quarantine(&path, ".corrupt", &mut quarantined)?;
            }
        }
    }

    let mut chosen: Option<(SnapshotSlot, IndexSnapshot)> = None;
    for (slot, snapshot) in valid {
        let replace = match &chosen {
            None => true,
            Some((_, current)) => snapshot.frame_seq() > current.frame_seq(),
        };
        if replace {
            chosen = Some((slot, snapshot));
        }
    }

    let had_snapshot = chosen.is_some();
    let (snapshot_slot, base_snapshot) = match chosen {
        Some((slot, snapshot)) => (Some(slot), Some(snapshot)),
        None => (None, None),
    };

    let mut journal_corrupt = false;
    let mut journal_gap = false;
    let mut skipped_tail_bytes = 0usize;
    let mut replayed_frames = 0u64;
    let mut fold_version_mismatch = false;

    let writer = if let Some(snapshot) = &base_snapshot {
        let mut writer = IndexWriter::from_snapshot(snapshot);
        let snapshot_frame_seq = snapshot.frame_seq();
        if snapshot.fold_version() != fold_version {
            fold_version_mismatch = true;
            writer.set_fold_version(fold_version);
        }
        let journal_bytes = match std::fs::read(journal_path(cache_dir)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(PersistError::Io(err)),
        };
        if !journal_bytes.is_empty() {
            let scan = read_journal(&journal_bytes, snapshot_frame_seq);
            journal_corrupt = scan.corrupted;
            journal_gap = scan.gap;
            skipped_tail_bytes = scan.discarded_tail_bytes;
            for frame in &scan.frames {
                match writer.apply_batch(&frame.batch) {
                    Ok(_) => {
                        writer.set_frame_seq(frame.seq);
                        replayed_frames += 1;
                    }
                    Err(_) => {
                        journal_corrupt = true;
                        break;
                    }
                }
            }
        }
        writer
    } else {
        let mut writer = IndexWriter::new();
        writer.set_fold_version(fold_version);
        writer
    };

    let reconciliation_required =
        !had_snapshot || journal_corrupt || journal_gap || skipped_tail_bytes > 0;
    let snapshot = writer.snapshot();
    Ok(RecoveryReport {
        writer,
        snapshot,
        snapshot_slot,
        replayed_frames,
        skipped_tail_bytes,
        journal_corrupt,
        journal_gap,
        had_snapshot,
        reconciliation_required,
        fold_version_mismatch,
        quarantined,
    })
}

/// Removes the known cache index files (`snapshot.a`, `snapshot.b`,
/// `snapshot.tmp`, `journal.log`). Other files and config are untouched.
pub fn reset_cache(cache_dir: &Path) -> Result<(), PersistError> {
    for path in [
        snapshot_a_path(cache_dir),
        snapshot_b_path(cache_dir),
        snapshot_tmp_path(cache_dir),
        journal_path(cache_dir),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(PersistError::Io(err)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_names_and_paths() {
        assert_eq!(SnapshotSlot::A.to_string(), "snapshot.a");
        assert_eq!(SnapshotSlot::B.to_string(), "snapshot.b");
        assert_eq!(SnapshotSlot::A.other(), SnapshotSlot::B);
        assert_eq!(SnapshotSlot::B.other(), SnapshotSlot::A);
        let dir = Path::new("/tmp/cache");
        assert_eq!(snapshot_a_path(dir), dir.join("snapshot.a"));
        assert_eq!(snapshot_b_path(dir), dir.join("snapshot.b"));
        assert_eq!(snapshot_tmp_path(dir), dir.join("snapshot.tmp"));
        assert_eq!(journal_path(dir), dir.join("journal.log"));
        assert_eq!(FaultPoint::ALL.len(), 10);
        assert!(NoFaults.check(FaultPoint::BeforeWrite).is_ok());
    }
}

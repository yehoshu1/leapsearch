//! Persistent snapshot and journal formats, validation and crash recovery.
//!
//! The crate owns the on-disk cache formats (snapshot v1, journal v1), the
//! single-instance lock, two-slot checkpoint protocol and startup recovery.
//! Every decoder is bounds-checked and validates CRCs before trusting data.

pub mod format;
pub mod journal;
pub mod lock;
pub mod recover;
pub mod snapshot;

pub use format::{Crc32c, PersistError, crc32c};
pub use journal::{
    JournalFrame, JournalHeader, JournalScan, JournalWriter, decode_header, encode_frame,
    encode_header, read_journal,
};
pub use lock::{InstanceLock, LockError};
pub use recover::{
    CheckpointOutcome, FaultInjector, FaultPoint, NoFaults, RecoveryReport, SnapshotSlot,
    journal_path, load_latest, reset_cache, snapshot_a_path, snapshot_b_path, snapshot_slot_path,
    snapshot_tmp_path, write_checkpoint,
};
pub use snapshot::{decode_snapshot, encode_snapshot};

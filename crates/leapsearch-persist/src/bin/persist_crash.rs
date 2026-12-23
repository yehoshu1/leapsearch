//! Crash-injection helper used by persistence integration tests.
//!
//! Usage:
//!   persist_crash <cache_dir> checkpoint [fault_point]
//!   persist_crash <cache_dir> append_then_abort
//!
//! `checkpoint` writes a deterministic base snapshot through
//! [`write_checkpoint`]; when a fault point is supplied the process aborts
//! (`std::process::abort`) exactly when the injector is asked about it.
//! `append_then_abort` appends three deterministic journal frames to the
//! existing journal and then aborts, simulating a kill before a checkpoint.

use std::path::Path;

use leapsearch_index::{IndexSnapshot, IndexWriter, MutationBatch, MutationOp};
use leapsearch_persist::format::PersistError;
use leapsearch_persist::journal::{JournalWriter, decode_header, read_journal};
use leapsearch_persist::recover::{FaultInjector, FaultPoint, journal_path, write_checkpoint};
use leapsearch_types::{
    FileKind, ObjectId, ObjectMeta, PathFlags, PathId, RootId, RootRecord, Timestamp, ValidField,
    dev_from_major_minor,
};

struct CrashAt {
    point: Option<FaultPoint>,
}

impl FaultInjector for CrashAt {
    fn check(&self, point: FaultPoint) -> Result<(), PersistError> {
        if self.point == Some(point) {
            std::process::abort();
        }
        Ok(())
    }
}

fn parse_fault(name: &str) -> Option<FaultPoint> {
    match name {
        "BeforeWrite" => Some(FaultPoint::BeforeWrite),
        "AfterWrite" => Some(FaultPoint::AfterWrite),
        "BeforeFsyncFile" => Some(FaultPoint::BeforeFsyncFile),
        "AfterFsyncFile" => Some(FaultPoint::AfterFsyncFile),
        "BeforeRename" => Some(FaultPoint::BeforeRename),
        "AfterRename" => Some(FaultPoint::AfterRename),
        "BeforeDirFsync" => Some(FaultPoint::BeforeDirFsync),
        "AfterDirFsync" => Some(FaultPoint::AfterDirFsync),
        "BeforeJournalReset" => Some(FaultPoint::BeforeJournalReset),
        "AfterJournalReset" => Some(FaultPoint::AfterJournalReset),
        _ => None,
    }
}

fn object_meta(ino: u64, kind: FileKind) -> ObjectMeta {
    ObjectMeta {
        dev: dev_from_major_minor(8, 1),
        ino,
        mode: if kind == FileKind::Dir {
            0o040_755
        } else {
            0o100_644
        },
        uid: 1000,
        gid: 1000,
        nlink: 1,
        kind,
        _pad: [0; 3],
        size: 0,
        mtime: Timestamp { sec: 100, nsec: 0 },
        ctime: Timestamp { sec: 100, nsec: 0 },
        btime: Timestamp::default(),
        atime: Timestamp::default(),
        mount_id: 1,
        validity: ValidField::SIZE
            | ValidField::MTIME
            | ValidField::CTIME
            | ValidField::KIND
            | ValidField::MODE
            | ValidField::FS_ID,
        fs_id: 0,
    }
}

/// Deterministic snapshot at frame sequence 1: root `/home/test` with
/// `a.txt` and a non-UTF-8 `bad\xff` entry.
pub fn build_base_snapshot() -> IndexSnapshot {
    let mut root = RootRecord::new(RootId(1), b"/home/test".to_vec());
    root.root_path_id = PathId(0);
    let batch = MutationBatch {
        ops: vec![
            MutationOp::PutObject {
                object_id: ObjectId(0),
                meta: object_meta(1, FileKind::Dir),
            },
            MutationOp::AddPath {
                path_id: PathId(0),
                parent_id: PathId::NONE,
                object_id: ObjectId(0),
                name: Vec::new(),
                flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
            },
            MutationOp::PutObject {
                object_id: ObjectId(1),
                meta: object_meta(2, FileKind::File),
            },
            MutationOp::AddPath {
                path_id: PathId(1),
                parent_id: PathId(0),
                object_id: ObjectId(1),
                name: b"a.txt".to_vec(),
                flags: PathFlags::LIVE | PathFlags::KIND_FILE,
            },
            MutationOp::PutObject {
                object_id: ObjectId(2),
                meta: object_meta(3, FileKind::File),
            },
            MutationOp::AddPath {
                path_id: PathId(2),
                parent_id: PathId(0),
                object_id: ObjectId(2),
                name: b"bad\xff".to_vec(),
                flags: PathFlags::LIVE | PathFlags::KIND_FILE | PathFlags::NAME_INVALID_UTF8,
            },
            MutationOp::UpsertRoot { root },
        ],
    };
    let mut writer = IndexWriter::new();
    writer.apply_batch(&batch).expect("base snapshot batch");
    writer.set_frame_seq(1);
    writer.set_index_epoch(1);
    writer.set_fold_version(1);
    (*writer.snapshot()).clone()
}

fn replay_batch(k: u32) -> MutationBatch {
    let object_id = ObjectId(3 + k);
    let path_id = PathId(3 + k);
    MutationBatch {
        ops: vec![
            MutationOp::PutObject {
                object_id,
                meta: object_meta(100 + u64::from(k), FileKind::File),
            },
            MutationOp::AddPath {
                path_id,
                parent_id: PathId(0),
                object_id,
                name: format!("replayed{}.txt", k + 1).into_bytes(),
                flags: PathFlags::LIVE | PathFlags::KIND_FILE,
            },
        ],
    }
}

fn append_and_abort(cache_dir: &Path) {
    let path = journal_path(cache_dir);
    let mut writer = if path.exists() {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("cannot read journal: {err}");
                std::process::exit(1);
            }
        };
        if bytes.len() < 24 {
            eprintln!("journal header missing");
            std::process::exit(1);
        }
        let header = match decode_header(&bytes[..24]) {
            Ok(header) => header,
            Err(err) => {
                eprintln!("invalid journal header: {err}");
                std::process::exit(1);
            }
        };
        let scan = read_journal(&bytes, header.base_frame_seq.saturating_sub(1));
        let next_seq = header
            .base_frame_seq
            .saturating_add(u64::try_from(scan.frames.len()).unwrap_or(0));
        match JournalWriter::open_append(&path, next_seq) {
            Ok(writer) => writer,
            Err(err) => {
                eprintln!("cannot open journal: {err}");
                std::process::exit(1);
            }
        }
    } else {
        match JournalWriter::create(&path, 1) {
            Ok(writer) => writer,
            Err(err) => {
                eprintln!("cannot create journal: {err}");
                std::process::exit(1);
            }
        }
    };

    for k in 0..3 {
        if let Err(err) = writer.append_frame(&replay_batch(k)) {
            eprintln!("append failed: {err}");
            std::process::exit(1);
        }
    }
    if let Err(err) = writer.sync_all() {
        eprintln!("sync failed: {err}");
        std::process::exit(1);
    }
    drop(writer);
    std::process::abort();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: persist_crash <cache_dir> <checkpoint|append_then_abort> [fault_point]");
        std::process::exit(2);
    }
    let cache_dir = Path::new(&args[1]);
    match args[2].as_str() {
        "checkpoint" => {
            let point = match args.get(3) {
                None => None,
                Some(name) => match parse_fault(name) {
                    Some(point) => Some(point),
                    None => {
                        eprintln!("unknown fault point {name}");
                        std::process::exit(2);
                    }
                },
            };
            let snapshot = build_base_snapshot();
            let faults = CrashAt { point };
            if let Err(err) = write_checkpoint(cache_dir, &snapshot, 1, &faults) {
                eprintln!("checkpoint failed: {err}");
                std::process::exit(1);
            }
        }
        "append_then_abort" => append_and_abort(cache_dir),
        other => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    }
}

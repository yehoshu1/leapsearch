#![allow(dead_code)]

use std::path::Path;

use leapsearch_index::{
    IndexSnapshot, IndexWriter, MutationBatch, MutationOp, NameArena, ObjectTable, PathTable,
    SnapshotParts,
};
use leapsearch_persist::format::PersistError;
use leapsearch_persist::journal::JournalWriter;
use leapsearch_persist::recover::{
    FaultInjector, FaultPoint, NoFaults, journal_path, write_checkpoint,
};
use leapsearch_types::{
    FileKind, FilesystemIdentity, ObjectId, ObjectMeta, PathEntry, PathFlags, PathId, RootId,
    RootRecord, SnapshotVersion, Timestamp, ValidField, dev_from_major_minor,
};

pub const ROOT_ID: RootId = RootId(1);
pub const ROOT_PATH_ID: PathId = PathId(0);

pub fn object_meta(ino: u64, kind: FileKind) -> ObjectMeta {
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

/// Deterministic base state: root `/home/test` containing `a.txt` and the
/// non-UTF-8 entry `bad\xff`.
pub fn base_snapshot(frame_seq: u64) -> IndexSnapshot {
    let mut names = NameArena::new();
    let a = names.intern(b"a.txt").expect("intern a.txt");
    let bad = names.intern(b"bad\xff").expect("intern bad name");

    let mut paths = PathTable::new();
    paths.push(PathEntry::new(
        PathId::NONE,
        ObjectId(0),
        0,
        0,
        PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
    ));
    paths.push(PathEntry::new(
        ROOT_PATH_ID,
        ObjectId(1),
        a.offset,
        a.len,
        PathFlags::LIVE | PathFlags::KIND_FILE,
    ));
    paths.push(PathEntry::new(
        ROOT_PATH_ID,
        ObjectId(2),
        bad.offset,
        bad.len,
        PathFlags::LIVE | PathFlags::KIND_FILE | PathFlags::NAME_INVALID_UTF8,
    ));

    let mut objects = ObjectTable::new();
    objects.push(object_meta(1, FileKind::Dir));
    objects.push(object_meta(2, FileKind::File));
    objects.push(object_meta(3, FileKind::File));

    let mut root = RootRecord::new(ROOT_ID, b"/home/test".to_vec());
    root.root_path_id = ROOT_PATH_ID;

    IndexSnapshot::from_parts(SnapshotParts {
        version: SnapshotVersion(1),
        frame_seq,
        index_epoch: 1,
        fold_version: 1,
        paths,
        objects,
        names,
        roots: vec![root],
        fs_identities: vec![FilesystemIdentity {
            dev_major: 8,
            dev_minor: 1,
            fs_type: b"ext4".to_vec(),
        }],
        next_path_id: 3,
        next_object_id: 3,
    })
}

/// Batch used by the replay frames: adds `replayed{k+1}.txt` under the root,
/// allocating object/path id `3 + k`.
pub fn replay_batch(k: u32) -> MutationBatch {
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
                parent_id: ROOT_PATH_ID,
                object_id,
                name: format!("replayed{}.txt", k + 1).into_bytes(),
                flags: PathFlags::LIVE | PathFlags::KIND_FILE,
            },
        ],
    }
}

/// Applies `batch` to `snapshot` and returns the resulting snapshot at
/// `frame_seq`.
pub fn apply_batch(
    snapshot: &IndexSnapshot,
    batch: &MutationBatch,
    frame_seq: u64,
) -> IndexSnapshot {
    let mut writer = IndexWriter::from_snapshot(snapshot);
    writer.apply_batch(batch).expect("batch applies");
    writer.set_frame_seq(frame_seq);
    (*writer.snapshot()).clone()
}

/// Replay frames 2, 3 and 4 (the base snapshot starts at frame sequence 1).
pub fn replay_batches() -> Vec<MutationBatch> {
    vec![replay_batch(0), replay_batch(1), replay_batch(2)]
}

/// Writes the base snapshot at frame sequence 1 through the checkpoint
/// protocol (leaving `snapshot.a` and a fresh journal with base 2).
pub fn write_initial_checkpoint(cache_dir: &Path) -> IndexSnapshot {
    let snapshot = base_snapshot(1);
    write_checkpoint(cache_dir, &snapshot, 1, &NoFaults).expect("initial checkpoint");
    snapshot
}

/// Appends `batches` to the cache journal starting at `start_seq`.
pub fn append_frames(cache_dir: &Path, start_seq: u64, batches: &[MutationBatch]) {
    let mut writer = JournalWriter::open_append(&journal_path(cache_dir), start_seq)
        .expect("open journal for append");
    for (index, batch) in batches.iter().enumerate() {
        let expected = start_seq + u64::try_from(index).expect("index fits u64");
        assert_eq!(writer.append_frame(batch).expect("append frame"), expected);
    }
    writer.sync_all().expect("sync journal");
}

/// Base checkpoint plus journal frames 2, 3 and 4.
pub fn setup_cache_with_replay_frames(cache_dir: &Path) -> IndexSnapshot {
    let snapshot = write_initial_checkpoint(cache_dir);
    append_frames(cache_dir, 2, &replay_batches());
    snapshot
}

/// Fault injector returning an error at exactly one point.
pub struct FaultAt(pub FaultPoint);

impl FaultInjector for FaultAt {
    fn check(&self, point: FaultPoint) -> Result<(), PersistError> {
        if point == self.0 {
            Err(PersistError::InjectedFault(point))
        } else {
            Ok(())
        }
    }
}

/// Whether a live entry named `name` exists directly under `parent`.
pub fn has_entry(snapshot: &IndexSnapshot, parent: PathId, name: &[u8]) -> bool {
    snapshot
        .paths()
        .iter_live()
        .any(|(_, entry)| entry.parent_id == parent && snapshot.name_bytes(entry) == Some(name))
}

/// Reconstructs the full path bytes for a live entry found under `parent` by
/// `name`, if present.
pub fn path_bytes_for(snapshot: &IndexSnapshot, parent: PathId, name: &[u8]) -> Option<Vec<u8>> {
    let (id, _) = snapshot
        .paths()
        .iter_live()
        .find(|(_, entry)| entry.parent_id == parent && snapshot.name_bytes(entry) == Some(name))?;
    let mut out = Vec::new();
    snapshot.reconstruct_path(id, &mut out).ok()?;
    Some(out)
}

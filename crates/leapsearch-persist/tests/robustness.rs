mod common;

use common::{base_snapshot, object_meta};
use leapsearch_index::{
    IndexSnapshot, IndexWriter, MutationBatch, MutationOp, NameArena, ObjectTable, PathTable,
    SnapshotParts,
};
use leapsearch_persist::format::{
    FRAME_MAGIC, MAX_FRAME_OPS, MAX_FRAME_PAYLOAD, MAX_SECTIONS, PersistError, SECTION_ARENAS,
    SECTION_OBJECT_TABLE, SECTION_PATH_TABLE, SECTION_ROOTS, SECTION_STATE, crc32c,
};
use leapsearch_persist::journal::{encode_frame, encode_header, read_journal};
use leapsearch_persist::snapshot::{decode_snapshot, encode_snapshot};
use leapsearch_types::{
    FileKind, FilesystemIdentity, ObjectId, PathFlags, PathId, RootId, RootRecord, SnapshotVersion,
};

const OFF_FORMAT_VERSION: usize = 8;
const OFF_HEADER_LEN: usize = 12;
const OFF_ENDIAN: usize = 16;
const OFF_SCHEMA: usize = 40;
const OFF_SECTION_COUNT: usize = 44;
const OFF_TABLE_OFFSET: usize = 48;
const OFF_RESERVED: usize = 64;
const OFF_HEADER_CRC: usize = 68;
const HEADER_LEN: usize = 72;
const SECTION_ENTRY_LEN: usize = 32;

fn fix_header_crc(bytes: &mut [u8]) {
    let crc = crc32c(&bytes[..OFF_HEADER_CRC]);
    bytes[OFF_HEADER_CRC..HEADER_LEN].copy_from_slice(&crc.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn patch_header_u32(bytes: &mut [u8], offset: usize, value: u32) {
    put_u32(bytes, offset, value);
    fix_header_crc(bytes);
}

fn patch_header_u64(bytes: &mut [u8], offset: usize, value: u64) {
    put_u64(bytes, offset, value);
    fix_header_crc(bytes);
}

#[derive(Debug, Clone, Copy)]
struct Section {
    id: u32,
    schema: u32,
    flags: u32,
    offset: u64,
    len: u64,
    crc: u32,
}

fn read_sections(bytes: &[u8]) -> Vec<Section> {
    let count = u32::from_le_bytes(
        bytes[OFF_SECTION_COUNT..OFF_SECTION_COUNT + 4]
            .try_into()
            .unwrap(),
    ) as usize;
    (0..count)
        .map(|index| {
            let base = HEADER_LEN + index * SECTION_ENTRY_LEN;
            Section {
                id: u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap()),
                schema: u32::from_le_bytes(bytes[base + 4..base + 8].try_into().unwrap()),
                flags: u32::from_le_bytes(bytes[base + 8..base + 12].try_into().unwrap()),
                offset: u64::from_le_bytes(bytes[base + 12..base + 20].try_into().unwrap()),
                len: u64::from_le_bytes(bytes[base + 20..base + 28].try_into().unwrap()),
                crc: u32::from_le_bytes(bytes[base + 28..base + 32].try_into().unwrap()),
            }
        })
        .collect()
}

fn write_section(bytes: &mut [u8], index: usize, section: Section) {
    let base = HEADER_LEN + index * SECTION_ENTRY_LEN;
    put_u32(bytes, base, section.id);
    put_u32(bytes, base + 4, section.schema);
    put_u32(bytes, base + 8, section.flags);
    put_u64(bytes, base + 12, section.offset);
    put_u64(bytes, base + 20, section.len);
    put_u32(bytes, base + 28, section.crc);
}

fn valid_snapshot() -> Vec<u8> {
    encode_snapshot(&base_snapshot(3)).expect("encode snapshot")
}

#[test]
fn malicious_snapshot_headers_are_rejected() {
    let valid = valid_snapshot();

    assert!(matches!(decode_snapshot(&[]), Err(PersistError::Truncated)));
    assert!(matches!(
        decode_snapshot(&valid[..40]),
        Err(PersistError::Truncated)
    ));

    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 1;
    assert!(matches!(
        decode_snapshot(&bad_magic),
        Err(PersistError::Corrupt(_))
    ));

    let mut bad_version = valid.clone();
    patch_header_u32(&mut bad_version, OFF_FORMAT_VERSION, 99);
    assert!(matches!(
        decode_snapshot(&bad_version),
        Err(PersistError::UnsupportedVersion {
            found: 99,
            expected: 2
        })
    ));

    let mut bad_header_len = valid.clone();
    patch_header_u32(&mut bad_header_len, OFF_HEADER_LEN, 71);
    assert!(matches!(
        decode_snapshot(&bad_header_len),
        Err(PersistError::Corrupt(_))
    ));

    let mut bad_endian = valid.clone();
    patch_header_u32(&mut bad_endian, OFF_ENDIAN, 0x0403_0201);
    assert!(matches!(
        decode_snapshot(&bad_endian),
        Err(PersistError::Corrupt(_))
    ));

    let mut bad_schema = valid.clone();
    patch_header_u32(&mut bad_schema, OFF_SCHEMA, 3);
    assert!(matches!(
        decode_snapshot(&bad_schema),
        Err(PersistError::UnsupportedVersion {
            found: 3,
            expected: 2
        })
    ));

    for count in [0u32, MAX_SECTIONS as u32 + 1, u32::MAX] {
        let mut bad_count = valid.clone();
        patch_header_u32(&mut bad_count, OFF_SECTION_COUNT, count);
        assert!(
            matches!(
                decode_snapshot(&bad_count),
                Err(PersistError::LimitExceeded(_)) | Err(PersistError::Truncated)
            ),
            "section count {count}"
        );
    }

    let mut bad_table_offset = valid.clone();
    patch_header_u64(&mut bad_table_offset, OFF_TABLE_OFFSET, u64::MAX);
    assert!(matches!(
        decode_snapshot(&bad_table_offset),
        Err(PersistError::Corrupt(_))
    ));

    let mut bad_reserved = valid.clone();
    patch_header_u32(&mut bad_reserved, OFF_RESERVED, 1);
    assert!(matches!(
        decode_snapshot(&bad_reserved),
        Err(PersistError::Corrupt(_))
    ));

    let mut bad_header_crc = valid.clone();
    bad_header_crc[OFF_HEADER_CRC] ^= 0x80;
    assert!(matches!(
        decode_snapshot(&bad_header_crc),
        Err(PersistError::ChecksumMismatch(_))
    ));
}

#[test]
fn malicious_section_tables_are_rejected() {
    let valid = valid_snapshot();
    let sections = read_sections(&valid);
    assert_eq!(sections.len(), 5);
    let ids: Vec<u32> = sections.iter().map(|s| s.id).collect();
    assert!(ids.contains(&SECTION_ROOTS));
    assert!(ids.contains(&SECTION_PATH_TABLE));
    assert!(ids.contains(&SECTION_OBJECT_TABLE));
    assert!(ids.contains(&SECTION_ARENAS));
    assert!(ids.contains(&SECTION_STATE));

    // Offset/len extremes on each section entry.
    for (index, section) in sections.iter().enumerate() {
        for (field, value) in [
            ("offset", u64::MAX),
            ("len", u64::MAX),
            ("offset", u64::MAX - 4),
        ] {
            let mut bytes = valid.clone();
            let mut section = *section;
            if field == "offset" {
                section.offset = value;
                if value == u64::MAX - 4 {
                    section.len = 16;
                }
            } else {
                section.len = value;
            }
            write_section(&mut bytes, index, section);
            assert!(
                decode_snapshot(&bytes).is_err(),
                "section {index} {field}={value} accepted"
            );
        }
    }

    // Overlapping sections.
    {
        let mut bytes = valid.clone();
        let mut second = sections[1];
        second.offset = sections[0].offset;
        second.len = sections[0].len;
        write_section(&mut bytes, 1, second);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::Corrupt(_))
        ));
    }

    // Duplicate section id.
    {
        let mut bytes = valid.clone();
        let mut second = sections[1];
        second.id = sections[0].id;
        write_section(&mut bytes, 1, second);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::Corrupt(_))
        ));
    }

    // Missing required section (replaced by an unknown id).
    {
        let mut bytes = valid.clone();
        for (index, section) in sections.iter().enumerate() {
            if section.id == SECTION_ROOTS {
                let mut section = *section;
                section.id = 9_999;
                write_section(&mut bytes, index, section);
            }
        }
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::Corrupt(_))
        ));
    }

    // Unsupported required-section schema version.
    {
        let mut bytes = valid.clone();
        let mut section = sections[0];
        section.schema = 3;
        write_section(&mut bytes, 0, section);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::UnsupportedVersion {
                found: 3,
                expected: 2
            })
        ));
    }

    // Unknown section flags.
    {
        let mut bytes = valid.clone();
        let mut section = sections[0];
        section.flags = 1;
        write_section(&mut bytes, 0, section);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::Corrupt(_))
        ));
    }

    // Bad section CRC.
    {
        let mut bytes = valid.clone();
        let mut section = sections[0];
        section.crc ^= 1;
        write_section(&mut bytes, 0, section);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::ChecksumMismatch(_))
        ));
    }

    // Corrupted payload byte.
    {
        let mut bytes = valid.clone();
        let section = sections[0];
        let offset = usize::try_from(section.offset).unwrap();
        bytes[offset] ^= 0x40;
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::ChecksumMismatch(_))
        ));
    }

    // Trailing bytes after the final section.
    {
        let mut bytes = valid.clone();
        bytes.push(0);
        assert!(matches!(
            decode_snapshot(&bytes),
            Err(PersistError::Corrupt(_))
        ));
    }
}

#[test]
fn malicious_journal_headers_and_frames_are_rejected() {
    // Huge declared payload lengths must be rejected before allocation.
    for frame_len in [MAX_FRAME_PAYLOAD as u32 + 1, u32::MAX] {
        let mut bytes = encode_header(1);
        let mut frame = Vec::new();
        frame.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        frame.extend_from_slice(&frame_len.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes()); // crc
        frame.extend_from_slice(&1u64.to_le_bytes()); // seq
        frame.extend_from_slice(&0u32.to_le_bytes()); // op_count
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted, "frame_len {frame_len}");
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, 24);
        assert_eq!(scan.discarded_tail_bytes, frame.len());
        assert!(scan.header.is_some());
    }

    // Huge op count with a valid CRC.
    let batch = MutationBatch {
        ops: vec![MutationOp::RemoveRoot { root_id: RootId(1) }],
    };
    let valid = encode_frame(1, &batch).unwrap();
    {
        let mut frame = valid.clone();
        frame[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut hasher = leapsearch_persist::format::Crc32c::new();
        hasher.update(&frame[12..24]);
        hasher.update(&frame[24..]);
        frame[8..12].copy_from_slice(&hasher.finish().to_le_bytes());
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
    }
    {
        // Beyond MAX_FRAME_OPS but representable.
        let mut frame = valid.clone();
        frame[20..24].copy_from_slice(&(MAX_FRAME_OPS as u32 + 1).to_le_bytes());
        let mut hasher = leapsearch_persist::format::Crc32c::new();
        hasher.update(&frame[12..24]);
        hasher.update(&frame[24..]);
        frame[8..12].copy_from_slice(&hasher.finish().to_le_bytes());
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
    }

    // op_count larger than the payload's operation data, with valid CRC.
    {
        let mut frame = valid.clone();
        frame[20..24].copy_from_slice(&2u32.to_le_bytes());
        let mut hasher = leapsearch_persist::format::Crc32c::new();
        hasher.update(&frame[12..24]);
        hasher.update(&frame[24..]);
        frame[8..12].copy_from_slice(&hasher.finish().to_le_bytes());
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
    }

    // Bad frame magic.
    {
        let mut bytes = encode_header(1);
        let mut frame = encode_frame(1, &batch).unwrap();
        frame[0] ^= 1;
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
    }

    // Unknown operation tag with valid CRC.
    {
        let payload = [99u8];
        let seq = 1u64;
        let op_count = 1u32;
        let mut hasher = leapsearch_persist::format::Crc32c::new();
        hasher.update(&seq.to_le_bytes());
        hasher.update(&op_count.to_le_bytes());
        hasher.update(&payload);
        let crc = hasher.finish();
        let mut frame = Vec::new();
        frame.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(&seq.to_le_bytes());
        frame.extend_from_slice(&op_count.to_le_bytes());
        frame.extend_from_slice(&payload);
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
    }

    // Header base near u64::MAX does not overflow.
    {
        let bytes = encode_header(u64::MAX);
        let scan = read_journal(&bytes, 0);
        assert!(scan.gap);
        assert!(!scan.corrupted);
        assert!(scan.frames.is_empty());

        let mut bytes = encode_header(u64::MAX);
        bytes.extend_from_slice(&encode_frame(u64::MAX, &batch).unwrap());
        let scan = read_journal(&bytes, u64::MAX - 1);
        assert!(!scan.corrupted);
        assert!(!scan.gap);
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.frames[0].seq, u64::MAX);

        // One stray byte after a u64::MAX frame is a corrupt tail.
        bytes.push(0);
        let scan = read_journal(&bytes, u64::MAX - 1);
        assert!(scan.corrupted);
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.valid_bytes, bytes.len() - 1);
        assert_eq!(scan.discarded_tail_bytes, 1);
    }

    // Snapshot sequence at u64::MAX skips every frame without overflowing.
    {
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&encode_frame(1, &batch).unwrap());
        let scan = read_journal(&bytes, u64::MAX);
        assert!(!scan.corrupted);
        assert!(!scan.gap);
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, bytes.len());
    }
}

fn writer_with_dead_slots() -> IndexSnapshot {
    let mut writer = IndexWriter::new();
    let mut ops = Vec::new();
    ops.push(MutationOp::PutObject {
        object_id: ObjectId(0),
        meta: object_meta(1, FileKind::Dir),
    });
    ops.push(MutationOp::AddPath {
        path_id: PathId(0),
        parent_id: PathId::NONE,
        object_id: ObjectId(0),
        name: Vec::new(),
        flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
    });
    let mut root = RootRecord::new(RootId(1), b"/srv/data".to_vec());
    root.root_path_id = PathId(0);
    ops.push(MutationOp::UpsertRoot { root });

    for k in 0..100u32 {
        let object_id = ObjectId(1 + k);
        let path_id = PathId(1 + k);
        ops.push(MutationOp::PutObject {
            object_id,
            meta: object_meta(100 + u64::from(k), FileKind::File),
        });
        let name = if k == 7 {
            b"bad\xffname".to_vec()
        } else {
            format!("entry-{k:03}").into_bytes()
        };
        ops.push(MutationOp::AddPath {
            path_id,
            parent_id: PathId(0),
            object_id,
            name,
            flags: PathFlags::LIVE | PathFlags::KIND_FILE,
        });
    }
    for k in (0..100u32).step_by(3) {
        ops.push(MutationOp::RemovePath {
            path_id: PathId(1 + k),
        });
    }
    writer
        .apply_batch(&MutationBatch { ops })
        .expect("writer fixture batch");
    writer.set_frame_seq(9);
    writer.set_index_epoch(4);
    writer.set_fold_version(2);
    (*writer.snapshot()).clone()
}

#[test]
fn snapshot_with_writer_tables_and_dead_slots_roundtrips() {
    let snapshot = writer_with_dead_slots();
    assert_eq!(snapshot.paths().len(), 101);
    assert_eq!(snapshot.paths().live_count(), 101 - 34);
    assert!(snapshot.paths().iter_live().any(|(_, e)| e.name_len == 8));

    let encoded = encode_snapshot(&snapshot).expect("encode");
    let decoded = decode_snapshot(&encoded).expect("decode");
    assert_eq!(decoded.version(), snapshot.version());
    assert_eq!(decoded.frame_seq(), 9);
    assert_eq!(decoded.index_epoch(), 4);
    assert_eq!(decoded.fold_version(), 2);
    assert_eq!(decoded.next_path_id(), snapshot.next_path_id());
    assert_eq!(decoded.next_object_id(), snapshot.next_object_id());
    assert_eq!(decoded.roots(), snapshot.roots());
    assert_eq!(decoded.fs_identities(), snapshot.fs_identities());

    // Live entries are preserved apart from arena offsets, which are
    // re-packed when the snapshot is encoded; names are compared by value.
    let live_original: Vec<_> = snapshot
        .paths()
        .iter_live()
        .map(|(id, entry)| {
            (
                id,
                entry.parent_id,
                entry.object_id,
                entry.flags,
                entry.name_len,
                snapshot.name_bytes(entry).unwrap().to_vec(),
            )
        })
        .collect();
    let live_decoded: Vec<_> = decoded
        .paths()
        .iter_live()
        .map(|(id, entry)| {
            (
                id,
                entry.parent_id,
                entry.object_id,
                entry.flags,
                entry.name_len,
                decoded.name_bytes(entry).unwrap().to_vec(),
            )
        })
        .collect();
    assert_eq!(live_original, live_decoded);

    // Dead slots are reconstructed as EMPTY placeholders.
    let dead_count = decoded
        .paths()
        .iter()
        .filter(|(_, entry)| entry.flags == PathFlags::EMPTY)
        .count();
    assert_eq!(dead_count, 34);
    // Objects are preserved exactly.
    let original_objects: Vec<_> = snapshot.objects().iter().map(|(_, m)| *m).collect();
    let decoded_objects: Vec<_> = decoded.objects().iter().map(|(_, m)| *m).collect();
    assert_eq!(original_objects, decoded_objects);

    // Re-encoding the decoded snapshot produces an equivalent file.
    let re_encoded = encode_snapshot(&decoded).expect("re-encode");
    let re_decoded = decode_snapshot(&re_encoded).expect("re-decode");
    assert_eq!(re_decoded.version(), snapshot.version());
    assert_eq!(
        re_decoded.paths().live_count(),
        snapshot.paths().live_count()
    );
    assert_eq!(re_decoded.next_path_id(), snapshot.next_path_id());
    assert_eq!(re_decoded.next_object_id(), snapshot.next_object_id());
}

#[test]
fn constructed_snapshot_from_parts_roundtrips() {
    let mut names = NameArena::new();
    let first = names.intern(b"first").unwrap();
    let second = names.intern(b"second\xff").unwrap();
    let mut paths = PathTable::new();
    paths.push(leapsearch_types::PathEntry::new(
        PathId::NONE,
        ObjectId(0),
        0,
        0,
        PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
    ));
    paths.push(leapsearch_types::PathEntry::new(
        PathId(0),
        ObjectId(1),
        first.offset,
        first.len,
        PathFlags::LIVE | PathFlags::KIND_FILE,
    ));
    paths.push(leapsearch_types::PathEntry::new(
        PathId(0),
        ObjectId(2),
        second.offset,
        second.len,
        PathFlags::LIVE | PathFlags::KIND_FILE | PathFlags::NAME_INVALID_UTF8,
    ));
    let mut objects = ObjectTable::new();
    objects.push(object_meta(1, FileKind::Dir));
    objects.push(object_meta(2, FileKind::File));
    objects.push(object_meta(3, FileKind::Symlink));
    let mut root = RootRecord::new(RootId(5), b"/x".to_vec());
    root.root_path_id = PathId(0);
    let snapshot = IndexSnapshot::from_parts(SnapshotParts {
        version: SnapshotVersion(12),
        frame_seq: 77,
        index_epoch: 3,
        fold_version: 4,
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
    });
    let decoded = decode_snapshot(&encode_snapshot(&snapshot).unwrap()).unwrap();
    assert_eq!(decoded.version().0, 12);
    assert_eq!(decoded.frame_seq(), 77);
    assert_eq!(decoded.index_epoch(), 3);
    assert_eq!(decoded.fold_version(), 4);
    assert_eq!(decoded.roots(), snapshot.roots());
    assert_eq!(decoded.fs_identities(), snapshot.fs_identities());
    assert_eq!(decoded.paths().len(), 3);
    assert_eq!(decoded.objects().len(), 3);
    assert_eq!(
        decoded.name_bytes(decoded.entry(PathId(1)).unwrap()),
        Some(&b"first"[..])
    );
    assert_eq!(
        decoded.name_bytes(decoded.entry(PathId(2)).unwrap()),
        Some(&b"second\xff"[..])
    );
}

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            self.next_u32() as usize % n
        }
    }
}

fn mutate_once(rng: &mut Lcg, original: &[u8]) -> Vec<u8> {
    let mut out = original.to_vec();
    match rng.next_u32() % 5 {
        0 => {
            let flips = 1 + rng.below(4);
            for _ in 0..flips {
                if !out.is_empty() {
                    let index = rng.below(out.len());
                    out[index] ^= (rng.next_u32() as u8) | 1;
                }
            }
        }
        1 => {
            let len = rng.below(out.len() + 1);
            out.truncate(len);
        }
        2 => {
            let pos = rng.below(out.len() + 1);
            let count = 1 + rng.below(8);
            let inserted: Vec<u8> = (0..count).map(|_| rng.next_u32() as u8).collect();
            out.splice(pos..pos, inserted);
        }
        3 => {
            if !out.is_empty() {
                let pos = rng.below(out.len());
                let count = (1 + rng.below(8)).min(out.len() - pos);
                for byte in &mut out[pos..pos + count] {
                    *byte = rng.next_u32() as u8;
                }
            }
        }
        _ => {
            let count = 1 + rng.below(16);
            for _ in 0..count {
                out.push(rng.next_u32() as u8);
            }
        }
    }
    out
}

#[test]
fn randomized_corruption_never_panics() {
    let snapshot_bytes = valid_snapshot();
    let mut journal_bytes = encode_header(2);
    for k in 0..3u32 {
        journal_bytes
            .extend_from_slice(&encode_frame(2 + u64::from(k), &common::replay_batch(k)).unwrap());
    }
    assert_eq!(read_journal(&journal_bytes, 1).frames.len(), 3);

    let mut rng = Lcg::new(0x5eed_1234_abcd_9876);
    for iteration in 0..2000usize {
        if iteration % 2 == 0 {
            let mutated = mutate_once(&mut rng, &snapshot_bytes);
            if let Ok(snapshot) = decode_snapshot(&mutated) {
                // Anything accepted must re-encode and decode again safely.
                let reencoded = encode_snapshot(&snapshot);
                if let Ok(reencoded) = reencoded {
                    assert!(decode_snapshot(&reencoded).is_ok(), "iteration {iteration}");
                }
            }
        } else {
            let mutated = mutate_once(&mut rng, &journal_bytes);
            let snapshot_seq = match iteration % 8 {
                0 => 0,
                1 => 1,
                2 => u64::MAX,
                3 => u64::MAX - 1,
                _ => rng.next_u32() as u64,
            };
            let scan = read_journal(&mutated, snapshot_seq);
            assert_eq!(
                scan.valid_bytes + scan.discarded_tail_bytes,
                mutated.len(),
                "iteration {iteration}"
            );
            assert!(scan.valid_bytes <= mutated.len());
            if scan.gap {
                assert!(scan.frames.is_empty(), "iteration {iteration}");
            }
            if scan.header.is_none() {
                assert!(scan.frames.is_empty(), "iteration {iteration}");
                assert_eq!(scan.valid_bytes, 0, "iteration {iteration}");
            }
            // Frames in a scan always form a contiguous increasing sequence.
            for pair in scan.frames.windows(2) {
                assert_eq!(pair[0].seq + 1, pair[1].seq, "iteration {iteration}");
            }
        }
    }
}

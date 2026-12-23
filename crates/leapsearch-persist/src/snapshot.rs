//! Snapshot format v1: encoding and strict validation/decoding.
//!
//! The snapshot is a self-describing little-endian file with a fixed header, a
//! section table and self-contained section payloads. Decoding validates every
//! offset, length, count, checksum and cross-reference before any structure is
//! trusted, so corrupt or hostile cache files can never panic or over-allocate.

use std::collections::{HashMap, HashSet};

use leapsearch_index::{IndexSnapshot, NameArena, ObjectTable, PathTable, SnapshotParts};
use leapsearch_types::{
    FilesystemIdentity, NameRef, ObjectId, ObjectMeta, PathEntry, PathFlags, PathId, RootId,
    RootRecord, SnapshotVersion, ValidField,
};

use crate::format::{
    MAX_EXCLUSIONS, MAX_FS_COUNT, MAX_FS_TYPE_LEN, MAX_NAME_LEN, MAX_ROOTS, MAX_SECTIONS,
    PATH_FLAGS_MASK, PersistError, Reader, SCHEMA_VERSION, SECTION_ARENAS, SECTION_ENTRY_LEN,
    SECTION_OBJECT_TABLE, SECTION_PATH_TABLE, SECTION_ROOTS, SECTION_STATE,
    SNAPSHOT_FORMAT_VERSION, SNAPSHOT_HEADER_LEN, SNAPSHOT_MAGIC, Writer, check_name, crc32c,
    read_object_meta, read_root_record, write_object_meta, write_root_record,
};

/// Hard cap on placeholder slots created after the highest live ID.
///
/// Live IDs must be preserved for journal replay, but a crafted file must not
/// be able to make the loader materialise a multi-gigabyte table. A snapshot
/// whose counters are further than this beyond the highest live ID is
/// rejected; the cache is rebuildable, so that is safe.
const MAX_DEAD_SLOTS: u32 = 1 << 20;

const REQUIRED_SECTIONS: [u32; 5] = [
    SECTION_ROOTS,
    SECTION_PATH_TABLE,
    SECTION_OBJECT_TABLE,
    SECTION_ARENAS,
    SECTION_STATE,
];

/// Encodes `snapshot` with the frame sequence recorded in the snapshot.
pub fn encode_snapshot(snapshot: &IndexSnapshot) -> Result<Vec<u8>, PersistError> {
    encode_snapshot_at(snapshot, snapshot.frame_seq())
}

/// Encodes `snapshot` while overriding the header frame sequence.
///
/// Checkpoints use this so the written snapshot names the exact journal frame
/// boundary it represents, which may differ from the snapshot's own field.
pub(crate) fn encode_snapshot_at(
    snapshot: &IndexSnapshot,
    frame_seq: u64,
) -> Result<Vec<u8>, PersistError> {
    let (path_payload, arena_bytes) = encode_path_table(snapshot)?;
    let sections = vec![
        (SECTION_ROOTS, encode_roots(snapshot)?),
        (SECTION_PATH_TABLE, path_payload),
        (SECTION_OBJECT_TABLE, encode_objects(snapshot)?),
        (
            SECTION_ARENAS,
            encode_arenas(&arena_bytes, snapshot.fs_identities())?,
        ),
        (SECTION_STATE, encode_state(snapshot)?),
    ];

    let section_count = u32::try_from(sections.len()).expect("five sections");
    let table_offset = u64::from(SNAPSHOT_HEADER_LEN);
    let mut next_offset = table_offset
        .checked_add(u64::from(section_count) * SECTION_ENTRY_LEN)
        .ok_or(PersistError::LimitExceeded("snapshot size"))?;

    let mut out = Writer::with_capacity(
        usize::try_from(next_offset).unwrap_or(0)
            + sections.iter().map(|(_, p)| p.len()).sum::<usize>(),
    );
    out.bytes(&SNAPSHOT_MAGIC);
    out.u32(SNAPSHOT_FORMAT_VERSION);
    out.u32(SNAPSHOT_HEADER_LEN);
    out.u32(crate::format::ENDIAN_MARKER);
    out.u64(frame_seq);
    out.u64(snapshot.index_epoch());
    out.u32(snapshot.fold_version());
    out.u32(SCHEMA_VERSION);
    out.u32(section_count);
    out.u64(table_offset);
    out.i64(created_unix_secs());
    out.u32(0);
    let header_crc = crc32c(out.as_slice());
    out.u32(header_crc);
    debug_assert_eq!(out.len(), SNAPSHOT_HEADER_LEN as usize);

    for (id, payload) in &sections {
        let len = u64::try_from(payload.len())
            .map_err(|_| PersistError::LimitExceeded("section length"))?;
        out.u32(*id);
        out.u32(SCHEMA_VERSION);
        out.u32(0);
        out.u64(next_offset);
        out.u64(len);
        out.u32(crc32c(payload));
        next_offset = next_offset
            .checked_add(len)
            .ok_or(PersistError::LimitExceeded("snapshot size"))?;
    }
    for (_, payload) in &sections {
        out.bytes(payload);
    }
    Ok(out.into_vec())
}

fn created_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

fn encode_roots(snapshot: &IndexSnapshot) -> Result<Vec<u8>, PersistError> {
    let roots = snapshot.roots();
    let mut w = Writer::new();
    w.u32(u32::try_from(roots.len()).map_err(|_| PersistError::LimitExceeded("root count"))?);
    let mut seen_ids = HashSet::with_capacity(roots.len());
    let mut seen_paths = HashSet::with_capacity(roots.len());
    for root in roots {
        if root.root_path_id == PathId::NONE {
            return Err(PersistError::Corrupt("root record has no root path id"));
        }
        if !seen_ids.insert(root.root_id) {
            return Err(PersistError::Corrupt("duplicate root id"));
        }
        if !seen_paths.insert(root.root_path_id) {
            return Err(PersistError::Corrupt("duplicate root path id"));
        }
        if root.exclusions.len() > MAX_EXCLUSIONS {
            return Err(PersistError::LimitExceeded("too many exclusions"));
        }
        write_root_record(&mut w, root)?;
    }
    Ok(w.into_vec())
}

fn encode_path_table(snapshot: &IndexSnapshot) -> Result<(Vec<u8>, Vec<u8>), PersistError> {
    let mut arena = Vec::new();
    let mut remap: HashMap<(u32, u16), (u32, u16)> = HashMap::new();
    let mut w = Writer::new();
    let live_count = snapshot.paths().iter_live().count();
    let live_count =
        u32::try_from(live_count).map_err(|_| PersistError::LimitExceeded("path count"))?;
    w.u32(live_count);

    let mut last_id = None;
    for (path_id, entry) in snapshot.paths().iter_live() {
        if path_id == PathId::NONE || entry.object_id == ObjectId::NONE {
            return Err(PersistError::Corrupt("live entry has sentinel id"));
        }
        if let Some(previous) = last_id
            && path_id <= previous
        {
            return Err(PersistError::Corrupt("path ids not increasing"));
        }
        last_id = Some(path_id);
        if entry.flags.bits() & !PATH_FLAGS_MASK != 0 {
            return Err(PersistError::Corrupt("unknown path flag bits"));
        }
        if snapshot.object(entry.object_id).is_none() {
            return Err(PersistError::Corrupt("path references missing object"));
        }
        let is_root = entry.flags.contains(PathFlags::ROOT_RECORD);
        if !is_root && (entry.parent_id == PathId::NONE || entry.name_len == 0) {
            return Err(PersistError::Corrupt(
                "non-root entry has no parent or name",
            ));
        }
        if is_root && entry.parent_id != PathId::NONE {
            return Err(PersistError::Corrupt("root record has a parent"));
        }
        let name = snapshot
            .names()
            .get(entry.name_ref())
            .ok_or(PersistError::Corrupt("path name out of arena bounds"))?;
        if name.len() > MAX_NAME_LEN {
            return Err(PersistError::Corrupt("name exceeds NAME_MAX"));
        }
        if !name.is_empty() {
            check_name(name)?;
        }
        let (new_offset, new_len) = if name.is_empty() {
            (0, 0)
        } else {
            match remap.get(&(entry.name_offset, entry.name_len)) {
                Some(pair) => *pair,
                None => {
                    let offset = u32::try_from(arena.len())
                        .map_err(|_| PersistError::LimitExceeded("name arena offset"))?;
                    let len = u16::try_from(name.len())
                        .map_err(|_| PersistError::LimitExceeded("name length"))?;
                    arena.extend_from_slice(name);
                    if u32::try_from(arena.len()).is_err() {
                        return Err(PersistError::LimitExceeded("name arena offset"));
                    }
                    let pair = (offset, len);
                    remap.insert((entry.name_offset, entry.name_len), pair);
                    pair
                }
            }
        };
        w.u32(path_id.0);
        w.u32(entry.parent_id.0);
        w.u32(entry.object_id.0);
        w.u32(new_offset);
        w.u16(new_len);
        w.u16(entry.flags.bits());
    }
    Ok((w.into_vec(), arena))
}

fn encode_objects(snapshot: &IndexSnapshot) -> Result<Vec<u8>, PersistError> {
    let fs_count = snapshot.fs_identities().len();
    let mut w = Writer::new();
    let count = u32::try_from(snapshot.objects().len())
        .map_err(|_| PersistError::LimitExceeded("object count"))?;
    w.u32(count);
    for (object_id, meta) in snapshot.objects().iter() {
        if object_id == ObjectId::NONE {
            return Err(PersistError::Corrupt("object id is NONE"));
        }
        if meta.has(ValidField::FS_ID) {
            if usize::try_from(meta.fs_id).map_or(true, |idx| idx >= fs_count) {
                return Err(PersistError::Corrupt("object fs_id out of range"));
            }
        } else if meta.fs_id != 0 {
            return Err(PersistError::Corrupt("fs_id set without FS_ID validity"));
        }
        w.u32(object_id.0);
        write_object_meta(&mut w, meta);
    }
    Ok(w.into_vec())
}

fn encode_arenas(
    arena_bytes: &[u8],
    identities: &[FilesystemIdentity],
) -> Result<Vec<u8>, PersistError> {
    let mut w = Writer::new();
    w.u32(
        u32::try_from(arena_bytes.len())
            .map_err(|_| PersistError::LimitExceeded("name arena length"))?,
    );
    w.bytes(arena_bytes);
    w.u32(
        u32::try_from(identities.len())
            .map_err(|_| PersistError::LimitExceeded("filesystem count"))?,
    );
    let mut seen = HashSet::with_capacity(identities.len());
    for identity in identities {
        if !seen.insert((identity.dev_major, identity.dev_minor)) {
            return Err(PersistError::Corrupt("duplicate filesystem identity"));
        }
        if identity.fs_type.len() > MAX_FS_TYPE_LEN {
            return Err(PersistError::LimitExceeded("filesystem type too long"));
        }
        w.u32(identity.dev_major);
        w.u32(identity.dev_minor);
        w.u16(
            u16::try_from(identity.fs_type.len())
                .map_err(|_| PersistError::LimitExceeded("filesystem type length"))?,
        );
        w.bytes(&identity.fs_type);
    }
    Ok(w.into_vec())
}

fn encode_state(snapshot: &IndexSnapshot) -> Result<Vec<u8>, PersistError> {
    let mut w = Writer::new();
    w.u64(snapshot.version().0);
    w.u32(snapshot.next_path_id());
    w.u32(snapshot.next_object_id());
    Ok(w.into_vec())
}

#[derive(Debug, Clone, Copy)]
struct SectionEntry {
    id: u32,
    schema_version: u32,
    offset: u64,
    len: u64,
    crc32c: u32,
}

/// Decodes and fully validates a snapshot file.
pub fn decode_snapshot(bytes: &[u8]) -> Result<IndexSnapshot, PersistError> {
    let mut r = Reader::new(bytes);
    let magic = r.array::<8>()?;
    if magic != SNAPSHOT_MAGIC {
        return Err(PersistError::Corrupt("bad snapshot magic"));
    }
    let format_version = r.u32()?;
    if format_version != SNAPSHOT_FORMAT_VERSION {
        return Err(PersistError::UnsupportedVersion {
            found: format_version,
            expected: SNAPSHOT_FORMAT_VERSION,
        });
    }
    let header_len = r.u32()?;
    if header_len != SNAPSHOT_HEADER_LEN {
        return Err(PersistError::Corrupt("unexpected header length"));
    }
    let endian = r.u32()?;
    if endian != crate::format::ENDIAN_MARKER {
        return Err(PersistError::Corrupt("bad endian marker"));
    }
    let frame_seq = r.u64()?;
    let index_epoch = r.u64()?;
    let fold_version = r.u32()?;
    let index_schema_version = r.u32()?;
    if index_schema_version != SCHEMA_VERSION {
        return Err(PersistError::UnsupportedVersion {
            found: index_schema_version,
            expected: SCHEMA_VERSION,
        });
    }
    let section_count = r.u32()?;
    let table_offset = r.u64()?;
    let _created = r.i64()?;
    if r.u32()? != 0 {
        return Err(PersistError::Corrupt("non-zero header reserved field"));
    }
    let header_crc = r.u32()?;
    debug_assert_eq!(r.position(), SNAPSHOT_HEADER_LEN as usize);
    let header_end = SNAPSHOT_HEADER_LEN as usize;
    if crc32c(&bytes[..header_end - 4]) != header_crc {
        return Err(PersistError::ChecksumMismatch("snapshot header"));
    }
    if table_offset != u64::from(SNAPSHOT_HEADER_LEN) {
        return Err(PersistError::Corrupt("unexpected section table offset"));
    }
    let section_count =
        usize::try_from(section_count).map_err(|_| PersistError::LimitExceeded("section count"))?;
    if section_count == 0 || section_count > MAX_SECTIONS {
        return Err(PersistError::LimitExceeded("section count"));
    }
    let table_len = u64::try_from(section_count)
        .ok()
        .and_then(|n| n.checked_mul(SECTION_ENTRY_LEN))
        .ok_or(PersistError::LimitExceeded("section table length"))?;
    let table_end = table_offset
        .checked_add(table_len)
        .ok_or(PersistError::Corrupt("section table offset overflow"))?;
    if table_end > bytes.len() as u64 {
        return Err(PersistError::Truncated);
    }

    let mut sections = Vec::with_capacity(section_count);
    let mut seen = HashSet::with_capacity(section_count);
    for _ in 0..section_count {
        let id = r.u32()?;
        let schema_version = r.u32()?;
        let flags = r.u32()?;
        let offset = r.u64()?;
        let len = r.u64()?;
        let crc = r.u32()?;
        if flags != 0 {
            return Err(PersistError::Corrupt("unknown section flags"));
        }
        if !seen.insert(id) {
            return Err(PersistError::Corrupt("duplicate section id"));
        }
        let end = offset
            .checked_add(len)
            .ok_or(PersistError::Corrupt("section offset overflow"))?;
        if offset < table_end {
            return Err(PersistError::Corrupt("section overlaps header or table"));
        }
        if end > bytes.len() as u64 {
            return Err(PersistError::Truncated);
        }
        sections.push(SectionEntry {
            id,
            schema_version,
            offset,
            len,
            crc32c: crc,
        });
    }
    debug_assert_eq!(r.position() as u64, table_end);

    let mut ranges: Vec<(u64, u64)> = sections
        .iter()
        .map(|section| (section.offset, section.offset + section.len))
        .collect();
    ranges.sort_unstable();
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(PersistError::Corrupt("overlapping sections"));
        }
    }
    if ranges.last().map(|range| range.1) != Some(bytes.len() as u64) {
        return Err(PersistError::Corrupt("trailing bytes after sections"));
    }

    for section in &sections {
        let start = usize::try_from(section.offset).map_err(|_| PersistError::Truncated)?;
        let end =
            usize::try_from(section.offset + section.len).map_err(|_| PersistError::Truncated)?;
        let payload = &bytes[start..end];
        if crc32c(payload) != section.crc32c {
            return Err(PersistError::ChecksumMismatch("snapshot section"));
        }
        if REQUIRED_SECTIONS.contains(&section.id) && section.schema_version != SCHEMA_VERSION {
            return Err(PersistError::UnsupportedVersion {
                found: section.schema_version,
                expected: SCHEMA_VERSION,
            });
        }
    }

    let payload = |id: u32| -> Result<&[u8], PersistError> {
        let section = sections
            .iter()
            .find(|section| section.id == id)
            .ok_or(PersistError::Corrupt("missing required section"))?;
        let start = usize::try_from(section.offset).map_err(|_| PersistError::Truncated)?;
        let end =
            usize::try_from(section.offset + section.len).map_err(|_| PersistError::Truncated)?;
        Ok(&bytes[start..end])
    };

    let (names, fs_identities) = decode_arenas(payload(SECTION_ARENAS)?)?;
    let objects = decode_objects(payload(SECTION_OBJECT_TABLE)?, fs_identities.len())?;
    let roots = decode_roots(payload(SECTION_ROOTS)?)?;
    let live_paths = decode_paths(payload(SECTION_PATH_TABLE)?, &names, &objects)?;
    let state = decode_state(payload(SECTION_STATE)?, &live_paths, &objects)?;
    validate_roots(&roots, &live_paths)?;

    let mut paths = PathTable::new();
    for _ in 0..state.next_path_id {
        paths.push(PathEntry::new(
            PathId::NONE,
            ObjectId::NONE,
            0,
            0,
            PathFlags::EMPTY,
        ));
    }
    for (id, entry) in &live_paths {
        *paths
            .get_mut(*id)
            .ok_or(PersistError::Corrupt("path id out of range"))? = *entry;
    }
    let mut object_table = ObjectTable::new();
    for _ in 0..state.next_object_id {
        object_table.push(ObjectMeta::default());
    }
    for (id, meta) in &objects {
        *object_table
            .get_mut(*id)
            .ok_or(PersistError::Corrupt("object id out of range"))? = *meta;
    }

    Ok(IndexSnapshot::from_parts(SnapshotParts {
        version: SnapshotVersion(state.version),
        frame_seq,
        index_epoch,
        fold_version,
        paths,
        objects: object_table,
        names,
        roots,
        fs_identities,
        next_path_id: state.next_path_id,
        next_object_id: state.next_object_id,
    }))
}

fn decode_arenas(payload: &[u8]) -> Result<(NameArena, Vec<FilesystemIdentity>), PersistError> {
    let mut r = Reader::new(payload);
    let arena_len = r.u32()? as usize;
    let arena_bytes = r.bytes(arena_len)?.to_vec();
    let names = if arena_bytes.is_empty() {
        NameArena::new()
    } else {
        NameArena::from_chunks(vec![arena_bytes])
            .map_err(|_| PersistError::LimitExceeded("name arena offset overflow"))?
    };
    let fs_count = r.u32()? as usize;
    if fs_count > MAX_FS_COUNT {
        return Err(PersistError::LimitExceeded("filesystem count"));
    }
    r.expect_items(fs_count, 10, "filesystem count exceeds section length")?;
    let mut identities = Vec::with_capacity(fs_count.min(256));
    let mut seen = HashSet::with_capacity(fs_count);
    for _ in 0..fs_count {
        let dev_major = r.u32()?;
        let dev_minor = r.u32()?;
        let len = r.u16()? as usize;
        if len > MAX_FS_TYPE_LEN {
            return Err(PersistError::LimitExceeded("filesystem type too long"));
        }
        let fs_type = r.bytes(len)?.to_vec();
        if !seen.insert((dev_major, dev_minor)) {
            return Err(PersistError::Corrupt("duplicate filesystem identity"));
        }
        identities.push(FilesystemIdentity {
            dev_major,
            dev_minor,
            fs_type,
        });
    }
    r.finish()?;
    Ok((names, identities))
}

fn decode_objects(
    payload: &[u8],
    fs_count: usize,
) -> Result<Vec<(ObjectId, ObjectMeta)>, PersistError> {
    let mut r = Reader::new(payload);
    let count = r.u32()? as usize;
    r.expect_items(count, 112, "object count exceeds section length")?;
    let mut objects = Vec::with_capacity(count.min(1024));
    let mut last = None;
    for _ in 0..count {
        let object_id = ObjectId(r.u32()?);
        if object_id == ObjectId::NONE {
            return Err(PersistError::Corrupt("object id is NONE"));
        }
        if let Some(previous) = last
            && object_id <= previous
        {
            return Err(PersistError::Corrupt("object ids not increasing"));
        }
        let meta = read_object_meta(&mut r)?;
        if meta.has(ValidField::FS_ID) {
            if usize::try_from(meta.fs_id).map_or(true, |idx| idx >= fs_count) {
                return Err(PersistError::Corrupt("object fs_id out of range"));
            }
        } else if meta.fs_id != 0 {
            return Err(PersistError::Corrupt("fs_id set without FS_ID validity"));
        }
        objects.push((object_id, meta));
        last = Some(object_id);
    }
    r.finish()?;
    Ok(objects)
}

fn decode_roots(payload: &[u8]) -> Result<Vec<RootRecord>, PersistError> {
    let mut r = Reader::new(payload);
    let count = r.u32()? as usize;
    if count > MAX_ROOTS {
        return Err(PersistError::LimitExceeded("root count"));
    }
    r.expect_items(count, 20, "root count exceeds section length")?;
    let mut roots = Vec::with_capacity(count.min(64));
    let mut ids = HashSet::with_capacity(count);
    let mut paths = HashSet::with_capacity(count);
    for _ in 0..count {
        let root = read_root_record(&mut r)?;
        if root.root_id == RootId::NONE {
            return Err(PersistError::Corrupt("root id is NONE"));
        }
        if root.root_path_id == PathId::NONE {
            return Err(PersistError::Corrupt("root path id is NONE"));
        }
        if !ids.insert(root.root_id) {
            return Err(PersistError::Corrupt("duplicate root id"));
        }
        if !paths.insert(root.root_path_id) {
            return Err(PersistError::Corrupt("duplicate root path id"));
        }
        roots.push(root);
    }
    r.finish()?;
    Ok(roots)
}

fn decode_paths(
    payload: &[u8],
    names: &NameArena,
    objects: &[(ObjectId, ObjectMeta)],
) -> Result<Vec<(PathId, PathEntry)>, PersistError> {
    let mut r = Reader::new(payload);
    let count = r.u32()? as usize;
    r.expect_items(count, 20, "path count exceeds section length")?;
    let object_ids: HashSet<ObjectId> = objects.iter().map(|(id, _)| *id).collect();
    let arena_len = names.len_bytes();
    let mut paths = Vec::with_capacity(count.min(1024));
    let mut seen_names: HashSet<(PathId, Vec<u8>)> = HashSet::with_capacity(count);
    let mut last = None;
    for _ in 0..count {
        let path_id = PathId(r.u32()?);
        let parent_id = PathId(r.u32()?);
        let object_id = ObjectId(r.u32()?);
        let name_offset = r.u32()?;
        let name_len = r.u16()?;
        let flags = PathFlags::from_bits(r.u16()?);
        if path_id == PathId::NONE {
            return Err(PersistError::Corrupt("path id is NONE"));
        }
        if let Some(previous) = last
            && path_id <= previous
        {
            return Err(PersistError::Corrupt("path ids not increasing"));
        }
        last = Some(path_id);
        if flags.bits() & !PATH_FLAGS_MASK != 0 {
            return Err(PersistError::Corrupt("unknown path flag bits"));
        }
        if !flags.contains(PathFlags::LIVE) {
            return Err(PersistError::Corrupt("serialized path is not live"));
        }
        if object_id == ObjectId::NONE || !object_ids.contains(&object_id) {
            return Err(PersistError::Corrupt("path references missing object"));
        }
        let is_root = flags.contains(PathFlags::ROOT_RECORD);
        if is_root {
            if parent_id != PathId::NONE {
                return Err(PersistError::Corrupt("root record has a parent"));
            }
            if name_len == 0 {
                if name_offset != 0 {
                    return Err(PersistError::Corrupt("empty name with non-zero offset"));
                }
            } else if name_len as usize > MAX_NAME_LEN {
                return Err(PersistError::Corrupt("root name exceeds NAME_MAX"));
            }
        } else {
            if parent_id == PathId::NONE {
                return Err(PersistError::Corrupt("non-root entry has no parent"));
            }
            if name_len == 0 || name_len as usize > MAX_NAME_LEN {
                return Err(PersistError::Corrupt("invalid name length"));
            }
        }
        if name_len > 0 {
            let end = usize::try_from(name_offset)
                .ok()
                .and_then(|offset| offset.checked_add(name_len as usize))
                .ok_or(PersistError::Corrupt("name range overflow"))?;
            if end > arena_len {
                return Err(PersistError::Corrupt("name out of arena bounds"));
            }
            let name = names
                .get(NameRef {
                    offset: name_offset,
                    len: name_len,
                })
                .ok_or(PersistError::Corrupt("name out of arena bounds"))?;
            check_name(name)?;
            if !is_root && !seen_names.insert((parent_id, name.to_vec())) {
                return Err(PersistError::Corrupt("duplicate (parent, name)"));
            }
        }
        paths.push((
            path_id,
            PathEntry::new(parent_id, object_id, name_offset, name_len, flags),
        ));
    }
    r.finish()?;

    let by_id: HashMap<PathId, &PathEntry> = paths.iter().map(|(id, e)| (*id, e)).collect();
    for (_, entry) in &paths {
        if entry.parent_id != PathId::NONE && !by_id.contains_key(&entry.parent_id) {
            return Err(PersistError::Corrupt("missing parent path entry"));
        }
    }
    validate_acyclic(&by_id)?;
    Ok(paths)
}

fn validate_acyclic(by_id: &HashMap<PathId, &PathEntry>) -> Result<(), PersistError> {
    const MAX_DEPTH: usize = 4096;
    let mut done: HashSet<PathId> = HashSet::with_capacity(by_id.len());
    let mut chain: Vec<PathId> = Vec::new();
    for &start in by_id.keys() {
        if done.contains(&start) {
            continue;
        }
        chain.clear();
        let mut on_chain: HashSet<PathId> = HashSet::new();
        let mut current = Some(start);
        while let Some(id) = current {
            if done.contains(&id) {
                break;
            }
            if !on_chain.insert(id) {
                return Err(PersistError::Corrupt("cycle in parent links"));
            }
            chain.push(id);
            if chain.len() > MAX_DEPTH {
                return Err(PersistError::Corrupt("parent chain too deep"));
            }
            let entry = by_id
                .get(&id)
                .ok_or(PersistError::Corrupt("missing parent path entry"))?;
            current = (entry.parent_id != PathId::NONE).then_some(entry.parent_id);
        }
        done.extend(chain.drain(..));
    }
    Ok(())
}

struct DecodedState {
    version: u64,
    next_path_id: u32,
    next_object_id: u32,
}

fn decode_state(
    payload: &[u8],
    live_paths: &[(PathId, PathEntry)],
    objects: &[(ObjectId, ObjectMeta)],
) -> Result<DecodedState, PersistError> {
    let mut r = Reader::new(payload);
    let version = r.u64()?;
    let next_path_id = r.u32()?;
    let next_object_id = r.u32()?;
    r.finish()?;
    let max_path = live_paths.last().map(|(id, _)| id.0);
    let max_object = objects.last().map(|(id, _)| id.0);
    check_next_id(next_path_id, max_path, live_paths.len(), "next_path_id")?;
    check_next_id(next_object_id, max_object, objects.len(), "next_object_id")?;
    Ok(DecodedState {
        version,
        next_path_id,
        next_object_id,
    })
}

fn check_next_id(
    next: u32,
    max_live: Option<u32>,
    live_count: usize,
    what: &'static str,
) -> Result<(), PersistError> {
    if next == u32::MAX {
        return Err(PersistError::Corrupt("next id is NONE"));
    }
    if let Some(max) = max_live
        && next <= max
    {
        return Err(PersistError::Corrupt("next id does not exceed max live id"));
    }
    // Materialising the dense table allocates `next` slots, so bound the
    // total number of dead slots, not just the gap after the highest live id.
    // A hostile snapshot can otherwise name one live id near `u32::MAX` and
    // force a multi-gigabyte allocation.
    let max_slots = live_count
        .min(u32::MAX as usize - MAX_DEAD_SLOTS as usize)
        .saturating_add(MAX_DEAD_SLOTS as usize) as u32;
    if next > max_slots {
        return Err(PersistError::LimitExceeded(what));
    }
    Ok(())
}

fn validate_roots(
    roots: &[RootRecord],
    live_paths: &[(PathId, PathEntry)],
) -> Result<(), PersistError> {
    for root in roots {
        let index = live_paths
            .binary_search_by_key(&root.root_path_id, |(id, _)| *id)
            .map_err(|_| PersistError::Corrupt("root references missing path entry"))?;
        if !live_paths[index].1.flags.contains(PathFlags::ROOT_RECORD) {
            return Err(PersistError::Corrupt(
                "root path entry is not a root record",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::{FileKind, Timestamp};

    use crate::format::{ENDIAN_MARKER, MAX_ROOT_PATH_LEN, MAX_ROOTS};

    fn meta(ino: u64, kind: FileKind, fs_id: u32) -> ObjectMeta {
        let (major, minor) = if fs_id == 0 { (8, 1) } else { (0, 42) };
        ObjectMeta {
            dev: leapsearch_types::dev_from_major_minor(major, minor),
            ino,
            mode: 0o100_644,
            uid: 1000,
            gid: 1000,
            nlink: 1,
            kind,
            _pad: [0; 3],
            size: 10,
            mtime: Timestamp { sec: 100, nsec: 5 },
            ctime: Timestamp { sec: 101, nsec: 6 },
            btime: Timestamp::default(),
            atime: Timestamp::default(),
            mount_id: 7,
            validity: ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::KIND
                | ValidField::MODE
                | ValidField::FS_ID,
            fs_id,
        }
    }

    fn fixture() -> IndexSnapshot {
        let mut names = NameArena::new();
        let a = names.intern(b"a.txt").unwrap();
        let dir = names.intern(b"d\xffir").unwrap();
        let link = names.intern(b"link").unwrap();
        let x = names.intern(b"x").unwrap();

        let mut paths = PathTable::new();
        paths.push(PathEntry::new(
            PathId::NONE,
            ObjectId(0),
            0,
            0,
            PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
        ));
        paths.push(PathEntry::new(
            PathId(0),
            ObjectId(1),
            a.offset,
            a.len,
            PathFlags::LIVE | PathFlags::KIND_FILE,
        ));
        let dead = paths.push(PathEntry::new(
            PathId(0),
            ObjectId(2),
            dir.offset,
            dir.len,
            PathFlags::LIVE | PathFlags::KIND_DIR,
        ));
        paths.push(PathEntry::new(
            PathId(0),
            ObjectId(2),
            dir.offset,
            dir.len,
            PathFlags::LIVE | PathFlags::KIND_DIR | PathFlags::NAME_INVALID_UTF8,
        ));
        paths.push(PathEntry::new(
            PathId(3),
            ObjectId(1),
            link.offset,
            link.len,
            PathFlags::LIVE | PathFlags::KIND_FILE,
        ));
        paths.push(PathEntry::new(
            PathId::NONE,
            ObjectId(3),
            0,
            0,
            PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
        ));
        paths.push(PathEntry::new(
            PathId(5),
            ObjectId(4),
            x.offset,
            x.len,
            PathFlags::LIVE | PathFlags::KIND_SYMLINK,
        ));
        paths.remove(dead);

        let mut objects = ObjectTable::new();
        objects.push(meta(1, FileKind::Dir, 0));
        objects.push(meta(2, FileKind::File, 0));
        objects.push(meta(3, FileKind::Dir, 1));
        objects.push(meta(4, FileKind::Dir, 1));
        objects.push(meta(5, FileKind::Symlink, 0));

        let mut root0 = RootRecord::new(RootId(1), format!("/{}", "d".repeat(300)).into_bytes());
        root0.root_path_id = PathId(0);
        root0.include_hidden = true;
        root0.exclusions = vec![b"*.tmp".to_vec(), b"/home/\xff/skip".to_vec()];
        let mut root1 = RootRecord::new(RootId(2), b"/srv/\xffdata".to_vec());
        root1.root_path_id = PathId(5);
        root1.cross_mounts = true;
        root1.include_hidden = false;

        IndexSnapshot::from_parts(SnapshotParts {
            version: SnapshotVersion(42),
            frame_seq: 7,
            index_epoch: 0xDEAD_BEEF,
            fold_version: 3,
            paths,
            objects,
            names,
            roots: vec![root0, root1],
            fs_identities: vec![
                FilesystemIdentity {
                    dev_major: 8,
                    dev_minor: 1,
                    fs_type: b"ext4".to_vec(),
                },
                FilesystemIdentity {
                    dev_major: 0,
                    dev_minor: 42,
                    fs_type: b"zfs0".to_vec(),
                },
            ],
            next_path_id: 7,
            next_object_id: 5,
        })
    }

    fn live_ids(snapshot: &IndexSnapshot) -> Vec<PathId> {
        snapshot.paths().iter_live().map(|(id, _)| id).collect()
    }

    fn recompute_header_crc(bytes: &mut [u8]) {
        let crc = crc32c(&bytes[..68]);
        bytes[68..72].copy_from_slice(&crc.to_le_bytes());
    }

    fn section_entry_pos(bytes: &[u8], id: u32) -> usize {
        let count = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;
        (0..count)
            .map(|index| 72 + index * 32)
            .find(|pos| u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap()) == id)
            .expect("section present")
    }

    fn patch_section(bytes: &mut [u8], id: u32, patch: impl FnOnce(&mut Vec<u8>)) {
        let pos = section_entry_pos(bytes, id);
        let offset = u64::from_le_bytes(bytes[pos + 12..pos + 20].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(bytes[pos + 20..pos + 28].try_into().unwrap()) as usize;
        let mut payload = bytes[offset..offset + len].to_vec();
        patch(&mut payload);
        assert_eq!(payload.len(), len, "patch must not resize the section");
        bytes[offset..offset + len].copy_from_slice(&payload);
        let crc = crc32c(&payload);
        bytes[pos + 28..pos + 32].copy_from_slice(&crc.to_le_bytes());
    }

    fn patch_path_record(bytes: &mut [u8], index: usize, patch: impl FnOnce(&mut [u8])) {
        patch_section(bytes, SECTION_PATH_TABLE, |payload| {
            let start = 4 + index * 20;
            patch(&mut payload[start..start + 20]);
        });
    }

    fn rebuild_with_sections(
        bytes: &[u8],
        transform: impl FnOnce(&mut Vec<(u32, u32, Vec<u8>)>),
    ) -> Vec<u8> {
        let mut r = Reader::new(bytes);
        r.bytes(8).unwrap();
        let _format_version = r.u32().unwrap();
        let _header_len = r.u32().unwrap();
        let _endian = r.u32().unwrap();
        let frame_seq = r.u64().unwrap();
        let index_epoch = r.u64().unwrap();
        let fold_version = r.u32().unwrap();
        let schema = r.u32().unwrap();
        let count = r.u32().unwrap() as usize;
        let table_offset = r.u64().unwrap() as usize;
        let created = r.i64().unwrap();
        let _reserved = r.u32().unwrap();
        let _header_crc = r.u32().unwrap();
        let mut table = Reader::new(&bytes[table_offset..]);
        let mut sections = Vec::with_capacity(count);
        for _ in 0..count {
            let id = table.u32().unwrap();
            let schema_version = table.u32().unwrap();
            let _flags = table.u32().unwrap();
            let offset = table.u64().unwrap() as usize;
            let len = table.u64().unwrap() as usize;
            let _crc = table.u32().unwrap();
            sections.push((id, schema_version, bytes[offset..offset + len].to_vec()));
        }
        transform(&mut sections);

        let mut w = Writer::new();
        w.bytes(&SNAPSHOT_MAGIC);
        w.u32(SNAPSHOT_FORMAT_VERSION);
        w.u32(SNAPSHOT_HEADER_LEN);
        w.u32(ENDIAN_MARKER);
        w.u64(frame_seq);
        w.u64(index_epoch);
        w.u32(fold_version);
        w.u32(schema);
        w.u32(u32::try_from(sections.len()).unwrap());
        w.u64(u64::from(SNAPSHOT_HEADER_LEN));
        w.i64(created);
        w.u32(0);
        let crc = crc32c(w.as_slice());
        w.u32(crc);
        let mut offset =
            u64::from(SNAPSHOT_HEADER_LEN) + 32 * u64::try_from(sections.len()).unwrap();
        for (id, schema_version, payload) in &sections {
            w.u32(*id);
            w.u32(*schema_version);
            w.u32(0);
            w.u64(offset);
            w.u64(u64::try_from(payload.len()).unwrap());
            w.u32(crc32c(payload));
            offset += u64::try_from(payload.len()).unwrap();
        }
        for (_, _, payload) in &sections {
            w.bytes(payload);
        }
        w.into_vec()
    }

    fn roots_payload(roots: &[RootRecord]) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(u32::try_from(roots.len()).unwrap());
        for root in roots {
            write_root_record(&mut w, root).unwrap();
        }
        w.into_vec()
    }

    fn state_payload(version: u64, next_path_id: u32, next_object_id: u32) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(version);
        w.u32(next_path_id);
        w.u32(next_object_id);
        w.into_vec()
    }

    #[test]
    fn roundtrip_preserves_every_field() {
        let snapshot = fixture();
        let encoded = encode_snapshot(&snapshot).unwrap();
        let decoded = decode_snapshot(&encoded).unwrap();

        assert_eq!(decoded.version(), snapshot.version());
        assert_eq!(decoded.frame_seq(), snapshot.frame_seq());
        assert_eq!(decoded.index_epoch(), snapshot.index_epoch());
        assert_eq!(decoded.fold_version(), snapshot.fold_version());
        assert_eq!(decoded.roots(), snapshot.roots());
        assert_eq!(decoded.fs_identities(), snapshot.fs_identities());
        assert_eq!(decoded.next_path_id(), snapshot.next_path_id());
        assert_eq!(decoded.next_object_id(), snapshot.next_object_id());
        assert_eq!(decoded.live_path_count(), snapshot.live_path_count());

        let original_objects: Vec<(ObjectId, ObjectMeta)> =
            snapshot.objects().iter().map(|(id, m)| (id, *m)).collect();
        let decoded_objects: Vec<(ObjectId, ObjectMeta)> =
            decoded.objects().iter().map(|(id, m)| (id, *m)).collect();
        assert_eq!(decoded_objects, original_objects);

        assert_eq!(live_ids(&decoded), live_ids(&snapshot));
        for id in live_ids(&snapshot) {
            let before = snapshot.entry(id).unwrap();
            let after = decoded.entry(id).unwrap();
            assert_eq!(after.parent_id, before.parent_id);
            assert_eq!(after.object_id, before.object_id);
            assert_eq!(after.flags, before.flags);
            assert_eq!(
                decoded.name_bytes(after),
                snapshot.name_bytes(before),
                "name mismatch for {id}"
            );
            let mut before_path = Vec::new();
            let mut after_path = Vec::new();
            snapshot.reconstruct_path(id, &mut before_path).unwrap();
            decoded.reconstruct_path(id, &mut after_path).unwrap();
            assert_eq!(after_path, before_path);
        }

        let dead = decoded.entry(PathId(2)).unwrap();
        assert_eq!(dead.flags, PathFlags::EMPTY);
        assert_eq!(decoded.names().len_bytes(), 5 + 4 + 4 + 1);
        assert_eq!(decoded.reconstruct_path(PathId(4), &mut Vec::new()), Ok(()));
    }

    #[test]
    fn roundtrip_with_trailing_dead_slots_keeps_next_id() {
        let snapshot = fixture();
        let mut paths = snapshot.paths().clone();
        paths.remove(PathId(5));
        paths.remove(PathId(6));
        let trailing = IndexSnapshot::from_parts(SnapshotParts {
            version: snapshot.version(),
            frame_seq: snapshot.frame_seq(),
            index_epoch: snapshot.index_epoch(),
            fold_version: snapshot.fold_version(),
            paths,
            objects: snapshot.objects().clone(),
            names: snapshot.names().clone(),
            roots: vec![snapshot.roots()[0].clone()],
            fs_identities: snapshot.fs_identities().to_vec(),
            next_path_id: 7,
            next_object_id: snapshot.next_object_id(),
        });
        let decoded = decode_snapshot(&encode_snapshot(&trailing).unwrap()).unwrap();
        assert_eq!(decoded.next_path_id(), 7);
        assert_eq!(decoded.paths().len(), 7);
        assert_eq!(decoded.entry(PathId(5)).unwrap().flags, PathFlags::EMPTY);
        assert_eq!(decoded.entry(PathId(6)).unwrap().flags, PathFlags::EMPTY);
    }

    #[test]
    fn frame_seq_override_wins() {
        let snapshot = fixture();
        let encoded = encode_snapshot_at(&snapshot, 99).unwrap();
        let decoded = decode_snapshot(&encoded).unwrap();
        assert_eq!(decoded.frame_seq(), 99);
        assert_eq!(decoded.version(), snapshot.version());
    }

    #[test]
    fn header_field_corruption_is_rejected() {
        let encoded = encode_snapshot(&fixture()).unwrap();

        let mut bad_magic = encoded.clone();
        bad_magic[0] ^= 0xFF;
        assert!(matches!(
            decode_snapshot(&bad_magic),
            Err(PersistError::Corrupt(_))
        ));

        let mut bad_version = encoded.clone();
        bad_version[8..12].copy_from_slice(&3u32.to_le_bytes());
        assert!(matches!(
            decode_snapshot(&bad_version),
            Err(PersistError::UnsupportedVersion {
                found: 3,
                expected: 2
            })
        ));

        let mut bad_len = encoded.clone();
        bad_len[12..16].copy_from_slice(&71u32.to_le_bytes());
        assert!(decode_snapshot(&bad_len).is_err());

        let mut bad_endian = encoded.clone();
        bad_endian[16..20].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            decode_snapshot(&bad_endian),
            Err(PersistError::Corrupt(_))
        ));

        let mut bad_schema = encoded.clone();
        bad_schema[40..44].copy_from_slice(&9u32.to_le_bytes());
        assert!(matches!(
            decode_snapshot(&bad_schema),
            Err(PersistError::UnsupportedVersion {
                found: 9,
                expected: 2
            })
        ));

        let mut huge_count = encoded.clone();
        huge_count[44..48].copy_from_slice(&(MAX_SECTIONS as u32 + 1).to_le_bytes());
        recompute_header_crc(&mut huge_count);
        assert!(matches!(
            decode_snapshot(&huge_count),
            Err(PersistError::LimitExceeded(_))
        ));

        let mut bad_table = encoded.clone();
        bad_table[48..56].copy_from_slice(&64u64.to_le_bytes());
        assert!(decode_snapshot(&bad_table).is_err());

        let mut bad_reserved = encoded.clone();
        bad_reserved[64..68].copy_from_slice(&1u32.to_le_bytes());
        assert!(decode_snapshot(&bad_reserved).is_err());

        let mut bad_crc = encoded;
        bad_crc[68] ^= 1;
        assert!(matches!(
            decode_snapshot(&bad_crc),
            Err(PersistError::ChecksumMismatch(_))
        ));
    }

    #[test]
    fn section_table_corruption_is_rejected() {
        let encoded = encode_snapshot(&fixture()).unwrap();

        let mut bad_section_crc = encoded.clone();
        let pos = section_entry_pos(&bad_section_crc, SECTION_ROOTS);
        bad_section_crc[pos + 28] ^= 1;
        assert!(matches!(
            decode_snapshot(&bad_section_crc),
            Err(PersistError::ChecksumMismatch(_))
        ));

        let mut bad_section_schema = encoded.clone();
        let pos = section_entry_pos(&bad_section_schema, SECTION_STATE);
        bad_section_schema[pos + 4..pos + 8].copy_from_slice(&3u32.to_le_bytes());
        assert!(matches!(
            decode_snapshot(&bad_section_schema),
            Err(PersistError::UnsupportedVersion {
                found: 3,
                expected: 2
            })
        ));

        let mut bad_flags = encoded.clone();
        let pos = section_entry_pos(&bad_flags, SECTION_STATE);
        bad_flags[pos + 8..pos + 12].copy_from_slice(&1u32.to_le_bytes());
        assert!(decode_snapshot(&bad_flags).is_err());

        let mut offset_overflow = encoded.clone();
        let pos = section_entry_pos(&offset_overflow, SECTION_ROOTS);
        offset_overflow[pos + 12..pos + 20].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(decode_snapshot(&offset_overflow).is_err());

        let mut offset_past_end = encoded.clone();
        let pos = section_entry_pos(&offset_past_end, SECTION_ROOTS);
        offset_past_end[pos + 12..pos + 20]
            .copy_from_slice(&(u64::try_from(encoded.len()).unwrap() + 8).to_le_bytes());
        assert!(matches!(
            decode_snapshot(&offset_past_end),
            Err(PersistError::Truncated)
        ));

        let mut overlap = encoded.clone();
        let roots = section_entry_pos(&overlap, SECTION_ROOTS);
        let paths = section_entry_pos(&overlap, SECTION_PATH_TABLE);
        let roots_offset = u64::from_le_bytes(overlap[roots + 12..roots + 20].try_into().unwrap());
        overlap[paths + 12..paths + 20].copy_from_slice(&roots_offset.to_le_bytes());
        assert!(matches!(
            decode_snapshot(&overlap),
            Err(PersistError::Corrupt(_))
        ));

        let mut duplicate = encoded.clone();
        let state = section_entry_pos(&duplicate, SECTION_STATE);
        duplicate[state..state + 4].copy_from_slice(&SECTION_ROOTS.to_le_bytes());
        assert!(decode_snapshot(&duplicate).is_err());

        let missing = rebuild_with_sections(&encoded, |sections| {
            sections.retain(|(id, _, _)| *id != SECTION_STATE);
        });
        assert!(matches!(
            decode_snapshot(&missing),
            Err(PersistError::Corrupt(_))
        ));

        let unknown = rebuild_with_sections(&encoded, |sections| {
            sections.push((99, 7, vec![1, 2, 3]));
        });
        assert!(decode_snapshot(&unknown).is_ok());

        let mut unknown_bad_crc = unknown.clone();
        let pos = section_entry_pos(&unknown_bad_crc, 99);
        let offset =
            u64::from_le_bytes(unknown_bad_crc[pos + 12..pos + 20].try_into().unwrap()) as usize;
        unknown_bad_crc[offset] ^= 0xFF;
        assert!(matches!(
            decode_snapshot(&unknown_bad_crc),
            Err(PersistError::ChecksumMismatch(_))
        ));
    }

    #[test]
    fn state_counters_are_cross_validated() {
        let encoded = encode_snapshot(&fixture()).unwrap();

        let replace_state = |payload: Vec<u8>| {
            rebuild_with_sections(&encoded, |sections| {
                let entry = sections
                    .iter_mut()
                    .find(|(id, _, _)| *id == SECTION_STATE)
                    .unwrap();
                entry.2 = payload.clone();
            })
        };

        assert!(decode_snapshot(&replace_state(state_payload(1, 7, 5))).is_ok());
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, u32::MAX, 5))),
            Err(PersistError::Corrupt(_))
        ));
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, 6, 5))),
            Err(PersistError::Corrupt(_))
        ));
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, 4, 5))),
            Err(PersistError::Corrupt(_))
        ));
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, 7, u32::MAX))),
            Err(PersistError::Corrupt(_))
        ));
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, 7, 4))),
            Err(PersistError::Corrupt(_))
        ));
        assert!(matches!(
            decode_snapshot(&replace_state(state_payload(1, u32::MAX - 1, 5))),
            Err(PersistError::LimitExceeded(_))
        ));
        let mut trailing = state_payload(1, 7, 5);
        trailing.push(0);
        assert!(decode_snapshot(&replace_state(trailing)).is_err());
        assert!(decode_snapshot(&replace_state(vec![0; 12])).is_err());
    }

    #[test]
    fn sparse_high_ids_cannot_force_huge_tables() {
        // A single live id near 1.5M with a matching next id would otherwise
        // materialise a dense table of millions of dead slots.
        let mut encoded = encode_snapshot(&fixture()).unwrap();
        patch_path_record(&mut encoded, 5, |record| {
            record[0..4].copy_from_slice(&1_500_000u32.to_le_bytes());
        });
        patch_section(&mut encoded, SECTION_STATE, |payload| {
            payload[8..12].copy_from_slice(&1_500_001u32.to_le_bytes());
        });
        assert!(matches!(
            decode_snapshot(&encoded),
            Err(PersistError::LimitExceeded(_))
        ));

        let mut encoded = encode_snapshot(&fixture()).unwrap();
        patch_section(&mut encoded, SECTION_OBJECT_TABLE, |payload| {
            let count = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let last = 4 + (count - 1) * 112;
            payload[last..last + 4].copy_from_slice(&1_500_000u32.to_le_bytes());
        });
        // Point the only reference (path 6) at the renamed high object id.
        patch_path_record(&mut encoded, 5, |record| {
            record[8..12].copy_from_slice(&1_500_000u32.to_le_bytes());
        });
        patch_section(&mut encoded, SECTION_STATE, |payload| {
            payload[12..16].copy_from_slice(&1_500_001u32.to_le_bytes());
        });
        assert!(matches!(
            decode_snapshot(&encoded),
            Err(PersistError::LimitExceeded(_))
        ));
    }

    fn with_section(encoded: &[u8], id: u32, payload: &[u8]) -> Vec<u8> {
        let payload = payload.to_vec();
        rebuild_with_sections(encoded, move |sections| {
            let entry = sections.iter_mut().find(|(sid, _, _)| *sid == id).unwrap();
            entry.2 = payload.clone();
        })
    }

    #[test]
    fn root_records_are_cross_validated() {
        let encoded = encode_snapshot(&fixture()).unwrap();
        let roots = fixture().roots().to_vec();
        let valid_payload = roots_payload(&roots);
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &valid_payload)).is_ok());

        let mut duplicate_id = roots.clone();
        duplicate_id[1].root_id = duplicate_id[0].root_id;
        assert!(
            decode_snapshot(&with_section(
                &encoded,
                SECTION_ROOTS,
                &roots_payload(&duplicate_id)
            ))
            .is_err()
        );

        let mut duplicate_path = roots.clone();
        duplicate_path[1].root_path_id = duplicate_path[0].root_path_id;
        assert!(
            decode_snapshot(&with_section(
                &encoded,
                SECTION_ROOTS,
                &roots_payload(&duplicate_path)
            ))
            .is_err()
        );

        let mut missing_path = roots.clone();
        missing_path[0].root_path_id = PathId(999);
        assert!(
            decode_snapshot(&with_section(
                &encoded,
                SECTION_ROOTS,
                &roots_payload(&missing_path)
            ))
            .is_err()
        );

        let mut non_root_entry = roots.clone();
        non_root_entry[0].root_path_id = PathId(1);
        assert!(
            decode_snapshot(&with_section(
                &encoded,
                SECTION_ROOTS,
                &roots_payload(&non_root_entry)
            ))
            .is_err()
        );

        // root id NONE
        let mut payload = valid_payload.clone();
        payload[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // root path id NONE
        let mut payload = valid_payload.clone();
        payload[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // unknown policy flag bit
        let mut payload = valid_payload.clone();
        payload[12] |= 0x80;
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // relative root path (first root path starts at offset 20)
        let mut payload = valid_payload.clone();
        payload[20] = b'x';
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // NUL in root path
        let mut payload = valid_payload.clone();
        payload[21] = 0;
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // root path length over the limit (prefix record length field at 16..20)
        let mut payload = valid_payload.clone();
        payload[16..20].copy_from_slice(&(MAX_ROOT_PATH_LEN as u32 + 1).to_le_bytes());
        assert!(matches!(
            decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)),
            Err(PersistError::LimitExceeded(_))
        ));

        // exclusion count over the limit (after 20 bytes fixed + 301-byte path)
        let path_len = roots[0].path.len();
        let mut payload = valid_payload.clone();
        let count_at = 20 + path_len;
        payload[count_at..count_at + 4].copy_from_slice(&(MAX_EXCLUSIONS as u32 + 1).to_le_bytes());
        assert!(matches!(
            decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)),
            Err(PersistError::LimitExceeded(_))
        ));

        // exclusion length over the limit
        let mut payload = valid_payload.clone();
        let len_at = count_at + 4;
        payload[len_at..len_at + 4].copy_from_slice(&(MAX_ROOT_PATH_LEN as u32 + 1).to_le_bytes());
        assert!(matches!(
            decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)),
            Err(PersistError::LimitExceeded(_))
        ));

        // trailing byte in ROOTS payload
        let mut payload = valid_payload.clone();
        payload.push(0);
        assert!(decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)).is_err());

        // root count over the cap
        let mut payload = valid_payload;
        payload[0..4].copy_from_slice(&(MAX_ROOTS as u32 + 1).to_le_bytes());
        assert!(matches!(
            decode_snapshot(&with_section(&encoded, SECTION_ROOTS, &payload)),
            Err(PersistError::LimitExceeded(_))
        ));
    }

    #[test]
    fn path_table_records_are_cross_validated() {
        let encoded = encode_snapshot(&fixture()).unwrap();

        // record 1 is the live child "a.txt" under root 0.
        let mut missing_parent = encoded.clone();
        patch_path_record(&mut missing_parent, 1, |rec| {
            rec[4..8].copy_from_slice(&999u32.to_le_bytes());
        });
        assert!(decode_snapshot(&missing_parent).is_err());

        let mut no_parent = encoded.clone();
        patch_path_record(&mut no_parent, 1, |rec| {
            rec[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        });
        assert!(decode_snapshot(&no_parent).is_err());

        let mut root_with_parent = encoded.clone();
        patch_path_record(&mut root_with_parent, 0, |rec| {
            rec[4..8].copy_from_slice(&0u32.to_le_bytes());
        });
        assert!(decode_snapshot(&root_with_parent).is_err());

        let mut missing_object = encoded.clone();
        patch_path_record(&mut missing_object, 1, |rec| {
            rec[8..12].copy_from_slice(&999u32.to_le_bytes());
        });
        assert!(decode_snapshot(&missing_object).is_err());

        let mut out_of_bounds = encoded.clone();
        patch_path_record(&mut out_of_bounds, 1, |rec| {
            rec[12..16].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        });
        assert!(decode_snapshot(&out_of_bounds).is_err());

        let mut cycle = encoded.clone();
        patch_path_record(&mut cycle, 2, |rec| {
            // entry 2 has path_id 3; entry 3 (record 3) points at 3, so make 3 point at 4.
            rec[4..8].copy_from_slice(&4u32.to_le_bytes());
        });
        assert!(decode_snapshot(&cycle).is_err());

        let mut duplicate_name = encoded.clone();
        let mut cached = [0u8; 20];
        let mut scratch = encoded.clone();
        patch_path_record(&mut scratch, 1, |rec| {
            cached.copy_from_slice(rec);
        });
        patch_path_record(&mut duplicate_name, 5, |rec| {
            // point record 5 at parent 0 with "a.txt" copied from record 1
            rec[4..8].copy_from_slice(&0u32.to_le_bytes());
            rec[12..18].copy_from_slice(&cached[12..18]);
        });
        assert!(decode_snapshot(&duplicate_name).is_err());

        let mut empty_name = encoded.clone();
        patch_path_record(&mut empty_name, 1, |rec| {
            rec[16..18].copy_from_slice(&0u16.to_le_bytes());
        });
        assert!(decode_snapshot(&empty_name).is_err());

        let mut not_live = encoded.clone();
        patch_path_record(&mut not_live, 1, |rec| {
            rec[18..20].copy_from_slice(&0u16.to_le_bytes());
        });
        assert!(decode_snapshot(&not_live).is_err());

        let mut unknown_flags = encoded.clone();
        patch_path_record(&mut unknown_flags, 1, |rec| {
            rec[19] |= 0x80;
        });
        assert!(decode_snapshot(&unknown_flags).is_err());

        let mut path_id_none = encoded.clone();
        patch_path_record(&mut path_id_none, 1, |rec| {
            rec[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        });
        assert!(decode_snapshot(&path_id_none).is_err());

        let mut non_increasing = encoded.clone();
        patch_path_record(&mut non_increasing, 1, |rec| {
            rec[0..4].copy_from_slice(&0u32.to_le_bytes());
        });
        assert!(decode_snapshot(&non_increasing).is_err());
    }

    #[test]
    fn arena_bytes_are_validated() {
        let encoded = encode_snapshot(&fixture()).unwrap();

        // "a.txt" appears once in the compacted arena; rewrite it with a slash.
        let mut slash = encoded.clone();
        patch_section(&mut slash, SECTION_ARENAS, |payload| {
            let arena_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let arena = &payload[4..4 + arena_len];
            let pos = arena.windows(5).position(|w| w == b"a.txt").unwrap();
            payload[4 + pos + 1] = b'/';
        });
        assert!(decode_snapshot(&slash).is_err());

        let mut nul = encoded.clone();
        patch_section(&mut nul, SECTION_ARENAS, |payload| {
            let arena_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let pos = payload[4..4 + arena_len]
                .windows(5)
                .position(|w| w == b"a.txt")
                .unwrap();
            payload[4 + pos + 1] = 0;
        });
        assert!(decode_snapshot(&nul).is_err());

        let mut huge_arena = encoded.clone();
        patch_section(&mut huge_arena, SECTION_ARENAS, |payload| {
            payload[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        });
        assert!(decode_snapshot(&huge_arena).is_err());

        let mut bad_fs_type_len = encoded.clone();
        patch_section(&mut bad_fs_type_len, SECTION_ARENAS, |payload| {
            let arena_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            // 4 header + arena + 4 fs_count + 8 major/minor
            let len_at = 4 + arena_len + 4 + 8;
            payload[len_at..len_at + 2].copy_from_slice(&300u16.to_le_bytes());
        });
        assert!(decode_snapshot(&bad_fs_type_len).is_err());

        let mut duplicate_fs = encoded.clone();
        patch_section(&mut duplicate_fs, SECTION_ARENAS, |payload| {
            let arena_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let first = 4 + arena_len + 4;
            // both fs_type values are 4 bytes: 8 fixed + 2 len + 4 type = 14 bytes
            let second = first + 14;
            let first_entry = {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&payload[first..first + 8]);
                bytes
            };
            payload[second..second + 8].copy_from_slice(&first_entry);
        });
        assert!(decode_snapshot(&duplicate_fs).is_err());

        let mut huge_fs_count = encoded.clone();
        patch_section(&mut huge_fs_count, SECTION_ARENAS, |payload| {
            let arena_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let count_at = 4 + arena_len;
            payload[count_at..count_at + 4]
                .copy_from_slice(&(MAX_FS_COUNT as u32 + 1).to_le_bytes());
        });
        assert!(decode_snapshot(&huge_fs_count).is_err());
    }

    #[test]
    fn object_records_are_validated() {
        let encoded = encode_snapshot(&fixture()).unwrap();
        // payload: count u32 then records of id u32 + meta 108 bytes.
        let patch_meta = |bytes: &mut [u8], index: usize, offset: usize, value: &[u8]| {
            patch_section(bytes, SECTION_OBJECT_TABLE, |payload| {
                let meta_at = 4 + index * 112 + 4;
                payload[meta_at + offset..meta_at + offset + value.len()].copy_from_slice(value);
            });
        };

        let mut bad_kind = encoded.clone();
        patch_meta(&mut bad_kind, 0, 32, &[7]);
        assert!(decode_snapshot(&bad_kind).is_err());

        let mut bad_pad = encoded.clone();
        patch_meta(&mut bad_pad, 0, 33, &[1]);
        assert!(decode_snapshot(&bad_pad).is_err());

        let mut bad_validity = encoded.clone();
        patch_meta(&mut bad_validity, 0, 100, &0x8000_0000u32.to_le_bytes());
        assert!(decode_snapshot(&bad_validity).is_err());

        let mut bad_nsec = encoded.clone();
        patch_meta(&mut bad_nsec, 0, 52, &1_000_000_000u32.to_le_bytes());
        assert!(decode_snapshot(&bad_nsec).is_err());

        let mut bad_fs_id = encoded.clone();
        patch_meta(&mut bad_fs_id, 0, 104, &99u32.to_le_bytes());
        assert!(decode_snapshot(&bad_fs_id).is_err());

        let mut fs_id_without_validity = encoded.clone();
        patch_meta(&mut fs_id_without_validity, 0, 100, &0u32.to_le_bytes());
        patch_section(
            &mut fs_id_without_validity,
            SECTION_OBJECT_TABLE,
            |payload| {
                // object count (4) + first entry id (4) + meta offset (4)
                let meta_at = 8;
                payload[meta_at + 104..meta_at + 108].copy_from_slice(&1u32.to_le_bytes());
            },
        );
        assert!(decode_snapshot(&fs_id_without_validity).is_err());

        let mut duplicate_id = encoded.clone();
        patch_section(&mut duplicate_id, SECTION_OBJECT_TABLE, |payload| {
            payload[116..120].copy_from_slice(&0u32.to_le_bytes());
        });
        assert!(decode_snapshot(&duplicate_id).is_err());

        let mut id_none = encoded.clone();
        patch_section(&mut id_none, SECTION_OBJECT_TABLE, |payload| {
            payload[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        });
        assert!(decode_snapshot(&id_none).is_err());

        let mut huge_count = encoded.clone();
        patch_section(&mut huge_count, SECTION_OBJECT_TABLE, |payload| {
            payload[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        });
        assert!(decode_snapshot(&huge_count).is_err());

        let with_trailing = rebuild_with_sections(&encoded, |sections| {
            let entry = sections
                .iter_mut()
                .find(|(id, _, _)| *id == SECTION_OBJECT_TABLE)
                .unwrap();
            entry.2.push(0);
        });
        assert!(decode_snapshot(&with_trailing).is_err());
    }

    #[test]
    fn every_truncation_of_a_valid_snapshot_is_rejected() {
        let encoded = encode_snapshot(&fixture()).unwrap();
        for len in 0..encoded.len() {
            assert!(
                decode_snapshot(&encoded[..len]).is_err(),
                "prefix of {len} bytes was accepted"
            );
        }
    }
}

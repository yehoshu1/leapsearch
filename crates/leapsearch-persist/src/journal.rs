//! Journal format v1: append-only frames of atomic [`MutationBatch`]es.
//!
//! A journal file starts with a 24-byte header naming the first frame sequence
//! allowed in the file, followed by frames. Each frame carries a CRC32C over
//! its sequence number, operation count and payload. Reading is strictly
//! bounded: corrupt or truncated tails stop parsing without panicking or
//! trusting untrusted lengths.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use leapsearch_index::{MutationBatch, MutationOp};
use leapsearch_types::{ObjectId, PathFlags, PathId, RootId};

use crate::format::{
    Crc32c, FRAME_HEADER_LEN, FRAME_MAGIC, JOURNAL_FORMAT_VERSION, JOURNAL_HEADER_LEN,
    JOURNAL_MAGIC, MAX_FRAME_OPS, MAX_FRAME_PAYLOAD, PATH_FLAGS_MASK, PersistError, Reader, Writer,
    check_name, crc32c, read_object_meta, read_root_record, write_object_meta, write_root_record,
};

/// Decoded journal file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalHeader {
    /// Format version stored in the header.
    pub version: u32,
    /// First frame sequence allowed in the file.
    pub base_frame_seq: u64,
}

/// Encodes the 24-byte journal file header.
#[must_use]
pub fn encode_header(base_frame_seq: u64) -> Vec<u8> {
    let mut w = Writer::with_capacity(JOURNAL_HEADER_LEN);
    w.bytes(&JOURNAL_MAGIC);
    w.u32(JOURNAL_FORMAT_VERSION);
    w.u64(base_frame_seq);
    let crc = crc32c(w.as_slice());
    w.u32(crc);
    debug_assert_eq!(w.len(), JOURNAL_HEADER_LEN);
    w.into_vec()
}

/// Decodes and validates a 24-byte journal file header.
pub fn decode_header(bytes: &[u8]) -> Result<JournalHeader, PersistError> {
    if bytes.len() < JOURNAL_HEADER_LEN {
        return Err(PersistError::Truncated);
    }
    if bytes.len() > JOURNAL_HEADER_LEN {
        return Err(PersistError::Corrupt("trailing bytes after journal header"));
    }
    let mut r = Reader::new(bytes);
    let magic = r.array::<8>()?;
    if magic != JOURNAL_MAGIC {
        return Err(PersistError::Corrupt("bad journal magic"));
    }
    let version = r.u32()?;
    if version != JOURNAL_FORMAT_VERSION {
        return Err(PersistError::UnsupportedVersion {
            found: version,
            expected: JOURNAL_FORMAT_VERSION,
        });
    }
    let base_frame_seq = r.u64()?;
    let stored_crc = r.u32()?;
    debug_assert!(r.is_empty());
    if crc32c(&bytes[..JOURNAL_HEADER_LEN - 4]) != stored_crc {
        return Err(PersistError::ChecksumMismatch("journal header"));
    }
    Ok(JournalHeader {
        version,
        base_frame_seq,
    })
}

/// Encodes one mutation batch as a complete journal frame for `frame_seq`.
pub fn encode_frame(frame_seq: u64, batch: &MutationBatch) -> Result<Vec<u8>, PersistError> {
    let op_count = u32::try_from(batch.ops.len())
        .map_err(|_| PersistError::LimitExceeded("too many operations in frame"))?;
    if batch.ops.len() > MAX_FRAME_OPS {
        return Err(PersistError::LimitExceeded("too many operations in frame"));
    }
    let mut payload_writer = Writer::new();
    for op in &batch.ops {
        encode_op(&mut payload_writer, op)?;
    }
    let payload = payload_writer.into_vec();
    if payload.len() > MAX_FRAME_PAYLOAD {
        return Err(PersistError::LimitExceeded("frame payload too large"));
    }
    let frame_len = u32::try_from(payload.len())
        .map_err(|_| PersistError::LimitExceeded("frame payload too large"))?;
    let mut hasher = Crc32c::new();
    hasher.update(&frame_seq.to_le_bytes());
    hasher.update(&op_count.to_le_bytes());
    hasher.update(&payload);
    let frame_crc = hasher.finish();

    let mut w = Writer::with_capacity(FRAME_HEADER_LEN + payload.len());
    w.u32(FRAME_MAGIC);
    w.u32(frame_len);
    w.u32(frame_crc);
    w.u64(frame_seq);
    w.u32(op_count);
    w.bytes(&payload);
    Ok(w.into_vec())
}

fn encode_op(w: &mut Writer, op: &MutationOp) -> Result<(), PersistError> {
    match op {
        MutationOp::UpsertRoot { root } => {
            if root.root_id == RootId::NONE || root.root_path_id == PathId::NONE {
                return Err(PersistError::Corrupt("invalid root record id"));
            }
            w.u8(1);
            write_root_record(w, root)?;
        }
        MutationOp::RemoveRoot { root_id } => {
            if root_id.0 == u32::MAX {
                return Err(PersistError::Corrupt("remove root id is NONE"));
            }
            w.u8(2);
            w.u32(root_id.0);
        }
        MutationOp::PutObject { object_id, meta } => {
            check_object_id(*object_id)?;
            w.u8(3);
            w.u32(object_id.0);
            write_object_meta(w, meta);
        }
        MutationOp::AddPath {
            path_id,
            parent_id,
            object_id,
            name,
            flags,
        } => {
            check_add_path(*path_id, *parent_id, *object_id, name, *flags)?;
            w.u8(4);
            w.u32(path_id.0);
            w.u32(parent_id.0);
            w.u32(object_id.0);
            w.u16(flags.bits());
            let len = u16::try_from(name.len())
                .map_err(|_| PersistError::Corrupt("invalid name length"))?;
            w.u16(len);
            w.bytes(name);
        }
        MutationOp::UpdateObjectMeta { object_id, meta } => {
            check_object_id(*object_id)?;
            w.u8(5);
            w.u32(object_id.0);
            write_object_meta(w, meta);
        }
        MutationOp::RenamePath {
            path_id,
            new_parent_id,
            new_name,
        } => {
            check_path_id(*path_id)?;
            check_path_id(*new_parent_id)?;
            check_name(new_name)?;
            let len = u16::try_from(new_name.len())
                .map_err(|_| PersistError::Corrupt("invalid name length"))?;
            w.u8(6);
            w.u32(path_id.0);
            w.u32(new_parent_id.0);
            w.u16(len);
            w.bytes(new_name);
        }
        MutationOp::RemovePath { path_id } => {
            check_path_id(*path_id)?;
            w.u8(7);
            w.u32(path_id.0);
        }
        MutationOp::RemoveSubtree { path_id } => {
            check_path_id(*path_id)?;
            w.u8(8);
            w.u32(path_id.0);
        }
    }
    Ok(())
}

fn check_path_id(id: PathId) -> Result<(), PersistError> {
    if id == PathId::NONE {
        return Err(PersistError::Corrupt("path id is NONE"));
    }
    Ok(())
}

fn check_object_id(id: ObjectId) -> Result<(), PersistError> {
    if id == ObjectId::NONE {
        return Err(PersistError::Corrupt("object id is NONE"));
    }
    Ok(())
}

fn check_add_path(
    path_id: PathId,
    parent_id: PathId,
    object_id: ObjectId,
    name: &[u8],
    flags: PathFlags,
) -> Result<(), PersistError> {
    check_path_id(path_id)?;
    check_object_id(object_id)?;
    if flags.bits() & !PATH_FLAGS_MASK != 0 {
        return Err(PersistError::Corrupt("unknown path flag bits"));
    }
    if !flags.contains(PathFlags::LIVE) {
        return Err(PersistError::Corrupt("add path entry is not live"));
    }
    if flags.contains(PathFlags::ROOT_RECORD) {
        if parent_id != PathId::NONE {
            return Err(PersistError::Corrupt("root record has a parent"));
        }
        if !name.is_empty() {
            check_name(name)?;
        }
    } else {
        if parent_id == PathId::NONE {
            return Err(PersistError::Corrupt("non-root entry has no parent"));
        }
        check_name(name)?;
    }
    Ok(())
}

fn decode_op(r: &mut Reader<'_>) -> Result<MutationOp, PersistError> {
    let tag = r.u8()?;
    match tag {
        1 => {
            let root = read_root_record(r)?;
            if root.root_id == RootId::NONE || root.root_path_id == PathId::NONE {
                return Err(PersistError::Corrupt("invalid root record id"));
            }
            Ok(MutationOp::UpsertRoot { root })
        }
        2 => {
            let root_id = RootId(r.u32()?);
            if root_id == RootId::NONE {
                return Err(PersistError::Corrupt("remove root id is NONE"));
            }
            Ok(MutationOp::RemoveRoot { root_id })
        }
        3 => {
            let object_id = ObjectId(r.u32()?);
            check_object_id(object_id)?;
            let meta = read_object_meta(r)?;
            Ok(MutationOp::PutObject { object_id, meta })
        }
        4 => {
            let path_id = PathId(r.u32()?);
            let parent_id = PathId(r.u32()?);
            let object_id = ObjectId(r.u32()?);
            let flags = PathFlags::from_bits(r.u16()?);
            let name_len = r.u16()? as usize;
            let name = r.bytes(name_len)?.to_vec();
            check_add_path(path_id, parent_id, object_id, &name, flags)?;
            Ok(MutationOp::AddPath {
                path_id,
                parent_id,
                object_id,
                name,
                flags,
            })
        }
        5 => {
            let object_id = ObjectId(r.u32()?);
            check_object_id(object_id)?;
            let meta = read_object_meta(r)?;
            Ok(MutationOp::UpdateObjectMeta { object_id, meta })
        }
        6 => {
            let path_id = PathId(r.u32()?);
            let new_parent_id = PathId(r.u32()?);
            let name_len = r.u16()? as usize;
            let new_name = r.bytes(name_len)?.to_vec();
            check_path_id(path_id)?;
            check_path_id(new_parent_id)?;
            check_name(&new_name)?;
            Ok(MutationOp::RenamePath {
                path_id,
                new_parent_id,
                new_name,
            })
        }
        7 => {
            let path_id = PathId(r.u32()?);
            check_path_id(path_id)?;
            Ok(MutationOp::RemovePath { path_id })
        }
        8 => {
            let path_id = PathId(r.u32()?);
            check_path_id(path_id)?;
            Ok(MutationOp::RemoveSubtree { path_id })
        }
        _ => Err(PersistError::Corrupt("unknown journal operation tag")),
    }
}

fn decode_ops(payload: &[u8], op_count: usize) -> Result<Vec<MutationOp>, PersistError> {
    if op_count > MAX_FRAME_OPS {
        return Err(PersistError::LimitExceeded("op count exceeds frame limit"));
    }
    if op_count > payload.len() {
        return Err(PersistError::Corrupt("op count exceeds payload length"));
    }
    let mut r = Reader::new(payload);
    let mut ops = Vec::with_capacity(op_count.min(1024));
    for _ in 0..op_count {
        ops.push(decode_op(&mut r)?);
    }
    r.finish()?;
    Ok(ops)
}

/// Append-only journal file writer.
#[derive(Debug)]
pub struct JournalWriter {
    file: File,
    path: PathBuf,
    next_seq: u64,
    base_frame_seq: u64,
}

impl JournalWriter {
    /// Creates (or truncates) `path` with a fresh header at `base_frame_seq`.
    pub fn create(path: &Path, base_frame_seq: u64) -> Result<Self, PersistError> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let header = encode_header(base_frame_seq);
        file.write_all(&header)?;
        file.sync_all()?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            next_seq: base_frame_seq,
            base_frame_seq,
        })
    }

    /// Opens an existing journal for appending, starting at `next_seq`.
    ///
    /// The existing file header is validated first; a missing or invalid
    /// header is an error rather than silently starting a new journal.
    pub fn open_append(path: &Path, next_seq: u64) -> Result<Self, PersistError> {
        let mut file = OpenOptions::new().read(true).append(true).open(path)?;
        let mut header_bytes = [0u8; JOURNAL_HEADER_LEN];
        file.read_exact(&mut header_bytes)
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::UnexpectedEof => {
                    PersistError::Corrupt("truncated journal header")
                }
                _ => PersistError::Io(err),
            })?;
        let header = decode_header(&header_bytes)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            next_seq,
            base_frame_seq: header.base_frame_seq,
        })
    }

    /// Appends one frame and returns the sequence number it was written at.
    pub fn append_frame(&mut self, batch: &MutationBatch) -> Result<u64, PersistError> {
        let seq = self.next_seq;
        let next = seq
            .checked_add(1)
            .ok_or(PersistError::LimitExceeded("frame sequence overflow"))?;
        let frame = encode_frame(seq, batch)?;
        self.file.write_all(&frame)?;
        self.next_seq = next;
        Ok(seq)
    }

    /// Sequence number that the next appended frame will use.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Base frame sequence recorded in the file header.
    #[must_use]
    pub const fn base_frame_seq(&self) -> u64 {
        self.base_frame_seq
    }

    /// Path of the journal file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Current file length in bytes.
    pub fn file_len(&self) -> Result<u64, PersistError> {
        Ok(self.file.metadata()?.len())
    }

    /// Flushes file data to stable storage (metadata not synced).
    pub fn sync(&self) -> Result<(), PersistError> {
        self.file.sync_data()?;
        Ok(())
    }

    /// Flushes file data and metadata to stable storage.
    pub fn sync_all(&self) -> Result<(), PersistError> {
        self.file.sync_all()?;
        Ok(())
    }
}

/// One complete journal frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalFrame {
    /// Sequence number of the frame.
    pub seq: u64,
    /// Operations contained in the frame.
    pub batch: MutationBatch,
}

/// Result of scanning a journal byte buffer.
#[derive(Debug, Clone, Default)]
pub struct JournalScan {
    /// Complete valid frames replayable after the snapshot.
    pub frames: Vec<JournalFrame>,
    /// Byte offset just past the last complete valid frame (or header).
    pub valid_bytes: usize,
    /// Bytes ignored after the last complete valid frame.
    pub discarded_tail_bytes: usize,
    /// A corrupt header or frame was encountered.
    pub corrupted: bool,
    /// Frames cannot be replayed contiguously from the snapshot.
    pub gap: bool,
    /// Decoded file header, when present and valid.
    pub header: Option<JournalHeader>,
}

/// Scans `bytes` against `snapshot_frame_seq`.
///
/// Complete valid frames strictly after `snapshot_frame_seq` are returned in
/// contiguous sequence order. A truncated tail is discarded without marking
/// the journal corrupt; a mid-file corruption or sequence gap stops replay
/// and sets the corresponding diagnostics.
#[must_use]
pub fn read_journal(bytes: &[u8], snapshot_frame_seq: u64) -> JournalScan {
    let mut scan = JournalScan::default();
    if bytes.is_empty() {
        return scan;
    }
    if bytes.len() < JOURNAL_HEADER_LEN {
        scan.corrupted = true;
        scan.discarded_tail_bytes = bytes.len();
        return scan;
    }
    let header = match decode_header(&bytes[..JOURNAL_HEADER_LEN]) {
        Ok(header) => header,
        Err(_) => {
            scan.corrupted = true;
            scan.discarded_tail_bytes = bytes.len();
            return scan;
        }
    };
    scan.header = Some(header);
    if header.base_frame_seq > snapshot_frame_seq.saturating_add(1) {
        scan.gap = true;
    }

    let mut offset = JOURNAL_HEADER_LEN;
    let mut valid_end = JOURNAL_HEADER_LEN;
    let mut expected = header.base_frame_seq;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < FRAME_HEADER_LEN {
            break;
        }
        let mut r = Reader::new(&bytes[offset..]);
        let magic = r.u32().unwrap_or(0);
        let frame_len = r.u32().unwrap_or(0);
        let frame_crc = r.u32().unwrap_or(0);
        let frame_seq = r.u64().unwrap_or(0);
        let op_count = r.u32().unwrap_or(0);
        if magic != FRAME_MAGIC {
            scan.corrupted = true;
            break;
        }
        let payload_len = frame_len as usize;
        if payload_len > MAX_FRAME_PAYLOAD {
            scan.corrupted = true;
            break;
        }
        let Some(end) = offset
            .checked_add(FRAME_HEADER_LEN)
            .and_then(|start| start.checked_add(payload_len))
        else {
            scan.corrupted = true;
            break;
        };
        if end > bytes.len() {
            // Frame payload is incomplete at the end of the file.
            break;
        }
        if frame_seq != expected {
            if frame_seq > expected {
                scan.gap = true;
            } else {
                scan.corrupted = true;
            }
            break;
        }
        let mut hasher = Crc32c::new();
        hasher.update(&bytes[offset + 12..offset + FRAME_HEADER_LEN]);
        hasher.update(&bytes[offset + FRAME_HEADER_LEN..end]);
        if hasher.finish() != frame_crc {
            scan.corrupted = true;
            break;
        }
        if op_count as usize > MAX_FRAME_OPS {
            scan.corrupted = true;
            break;
        }
        let ops = match decode_ops(&bytes[offset + FRAME_HEADER_LEN..end], op_count as usize) {
            Ok(ops) => ops,
            Err(_) => {
                scan.corrupted = true;
                break;
            }
        };
        scan.frames.push(JournalFrame {
            seq: frame_seq,
            batch: MutationBatch { ops },
        });
        offset = end;
        valid_end = end;
        match expected.checked_add(1) {
            Some(next) => expected = next,
            None => {
                if offset < bytes.len() {
                    scan.corrupted = true;
                }
                break;
            }
        }
    }
    scan.valid_bytes = valid_end;
    scan.discarded_tail_bytes = bytes.len() - valid_end;

    let mut remaining: Vec<JournalFrame> = std::mem::take(&mut scan.frames)
        .into_iter()
        .filter(|frame| frame.seq > snapshot_frame_seq)
        .collect();
    if let Some(first) = remaining.first()
        && first.seq != snapshot_frame_seq.saturating_add(1)
    {
        scan.gap = true;
    }
    if scan.gap {
        remaining.clear();
    }
    scan.frames = remaining;
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::{FileKind, ObjectMeta, RootRecord, Timestamp, ValidField};

    use crate::format::{MAX_EXCLUSIONS, MAX_ROOT_PATH_LEN};

    fn meta(ino: u64, kind: FileKind) -> ObjectMeta {
        ObjectMeta {
            dev: leapsearch_types::dev_from_major_minor(8, 1),
            ino,
            mode: 0o100_644,
            uid: 1000,
            gid: 1000,
            nlink: 1,
            kind,
            _pad: [0; 3],
            size: 1234,
            mtime: Timestamp { sec: 100, nsec: 7 },
            ctime: Timestamp { sec: 101, nsec: 8 },
            btime: Timestamp { sec: 102, nsec: 9 },
            atime: Timestamp { sec: 103, nsec: 8 },
            mount_id: 55,
            validity: ValidField::SIZE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::BTIME
                | ValidField::KIND
                | ValidField::FS_ID,
            fs_id: 2,
        }
    }

    fn full_batch() -> MutationBatch {
        let mut root = RootRecord::new(RootId(7), format!("/{}", "r".repeat(400)).into_bytes());
        root.root_path_id = PathId(3);
        root.cross_mounts = true;
        root.follow_symlinks = true;
        root.include_hidden = false;
        root.exclusions = vec![b"*.tmp".to_vec(), b"/home/\xffdata".to_vec()];
        MutationBatch {
            ops: vec![
                MutationOp::UpsertRoot { root },
                MutationOp::RemoveRoot { root_id: RootId(9) },
                MutationOp::PutObject {
                    object_id: ObjectId(1),
                    meta: meta(10, FileKind::Dir),
                },
                MutationOp::AddPath {
                    path_id: PathId(1),
                    parent_id: PathId::NONE,
                    object_id: ObjectId(1),
                    name: Vec::new(),
                    flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
                },
                MutationOp::AddPath {
                    path_id: PathId(2),
                    parent_id: PathId(1),
                    object_id: ObjectId(1),
                    name: b"bad\xffname".to_vec(),
                    flags: PathFlags::LIVE | PathFlags::KIND_FILE | PathFlags::NAME_INVALID_UTF8,
                },
                MutationOp::UpdateObjectMeta {
                    object_id: ObjectId(1),
                    meta: meta(11, FileKind::Symlink),
                },
                MutationOp::RenamePath {
                    path_id: PathId(2),
                    new_parent_id: PathId(5),
                    new_name: b"renamed".to_vec(),
                },
                MutationOp::RemovePath { path_id: PathId(4) },
                MutationOp::RemoveSubtree { path_id: PathId(3) },
            ],
        }
    }

    fn journal(base: u64, frames: &[(u64, &MutationBatch)]) -> Vec<u8> {
        let mut out = encode_header(base);
        for (seq, batch) in frames {
            out.extend_from_slice(&encode_frame(*seq, batch).unwrap());
        }
        out
    }

    fn craft_frame(seq: u64, op_count: u32, payload: &[u8]) -> Vec<u8> {
        let mut hasher = Crc32c::new();
        hasher.update(&seq.to_le_bytes());
        hasher.update(&op_count.to_le_bytes());
        hasher.update(payload);
        let crc = hasher.finish();
        let mut w = Writer::new();
        w.u32(FRAME_MAGIC);
        w.u32(u32::try_from(payload.len()).unwrap());
        w.u32(crc);
        w.u64(seq);
        w.u32(op_count);
        w.bytes(payload);
        w.into_vec()
    }

    #[test]
    fn header_roundtrip_and_validation() {
        let header = encode_header(0x0102_0304_0506_0708);
        assert_eq!(header.len(), 24);
        assert_eq!(
            decode_header(&header).unwrap(),
            JournalHeader {
                version: 2,
                base_frame_seq: 0x0102_0304_0506_0708,
            }
        );

        assert!(matches!(
            decode_header(&header[..23]),
            Err(PersistError::Truncated)
        ));
        let mut extra = header.clone();
        extra.push(0);
        assert!(decode_header(&extra).is_err());

        let mut bad_magic = header.clone();
        bad_magic[0] ^= 1;
        assert!(decode_header(&bad_magic).is_err());

        let mut bad_version = header.clone();
        bad_version[8..12].copy_from_slice(&3u32.to_le_bytes());
        assert!(matches!(
            decode_header(&bad_version),
            Err(PersistError::UnsupportedVersion {
                found: 3,
                expected: 2
            })
        ));

        let mut bad_crc = header.clone();
        bad_crc[20] ^= 1;
        assert!(matches!(
            decode_header(&bad_crc),
            Err(PersistError::ChecksumMismatch(_))
        ));

        let mut bad_base = header;
        bad_base[12] ^= 1;
        assert!(matches!(
            decode_header(&bad_base),
            Err(PersistError::ChecksumMismatch(_))
        ));
    }

    #[test]
    fn all_operations_roundtrip() {
        let batch = full_batch();
        let bytes = journal(1, &[(1, &batch)]);
        let scan = read_journal(&bytes, 0);
        assert_eq!(
            scan.header,
            Some(JournalHeader {
                version: 2,
                base_frame_seq: 1
            })
        );
        assert!(!scan.corrupted);
        assert!(!scan.gap);
        assert_eq!(scan.discarded_tail_bytes, 0);
        assert_eq!(scan.valid_bytes, bytes.len());
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.frames[0].seq, 1);
        assert_eq!(scan.frames[0].batch, batch);
    }

    #[test]
    fn multi_frame_sequence() {
        let batch = full_batch();
        let bytes = journal(10, &[(10, &batch), (11, &batch), (12, &batch)]);
        let scan = read_journal(&bytes, 9);
        assert!(!scan.corrupted && !scan.gap);
        assert_eq!(scan.valid_bytes, bytes.len());
        assert_eq!(
            scan.frames.iter().map(|f| f.seq).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
    }

    #[test]
    fn truncation_at_every_byte_is_safe() {
        let batch = full_batch();
        let f1 = encode_frame(1, &batch).unwrap();
        let f2 = encode_frame(2, &batch).unwrap();
        let mut full = encode_header(1);
        full.extend_from_slice(&f1);
        full.extend_from_slice(&f2);
        let first_end = 24 + f1.len();
        let full_len = full.len();
        for len in 0..=full_len {
            let scan = read_journal(&full[..len], 0);
            if len == 0 {
                assert!(scan.frames.is_empty());
                assert!(!scan.corrupted);
                assert!(scan.header.is_none());
                assert_eq!(scan.valid_bytes, 0);
                assert_eq!(scan.discarded_tail_bytes, 0);
                continue;
            }
            if len < 24 {
                assert!(scan.corrupted);
                assert!(scan.header.is_none());
                assert_eq!(scan.valid_bytes, 0);
                assert_eq!(scan.discarded_tail_bytes, len);
                assert!(scan.frames.is_empty());
                continue;
            }
            assert!(scan.header.is_some());
            assert!(
                !scan.corrupted,
                "prefix of {len} bytes must be a clean tail"
            );
            assert!(!scan.gap);
            let (expected_frames, expected_valid) = if len >= full_len {
                (2, full_len)
            } else if len >= first_end {
                (1, first_end)
            } else {
                (0, 24)
            };
            assert_eq!(scan.frames.len(), expected_frames, "prefix {len}");
            assert_eq!(scan.valid_bytes, expected_valid, "prefix {len}");
            assert_eq!(
                scan.discarded_tail_bytes,
                len - expected_valid,
                "prefix {len}"
            );
        }
    }

    #[test]
    fn any_single_bit_flip_is_detected() {
        let batch = full_batch();
        let clean = journal(1, &[(1, &batch), (2, &batch)]);
        let clean_scan = read_journal(&clean, 0);
        assert_eq!(clean_scan.frames.len(), 2);
        for index in 0..clean.len() {
            let mut flipped = clean.clone();
            flipped[index] ^= 0x01;
            let scan = read_journal(&flipped, 0);
            assert!(
                scan.corrupted || scan.gap || scan.frames != clean_scan.frames,
                "flip at byte {index} was not detected"
            );
        }
    }

    #[test]
    fn oversize_frame_len_is_rejected_without_allocation() {
        for len in [MAX_FRAME_PAYLOAD as u32 + 1, u32::MAX] {
            let mut frame = Writer::new();
            frame.u32(FRAME_MAGIC);
            frame.u32(len);
            frame.u32(0);
            frame.u64(1);
            frame.u32(0);
            let mut bytes = encode_header(1);
            bytes.extend_from_slice(frame.as_slice());
            let scan = read_journal(&bytes, 0);
            assert!(scan.corrupted);
            assert!(scan.frames.is_empty());
            assert_eq!(scan.valid_bytes, 24);
            assert_eq!(scan.discarded_tail_bytes, 24);
            assert!(scan.header.is_some());
        }
    }

    #[test]
    fn huge_op_count_is_rejected() {
        let mut frame = encode_frame(1, &full_batch()).unwrap();
        // Patch op_count to u32::MAX and repair the CRC so the op-count guard fires.
        frame[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut hasher = Crc32c::new();
        hasher.update(&frame[12..24]);
        hasher.update(&frame[24..]);
        frame[8..12].copy_from_slice(&hasher.finish().to_le_bytes());
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&frame);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, 24);
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        // Unknown tag.
        let bytes = {
            let mut b = encode_header(1);
            b.extend_from_slice(&craft_frame(1, 1, &[9]));
            b
        };
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted && scan.frames.is_empty());

        // op_count mismatch: claims two ops, payload holds one.
        let one = encode_frame(
            1,
            &MutationBatch {
                ops: vec![MutationOp::RemovePath { path_id: PathId(4) }],
            },
        )
        .unwrap();
        let payload = &one[FRAME_HEADER_LEN..];
        let bytes = {
            let mut b = encode_header(1);
            b.extend_from_slice(&craft_frame(1, 2, payload));
            b
        };
        assert!(read_journal(&bytes, 0).corrupted);

        // Trailing payload bytes after the declared operations.
        let mut with_trailing = payload.to_vec();
        with_trailing.push(0);
        let bytes = {
            let mut b = encode_header(1);
            b.extend_from_slice(&craft_frame(1, 1, &with_trailing));
            b
        };
        assert!(read_journal(&bytes, 0).corrupted);

        // Zero ops with a non-empty payload.
        let bytes = {
            let mut b = encode_header(1);
            b.extend_from_slice(&craft_frame(1, 0, &[7]));
            b
        };
        assert!(read_journal(&bytes, 0).corrupted);
    }

    #[test]
    fn encoder_rejects_invalid_operations() {
        let invalid = [
            MutationBatch {
                ops: vec![MutationOp::RemovePath {
                    path_id: PathId::NONE,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::RemoveRoot {
                    root_id: RootId::NONE,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::RemoveSubtree {
                    path_id: PathId::NONE,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::AddPath {
                    path_id: PathId(1),
                    parent_id: PathId(0),
                    object_id: ObjectId(0),
                    name: Vec::new(),
                    flags: PathFlags::LIVE,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::AddPath {
                    path_id: PathId(1),
                    parent_id: PathId(0),
                    object_id: ObjectId(0),
                    name: b"a/b".to_vec(),
                    flags: PathFlags::LIVE,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::AddPath {
                    path_id: PathId(1),
                    parent_id: PathId::NONE,
                    object_id: ObjectId(0),
                    name: Vec::new(),
                    flags: PathFlags::KIND_DIR,
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::RenamePath {
                    path_id: PathId(1),
                    new_parent_id: PathId(2),
                    new_name: Vec::new(),
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::RenamePath {
                    path_id: PathId(1),
                    new_parent_id: PathId::NONE,
                    new_name: b"x".to_vec(),
                }],
            },
            MutationBatch {
                ops: vec![MutationOp::PutObject {
                    object_id: ObjectId::NONE,
                    meta: meta(1, FileKind::File),
                }],
            },
        ];
        for batch in invalid {
            assert!(encode_frame(1, &batch).is_err());
        }
    }

    #[test]
    fn encoder_enforces_frame_limits() {
        let too_many = MutationBatch {
            ops: vec![MutationOp::RemoveRoot { root_id: RootId(1) }; MAX_FRAME_OPS + 1],
        };
        assert!(matches!(
            encode_frame(1, &too_many),
            Err(PersistError::LimitExceeded(_))
        ));

        let mut root = RootRecord::new(RootId(1), b"/big".to_vec());
        root.root_path_id = PathId(1);
        root.exclusions = vec![vec![b'x'; MAX_ROOT_PATH_LEN]; MAX_EXCLUSIONS.min(65)];
        let too_big = MutationBatch {
            ops: vec![MutationOp::UpsertRoot { root }],
        };
        assert!(matches!(
            encode_frame(1, &too_big),
            Err(PersistError::LimitExceeded(_))
        ));
    }

    #[test]
    fn gap_detection() {
        let batch = full_batch();

        // Header base beyond snapshot + 1: frames are not replayed.
        let bytes = journal(5, &[(5, &batch)]);
        let scan = read_journal(&bytes, 1);
        assert!(scan.gap);
        assert!(!scan.corrupted);
        assert!(scan.frames.is_empty());
        assert_eq!(scan.header.unwrap().base_frame_seq, 5);
        assert_eq!(scan.valid_bytes, bytes.len());

        // Forward jump in the middle of the file.
        let f1 = encode_frame(1, &batch).unwrap();
        let f2 = encode_frame(2, &batch).unwrap();
        let f4 = encode_frame(4, &batch).unwrap();
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&f1);
        bytes.extend_from_slice(&f2);
        bytes.extend_from_slice(&f4);
        let scan = read_journal(&bytes, 0);
        assert!(scan.gap);
        assert!(!scan.corrupted);
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, 24 + f1.len() + f2.len());
        assert_eq!(scan.discarded_tail_bytes, f4.len());

        // Duplicate/decreasing sequence is corruption, keeping the valid prefix.
        let mut bytes = encode_header(1);
        bytes.extend_from_slice(&f1);
        bytes.extend_from_slice(&f1);
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(!scan.gap);
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.frames[0].seq, 1);
        assert_eq!(scan.valid_bytes, 24 + f1.len());
        assert_eq!(scan.discarded_tail_bytes, f1.len());
    }

    #[test]
    fn snapshot_sequence_selects_replay_frames() {
        let batch = full_batch();
        let bytes = journal(1, &[(1, &batch), (2, &batch), (3, &batch), (4, &batch)]);

        // Frames older than or equal to the snapshot are skipped.
        let scan = read_journal(&bytes, 3);
        assert!(!scan.corrupted && !scan.gap);
        assert_eq!(scan.frames.len(), 1);
        assert_eq!(scan.frames[0].seq, 4);
        assert_eq!(scan.valid_bytes, bytes.len());
        assert_eq!(scan.discarded_tail_bytes, 0);

        // All frames already included in the snapshot.
        let scan = read_journal(&bytes, 5);
        assert!(!scan.corrupted && !scan.gap);
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, bytes.len());

        // Header base is exactly snapshot + 1: clean.
        let scan = read_journal(&bytes, 0);
        assert!(!scan.gap && !scan.corrupted);
        assert_eq!(scan.frames.len(), 4);
    }

    #[test]
    fn invalid_headers_and_empty_input() {
        let scan = read_journal(&[], 0);
        assert!(scan.header.is_none());
        assert!(scan.frames.is_empty());
        assert!(!scan.corrupted && !scan.gap);
        assert_eq!(scan.valid_bytes, 0);
        assert_eq!(scan.discarded_tail_bytes, 0);

        let scan = read_journal(&[0u8; 10], 0);
        assert!(scan.corrupted);
        assert!(scan.header.is_none());
        assert_eq!(scan.valid_bytes, 0);
        assert_eq!(scan.discarded_tail_bytes, 10);

        let mut bytes = journal(1, &[(1, &full_batch())]);
        bytes[20] ^= 0x40;
        let scan = read_journal(&bytes, 0);
        assert!(scan.corrupted);
        assert!(scan.header.is_none());
        assert!(scan.frames.is_empty());
        assert_eq!(scan.valid_bytes, 0);
        assert_eq!(scan.discarded_tail_bytes, bytes.len());
    }

    #[test]
    fn writer_creates_appends_and_reopens() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.log");
        let batch = full_batch();

        let mut writer = JournalWriter::create(&path, 10).unwrap();
        assert_eq!(writer.next_seq(), 10);
        assert_eq!(writer.base_frame_seq(), 10);
        assert_eq!(writer.path(), path.as_path());
        assert_eq!(writer.file_len().unwrap(), 24);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        assert_eq!(writer.append_frame(&batch).unwrap(), 10);
        let after_first = writer.file_len().unwrap();
        assert!(after_first > 24);
        assert_eq!(writer.append_frame(&batch).unwrap(), 11);
        writer.sync().unwrap();
        writer.sync_all().unwrap();
        assert_eq!(writer.next_seq(), 12);
        drop(writer);

        let bytes = std::fs::read(&path).unwrap();
        let scan = read_journal(&bytes, 9);
        assert!(!scan.corrupted && !scan.gap);
        assert_eq!(
            scan.frames.iter().map(|f| f.seq).collect::<Vec<_>>(),
            vec![10, 11]
        );
        assert_eq!(scan.frames[0].batch, batch);
        assert_eq!(scan.valid_bytes, bytes.len());

        let mut writer = JournalWriter::open_append(&path, 12).unwrap();
        assert_eq!(writer.next_seq(), 12);
        assert_eq!(writer.base_frame_seq(), 10);
        assert_eq!(writer.append_frame(&batch).unwrap(), 12);
        drop(writer);

        let bytes = std::fs::read(&path).unwrap();
        let scan = read_journal(&bytes, 9);
        assert_eq!(
            scan.frames.iter().map(|f| f.seq).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
    }

    #[test]
    fn writer_rejects_bad_reopen_and_bad_batches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.log");
        assert!(matches!(
            JournalWriter::open_append(&path, 1),
            Err(PersistError::Io(_))
        ));

        std::fs::write(&path, [0u8; 24]).unwrap();
        assert!(JournalWriter::open_append(&path, 1).is_err());

        std::fs::write(&path, [0u8; 4]).unwrap();
        assert!(JournalWriter::open_append(&path, 1).is_err());

        // create truncates an existing corrupt file.
        let mut writer = JournalWriter::create(&path, 1).unwrap();
        let before_len = writer.file_len().unwrap();
        let invalid = MutationBatch {
            ops: vec![MutationOp::RemoveRoot {
                root_id: RootId::NONE,
            }],
        };
        assert!(writer.append_frame(&invalid).is_err());
        assert_eq!(writer.next_seq(), 1);
        assert_eq!(writer.file_len().unwrap(), before_len);
    }
}

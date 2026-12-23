//! Shared persistence primitives: CRC32C, format constants, errors and
//! bounds-checked little-endian readers/writers.
//!
//! Every decoder in this crate is written against [`Reader`], which never
//! panics and never trusts a length or count before checking it against the
//! remaining input. All on-disk integers are little-endian.

use std::fmt;

use leapsearch_types::{FileKind, ObjectMeta, PathId, RootId, RootRecord, Timestamp, ValidField};

use crate::recover::FaultPoint;

/// Snapshot file magic (`LEAPSNAP`).
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"LEAPSNAP";
/// Snapshot format version implemented by this crate.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 2;
/// Endianness marker stored in the snapshot header.
pub const ENDIAN_MARKER: u32 = 0x0102_0304;
/// Journal file magic (`LEAPJRNL`).
pub const JOURNAL_MAGIC: [u8; 8] = *b"LEAPJRNL";
/// Journal format version implemented by this crate.
pub const JOURNAL_FORMAT_VERSION: u32 = 2;
/// Journal frame magic (`LJRN` little-endian).
pub const FRAME_MAGIC: u32 = 0x4C4A_524E;
/// Maximum journal frame payload in bytes (4 MiB).
pub const MAX_FRAME_PAYLOAD: usize = 4 * 1024 * 1024;
/// Maximum number of operations in one frame.
pub const MAX_FRAME_OPS: usize = 65_536;
/// Maximum root path length in bytes.
pub const MAX_ROOT_PATH_LEN: usize = 64 * 1024;
/// Maximum filename length in bytes (`NAME_MAX`).
pub const MAX_NAME_LEN: usize = 255;
/// Maximum filesystem type name length in bytes.
pub const MAX_FS_TYPE_LEN: usize = 256;
/// Maximum number of exclusions per root.
pub const MAX_EXCLUSIONS: usize = 65_536;
/// Maximum number of filesystem identities in one snapshot.
pub const MAX_FS_COUNT: usize = 65_536;
/// Maximum number of root records in one snapshot.
pub const MAX_ROOTS: usize = 65_536;
/// Maximum number of sections in a snapshot.
pub const MAX_SECTIONS: usize = 1024;
/// Schema version shared by every required section.
pub const SCHEMA_VERSION: u32 = 2;
/// Snapshot header length in bytes (including the trailing CRC).
pub const SNAPSHOT_HEADER_LEN: u32 = 72;
/// Snapshot section table entry size in bytes.
pub const SECTION_ENTRY_LEN: u64 = 32;
/// Journal file header length in bytes.
pub const JOURNAL_HEADER_LEN: usize = 24;
/// Journal frame header length in bytes.
pub const FRAME_HEADER_LEN: usize = 24;

/// `ROOTS` section identifier.
pub const SECTION_ROOTS: u32 = 1;
/// `PATH_TABLE` section identifier.
pub const SECTION_PATH_TABLE: u32 = 2;
/// `OBJECT_TABLE` section identifier.
pub const SECTION_OBJECT_TABLE: u32 = 3;
/// `ARENAS` section identifier.
pub const SECTION_ARENAS: u32 = 4;
/// `STATE` section identifier.
pub const SECTION_STATE: u32 = 5;

/// Bitmask of every defined [`ValidField`] bit.
pub const VALID_FIELD_MASK: u32 = 0xFFF;
/// Bitmask of every defined [`leapsearch_types::PathFlags`] bit.
pub const PATH_FLAGS_MASK: u16 = 0xFF;

/// Failure while reading, writing or validating persistent state.
#[derive(Debug)]
pub enum PersistError {
    /// Underlying filesystem or stream error.
    Io(std::io::Error),
    /// Structurally invalid data.
    Corrupt(&'static str),
    /// Input ended before a complete value could be read.
    Truncated,
    /// A CRC32C checksum did not match.
    ChecksumMismatch(&'static str),
    /// The on-disk format or section version is not supported.
    UnsupportedVersion { found: u32, expected: u32 },
    /// A count or length exceeded a hard safety limit.
    LimitExceeded(&'static str),
    /// The instance lock is already held by another owner.
    LockBusy,
    /// A test fault injector requested an abort at this point.
    InjectedFault(FaultPoint),
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "i/o error: {err}"),
            Self::Corrupt(msg) => write!(f, "corrupt data: {msg}"),
            Self::Truncated => f.write_str("truncated data"),
            Self::ChecksumMismatch(what) => write!(f, "checksum mismatch: {what}"),
            Self::UnsupportedVersion { found, expected } => {
                write!(f, "unsupported version {found}, expected {expected}")
            }
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::LockBusy => f.write_str("instance lock already held"),
            Self::InjectedFault(point) => write!(f, "injected fault at {point:?}"),
        }
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PersistError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl PersistError {
    /// Returns the underlying I/O error, if any.
    #[must_use]
    pub fn as_io(&self) -> Option<&std::io::Error> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }

    /// Returns whether this error was an injected test fault.
    #[must_use]
    pub fn is_injected(&self) -> bool {
        matches!(self, Self::InjectedFault(_))
    }
}

const CRC32C_POLY: u32 = 0x82F6_3B78;

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC32C_TABLE: [u32; 256] = crc32c_table();

/// Incremental CRC32C hasher (same parameters as [`crc32c`]).
#[derive(Debug, Clone, Copy)]
pub struct Crc32c {
    state: u32,
}

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32c {
    /// Starts a new checksum.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: !0 }
    }

    /// Feeds more bytes into the checksum.
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let index = ((self.state ^ u32::from(byte)) & 0xFF) as usize;
            self.state = CRC32C_TABLE[index] ^ (self.state >> 8);
        }
    }

    /// Finalises and returns the checksum.
    #[must_use]
    pub const fn finish(self) -> u32 {
        !self.state
    }
}

/// Computes the CRC32C (Castagnoli) checksum of `bytes`.
///
/// Uses the reflected polynomial `0x82F63B78`, an initial value of all ones
/// and a final xor of all ones, matching the standard test vector
/// `crc32c(b"123456789") == 0xE3069283`.
#[must_use]
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32c::new();
    hasher.update(bytes);
    hasher.finish()
}

/// Bounds-checked little-endian reader over an untrusted byte slice.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Wraps `bytes` in a reader positioned at offset zero.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Current absolute offset within the original slice.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Number of unread bytes.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    /// Whether the reader is exhausted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Returns the next `n` bytes without advancing.
    pub fn peek(&self, n: usize) -> Result<&'a [u8], PersistError> {
        let end = self.pos.checked_add(n).ok_or(PersistError::Truncated)?;
        self.bytes.get(self.pos..end).ok_or(PersistError::Truncated)
    }

    /// Reads exactly `n` bytes.
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], PersistError> {
        let slice = self.peek(n)?;
        self.pos += n;
        Ok(slice)
    }

    /// Reads a fixed-size array.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], PersistError> {
        let slice = self.bytes(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    /// Reads one byte.
    pub fn u8(&mut self) -> Result<u8, PersistError> {
        Ok(self.bytes(1)?[0])
    }

    /// Reads a little-endian `u16`.
    pub fn u16(&mut self) -> Result<u16, PersistError> {
        Ok(u16::from_le_bytes(self.array::<2>()?))
    }

    /// Reads a little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, PersistError> {
        Ok(u32::from_le_bytes(self.array::<4>()?))
    }

    /// Reads a little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, PersistError> {
        Ok(u64::from_le_bytes(self.array::<8>()?))
    }

    /// Reads a little-endian `i64`.
    pub fn i64(&mut self) -> Result<i64, PersistError> {
        Ok(i64::from_le_bytes(self.array::<8>()?))
    }

    /// Checks that `count` items of `item_size` bytes each fit in the
    /// remaining input before any allocation happens.
    pub fn expect_items(
        &self,
        count: usize,
        item_size: usize,
        what: &'static str,
    ) -> Result<(), PersistError> {
        let needed = count
            .checked_mul(item_size)
            .ok_or(PersistError::LimitExceeded(what))?;
        if needed > self.remaining() {
            return Err(PersistError::Corrupt(what));
        }
        Ok(())
    }

    /// Rejects any unread trailing bytes.
    pub fn finish(self) -> Result<(), PersistError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(PersistError::Corrupt("trailing bytes"))
        }
    }
}

/// Little-endian byte writer used by every encoder.
#[derive(Debug, Clone, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Creates an empty writer.
    #[must_use]
    pub const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Creates a writer with reserved capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Appends raw bytes.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Appends one byte.
    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Appends a little-endian `u16`.
    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `u32`.
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `u64`.
    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `i64`.
    pub fn i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Number of bytes written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing has been written.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Borrows the written bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns its buffer.
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Validates a root path: non-empty, absolute, NUL-free and bounded.
pub(crate) fn check_root_path(path: &[u8]) -> Result<(), PersistError> {
    if path.is_empty() || path[0] != b'/' {
        return Err(PersistError::Corrupt("root path is not absolute"));
    }
    if path.len() > MAX_ROOT_PATH_LEN {
        return Err(PersistError::LimitExceeded("root path too long"));
    }
    if path.contains(&0) {
        return Err(PersistError::Corrupt("root path contains NUL"));
    }
    Ok(())
}

/// Validates a filename: `1..=255` bytes, NUL-free and slash-free.
pub(crate) fn check_name(name: &[u8]) -> Result<(), PersistError> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(PersistError::Corrupt("invalid name length"));
    }
    if name.contains(&0) || name.contains(&b'/') {
        return Err(PersistError::Corrupt("invalid name byte"));
    }
    Ok(())
}

/// Encodes one [`ObjectMeta`] in the fixed 108-byte explicit layout.
pub(crate) fn write_object_meta(w: &mut Writer, meta: &ObjectMeta) {
    w.u64(meta.dev);
    w.u64(meta.ino);
    w.u32(meta.mode);
    w.u32(meta.uid);
    w.u32(meta.gid);
    w.u32(meta.nlink);
    w.u8(meta.kind as u8);
    w.bytes(&meta._pad);
    w.u64(meta.size);
    w.i64(meta.mtime.sec);
    w.u32(meta.mtime.nsec);
    w.i64(meta.ctime.sec);
    w.u32(meta.ctime.nsec);
    w.i64(meta.btime.sec);
    w.u32(meta.btime.nsec);
    w.i64(meta.atime.sec);
    w.u32(meta.atime.nsec);
    w.u64(meta.mount_id);
    w.u32(meta.validity.bits());
    w.u32(meta.fs_id);
}

/// Decodes one [`ObjectMeta`] from the fixed 108-byte explicit layout.
pub(crate) fn read_object_meta(r: &mut Reader<'_>) -> Result<ObjectMeta, PersistError> {
    let dev = r.u64()?;
    let ino = r.u64()?;
    let mode = r.u32()?;
    let uid = r.u32()?;
    let gid = r.u32()?;
    let nlink = r.u32()?;
    let kind = match r.u8()? {
        0 => FileKind::File,
        1 => FileKind::Dir,
        2 => FileKind::Symlink,
        3 => FileKind::Other,
        _ => return Err(PersistError::Corrupt("invalid file kind")),
    };
    let pad = r.array::<3>()?;
    if pad != [0, 0, 0] {
        return Err(PersistError::Corrupt("non-zero object padding"));
    }
    let size = r.u64()?;
    let mtime = Timestamp {
        sec: r.i64()?,
        nsec: r.u32()?,
    };
    let ctime = Timestamp {
        sec: r.i64()?,
        nsec: r.u32()?,
    };
    let btime = Timestamp {
        sec: r.i64()?,
        nsec: r.u32()?,
    };
    let atime = Timestamp {
        sec: r.i64()?,
        nsec: r.u32()?,
    };
    let mount_id = r.u64()?;
    let validity_bits = r.u32()?;
    if validity_bits & !VALID_FIELD_MASK != 0 {
        return Err(PersistError::Corrupt("unknown validity bits"));
    }
    let fs_id = r.u32()?;
    for stamp in [mtime, ctime, btime, atime] {
        if stamp.nsec >= 1_000_000_000 {
            return Err(PersistError::Corrupt("timestamp nanoseconds out of range"));
        }
    }
    Ok(ObjectMeta {
        dev,
        ino,
        mode,
        uid,
        gid,
        nlink,
        kind,
        _pad: pad,
        size,
        mtime,
        ctime,
        btime,
        atime,
        mount_id,
        validity: ValidField::from_bits(validity_bits),
        fs_id,
    })
}

/// Encodes one root record (shared by the snapshot `ROOTS` section and the
/// journal `UpsertRoot` operation).
pub(crate) fn write_root_record(w: &mut Writer, root: &RootRecord) -> Result<(), PersistError> {
    check_root_path(&root.path)?;
    if root.root_id == RootId::NONE {
        return Err(PersistError::Corrupt("root id is NONE"));
    }
    if root.exclusions.len() > MAX_EXCLUSIONS {
        return Err(PersistError::LimitExceeded("too many exclusions"));
    }
    w.u32(root.root_id.0);
    w.u32(root.root_path_id.0);
    let mut flags = 0u8;
    if root.cross_mounts {
        flags |= 1;
    }
    if root.follow_symlinks {
        flags |= 2;
    }
    if root.include_hidden {
        flags |= 4;
    }
    w.u8(flags);
    w.bytes(&[0, 0, 0]);
    w.u32(u32::try_from(root.path.len()).map_err(|_| PersistError::LimitExceeded("root path"))?);
    w.bytes(&root.path);
    w.u32(
        u32::try_from(root.exclusions.len())
            .map_err(|_| PersistError::LimitExceeded("exclusions"))?,
    );
    for exclusion in &root.exclusions {
        if exclusion.len() > MAX_ROOT_PATH_LEN {
            return Err(PersistError::LimitExceeded("exclusion too long"));
        }
        w.u32(
            u32::try_from(exclusion.len()).map_err(|_| PersistError::LimitExceeded("exclusion"))?,
        );
        w.bytes(exclusion);
    }
    Ok(())
}

/// Decodes one root record.
pub(crate) fn read_root_record(r: &mut Reader<'_>) -> Result<RootRecord, PersistError> {
    let root_id = RootId(r.u32()?);
    let root_path_id = PathId(r.u32()?);
    let flags = r.u8()?;
    if flags & !0x07 != 0 {
        return Err(PersistError::Corrupt("unknown root policy flags"));
    }
    if r.array::<3>()? != [0, 0, 0] {
        return Err(PersistError::Corrupt("non-zero root padding"));
    }
    let path_len = r.u32()? as usize;
    if path_len > MAX_ROOT_PATH_LEN {
        return Err(PersistError::LimitExceeded("root path too long"));
    }
    let path = r.bytes(path_len)?.to_vec();
    check_root_path(&path)?;
    let exclusion_count = r.u32()? as usize;
    if exclusion_count > MAX_EXCLUSIONS {
        return Err(PersistError::LimitExceeded("too many exclusions"));
    }
    r.expect_items(exclusion_count, 4, "exclusion count exceeds section length")?;
    let mut exclusions = Vec::with_capacity(exclusion_count.min(64));
    for _ in 0..exclusion_count {
        let len = r.u32()? as usize;
        if len > MAX_ROOT_PATH_LEN {
            return Err(PersistError::LimitExceeded("exclusion too long"));
        }
        exclusions.push(r.bytes(len)?.to_vec());
    }
    Ok(RootRecord {
        root_id,
        path,
        root_path_id,
        cross_mounts: flags & 1 != 0,
        follow_symlinks: flags & 2 != 0,
        include_hidden: flags & 4 != 0,
        exclusions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_standard_vectors() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b"a"), 0xC1D0_4330);
        assert_eq!(
            crc32c(b"The quick brown fox jumps over the lazy dog"),
            0x2262_0404
        );
    }

    #[test]
    fn crc32c_detects_single_bit_flip() {
        let mut bytes = b"snapshot payload".to_vec();
        let before = crc32c(&bytes);
        bytes[3] ^= 0x01;
        assert_ne!(crc32c(&bytes), before);
    }

    #[test]
    fn reader_writer_roundtrip() {
        let mut w = Writer::new();
        w.u8(0xAB);
        w.u16(0x1234);
        w.u32(0xDEAD_BEEF);
        w.u64(0x0102_0304_0506_0708);
        w.i64(-42);
        w.bytes(b"xyz");
        let bytes = w.into_vec();
        let mut r = Reader::new(&bytes);
        assert_eq!(r.u8().unwrap(), 0xAB);
        assert_eq!(r.u16().unwrap(), 0x1234);
        assert_eq!(r.u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.u64().unwrap(), 0x0102_0304_0506_0708);
        assert_eq!(r.i64().unwrap(), -42);
        assert_eq!(r.bytes(3).unwrap(), b"xyz");
        assert!(r.is_empty());
        r.finish().unwrap();
    }

    #[test]
    fn reader_never_reads_past_end() {
        let bytes = [1u8, 2, 3];
        let mut r = Reader::new(&bytes);
        assert!(matches!(r.u32(), Err(PersistError::Truncated)));
        assert!(matches!(r.bytes(4), Err(PersistError::Truncated)));
        assert_eq!(r.remaining(), 3);
    }

    #[test]
    fn expect_items_rejects_impossible_counts() {
        let bytes = [0u8; 10];
        let r = Reader::new(&bytes);
        assert!(r.expect_items(1000, 8, "items").is_err());
        assert!(r.expect_items(1, 8, "items").is_ok());
    }

    #[test]
    fn finish_rejects_trailing_bytes() {
        let bytes = [0u8; 3];
        let mut r = Reader::new(&bytes);
        r.bytes(1).unwrap();
        assert!(matches!(r.finish(), Err(PersistError::Corrupt(_))));
    }

    #[test]
    fn object_meta_roundtrip_is_108_bytes() {
        let meta = ObjectMeta {
            dev: 0x1122_3344_5566_7788,
            ino: 99,
            mode: 0o100644,
            uid: 1000,
            gid: 1000,
            nlink: 2,
            kind: FileKind::Symlink,
            _pad: [0; 3],
            size: 4096,
            mtime: Timestamp { sec: -5, nsec: 7 },
            ctime: Timestamp { sec: 8, nsec: 9 },
            btime: Timestamp { sec: 10, nsec: 11 },
            atime: Timestamp { sec: 12, nsec: 13 },
            mount_id: 44,
            validity: ValidField::SIZE | ValidField::MTIME,
            fs_id: 3,
        };
        let mut w = Writer::new();
        write_object_meta(&mut w, &meta);
        assert_eq!(w.len(), 108);
        let bytes = w.into_vec();
        let mut r = Reader::new(&bytes);
        assert_eq!(read_object_meta(&mut r).unwrap(), meta);
        assert!(r.is_empty());
    }

    #[test]
    fn object_meta_rejects_bad_kind_pad_and_nsec() {
        let base = ObjectMeta::default();
        let mut w = Writer::new();
        write_object_meta(&mut w, &base);
        let good = w.into_vec();

        let mut bad_kind = good.clone();
        bad_kind[32] = 9;
        assert!(read_object_meta(&mut Reader::new(&bad_kind)).is_err());

        let mut bad_pad = good.clone();
        bad_pad[33] = 1;
        assert!(read_object_meta(&mut Reader::new(&bad_pad)).is_err());

        let mut bad_nsec = good.clone();
        // mtime_nsec starts at offset 52.
        bad_nsec[52..56].copy_from_slice(&1_000_000_000u32.to_le_bytes());
        assert!(read_object_meta(&mut Reader::new(&bad_nsec)).is_err());

        let mut bad_validity = good;
        // validity starts at offset 100.
        bad_validity[100..104].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        assert!(read_object_meta(&mut Reader::new(&bad_validity)).is_err());
    }

    #[test]
    fn root_record_roundtrip_preserves_bytes() {
        let root = RootRecord {
            root_id: RootId(3),
            path: b"/home/\xfftest".to_vec(),
            root_path_id: PathId(7),
            cross_mounts: true,
            follow_symlinks: false,
            include_hidden: true,
            exclusions: vec![b"*.tmp".to_vec(), b"/home/\xff/skip".to_vec()],
        };
        let mut w = Writer::new();
        write_root_record(&mut w, &root).unwrap();
        let bytes = w.into_vec();
        let mut r = Reader::new(&bytes);
        assert_eq!(read_root_record(&mut r).unwrap(), root);
        r.finish().unwrap();
    }

    #[test]
    fn root_record_rejects_relative_path_and_bad_flags() {
        let mut root = RootRecord::new(RootId(1), b"relative".to_vec());
        root.root_path_id = PathId(1);
        let mut w = Writer::new();
        assert!(write_root_record(&mut w, &root).is_err());

        root.path = b"/ok".to_vec();
        let mut w = Writer::new();
        write_root_record(&mut w, &root).unwrap();
        let mut bytes = w.into_vec();
        bytes[8] = 0x80;
        assert!(read_root_record(&mut Reader::new(&bytes)).is_err());
    }

    #[test]
    fn name_and_path_validation() {
        assert!(check_name(b"ok.txt").is_ok());
        assert!(check_name(b"").is_err());
        assert!(check_name(&vec![b'x'; 256]).is_err());
        assert!(check_name(b"a/b").is_err());
        assert!(check_name(b"a\0b").is_err());
        assert!(check_root_path(b"/home").is_ok());
        assert!(check_root_path(b"home").is_err());
        assert!(check_root_path(b"").is_err());
        assert!(check_root_path(&[b'/'; MAX_ROOT_PATH_LEN + 1]).is_err());
    }
}

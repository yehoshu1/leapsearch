//! Metadata collection via `statx()` with a `fstatat()` fallback.
//!
//! Every returned [`ObjectMeta`] records which fields the kernel actually
//! supplied in [`ObjectMeta::validity`]. Fields that were not reported are
//! never marked valid, even when their storage happens to contain zero.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use leapsearch_types::{FileKind, ObjectMeta, Timestamp, ValidField, dev_from_major_minor};
use rustix::fs::{AtFlags, CWD, Stat, Statx, StatxFlags, major, minor, statat, statx};
use rustix::io::Errno;

const STATX_REQUEST: StatxFlags = StatxFlags::BASIC_STATS
    .union(StatxFlags::BTIME)
    .union(StatxFlags::MNT_ID);

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;

/// Collects metadata for `name` relative to `dirfd` without following a
/// trailing symlink.
///
/// Uses `statx()` with `STATX_BASIC_STATS | STATX_BTIME | STATX_MNT_ID`; on
/// kernels without `statx()` (`ENOSYS`) falls back to `fstatat()`. The fallback
/// reports no birth time, mount ID or filesystem ID.
pub fn stat_entry(dirfd: impl AsFd, name: &CStr) -> io::Result<ObjectMeta> {
    stat_with_fallback(dirfd.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW)
}

/// Collects metadata for `path`, following a symlink at the final component.
///
/// Intended for the configured root directory itself. Uses `statx()` with an
/// `fstatat()` fallback like [`stat_entry`].
pub fn stat_path_follow(path: &CStr) -> io::Result<ObjectMeta> {
    stat_with_fallback(CWD, path, AtFlags::empty())
}

/// Collects metadata for `path`, without following a trailing symlink.
pub fn stat_path_nofollow(path: &CStr) -> io::Result<ObjectMeta> {
    stat_with_fallback(CWD, path, AtFlags::SYMLINK_NOFOLLOW)
}

fn stat_with_fallback(
    dirfd: BorrowedFd<'_>,
    path: &CStr,
    flags: AtFlags,
) -> io::Result<ObjectMeta> {
    match statx(dirfd, path, flags, STATX_REQUEST) {
        Ok(stx) => Ok(meta_from_statx(&stx)),
        Err(Errno::NOSYS) => {
            let stat = statat(dirfd, path, flags)?;
            Ok(meta_from_stat(&stat))
        }
        Err(err) => Err(err.into()),
    }
}

/// Maps a `statx` result to [`ObjectMeta`], preserving `stx_mask` validity.
pub(crate) fn meta_from_statx(stx: &Statx) -> ObjectMeta {
    let mask = stx.stx_mask;
    let has = |flag: StatxFlags| mask & flag.bits() != 0;

    let mut validity = ValidField::EMPTY;
    if has(StatxFlags::SIZE) {
        validity = validity | ValidField::SIZE;
    }
    if has(StatxFlags::MTIME) {
        validity = validity | ValidField::MTIME;
    }
    if has(StatxFlags::CTIME) {
        validity = validity | ValidField::CTIME;
    }
    if has(StatxFlags::BTIME) {
        validity = validity | ValidField::BTIME;
    }
    if has(StatxFlags::ATIME) {
        validity = validity | ValidField::ATIME;
    }
    if has(StatxFlags::UID) {
        validity = validity | ValidField::UID;
    }
    if has(StatxFlags::GID) {
        validity = validity | ValidField::GID;
    }
    if has(StatxFlags::NLINK) {
        validity = validity | ValidField::NLINK;
    }
    if has(StatxFlags::MNT_ID) {
        validity = validity | ValidField::MOUNT_ID;
    }
    if has(StatxFlags::TYPE) {
        validity = validity | ValidField::KIND;
    }
    if has(StatxFlags::MODE) {
        validity = validity | ValidField::MODE;
    }

    let mode = u32::from(stx.stx_mode);
    ObjectMeta {
        dev: dev_from_major_minor(stx.stx_dev_major, stx.stx_dev_minor),
        ino: stx.stx_ino,
        mode,
        uid: stx.stx_uid,
        gid: stx.stx_gid,
        nlink: stx.stx_nlink,
        kind: kind_from_mode(mode),
        _pad: [0; 3],
        size: stx.stx_size,
        mtime: Timestamp {
            sec: stx.stx_mtime.tv_sec,
            nsec: stx.stx_mtime.tv_nsec,
        },
        ctime: Timestamp {
            sec: stx.stx_ctime.tv_sec,
            nsec: stx.stx_ctime.tv_nsec,
        },
        btime: Timestamp {
            sec: stx.stx_btime.tv_sec,
            nsec: stx.stx_btime.tv_nsec,
        },
        atime: Timestamp {
            sec: stx.stx_atime.tv_sec,
            nsec: stx.stx_atime.tv_nsec,
        },
        mount_id: stx.stx_mnt_id,
        validity,
        fs_id: 0,
    }
}

/// Maps a traditional `stat` result to [`ObjectMeta`].
///
/// Every field `stat` supplies is marked valid; birth time, mount ID and
/// filesystem ID are never marked valid.
pub(crate) fn meta_from_stat(stat: &Stat) -> ObjectMeta {
    let mode = stat.st_mode;
    let validity = ValidField::SIZE
        | ValidField::MTIME
        | ValidField::CTIME
        | ValidField::UID
        | ValidField::GID
        | ValidField::NLINK
        | ValidField::KIND
        | ValidField::MODE
        | ValidField::ATIME;
    ObjectMeta {
        dev: dev_from_major_minor(major(stat.st_dev), minor(stat.st_dev)),
        ino: stat.st_ino,
        mode,
        uid: stat.st_uid,
        gid: stat.st_gid,
        nlink: u32::try_from(stat.st_nlink).unwrap_or(u32::MAX),
        kind: kind_from_mode(mode),
        _pad: [0; 3],
        size: u64::try_from(stat.st_size).unwrap_or(0),
        mtime: Timestamp {
            sec: stat.st_mtime,
            nsec: u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        },
        ctime: Timestamp {
            sec: stat.st_ctime,
            nsec: u32::try_from(stat.st_ctime_nsec).unwrap_or(0),
        },
        btime: Timestamp::default(),
        atime: Timestamp {
            sec: stat.st_atime,
            nsec: u32::try_from(stat.st_atime_nsec).unwrap_or(0),
        },
        mount_id: 0,
        validity,
        fs_id: 0,
    }
}

fn kind_from_mode(mode: u32) -> FileKind {
    match mode & S_IFMT {
        S_IFREG => FileKind::File,
        S_IFDIR => FileKind::Dir,
        S_IFLNK => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, symlink};
    use std::path::Path;

    use rustix::fs::{FileType, Mode, OFlags, mknodat, open};

    fn cpath(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).expect("path has no NUL")
    }

    #[test]
    fn sizes_kinds_and_validity_for_real_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("payload.bin");
        fs::write(&path, vec![0xABu8; 1234]).unwrap();
        let c = cpath(&path);

        let meta = stat_path_follow(&c).unwrap();
        let std_meta = fs::metadata(&path).unwrap();

        assert_eq!(meta.kind, FileKind::File);
        assert_eq!(meta.size, 1234);
        assert!(meta.has(ValidField::SIZE));
        assert!(meta.has(ValidField::MTIME));
        assert!(meta.has(ValidField::CTIME));
        assert!(meta.has(ValidField::UID));
        assert!(meta.has(ValidField::GID));
        assert!(meta.has(ValidField::NLINK));
        assert!(meta.has(ValidField::KIND));
        assert!(meta.has(ValidField::MODE));
        assert!(meta.has(ValidField::ATIME));
        assert_eq!(
            meta.atime,
            Timestamp {
                sec: std_meta.atime(),
                nsec: u32::try_from(std_meta.atime_nsec()).unwrap(),
            }
        );
        assert!(!meta.has(ValidField::FS_ID));
        assert_eq!(meta.fs_id, 0);
        assert_eq!(meta._pad, [0; 3]);
        assert_eq!(meta.ino, std_meta.ino());
        assert_eq!(
            meta.mtime,
            Timestamp {
                sec: std_meta.mtime(),
                nsec: u32::try_from(std_meta.mtime_nsec()).unwrap(),
            }
        );
        assert_eq!(
            meta.ctime,
            Timestamp {
                sec: std_meta.ctime(),
                nsec: u32::try_from(std_meta.ctime_nsec()).unwrap(),
            }
        );
        assert_eq!(meta.mode, std_meta.mode());
    }

    #[test]
    fn dev_encoding_matches_major_minor_helper() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        fs::write(&path, b"x").unwrap();
        let c = cpath(&path);

        let stx = statx(CWD, &c, AtFlags::empty(), STATX_REQUEST).unwrap();
        let meta = stat_path_follow(&c).unwrap();
        assert_eq!(
            meta.dev,
            dev_from_major_minor(stx.stx_dev_major, stx.stx_dev_minor)
        );

        let st_meta = fs::metadata(&path).unwrap();
        assert_eq!(
            meta.dev,
            dev_from_major_minor(major(st_meta.dev()), minor(st_meta.dev()))
        );
    }

    #[test]
    fn symlink_is_not_followed_for_entry_and_nofollow_path() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        fs::write(&target, b"hello").unwrap();
        let link = tmp.path().join("link");
        symlink("target", &link).unwrap();

        let dirfd = open(
            tmp.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let name = CString::new("link").unwrap();
        let entry_meta = stat_entry(&dirfd, &name).unwrap();
        assert_eq!(entry_meta.kind, FileKind::Symlink);
        assert_eq!(entry_meta.size, 6);

        let link_c = cpath(&link);
        assert_eq!(stat_path_nofollow(&link_c).unwrap().kind, FileKind::Symlink);
        let followed = stat_path_follow(&link_c).unwrap();
        assert_eq!(followed.kind, FileKind::File);
        assert_eq!(followed.ino, stat_path_follow(&cpath(&target)).unwrap().ino);
    }

    #[test]
    fn directory_and_special_kinds_are_classified() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        assert_eq!(stat_path_follow(&cpath(&dir)).unwrap().kind, FileKind::Dir);

        let fifo = tmp.path().join("fifo");
        let cfifo = cpath(&fifo);
        mknodat(CWD, &cfifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        let fifo_meta = stat_path_nofollow(&cfifo).unwrap();
        assert_eq!(fifo_meta.kind, FileKind::Other);
        assert!(fifo_meta.has(ValidField::MODE));
    }

    #[test]
    fn statx_and_stat_mappers_agree_on_real_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agree.txt");
        fs::write(&path, b"same").unwrap();
        let c = cpath(&path);

        let stx = statx(CWD, &c, AtFlags::empty(), STATX_REQUEST).unwrap();
        let stat = statat(CWD, &c, AtFlags::empty()).unwrap();
        let from_statx = meta_from_statx(&stx);
        let from_stat = meta_from_stat(&stat);

        assert_eq!(from_statx.dev, from_stat.dev);
        assert_eq!(from_statx.ino, from_stat.ino);
        assert_eq!(from_statx.mode, from_stat.mode);
        assert_eq!(from_statx.uid, from_stat.uid);
        assert_eq!(from_statx.gid, from_stat.gid);
        assert_eq!(from_statx.nlink, from_stat.nlink);
        assert_eq!(from_statx.kind, from_stat.kind);
        assert_eq!(from_statx.size, from_stat.size);
        assert_eq!(from_statx.mtime, from_stat.mtime);
        assert_eq!(from_statx.ctime, from_stat.ctime);
        assert_eq!(from_statx.atime, from_stat.atime);
        assert_eq!(from_statx.fs_id, from_stat.fs_id);
        assert_eq!(from_statx._pad, from_stat._pad);
        assert_eq!(
            from_statx.validity.bits() & from_stat.validity.bits(),
            from_stat.validity.bits()
        );
    }

    #[test]
    fn btime_and_mount_id_validity_follow_stx_mask() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mask.txt");
        fs::write(&path, b"m").unwrap();
        let c = cpath(&path);

        let stx = statx(CWD, &c, AtFlags::empty(), STATX_REQUEST).unwrap();
        let meta = meta_from_statx(&stx);
        assert_eq!(
            meta.has(ValidField::BTIME),
            stx.stx_mask & StatxFlags::BTIME.bits() != 0
        );
        assert_eq!(
            meta.has(ValidField::MOUNT_ID),
            stx.stx_mask & StatxFlags::MNT_ID.bits() != 0
        );
        assert!(!meta.has(ValidField::FS_ID));

        let stat = statat(CWD, &c, AtFlags::empty()).unwrap();
        let fallback = meta_from_stat(&stat);
        assert!(!fallback.has(ValidField::BTIME));
        assert!(!fallback.has(ValidField::MOUNT_ID));
        assert!(!fallback.has(ValidField::FS_ID));
    }

    #[test]
    fn stat_entry_works_relative_to_dirfd() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("child");
        fs::write(&path, b"abc").unwrap();
        let dirfd = open(
            tmp.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let meta = stat_entry(&dirfd, &CString::new("child").unwrap()).unwrap();
        assert_eq!(meta.kind, FileKind::File);
        assert_eq!(meta.size, 3);
        assert_eq!(meta.ino, fs::metadata(&path).unwrap().ino());
    }
}

//! Single-instance ownership of the cache directory.
//!
//! An advisory `flock` on `<run_dir>/instance.lock` ensures only one engine
//! process loads or mutates persisted index state. The lock file is opened
//! and tightened to mode `0600` inside a `0700` directory. The lock is
//! released when the returned handle is dropped; the file is never unlinked,
//! so later owners lock the same inode.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

/// Failure while acquiring the instance lock.
#[derive(Debug)]
pub enum LockError {
    /// Another owner already holds the advisory lock.
    AlreadyHeld,
    /// Underlying filesystem error while preparing or locking the file.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyHeld => f.write_str("instance lock is already held"),
            Self::Io(err) => write!(f, "instance lock i/o error: {err}"),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::AlreadyHeld => None,
        }
    }
}

impl From<io::Error> for LockError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Held advisory lock over `<run_dir>/instance.lock`.
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Creates `run_dir` (mode `0700`) and acquires an exclusive non-blocking
    /// advisory lock on `instance.lock` (mode `0600`).
    pub fn acquire(run_dir: &Path) -> Result<Self, LockError> {
        std::fs::create_dir_all(run_dir)?;
        std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700))?;
        let path = run_dir.join("instance.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Self { file, path }),
            Err(errno) if errno == Errno::WOULDBLOCK || errno == Errno::AGAIN => {
                Err(LockError::AlreadyHeld)
            }
            Err(errno) => Err(LockError::Io(errno.into())),
        }
    }

    /// Path of the lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrows the locked file descriptor.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_sets_permissions_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        let first = InstanceLock::acquire(&run_dir).unwrap();
        assert_eq!(first.path(), run_dir.join("instance.lock").as_path());

        let run_mode = std::fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(run_mode, 0o700);
        let lock_mode = std::fs::metadata(first.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);

        assert!(matches!(
            InstanceLock::acquire(&run_dir),
            Err(LockError::AlreadyHeld)
        ));

        drop(first);
        let second = InstanceLock::acquire(&run_dir).unwrap();
        assert!(second.path().exists());
    }

    #[test]
    fn acquire_creates_missing_parent_dirs_and_tightens_existing() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("run");
        let lock = InstanceLock::acquire(&nested).unwrap();
        assert!(lock.path().exists());

        // Existing wider directory and file permissions are tightened.
        let wide = dir.path().join("wide");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o755)).unwrap();
        let lock_file = wide.join("instance.lock");
        std::fs::write(&lock_file, b"x").unwrap();
        std::fs::set_permissions(&lock_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _lock = InstanceLock::acquire(&wide).unwrap();
        let mode = std::fs::metadata(&wide).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = std::fs::metadata(&lock_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn lock_file_is_not_addressed_by_symlink_following_content() {
        // The lock file may pre-exist with content; locking does not truncate it.
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("instance.lock"), b"keep").unwrap();
        let lock = InstanceLock::acquire(&run_dir).unwrap();
        assert_eq!(std::fs::read(lock.path()).unwrap(), b"keep");
    }

    #[test]
    fn lock_error_display_and_source() {
        let err = LockError::AlreadyHeld;
        assert!(!err.to_string().is_empty());
        assert!(std::error::Error::source(&err).is_none());
        let io_err = LockError::from(io::Error::other("boom"));
        assert!(std::error::Error::source(&io_err).is_some());
        assert!(!io_err.to_string().is_empty());
    }
}

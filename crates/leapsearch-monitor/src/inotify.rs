//! One inotify instance per index root.
//!
//! Per-root descriptors bound the scope of `IN_Q_OVERFLOW` (it is reported per
//! inotify instance) and let watch limits be tracked per root. The instance is
//! non-blocking and close-on-exec; reads are gated by `poll` with a caller
//! supplied timeout.

use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::Errno;

use crate::event::{self, DecodedEvent, RawEvent};
use crate::watch_table::WatchTable;

/// Size of the read buffer. The kernel returns whole event records only; an
/// event is at most `size_of::<inotify_event>() + NAME_MAX + 1` bytes, so a
/// buffer this large always has room for the next record.
const READ_BUFFER_SIZE: usize = 64 * 1024;

/// Watch mask used by the prototype for directories.
///
/// `IN_ONLYDIR` rejects non-directories and `IN_EXCL_UNLINK` stops events for
/// entries that were already unlinked. `IN_UNMOUNT` is always reported by the
/// kernel and needs no mask bit.
pub const fn default_watch_mask() -> WatchFlags {
    WatchFlags::CREATE
        .union(WatchFlags::DELETE)
        .union(WatchFlags::MOVED_FROM)
        .union(WatchFlags::MOVED_TO)
        .union(WatchFlags::ATTRIB)
        .union(WatchFlags::MODIFY)
        .union(WatchFlags::CLOSE_WRITE)
        .union(WatchFlags::DELETE_SELF)
        .union(WatchFlags::MOVE_SELF)
        .union(WatchFlags::ONLYDIR)
        .union(WatchFlags::EXCL_UNLINK)
}

/// An inotify instance scoped to one index root.
///
/// Dropping the value closes the descriptor, which makes the kernel release
/// every watch owned by it; no explicit teardown is required.
pub struct InotifyRoot {
    root: PathBuf,
    fd: OwnedFd,
    watches: WatchTable,
    buffer: Vec<MaybeUninit<u8>>,
}

impl InotifyRoot {
    /// Creates a non-blocking, close-on-exec inotify instance for `root`.
    ///
    /// No watches are installed yet; call [`Self::add_watch`] or
    /// [`Self::add_watch_recursive`].
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        Self::new_with_buffer_size(root, READ_BUFFER_SIZE)
    }

    /// Creates an inotify instance with a caller-configured read buffer.
    ///
    /// `buffer_size` is clamped to the kernel/useful range `4 KiB..=4 MiB`.
    pub fn new_with_buffer_size(root: impl Into<PathBuf>, buffer_size: usize) -> io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let buffer_size = buffer_size.clamp(4 * 1024, 4 * 1024 * 1024);
        Ok(Self {
            root: root.into(),
            fd,
            watches: WatchTable::new(),
            buffer: vec![MaybeUninit::uninit(); buffer_size],
        })
    }

    /// The index root this instance is scoped to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The current descriptor-to-directory mapping.
    pub fn watch_table(&self) -> &WatchTable {
        &self.watches
    }

    /// Iterates over the directories currently watched.
    pub fn watched_dirs(&self) -> impl Iterator<Item = &Path> {
        self.watches.iter().map(|(_, entry)| entry.path.as_path())
    }

    /// Adds (or updates) a watch for `dir` and records it in the table.
    ///
    /// If the kernel returns a descriptor that is already in use (hard-linked
    /// directories, or re-adding the same path), the table entry is replaced
    /// with a fresh generation.
    pub fn add_watch(&mut self, dir: &Path, mask: WatchFlags) -> io::Result<()> {
        self.add_watch_and_wd(dir, mask).map(|_| ())
    }

    /// Adds (or updates) a watch for `dir`, returning its watch descriptor.
    ///
    /// Callers that need the descriptor immediately use this instead of
    /// searching the whole watch table by path (which would be quadratic when
    /// installing tens of thousands of recursive watches).
    pub fn add_watch_and_wd(&mut self, dir: &Path, mask: WatchFlags) -> io::Result<i32> {
        let wd = inotify::add_watch(&self.fd, dir, mask)?;
        self.watches.insert(wd, dir);
        Ok(wd)
    }

    /// Recursively watches every real directory below `root`.
    ///
    /// Each directory is watched *before* it is enumerated, so entries created
    /// during the walk are still reported (the caller reconciles the contents
    /// afterwards). Symbolic links are not followed, which both avoids cycles
    /// and prevents a link from replacing the real directory's table entry.
    ///
    /// On error the watches installed so far are kept; the caller can inspect
    /// [`Self::watch_table`] to see the partial coverage.
    pub fn add_watch_recursive(&mut self, root: &Path) -> io::Result<()> {
        let mask = default_watch_mask();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            self.add_watch(&dir, mask)?;
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                // `file_type` does not follow symlinks: only real directories
                // are queued, so a symlinked directory is skipped.
                if entry.file_type()?.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Removes a watch from the kernel and from the table.
    ///
    /// Idempotent for descriptors the table no longer knows (for example after
    /// `IN_IGNORED` was consumed by [`Self::read_events`]).
    pub fn remove_watch(&mut self, wd: i32) -> io::Result<()> {
        if !self.watches.contains(wd) {
            return Ok(());
        }
        match inotify::remove_watch(&self.fd, wd) {
            Ok(()) => {
                self.watches.remove(wd);
                Ok(())
            }
            // The kernel already dropped the watch (e.g. the directory was
            // deleted and IN_IGNORED is still queued): forget it locally.
            Err(Errno::INVAL) => {
                self.watches.remove(wd);
                Ok(())
            }
            Err(errno) => Err(errno.into()),
        }
    }

    /// Waits up to `timeout` for events and decodes everything that is ready.
    ///
    /// Returns an empty vector on timeout. Watches that the kernel has ended
    /// (`IN_IGNORED`, `IN_DELETE_SELF`, `IN_UNMOUNT`) are removed from the table
    /// before returning, while the events themselves are still reported.
    ///
    /// The kernel only ever returns complete event records from `read(2)`;
    /// a record larger than the read buffer makes the read fail with `EINVAL`
    /// instead of yielding a partial record, and that error is surfaced.
    pub fn read_events(&mut self, timeout: Duration) -> io::Result<Vec<DecodedEvent>> {
        if !wait_readable(&self.fd, timeout)? {
            return Ok(Vec::new());
        }

        let mut decoded = Vec::new();
        {
            let mut reader = inotify::Reader::new(&self.fd, &mut self.buffer);
            loop {
                match reader.next() {
                    Ok(raw) => decoded.push(event::decode(RawEvent::from_rustix(&raw))),
                    // Non-blocking descriptor drained: no more events for now.
                    Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Err(errno) => return Err(errno.into()),
                }
            }
        }

        for event in &decoded {
            if event.ends_watch() {
                self.watches.remove(event.wd);
            }
        }
        Ok(decoded)
    }
}

/// Polls `fd` until it is readable or the timeout expires.
///
/// Returns `false` on timeout. `EINTR` is retried with the remaining time.
fn wait_readable(fd: &OwnedFd, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timespec = to_timespec(remaining);
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut fds, Some(&timespec)) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            Err(Errno::INTR) if !remaining.is_zero() => continue,
            Err(Errno::INTR) => return Ok(false),
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Converts a duration for `poll`, clamping values that do not fit.
fn to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn timespec_splits_seconds_and_nanos() {
        let ts = to_timespec(Duration::new(2, 500));
        assert_eq!(ts.tv_sec, 2);
        assert_eq!(ts.tv_nsec, 500);
    }

    #[test]
    fn timespec_clamps_huge_durations() {
        let ts = to_timespec(Duration::from_secs(u64::MAX));
        assert_eq!(ts.tv_sec, i64::MAX);
    }

    #[test]
    fn read_events_times_out_without_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut monitor = InotifyRoot::new(dir.path()).unwrap();
        monitor.add_watch_recursive(dir.path()).unwrap();

        let start = Instant::now();
        let events = monitor.read_events(Duration::from_millis(20)).unwrap();
        assert!(events.is_empty());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn recursive_watch_skips_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();

        let mut monitor = InotifyRoot::new(dir.path()).unwrap();
        monitor.add_watch_recursive(dir.path()).unwrap();

        let watched: Vec<PathBuf> = monitor.watched_dirs().map(Path::to_path_buf).collect();
        assert!(watched.contains(&real));
        assert!(!watched.contains(&dir.path().join("link")));
        assert_eq!(watched.len(), 2);
    }
}

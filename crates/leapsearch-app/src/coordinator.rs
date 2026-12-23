//! Ordered update coordinator: filesystem events, reconciliation, and
//! durable commits.
//!
//! One coordinator owns the [`RootManager`] and one per-root inotify
//! instance. Notifications are treated as acceleration hints: every event is
//! applied as one atomic [`MutationBatch`] against the live writer, and any
//! ambiguity (overflow, watch failure, unmatched move, unmount, periodic
//! timer) schedules a full root reconciliation that converges to a fresh
//! traversal. Persistence is optional: when a cache directory is attached,
//! each committed batch is appended as a contiguous journal frame and
//! checkpoints reset the journal after a durable two-slot snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leapsearch_fs::scan::scan_root;
use leapsearch_fs::statx::stat_path_nofollow;
use leapsearch_index::{IndexError, IndexSnapshot, MutationBatch, MutationOp};
use leapsearch_monitor::event::{DecodedEvent, EventKind};
use leapsearch_monitor::inotify::{InotifyRoot, default_watch_mask};
use leapsearch_persist::format::MAX_FRAME_PAYLOAD;
use leapsearch_persist::format::PersistError;
use leapsearch_persist::journal::{JournalWriter, encode_frame};
use leapsearch_persist::recover::{
    NoFaults, RecoveryReport, journal_path, load_latest, write_checkpoint,
};
use leapsearch_types::fold::FOLD_VERSION;
use leapsearch_types::{
    CancelToken, FileKind, ObjectId, ObjectMeta, PathEntry, PathFlags, PathId, RootId, RootRecord,
    ScanStats, ScannedRoot, SnapshotVersion, ValidField,
};

use crate::config::AppConfig;
use crate::reconcile::{
    RootScanError, root_record_from_config, scan_options_for_root, scan_root_config_with_settings,
};
use crate::runtime::{RootManager, RootManagerError};
use crate::status::{RootCoverage, RootProgress, ScanStage};

/// Default periodic reconciliation interval for fully monitored roots.
pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Default reconciliation retry interval for partial/offline roots.
pub const DEFAULT_DEGRADED_INTERVAL: Duration = Duration::from_secs(30);

/// Failure from coordinator operations.
#[derive(Debug)]
pub enum CoordinatorError {
    /// Underlying root-manager error.
    Manager(RootManagerError),
    /// Filesystem/monitor I/O error.
    Io(io::Error),
    /// Root scan/planning error.
    Scan(RootScanError),
    /// Index batch application failure.
    Index(IndexError),
    /// Persistence failure.
    Persist(PersistError),
    /// Requested root is not configured.
    UnknownRoot(RootId),
    /// Configuration error while normalising a recovered root manager.
    Config(crate::config::ConfigError),
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manager(err) => write!(f, "{err}"),
            Self::Io(err) => write!(f, "monitor I/O error: {err}"),
            Self::Scan(err) => write!(f, "reconciliation scan error: {err}"),
            Self::Index(err) => write!(f, "index mutation failed: {err}"),
            Self::Persist(err) => write!(f, "persistence error: {err}"),
            Self::UnknownRoot(id) => write!(f, "unknown root {id}"),
            Self::Config(err) => write!(f, "configuration error: {err}"),
        }
    }
}

impl std::error::Error for CoordinatorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Manager(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Scan(err) => Some(err),
            Self::Index(err) => Some(err),
            Self::Persist(err) => Some(err),
            Self::UnknownRoot(_) => None,
            Self::Config(err) => Some(err),
        }
    }
}

impl From<io::Error> for CoordinatorError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
impl From<IndexError> for CoordinatorError {
    fn from(err: IndexError) -> Self {
        Self::Index(err)
    }
}
impl From<PersistError> for CoordinatorError {
    fn from(err: PersistError) -> Self {
        Self::Persist(err)
    }
}
impl From<RootScanError> for CoordinatorError {
    fn from(err: RootScanError) -> Self {
        Self::Scan(err)
    }
}
impl From<RootManagerError> for CoordinatorError {
    fn from(err: RootManagerError) -> Self {
        Self::Manager(err)
    }
}
impl From<crate::config::ConfigError> for CoordinatorError {
    fn from(err: crate::config::ConfigError) -> Self {
        Self::Config(err)
    }
}

/// Outcome of reconciling one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// Root identifier.
    pub root_id: RootId,
    /// New snapshot version when a scan committed.
    pub snapshot_version: Option<SnapshotVersion>,
    /// Indexed entries under the root after the reconciliation.
    pub entries_indexed: u64,
    /// Scanner statistics.
    pub stats: ScanStats,
    /// Whether cancellation stopped the scan before commit.
    pub cancelled: bool,
    /// Whether the root path was unavailable (offline).
    pub offline: bool,
    /// Whether coverage is partial (scan errors, mount skips, watch failure).
    pub partial: bool,
}

struct CacheState {
    dir: PathBuf,
    journal: JournalWriter,
    sync_interval: Duration,
    last_sync: Instant,
}

impl CacheState {
    fn open(
        dir: &Path,
        frame_seq: u64,
        reset: bool,
        sync_interval: Duration,
    ) -> Result<Self, PersistError> {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let path = journal_path(dir);
        let next_seq = frame_seq
            .checked_add(1)
            .ok_or(PersistError::LimitExceeded("frame sequence overflow"))?;
        let journal = if !reset && path.exists() {
            JournalWriter::open_append(&path, next_seq)?
        } else {
            JournalWriter::create(&path, next_seq)?
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            journal,
            sync_interval,
            last_sync: Instant::now(),
        })
    }

    fn append(&mut self, batch: &MutationBatch) -> Result<u64, PersistError> {
        let seq = self.journal.append_frame(batch)?;
        if self.last_sync.elapsed() >= self.sync_interval {
            self.journal.sync()?;
            self.last_sync = Instant::now();
        }
        Ok(seq)
    }

    fn checkpoint(&mut self, snapshot: &IndexSnapshot, frame_seq: u64) -> Result<(), PersistError> {
        write_checkpoint(&self.dir, snapshot, frame_seq, &NoFaults)?;
        let next_seq = frame_seq
            .checked_add(1)
            .ok_or(PersistError::LimitExceeded("frame sequence overflow"))?;
        self.journal = JournalWriter::open_append(&journal_path(&self.dir), next_seq)?;
        Ok(())
    }
}

struct RootMonitor {
    inotify: InotifyRoot,
    wd_paths: HashMap<i32, PathBuf>,
    offline: bool,
}

impl RootMonitor {
    fn new(root_path: &Path, buffer_bytes: usize) -> io::Result<Self> {
        Ok(Self {
            inotify: InotifyRoot::new_with_buffer_size(root_path, buffer_bytes)?,
            wd_paths: HashMap::new(),
            offline: false,
        })
    }

    fn add_watch_path(&mut self, path: &Path) -> io::Result<i32> {
        let wd = self.inotify.add_watch_and_wd(path, default_watch_mask())?;
        self.wd_paths.insert(wd, path.to_path_buf());
        Ok(wd)
    }

    fn remove_watch_wd(&mut self, wd: i32) {
        self.wd_paths.remove(&wd);
        let _ = self.inotify.remove_watch(wd);
    }

    fn clear_watches(&mut self) {
        let wds: Vec<i32> = self.wd_paths.keys().copied().collect();
        for wd in wds {
            self.remove_watch_wd(wd);
        }
        self.inotify.watch_table();
    }

    fn remove_watches_under(&mut self, prefix: &Path) {
        let prefix_bytes = prefix.as_os_str().as_bytes();
        let wds: Vec<i32> = self
            .wd_paths
            .iter()
            .filter(|(_, path)| path_is_within(path, prefix_bytes))
            .map(|(wd, _)| *wd)
            .collect();
        for wd in wds {
            self.remove_watch_wd(wd);
        }
    }

    fn rewrite_watches_under(&mut self, from: &Path, to: &Path) {
        let from_bytes = from.as_os_str().as_bytes();
        let to_bytes = to.as_os_str().as_bytes();
        for path in self.wd_paths.values_mut() {
            let bytes = path.as_os_str().as_bytes();
            if bytes == from_bytes || bytes.starts_with(&join_prefix(from_bytes)) {
                let suffix = &bytes[from_bytes.len()..];
                let mut rewritten = Vec::with_capacity(to_bytes.len() + suffix.len());
                rewritten.extend_from_slice(to_bytes);
                rewritten.extend_from_slice(suffix);
                *path = PathBuf::from(OsString::from_vec(rewritten));
            }
        }
    }
}

fn join_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    if !out.is_empty() && !out.ends_with(b"/") {
        out.push(b'/');
    }
    out
}

fn path_is_within(path: &Path, prefix: &[u8]) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes == prefix || bytes.starts_with(&join_prefix(prefix))
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

fn join_bytes(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + name.len() + 1);
    out.extend_from_slice(dir);
    if !out.is_empty() && !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn strip_child<'a>(full: &'a [u8], dir: &[u8]) -> &'a [u8] {
    let prefix = join_prefix(dir);
    full.strip_prefix(prefix.as_slice())
        .or_else(|| full.strip_prefix(dir))
        .unwrap_or(full)
}

fn child_path(dir: &Path, name: &[u8]) -> PathBuf {
    dir.join(OsStr::from_bytes(name))
}

fn batch_size_hint(batch: &MutationBatch) -> usize {
    batch
        .ops
        .iter()
        .map(|op| match op {
            MutationOp::AddPath { name, .. } => 17 + name.len(),
            MutationOp::PutObject { .. } | MutationOp::UpdateObjectMeta { .. } => 101,
            MutationOp::RenamePath { new_name, .. } => 11 + new_name.len(),
            MutationOp::RemovePath { .. } | MutationOp::RemoveSubtree { .. } => 5,
            MutationOp::RemoveRoot { .. } => 5,
            MutationOp::UpsertRoot { root } => {
                16 + root.path.len() + root.exclusions.iter().map(|e| e.len() + 2).sum::<usize>()
            }
        })
        .sum()
}

/// Compares incoming metadata with stored metadata, ignoring the interned
/// filesystem ID that `PutObject`/`UpdateObjectMeta` fills in on apply.
fn meta_equivalent(stored: &ObjectMeta, incoming: &ObjectMeta) -> bool {
    let mut normalized = *incoming;
    normalized.fs_id = stored.fs_id;
    normalized.validity =
        ValidField::from_bits(normalized.validity.bits() | ValidField::FS_ID.bits());
    normalized == *stored
}

fn kind_flag(kind: FileKind) -> PathFlags {
    match kind {
        FileKind::File => PathFlags::KIND_FILE,
        FileKind::Dir => PathFlags::KIND_DIR,
        FileKind::Symlink => PathFlags::KIND_SYMLINK,
        FileKind::Other => PathFlags::KIND_OTHER,
    }
}

fn path_flags(name: &[u8], meta: &ObjectMeta, incomplete: bool) -> PathFlags {
    let mut flags = PathFlags::LIVE | kind_flag(meta.kind);
    if std::str::from_utf8(name).is_err() {
        flags = flags | PathFlags::NAME_INVALID_UTF8;
    }
    if incomplete {
        flags = flags | PathFlags::META_INCOMPLETE;
    }
    flags
}

fn stat_nofollow(path: &Path) -> io::Result<ObjectMeta> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    stat_path_nofollow(&c)
}

fn is_not_found(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Contribution of one indexed object to its parent directory's recursive
/// size: regular files and nested directory totals (when recursive folder
/// sizes are enabled). Symlinks and special files are never followed/counted.
fn folder_size_contribution(recursive: bool, meta: &ObjectMeta) -> i128 {
    if !recursive || !meta.has(ValidField::SIZE) {
        return 0;
    }
    match meta.kind {
        FileKind::File | FileKind::Dir => i128::from(meta.size),
        FileKind::Symlink | FileKind::Other => 0,
    }
}

fn apply_size_delta(size: u64, delta: i128) -> u64 {
    i128::from(size)
        .saturating_add(delta)
        .clamp(0, i128::from(u64::MAX)) as u64
}

/// Coordinates monitoring, reconciliation and commits for all configured
/// Computes the wait until the next local-time `HH:MM` occurrence.
///
/// Uses the system IANA time zone (including DST transitions); if the target
/// local time does not exist on the next day it resolves using the standard
/// compatible rule and still returns a future delay.
fn next_local_daily_delay(hour: u8, minute: u8) -> Duration {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok());
    now_unix
        .and_then(|unix| {
            next_local_daily_delay_at(unix, hour, minute, &jiff::tz::TimeZone::system())
        })
        .unwrap_or(Duration::from_secs(24 * 3600))
}

/// Testable local-time daily schedule calculation for one Unix timestamp.
fn next_local_daily_delay_at(
    now_unix: i64,
    hour: u8,
    minute: u8,
    tz: &jiff::tz::TimeZone,
) -> Option<Duration> {
    use jiff::Timestamp;
    let now_ts = Timestamp::from_second(now_unix).ok()?;
    let now = now_ts.to_zoned_datetime(tz.clone());
    let hour = i8::try_from(hour.min(23)).ok()?;
    let minute = i8::try_from(minute.min(59)).ok()?;
    let today = now
        .date()
        .at(hour, minute, 0, 0)
        .to_zoned_datetime(tz.clone())
        .ok()?;
    let target = if today.timestamp() > now_ts {
        today
    } else {
        now.date()
            .tomorrow()
            .ok()?
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(tz.clone())
            .ok()?
    };
    let delta = target.timestamp().as_second().saturating_sub(now_unix);
    Some(Duration::from_secs(
        u64::try_from(delta)
            .ok()
            .filter(|d| *d > 0)
            .unwrap_or(24 * 3600),
    ))
}

/// roots.
pub struct Coordinator {
    manager: RootManager,
    monitors: BTreeMap<RootId, RootMonitor>,
    reconcile_due: BTreeMap<RootId, Instant>,
    reconcile_interval: Duration,
    degraded_interval: Duration,
    cache: Option<CacheState>,
    next_snapshot_seq: u64,
    root_identity: BTreeMap<RootId, (u64, u64)>,
    progress: Arc<Mutex<Vec<RootProgress>>>,
    /// Shared cancellation token for the monitor worker driving this coordinator.
    /// `MonitorRuntime::stop` cancels it without waiting for the coordinator lock,
    /// so an in-flight directory scan aborts cooperatively instead of blocking
    /// settings Apply/rebuild/quit joins.
    scan_cancel: CancelToken,
}

impl Coordinator {
    /// Creates a coordinator around `manager` with no persistence attached.
    #[must_use]
    pub fn new(manager: RootManager) -> Self {
        Self {
            manager,
            monitors: BTreeMap::new(),
            reconcile_due: BTreeMap::new(),
            reconcile_interval: DEFAULT_RECONCILE_INTERVAL,
            degraded_interval: DEFAULT_DEGRADED_INTERVAL,
            cache: None,
            next_snapshot_seq: 1,
            root_identity: BTreeMap::new(),
            progress: Arc::new(Mutex::new(Vec::new())),
            scan_cancel: CancelToken::new(),
        }
    }

    /// Opens (or creates) the cache and loads the newest valid snapshot plus
    /// contiguous journal frames, returning a coordinator ready to reconcile
    /// the configured roots.
    pub fn open_recovered(
        cache_dir: &Path,
        config: AppConfig,
        home: Vec<u8>,
    ) -> Result<(Self, RecoveryReport), CoordinatorError> {
        let mut report = load_latest(cache_dir, FOLD_VERSION)?;
        let reset_journal = !report.had_snapshot
            || report.journal_corrupt
            || report.journal_gap
            || report.skipped_tail_bytes > 0;
        let writer = std::mem::take(&mut report.writer);
        let frame_seq = writer.frame_seq();
        let sync_interval = Duration::from_secs(config.journal_fsync_secs.max(1));
        let manager = RootManager::with_writer(config, home, writer)?;
        let mut coordinator = Self::new(manager);
        coordinator.cache = Some(CacheState::open(
            cache_dir,
            frame_seq,
            reset_journal,
            sync_interval,
        )?);
        Ok((coordinator, report))
    }

    /// Attaches a cache journal to an existing coordinator. `reset` truncates
    /// the journal with a fresh header at the writer's current frame boundary.
    pub fn enable_cache(&mut self, cache_dir: &Path, reset: bool) -> Result<(), CoordinatorError> {
        let frame_seq = self.manager.frame_seq();
        let sync_interval = Duration::from_secs(self.manager.config().journal_fsync_secs.max(1));
        self.cache = Some(CacheState::open(
            cache_dir,
            frame_seq,
            reset,
            sync_interval,
        )?);
        Ok(())
    }

    /// Cache directory when persistence is attached.
    #[must_use]
    pub fn cache_dir(&self) -> Option<&Path> {
        self.cache.as_ref().map(|cache| cache.dir.as_path())
    }

    /// Shared live scan-progress handle so status/UI reads never wait on the
    /// coordinator lock held during scans.
    #[must_use]
    pub fn progress_handle(&self) -> Arc<Mutex<Vec<RootProgress>>> {
        Arc::clone(&self.progress)
    }

    /// Installs the cancellation token used by this coordinator's scans.
    /// The monitor runtime clones it so `stop()` can abort active scans
    /// without taking the coordinator mutex.
    pub(crate) fn set_scan_cancel(&mut self, cancel: CancelToken) {
        self.scan_cancel = cancel;
    }

    /// Snapshot of currently active root scan progress.
    #[must_use]
    pub fn progress(&self) -> Vec<RootProgress> {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_progress(&self, root_id: RootId, root_path: &[u8], stage: ScanStage, stats: ScanStats) {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = progress.iter_mut().find(|entry| entry.root_id == root_id) {
            entry.stage = stage;
            entry.stats = stats;
        } else {
            progress.push(RootProgress {
                root_id,
                root_path: root_path.to_vec(),
                stage,
                stats,
            });
        }
    }

    fn set_progress_stage_if_active(&self, root_id: RootId, stage: ScanStage) {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = progress.iter_mut().find(|entry| entry.root_id == root_id) {
            entry.stage = stage;
        }
    }

    fn clear_progress(&self, root_id: RootId) {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|entry| entry.root_id != root_id);
    }

    /// Underlying root manager.
    #[must_use]
    pub fn manager(&self) -> &RootManager {
        &self.manager
    }

    /// Mutable underlying root manager (queries/status read paths).
    pub fn manager_mut(&mut self) -> &mut RootManager {
        &mut self.manager
    }

    /// Current index snapshot.
    #[must_use]
    pub fn snapshot(&self) -> std::sync::Arc<IndexSnapshot> {
        self.manager.snapshot()
    }

    /// Overrides periodic reconciliation intervals.
    pub fn set_reconcile_intervals(&mut self, periodic: Duration, degraded: Duration) {
        self.reconcile_interval = periodic;
        self.degraded_interval = degraded;
    }

    /// Applies a new runtime configuration in place: updates root/status and
    /// metadata policy, drops monitors so they are recreated with new watch
    /// options on the next reconciliation, and clears stale scheduling.
    pub fn apply_config(&mut self, config: AppConfig) -> Result<(), CoordinatorError> {
        self.manager.apply_config(config)?;
        self.monitors.clear();
        self.reconcile_due.clear();
        self.root_identity.clear();
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        Ok(())
    }

    /// Earliest scheduled reconciliation time for `root_id`.
    #[must_use]
    pub fn next_reconcile(&self, root_id: RootId) -> Option<Instant> {
        self.reconcile_due.get(&root_id).copied()
    }

    fn configured_root_ids(&self) -> Vec<RootId> {
        self.manager
            .config()
            .roots
            .iter()
            .map(|root| RootId(root.id))
            .collect()
    }

    fn ensure_monitor(
        &mut self,
        root_id: RootId,
        root_path: &Path,
    ) -> Result<(), CoordinatorError> {
        if self.monitors.contains_key(&root_id) {
            return Ok(());
        }
        let buffer_kb = self
            .manager
            .config()
            .roots
            .iter()
            .find(|root| RootId(root.id) == root_id)
            .map_or(64, |root| root.buffer_size_kb);
        let buffer_bytes = usize::try_from(buffer_kb)
            .unwrap_or(64)
            .saturating_mul(1024);
        let monitor = RootMonitor::new(root_path, buffer_bytes)?;
        self.monitors.insert(root_id, monitor);
        Ok(())
    }

    fn schedule(&mut self, root_id: RootId, due: Instant) {
        self.reconcile_due.insert(root_id, due);
    }

    fn root_monitoring_enabled(&self, root_id: RootId) -> bool {
        self.manager.metadata_policy().recent_changes
            && self
                .manager
                .root_config(root_id)
                .is_some_and(|root| root.monitor_changes)
    }

    /// Computes the next automatic reconciliation for a healthy root honoring
    /// its per-root rescan schedule.
    fn schedule_after_reconcile(&mut self, root_id: RootId, partial: bool) {
        let now = Instant::now();
        if partial {
            self.schedule(root_id, now + self.degraded_interval);
            return;
        }
        let Some(root) = self
            .manager
            .config()
            .roots
            .iter()
            .find(|root| RootId(root.id) == root_id)
            .cloned()
        else {
            return;
        };
        let due = match root.rescan_schedule {
            crate::config::RescanSchedule::Periodic => Some(now + self.reconcile_interval),
            crate::config::RescanSchedule::Hours => Some(
                now + Duration::from_secs(
                    u64::from(root.rescan_every_hours.max(1)).saturating_mul(3600),
                ),
            ),
            crate::config::RescanSchedule::Daily => {
                let mut parts = root.rescan_daily_at.split(':');
                let hour: u8 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(3);
                let minute: u8 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                Some(now + next_local_daily_delay(hour, minute))
            }
            crate::config::RescanSchedule::Never => None,
        };
        if let Some(due) = due {
            self.schedule(root_id, due);
        } else {
            self.reconcile_due.remove(&root_id);
        }
    }

    /// Performs full root reconciliation: scan, install watches, atomically
    /// replace the root subtree in the index, and drain events queued during
    /// the scan. Returns the outcome; status reflects partial/offline state.
    pub fn reconcile_root(
        &mut self,
        root_id: RootId,
    ) -> Result<ReconcileOutcome, CoordinatorError> {
        let cfg = self
            .manager
            .root_config(root_id)
            .cloned()
            .ok_or(CoordinatorError::UnknownRoot(root_id))?;
        let (record, _) = root_record_from_config(&cfg, self.manager.home())?;
        let root_path_buf = path_from_bytes(&record.path);

        // Unavailable root: mark offline, clear watches, retry later.
        let root_meta = stat_nofollow(&root_path_buf)
            .ok()
            .filter(|meta| meta.kind == FileKind::Dir);
        let root_available = root_meta.is_some();
        if let Some(meta) = root_meta {
            let identity = (meta.dev, meta.ino);
            if let Some(previous) = self.root_identity.get(&root_id)
                && *previous != identity
            {
                // Mount or directory identity changed: old watches follow
                // the previous inode subtree and must not be trusted.
                self.monitors.remove(&root_id);
            }
            self.root_identity.insert(root_id, identity);
        }
        if !root_available {
            if let Some(monitor) = self.monitors.get_mut(&root_id) {
                monitor.clear_watches();
                monitor.offline = true;
            }
            let stats = self
                .manager
                .status(root_id)
                .map(|s| ScanStats {
                    errors: s.errors,
                    skipped_mounts: s.skipped_mounts,
                    ..ScanStats::default()
                })
                .unwrap_or_default();
            if let Some(status) = self.manager.status_mut(root_id) {
                status.coverage = RootCoverage::Offline;
                status.cancelled = false;
                status.detail = Some("root path is unavailable".to_owned());
            }
            let due = Instant::now() + self.degraded_interval;
            self.schedule(root_id, due);
            return Ok(ReconcileOutcome {
                root_id,
                snapshot_version: None,
                entries_indexed: self.manager.indexed_entries_for_root(root_id),
                stats,
                cancelled: false,
                offline: true,
                partial: false,
            });
        }

        // Monitoring is an acceleration layer: if an inotify instance cannot
        // be created (for example the per-user instance limit is exhausted),
        // still index the root and report partial coverage with reconciliation
        // scheduled instead of failing the scan.
        let policy = self.manager.metadata_policy();
        let monitor_enabled = policy.recent_changes && cfg.monitor_changes;
        let mut watch_failure = false;
        let mut watch_failure_reason: Option<String> = None;
        if monitor_enabled {
            if let Err(err) = self.ensure_monitor(root_id, &root_path_buf) {
                watch_failure = true;
                watch_failure_reason = Some(format!("inotify unavailable: {err}"));
            } else if let Some(monitor) = self.monitors.get_mut(&root_id) {
                monitor.offline = false;
                if monitor.add_watch_path(&root_path_buf).is_err() {
                    watch_failure = true;
                    watch_failure_reason = Some("root watch installation failed".to_owned());
                }
            }
        } else {
            self.monitors.remove(&root_id);
        }

        let cancel = self.scan_cancel.clone();
        let root_path_for_progress = cfg.raw_path().unwrap_or_default();
        self.set_progress(
            root_id,
            &root_path_for_progress,
            ScanStage::Scanning,
            ScanStats::default(),
        );
        let progress_handle = Arc::clone(&self.progress);
        let progress_root_path = root_path_for_progress.clone();
        let mut on_progress = |progress_root_id: RootId, stats: &ScanStats| {
            let mut list = progress_handle.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = list
                .iter_mut()
                .find(|entry| entry.root_id == progress_root_id)
            {
                entry.stats = *stats;
            } else {
                list.push(RootProgress {
                    root_id: progress_root_id,
                    root_path: progress_root_path.clone(),
                    stage: ScanStage::Scanning,
                    stats: *stats,
                });
            }
        };
        let (record, scanned) = match scan_root_config_with_settings(
            self.manager.config(),
            &cfg,
            self.manager.home(),
            &policy,
            &cancel,
            &mut on_progress,
        ) {
            Ok(value) => value,
            Err(err) => {
                let gone = stat_nofollow(&root_path_buf).is_err();
                if let Some(status) = self.manager.status_mut(root_id) {
                    status.coverage = if gone {
                        RootCoverage::Offline
                    } else {
                        RootCoverage::ReconciliationRequired
                    };
                    status.detail = Some(format!("scan failed: {err}"));
                }
                if gone && let Some(monitor) = self.monitors.get_mut(&root_id) {
                    monitor.clear_watches();
                    monitor.offline = true;
                }
                self.clear_progress(root_id);
                self.schedule(root_id, Instant::now() + self.degraded_interval);
                return Ok(ReconcileOutcome {
                    root_id,
                    snapshot_version: None,
                    entries_indexed: self.manager.indexed_entries_for_root(root_id),
                    stats: ScanStats::default(),
                    cancelled: false,
                    offline: gone,
                    partial: !gone,
                });
            }
        };
        if scanned.cancelled {
            self.clear_progress(root_id);
            if let Some(status) = self.manager.status_mut(root_id) {
                status.cancelled = true;
                status.coverage = RootCoverage::Indexing;
                status.detail = Some("reconciliation scan cancelled".to_owned());
            }
            let due = Instant::now() + self.degraded_interval;
            self.schedule(root_id, due);
            return Ok(ReconcileOutcome {
                root_id,
                snapshot_version: None,
                entries_indexed: self.manager.indexed_entries_for_root(root_id),
                stats: scanned.stats,
                cancelled: true,
                offline: false,
                partial: false,
            });
        }

        // Install watches for every scanned directory before committing, so
        // changes after the scan are captured.
        if monitor_enabled {
            let scanned_dirs = scanned_directory_paths(&scanned);
            for dir in &scanned_dirs {
                let path = path_from_bytes(dir);
                if let Some(monitor) = self.monitors.get_mut(&root_id)
                    && monitor.add_watch_path(&path).is_err()
                {
                    watch_failure = true;
                    if watch_failure_reason.is_none() {
                        watch_failure_reason =
                            Some("directory watch installation failed".to_owned());
                    }
                    self.mark_watch_failure_internal(root_id, &path);
                }
            }
        }

        self.set_progress(
            root_id,
            &root_path_for_progress,
            ScanStage::Committing,
            scanned.stats,
        );
        let replace = self
            .manager
            .writer()
            .roots()
            .iter()
            .any(|r| r.root_id == root_id);
        let batch = if replace {
            self.manager
                .writer()
                .plan_root_replacement(record.clone(), &scanned)?
        } else {
            self.manager
                .writer()
                .plan_root_scan(record.clone(), &scanned)?
        };
        let version = self.commit_persisted(root_id, &batch)?;
        let entries_indexed = self.manager.indexed_entries_for_root(root_id);
        let partial = watch_failure || scanned.stats.errors > 0 || scanned.stats.skipped_mounts > 0;
        {
            let status = self
                .manager
                .status_mut(root_id)
                .expect("configured root has status");
            status.coverage = if !monitor_enabled {
                RootCoverage::UnsupportedLimitedMonitoring
            } else if partial {
                RootCoverage::PartiallyMonitored
            } else {
                RootCoverage::IndexedAndMonitored
            };
            status.entries_indexed = entries_indexed;
            status.errors = scanned.stats.errors;
            status.skipped_mounts = scanned.stats.skipped_mounts;
            status.cancelled = false;
            status.detail = if !monitor_enabled {
                Some(if cfg.monitor_changes {
                    "live monitoring disabled; periodic reconciliation only".to_owned()
                } else {
                    "root monitoring disabled in Options → Folders; periodic reconciliation only"
                        .to_owned()
                })
            } else {
                partial.then(|| {
                    if watch_failure {
                        format!(
                            "{}; reconciliation scheduled",
                            watch_failure_reason
                                .as_deref()
                                .unwrap_or("some directories could not be watched")
                        )
                    } else {
                        "some directories were not fully indexed; reconciliation scheduled"
                            .to_owned()
                    }
                })
            };
        }
        self.schedule_after_reconcile(root_id, partial);
        self.clear_progress(root_id);

        // Drain any events that arrived while the scan was in progress; they
        // are idempotent against the committed tree.
        let _ = self.poll_root(root_id, Duration::ZERO)?;
        Ok(ReconcileOutcome {
            root_id,
            snapshot_version: Some(version),
            entries_indexed,
            stats: scanned.stats,
            cancelled: false,
            offline: false,
            partial,
        })
    }

    /// Reconciles every configured root.
    pub fn reconcile_all(&mut self) -> Vec<(RootId, Result<ReconcileOutcome, CoordinatorError>)> {
        let ids = self.configured_root_ids();
        let mut out = Vec::with_capacity(ids.len());
        for root_id in ids {
            let result = self.reconcile_root(root_id);
            out.push((root_id, result));
        }
        out
    }

    /// Runs all reconciliations whose scheduled time is at or before `now`.
    pub fn run_due_reconciliations(
        &mut self,
        now: Instant,
    ) -> Vec<(RootId, Result<ReconcileOutcome, CoordinatorError>)> {
        let due: Vec<RootId> = self
            .reconcile_due
            .iter()
            .filter(|(_, when)| **when <= now)
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::new();
        for root_id in due {
            if self.reconcile_due.contains_key(&root_id) {
                let result = self.reconcile_root(root_id);
                out.push((root_id, result));
            }
        }
        out
    }

    /// Runs due reconciliations; convenience wrapper for the monitor/timer
    /// loop.
    pub fn tick(
        &mut self,
        now: Instant,
    ) -> Vec<(RootId, Result<ReconcileOutcome, CoordinatorError>)> {
        self.run_due_reconciliations(now)
    }

    /// Records that `path` could not be watched: coverage becomes partial and
    /// reconciliation is scheduled earlier.
    pub fn handle_watch_failure(&mut self, root_id: RootId, path: &Path) {
        if let Some(status) = self.manager.status_mut(root_id) {
            status.coverage = RootCoverage::PartiallyMonitored;
            status.detail = Some("watch installation failed; reconciliation scheduled".to_owned());
        }
        let path_bytes = path.as_os_str().as_bytes();
        if let Some(monitor) = self.monitors.get_mut(&root_id) {
            monitor.remove_watches_under(path);
            let _ = path_bytes;
        }
        let due = Instant::now() + self.degraded_interval;
        self.schedule(root_id, due);
    }

    fn mark_watch_failure_internal(&mut self, root_id: RootId, path: &Path) {
        self.handle_watch_failure(root_id, path);
    }

    /// Records a kernel queue overflow: all incremental ordering for this
    /// root is suspect, so the prior snapshot stays searchable with
    /// `ReconciliationRequired` and a reconciliation runs immediately.
    pub fn handle_overflow(&mut self, root_id: RootId) -> Result<(), CoordinatorError> {
        if !self.configured_root_ids().contains(&root_id) {
            return Err(CoordinatorError::UnknownRoot(root_id));
        }
        let rescan_now = self
            .manager
            .config()
            .roots
            .iter()
            .find(|root| RootId(root.id) == root_id)
            .is_none_or(|root| root.rescan_on_full_buffer);
        if let Some(status) = self.manager.status_mut(root_id) {
            status.coverage = RootCoverage::ReconciliationRequired;
            status.detail = Some(if rescan_now {
                "inotify queue overflow; reconciliation required".to_owned()
            } else {
                "inotify buffer full; deferred safety reconciliation scheduled".to_owned()
            });
        }
        let due = if rescan_now {
            Instant::now()
        } else {
            Instant::now() + self.degraded_interval
        };
        self.schedule(root_id, due);
        Ok(())
    }

    /// Records an unmount: watches are dropped and coverage becomes `Offline`
    /// until a later reconciliation verifies the root exists again.
    pub fn handle_unmount(&mut self, root_id: RootId) -> Result<(), CoordinatorError> {
        if !self.configured_root_ids().contains(&root_id) {
            return Err(CoordinatorError::UnknownRoot(root_id));
        }
        if let Some(monitor) = self.monitors.get_mut(&root_id) {
            monitor.clear_watches();
            monitor.offline = true;
        }
        if let Some(status) = self.manager.status_mut(root_id) {
            status.coverage = RootCoverage::Offline;
            status.detail = Some("root unmounted".to_owned());
        }
        self.schedule(root_id, Instant::now() + self.degraded_interval);
        Ok(())
    }

    /// Reads and applies ready events for one root, waiting up to `timeout`
    /// for the first event. Returns the number of raw events consumed.
    pub fn poll_root(
        &mut self,
        root_id: RootId,
        timeout: Duration,
    ) -> Result<usize, CoordinatorError> {
        let events = match self.monitors.get_mut(&root_id) {
            Some(monitor) => monitor.inotify.read_events(timeout)?,
            None => return Ok(0),
        };
        if events.is_empty() {
            return Ok(0);
        }
        let count = events.len();
        let mut pending_from: HashMap<u32, (i32, Vec<u8>)> = HashMap::new();
        let mut pending_to: HashMap<u32, (i32, Vec<u8>)> = HashMap::new();
        let mut overflow = false;
        let mut unmount = false;
        let mut terminal: Vec<(i32, bool, bool)> = Vec::new(); // wd, delete_self, move_self

        for event in &events {
            match &event.kind {
                EventKind::QueueOverflow => {
                    overflow = true;
                }
                EventKind::Unmount => {
                    unmount = true;
                }
                EventKind::DeleteSelf => terminal.push((event.wd, true, false)),
                EventKind::MoveSelf => terminal.push((event.wd, false, true)),
                EventKind::Ignored => terminal.push((event.wd, false, false)),
                EventKind::MovedFrom { cookie } => {
                    if let Some(monitor) = self.monitors.get(&root_id)
                        && let Some(dir) = monitor.wd_paths.get(&event.wd).cloned()
                        && let Some(name) = &event.name
                    {
                        pending_from.insert(
                            *cookie,
                            (event.wd, join_bytes(dir.as_os_str().as_bytes(), name)),
                        );
                    }
                }
                EventKind::MovedTo { cookie } => {
                    if let Some(monitor) = self.monitors.get(&root_id)
                        && let Some(dir) = monitor.wd_paths.get(&event.wd).cloned()
                        && let Some(name) = &event.name
                    {
                        pending_to.insert(
                            *cookie,
                            (event.wd, join_bytes(dir.as_os_str().as_bytes(), name)),
                        );
                    }
                }
                _ => {
                    self.apply_simple_event(root_id, event)?;
                }
            }
        }

        if overflow {
            self.handle_overflow(root_id)?;
            return Ok(count);
        }
        if unmount {
            self.handle_unmount(root_id)?;
            return Ok(count);
        }

        // Resolve move pairs within this batch; unmatched halves act as
        // delete/create rather than guessing.
        let cookies: BTreeSet<u32> = pending_from
            .keys()
            .chain(pending_to.keys())
            .copied()
            .collect();
        for cookie in cookies {
            match (pending_from.remove(&cookie), pending_to.remove(&cookie)) {
                (Some((from_wd, from_abs)), Some((to_wd, to_abs))) => {
                    let Some(from_dir) = self
                        .monitors
                        .get(&root_id)
                        .and_then(|m| m.wd_paths.get(&from_wd).cloned())
                    else {
                        continue;
                    };
                    let Some(to_dir) = self
                        .monitors
                        .get(&root_id)
                        .and_then(|m| m.wd_paths.get(&to_wd).cloned())
                    else {
                        continue;
                    };
                    self.apply_move(root_id, &from_dir, &from_abs, &to_dir, &to_abs)?;
                }
                (Some((from_wd, from_abs)), None) => {
                    if let Some(from_dir) = self
                        .monitors
                        .get(&root_id)
                        .and_then(|m| m.wd_paths.get(&from_wd).cloned())
                    {
                        self.apply_delete_path(root_id, &from_dir, &from_abs)?;
                    }
                }
                (None, Some((to_wd, to_abs))) => {
                    if let Some(to_dir) = self
                        .monitors
                        .get(&root_id)
                        .and_then(|m| m.wd_paths.get(&to_wd).cloned())
                    {
                        self.apply_create_or_update(root_id, &to_dir, &to_abs)?;
                    }
                }
                (None, None) => {}
            }
        }

        for (wd, delete_self, move_self) in terminal {
            let path = self
                .monitors
                .get(&root_id)
                .and_then(|m| m.wd_paths.get(&wd).cloned());
            if let Some(monitor) = self.monitors.get_mut(&root_id) {
                monitor.wd_paths.remove(&wd);
            }
            if let Some(path) = path {
                if delete_self {
                    let root_path = self
                        .manager
                        .writer()
                        .roots()
                        .iter()
                        .find(|r| r.root_id == root_id)
                        .map(|r| r.path.clone());
                    if let Some(root_bytes) = root_path
                        && path.as_os_str().as_bytes() == root_bytes.as_slice()
                    {
                        self.handle_unmount(root_id)?;
                    } else if let Some(parent) = path.parent() {
                        let bytes = parent.as_os_str().as_bytes().to_vec();
                        self.apply_delete_by_abs(root_id, &bytes, path.as_os_str().as_bytes())?;
                    }
                } else if move_self {
                    // The watch follows the directory; force a reconciliation
                    // to refresh path mappings before trusting its children.
                    let _ = self.handle_overflow(root_id);
                }
            }
        }
        self.refresh_root_count(root_id);
        Ok(count)
    }

    /// Polls all configured roots once.
    pub fn poll_all(&mut self, timeout: Duration) -> Result<usize, CoordinatorError> {
        let ids = self.configured_root_ids();
        let mut count = 0usize;
        for root_id in ids {
            count += self.poll_root(root_id, timeout)?;
        }
        Ok(count)
    }

    /// Writes a checkpoint at the current snapshot/frame boundary and resets
    /// the journal.
    pub fn checkpoint(&mut self) -> Result<(), CoordinatorError> {
        let Some(cache) = self.cache.as_mut() else {
            return Ok(());
        };
        let snapshot = self.manager.snapshot();
        let frame_seq = snapshot.frame_seq();
        cache.checkpoint(&snapshot, frame_seq)?;
        self.next_snapshot_seq = frame_seq + 1;
        Ok(())
    }

    fn commit_persisted(
        &mut self,
        root_id: RootId,
        batch: &MutationBatch,
    ) -> Result<SnapshotVersion, CoordinatorError> {
        let version = self.manager.commit_batch(batch)?;
        if self.cache.is_none() {
            return Ok(version);
        }
        // Large batches (for example an initial root scan) cannot fit in one
        // bounded journal frame. Persist them directly as a checkpoint snapshot
        // instead: the snapshot fully represents the committed state and the
        // two-slot protocol keeps the previous slot intact until the new one is
        // durable.
        let next_seq = self
            .manager
            .frame_seq()
            .checked_add(1)
            .ok_or(PersistError::LimitExceeded("frame sequence overflow"))?;
        let fits_journal = batch_size_hint(batch) <= MAX_FRAME_PAYLOAD / 2
            && encode_frame(next_seq, batch).is_ok();
        let persist_result: Result<(), PersistError> = if fits_journal {
            let cache = self.cache.as_mut().expect("cache checked above");
            match cache.append(batch) {
                Ok(seq) => {
                    self.manager.set_frame_seq(seq);
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            self.set_progress_stage_if_active(root_id, ScanStage::SavingSnapshot);
            self.manager.set_frame_seq(next_seq);
            let snapshot = self.manager.snapshot();
            let cache = self.cache.as_mut().expect("cache checked above");
            cache.checkpoint(&snapshot, next_seq)
        };
        if let Err(err) = persist_result {
            if let Some(status) = self.manager.status_mut(root_id) {
                status.coverage = RootCoverage::ReconciliationRequired;
                status.detail = Some(format!("journal/checkpoint failed: {err}"));
            }
            self.schedule(root_id, Instant::now());
            self.clear_progress(root_id);
            return Err(CoordinatorError::Persist(err));
        }
        Ok(version)
    }

    fn refresh_root_count(&mut self, root_id: RootId) {
        let count = self.manager.indexed_entries_for_root(root_id);
        if let Some(status) = self.manager.status_mut(root_id) {
            status.entries_indexed = count;
        }
    }

    fn recursive_folder_sizes_enabled(&self) -> bool {
        self.manager.metadata_policy().compute_folder_sizes
    }

    /// Adds `delta` to the recursive size stored on `start` and every indexed
    /// ancestor directory up to and including the root record.
    fn adjust_directory_ancestors(
        &mut self,
        root_id: RootId,
        start: PathId,
        delta: i128,
    ) -> Result<(), CoordinatorError> {
        if delta == 0 || start == PathId::NONE || !self.recursive_folder_sizes_enabled() {
            return Ok(());
        }
        let snapshot = self.manager.snapshot();
        let mut ops = Vec::new();
        let mut current = start;
        while current != PathId::NONE {
            let Some(entry) = snapshot.live_entry(current).copied() else {
                break;
            };
            let Some(meta) = snapshot.object(entry.object_id).copied() else {
                break;
            };
            if meta.kind != FileKind::Dir {
                break;
            }
            let mut updated = meta;
            updated.size = apply_size_delta(meta.size, delta);
            updated.validity =
                ValidField::from_bits(updated.validity.bits() | ValidField::SIZE.bits());
            if !meta_equivalent(&meta, &updated) {
                ops.push(MutationOp::UpdateObjectMeta {
                    object_id: entry.object_id,
                    meta: updated,
                });
            }
            if entry.flags.contains(PathFlags::ROOT_RECORD) || entry.parent_id == PathId::NONE {
                break;
            }
            current = entry.parent_id;
        }
        if ops.is_empty() {
            return Ok(());
        }
        self.commit_persisted(root_id, &MutationBatch { ops })?;
        Ok(())
    }

    /// New directories start at zero recursive size; their subtree scan (or
    /// moved-in scan) replaces the total before publishing new child entries.
    fn prepare_new_entry_meta(&self, meta: &mut ObjectMeta) {
        if self.recursive_folder_sizes_enabled() && meta.kind == FileKind::Dir {
            meta.size = 0;
            meta.validity = ValidField::from_bits(meta.validity.bits() | ValidField::SIZE.bits());
        }
    }

    fn refresh_entry_meta(
        &mut self,
        root_id: RootId,
        path_id: PathId,
        path: &Path,
    ) -> Result<(), CoordinatorError> {
        let Ok(mut meta) = stat_nofollow(path) else {
            return Ok(());
        };
        let policy = self.manager.metadata_policy();
        policy.apply_to_meta(&mut meta);
        let snapshot = self.manager.snapshot();
        let Some(entry) = snapshot.live_entry(path_id).copied() else {
            return Ok(());
        };
        let Some(existing) = snapshot.object(entry.object_id).copied() else {
            return Ok(());
        };
        let mut ancestor_delta = 0i128;
        if policy.compute_folder_sizes {
            match (existing.kind, meta.kind) {
                (FileKind::Dir, FileKind::Dir) => {
                    // Preserve the recursively aggregated total; re-stat only
                    // refreshes timestamps/mode/ownership.
                    meta.size = existing.size;
                    meta.validity =
                        ValidField::from_bits(meta.validity.bits() | ValidField::SIZE.bits());
                }
                (FileKind::File, FileKind::File) => {
                    ancestor_delta = folder_size_contribution(true, &meta)
                        - folder_size_contribution(true, &existing);
                }
                _ => {}
            }
        }
        if meta_equivalent(&existing, &meta) {
            return Ok(());
        }
        let batch = MutationBatch {
            ops: vec![MutationOp::UpdateObjectMeta {
                object_id: entry.object_id,
                meta,
            }],
        };
        self.commit_persisted(root_id, &batch)?;
        if ancestor_delta != 0 {
            self.adjust_directory_ancestors(root_id, entry.parent_id, ancestor_delta)?;
        }
        Ok(())
    }

    fn root_record(&self, root_id: RootId) -> Option<RootRecord> {
        self.manager
            .writer()
            .roots()
            .iter()
            .find(|record| record.root_id == root_id)
            .cloned()
    }

    fn resolve_abs(&self, root_id: RootId, abs_path: &[u8]) -> Option<PathId> {
        let root = self.root_record(root_id)?;
        if root.path == abs_path {
            return Some(root.root_path_id);
        }
        let root_bytes = root.path.as_slice();
        let relative = if root.path.ends_with(b"/") {
            abs_path.strip_prefix(root_bytes)?
        } else {
            abs_path.strip_prefix(root_bytes)?.strip_prefix(b"/")?
        };
        let snapshot = self.manager.snapshot();
        let mut current = root.root_path_id;
        for part in relative.split(|b| *b == b'/') {
            if part.is_empty() {
                continue;
            }
            current = self.manager.writer().child(current, part)?;
            snapshot.live_entry(current)?;
        }
        Some(current)
    }

    fn policy_allows(&self, root_id: RootId, abs_path: &[u8], name: &[u8]) -> bool {
        let Some(root) = self.root_record(root_id) else {
            return false;
        };
        if name.starts_with(b".")
            && (!root.include_hidden || self.manager.config().exclude.exclude_hidden)
        {
            return false;
        }
        let Some(cfg) = self.manager.root_config(root_id).cloned() else {
            return false;
        };
        match scan_options_for_root(self.manager.config(), &cfg, self.manager.home()) {
            Ok(options) => !options.exclusions.is_excluded(abs_path),
            Err(_) => true,
        }
    }

    fn apply_simple_event(
        &mut self,
        root_id: RootId,
        event: &DecodedEvent,
    ) -> Result<(), CoordinatorError> {
        let Some(dir) = self
            .monitors
            .get(&root_id)
            .and_then(|m| m.wd_paths.get(&event.wd).cloned())
        else {
            let _ = self.handle_overflow(root_id);
            return Ok(());
        };
        let Some(name) = &event.name else {
            return Ok(());
        };
        let full = child_path(&dir, name);
        match event.kind {
            EventKind::Create
            | EventKind::Modify
            | EventKind::CloseWrite
            | EventKind::Attrib
            | EventKind::Other { .. } => {
                self.apply_create_or_update(root_id, &dir, full.as_os_str().as_bytes())
            }
            EventKind::Delete => self.apply_delete_path(root_id, &dir, full.as_os_str().as_bytes()),
            _ => Ok(()),
        }
    }

    fn apply_create_or_update(
        &mut self,
        root_id: RootId,
        dir: &Path,
        full_bytes: &[u8],
    ) -> Result<(), CoordinatorError> {
        let dir_bytes = dir.as_os_str().as_bytes();
        let Some(parent_id) = self.resolve_abs(root_id, dir_bytes) else {
            // Parent not indexed (excluded/hidden/moved): reconcile the root
            // only if the parent itself is within the configured root.
            if let Some(root) = self.root_record(root_id)
                && (dir_bytes.starts_with(&join_prefix(&root.path))
                    || dir_bytes == root.path.as_slice())
            {
                let _ = self.handle_overflow(root_id);
            }
            return Ok(());
        };
        let name = strip_child(full_bytes, dir_bytes);
        if name.is_empty() || name.contains(&b'/') {
            let _ = self.handle_overflow(root_id);
            return Ok(());
        }
        if !self.policy_allows(root_id, full_bytes, name) {
            return Ok(());
        }
        let full = path_from_bytes(full_bytes);
        let mut meta = match stat_nofollow(&full) {
            Ok(meta) => meta,
            Err(err) if is_not_found(&err) => {
                return self.apply_delete_by_abs(root_id, dir_bytes, full_bytes);
            }
            Err(_) => {
                if let Some(status) = self.manager.status_mut(root_id) {
                    status.coverage = RootCoverage::ReconciliationRequired;
                    status.detail = Some("metadata read failed during event".to_owned());
                }
                self.schedule(root_id, Instant::now());
                return Ok(());
            }
        };
        self.manager.metadata_policy().apply_to_meta(&mut meta);
        let recursive = self.recursive_folder_sizes_enabled();
        let existing = self.existing_child(root_id, parent_id, name);
        let name_allowed = self
            .manager
            .root_config(root_id)
            .cloned()
            .and_then(|cfg| {
                scan_options_for_root(self.manager.config(), &cfg, self.manager.home()).ok()
            })
            .is_none_or(|options| options.name_allowed(name, meta.kind));
        if !name_allowed {
            if let Some((existing_id, existing_entry)) = existing {
                let old_obj = self
                    .manager
                    .writer()
                    .objects()
                    .get(existing_entry.object_id)
                    .copied()
                    .unwrap_or_default();
                let old_contribution = folder_size_contribution(recursive, &old_obj);
                let batch = MutationBatch {
                    ops: vec![MutationOp::RemoveSubtree {
                        path_id: existing_id,
                    }],
                };
                self.commit_persisted(root_id, &batch)?;
                if old_contribution != 0 {
                    self.adjust_directory_ancestors(root_id, parent_id, -old_contribution)?;
                }
                self.refresh_root_count(root_id);
            }
            return Ok(());
        }
        if let Some((existing_id, existing_entry)) = existing {
            let existing_obj = self
                .manager
                .writer()
                .objects()
                .get(existing_entry.object_id)
                .copied();
            let same_object = existing_obj.is_some_and(|obj| {
                obj.dev == meta.dev && obj.ino == meta.ino && obj.kind == meta.kind
            });
            if same_object {
                let old_obj = existing_obj.expect("same_object requires stored metadata");
                let object_id = existing_entry.object_id;
                let mut stored_meta = meta;
                let mut ancestor_delta = 0i128;
                if recursive {
                    match meta.kind {
                        FileKind::Dir => {
                            // Content changes arrive through child events; keep
                            // the recursively computed total rather than st_size.
                            stored_meta.size = if old_obj.has(ValidField::SIZE) {
                                old_obj.size
                            } else {
                                0
                            };
                            stored_meta.validity = ValidField::from_bits(
                                stored_meta.validity.bits() | ValidField::SIZE.bits(),
                            );
                        }
                        FileKind::File => {
                            ancestor_delta = folder_size_contribution(true, &stored_meta)
                                - folder_size_contribution(true, &old_obj);
                        }
                        FileKind::Symlink | FileKind::Other => {}
                    }
                }
                if !meta_equivalent(&old_obj, &stored_meta) {
                    let batch = MutationBatch {
                        ops: vec![MutationOp::UpdateObjectMeta {
                            object_id,
                            meta: stored_meta,
                        }],
                    };
                    self.commit_persisted(root_id, &batch)?;
                    if ancestor_delta != 0 {
                        self.adjust_directory_ancestors(root_id, parent_id, ancestor_delta)?;
                    }
                    if stored_meta.kind == FileKind::File
                        && ancestor_delta != 0
                        && (old_obj.nlink > 1 || stored_meta.nlink > 1)
                    {
                        // Another hard-link path shares this inode; schedule a
                        // reconciliation so its parent totals also converge.
                        self.schedule(root_id, Instant::now());
                    }
                }
                if stored_meta.kind == FileKind::Dir {
                    self.ensure_directory_watched(root_id, &full);
                    // Directory contents may have changed while unwatched.
                    // Watch is installed now; reconcile its subtree if the
                    // directory is new to the index (existing dir is fine).
                }
                return Ok(());
            }
            // Object changed: replace the old entry/subtree atomically with a
            // freshly allocated path ID.
            let old_obj = existing_obj.unwrap_or_default();
            let old_contribution = folder_size_contribution(recursive, &old_obj);
            let mut new_meta = meta;
            self.prepare_new_entry_meta(&mut new_meta);
            let (batch, new_path_id) = self.plan_add_path(parent_id, name, &new_meta, false)?;
            let mut ops = vec![MutationOp::RemoveSubtree {
                path_id: existing_id,
            }];
            ops.extend(batch.ops);
            let commit = MutationBatch { ops };
            self.commit_persisted(root_id, &commit)?;
            if old_contribution != 0 {
                self.adjust_directory_ancestors(root_id, parent_id, -old_contribution)?;
            }
            self.after_add_entry(root_id, &full, new_path_id, &new_meta)?;
            self.refresh_entry_meta(root_id, parent_id, dir)?;
            return Ok(());
        }
        let mut new_meta = meta;
        self.prepare_new_entry_meta(&mut new_meta);
        let (batch, new_path_id) = self.plan_add_path(parent_id, name, &new_meta, false)?;
        self.commit_persisted(root_id, &batch)?;
        self.after_add_entry(root_id, &full, new_path_id, &new_meta)?;
        self.refresh_entry_meta(root_id, parent_id, dir)?;
        Ok(())
    }

    fn after_add_entry(
        &mut self,
        root_id: RootId,
        full: &Path,
        new_path_id: PathId,
        meta: &ObjectMeta,
    ) -> Result<(), CoordinatorError> {
        if meta.kind == FileKind::Dir {
            self.ensure_directory_watched(root_id, full);
            self.scan_subtree_into(root_id, full, new_path_id)?;
        } else if self.recursive_folder_sizes_enabled() && meta.kind == FileKind::File {
            let contribution = folder_size_contribution(true, meta);
            if contribution != 0
                && let Some(entry) = self.manager.snapshot().live_entry(new_path_id).copied()
            {
                self.adjust_directory_ancestors(root_id, entry.parent_id, contribution)?;
            }
        }
        let _ = self.refresh_entry_meta(root_id, new_path_id, full);
        self.refresh_root_count(root_id);
        Ok(())
    }

    fn ensure_directory_watched(&mut self, root_id: RootId, dir: &Path) {
        if !self.root_monitoring_enabled(root_id) {
            return;
        }
        if let Some(monitor) = self.monitors.get_mut(&root_id)
            && monitor.add_watch_path(dir).is_err()
        {
            if let Some(status) = self.manager.status_mut(root_id) {
                status.coverage = RootCoverage::PartiallyMonitored;
                status.detail =
                    Some("watch installation failed; reconciliation scheduled".to_owned());
            }
            self.schedule(root_id, Instant::now() + self.degraded_interval);
        }
    }

    fn existing_child(
        &self,
        root_id: RootId,
        parent_id: PathId,
        name: &[u8],
    ) -> Option<(PathId, PathEntry)> {
        let _ = root_id;
        let child = self.manager.writer().child(parent_id, name)?;
        let entry = *self.manager.writer().snapshot().live_entry(child)?;
        Some((child, entry))
    }

    fn plan_add_path(
        &self,
        parent_id: PathId,
        name: &[u8],
        meta: &ObjectMeta,
        incomplete: bool,
    ) -> Result<(MutationBatch, PathId), CoordinatorError> {
        let snapshot = self.manager.writer().snapshot();
        let next_path = snapshot.next_path_id();
        let next_object = snapshot.next_object_id();
        let mut ops = Vec::new();
        let object_id = if let Some(existing) = self.manager.writer().lookup().object_for_dev_ino(
            self.manager.writer().fs_identities(),
            meta.dev,
            meta.ino,
        ) {
            if self
                .manager
                .writer()
                .objects()
                .get(existing)
                .is_some_and(|stored| !meta_equivalent(stored, meta))
            {
                ops.push(MutationOp::UpdateObjectMeta {
                    object_id: existing,
                    meta: *meta,
                });
            }
            existing
        } else {
            let id = ObjectId(next_object);
            ops.push(MutationOp::PutObject {
                object_id: id,
                meta: *meta,
            });
            id
        };
        let path_id = PathId(next_path);
        ops.push(MutationOp::AddPath {
            path_id,
            parent_id,
            object_id,
            name: name.to_vec(),
            flags: path_flags(name, meta, incomplete),
        });
        Ok((MutationBatch { ops }, path_id))
    }

    fn scan_subtree_into(
        &mut self,
        root_id: RootId,
        dir: &Path,
        dir_path_id: PathId,
    ) -> Result<(), CoordinatorError> {
        let Some(cfg) = self.manager.root_config(root_id).cloned() else {
            return Err(CoordinatorError::UnknownRoot(root_id));
        };
        let options = scan_options_for_root(self.manager.config(), &cfg, self.manager.home())?;
        let cancel = self.scan_cancel.clone();
        let mut scanned = match scan_root(dir, &options, &mut |_| {}, &cancel) {
            Ok(scanned) => scanned,
            Err(err) => {
                if let Some(status) = self.manager.status_mut(root_id) {
                    status.coverage = RootCoverage::ReconciliationRequired;
                    status.detail = Some(format!("subtree scan failed: {err}"));
                }
                self.schedule(root_id, Instant::now());
                return Ok(());
            }
        };
        if scanned.cancelled {
            return Ok(());
        }
        self.manager
            .metadata_policy()
            .apply_to_scanned(&mut scanned);
        // Install watches for all directories discovered in the subtree.
        let dir_bytes = dir.as_os_str().as_bytes();
        let mut dir_map: Vec<PathId> = Vec::with_capacity(scanned.entries.len());
        let mut watch_failure = false;
        let mut ops = Vec::new();
        let snapshot = self.manager.writer().snapshot();
        let Some(top_entry) = snapshot.live_entry(dir_path_id).copied() else {
            return Ok(());
        };
        let old_top_meta = snapshot
            .object(top_entry.object_id)
            .copied()
            .unwrap_or_default();
        let base_path_id = snapshot.next_path_id();
        let mut next_object = snapshot.next_object_id();
        let mut local_objects: HashMap<(u64, u64), ObjectId> = HashMap::new();
        for (idx, entry) in scanned.entries.iter().enumerate() {
            let parent_id = match entry.parent {
                None => dir_path_id,
                Some(parent_idx) => {
                    let Some(id) = dir_map.get(parent_idx).copied() else {
                        return Ok(());
                    };
                    id
                }
            };
            let key = (entry.meta.dev, entry.meta.ino);
            let object_id = if let Some(id) = local_objects.get(&key) {
                *id
            } else if let Some(existing) = self.manager.writer().lookup().object_for_dev_ino(
                self.manager.writer().fs_identities(),
                entry.meta.dev,
                entry.meta.ino,
            ) {
                local_objects.insert(key, existing);
                if self
                    .manager
                    .writer()
                    .objects()
                    .get(existing)
                    .is_some_and(|stored| !meta_equivalent(stored, &entry.meta))
                {
                    ops.push(MutationOp::UpdateObjectMeta {
                        object_id: existing,
                        meta: entry.meta,
                    });
                }
                existing
            } else {
                let id = ObjectId(next_object);
                next_object += 1;
                ops.push(MutationOp::PutObject {
                    object_id: id,
                    meta: entry.meta,
                });
                local_objects.insert(key, id);
                id
            };
            let path_id = PathId(base_path_id + u32::try_from(idx).expect("entry count fits u32"));
            ops.push(MutationOp::AddPath {
                path_id,
                parent_id,
                object_id,
                name: entry.name.clone(),
                flags: path_flags(&entry.name, &entry.meta, entry.incomplete),
            });
            dir_map.push(path_id);
            if entry.meta.kind == FileKind::Dir
                && !entry.incomplete
                && self.root_monitoring_enabled(root_id)
            {
                let dir_name_path = absolute_subtree_path(dir_bytes, &scanned.entries, idx);
                if let Some(monitor) = self.monitors.get_mut(&root_id)
                    && monitor
                        .add_watch_path(&path_from_bytes(&dir_name_path))
                        .is_err()
                {
                    watch_failure = true;
                }
            }
        }
        if !meta_equivalent(&old_top_meta, &scanned.root_meta) {
            ops.push(MutationOp::UpdateObjectMeta {
                object_id: top_entry.object_id,
                meta: scanned.root_meta,
            });
        }
        if watch_failure {
            if let Some(status) = self.manager.status_mut(root_id) {
                status.coverage = RootCoverage::PartiallyMonitored;
                status.detail = Some(
                    "watch installation failed for subtree; reconciliation scheduled".to_owned(),
                );
            }
            self.schedule(root_id, Instant::now() + self.degraded_interval);
        }
        if ops.is_empty() {
            return Ok(());
        }
        let batch = MutationBatch { ops };
        self.commit_persisted(root_id, &batch)?;
        if self.recursive_folder_sizes_enabled() && top_entry.parent_id != PathId::NONE {
            let delta = folder_size_contribution(true, &scanned.root_meta)
                - folder_size_contribution(true, &old_top_meta);
            if delta != 0 {
                self.adjust_directory_ancestors(root_id, top_entry.parent_id, delta)?;
            }
        }
        self.refresh_root_count(root_id);
        Ok(())
    }

    fn apply_delete_path(
        &mut self,
        root_id: RootId,
        dir: &Path,
        full_bytes: &[u8],
    ) -> Result<(), CoordinatorError> {
        self.apply_delete_by_abs(root_id, dir.as_os_str().as_bytes(), full_bytes)
    }

    fn apply_delete_by_abs(
        &mut self,
        root_id: RootId,
        dir_bytes: &[u8],
        full_bytes: &[u8],
    ) -> Result<(), CoordinatorError> {
        let Some(parent_id) = self.resolve_abs(root_id, dir_bytes) else {
            return Ok(());
        };
        let name = strip_child(full_bytes, dir_bytes);
        if name.is_empty() || name.contains(&b'/') {
            return Ok(());
        }
        let Some((child_id, child_entry)) = self.existing_child(root_id, parent_id, name) else {
            return Ok(());
        };
        let child_obj = self
            .manager
            .writer()
            .objects()
            .get(child_entry.object_id)
            .copied()
            .unwrap_or_default();
        let old_contribution =
            folder_size_contribution(self.recursive_folder_sizes_enabled(), &child_obj);
        let batch = MutationBatch {
            ops: vec![MutationOp::RemoveSubtree { path_id: child_id }],
        };
        self.commit_persisted(root_id, &batch)?;
        if old_contribution != 0 {
            self.adjust_directory_ancestors(root_id, parent_id, -old_contribution)?;
        }
        let full = path_from_bytes(full_bytes);
        if let Some(monitor) = self.monitors.get_mut(&root_id) {
            monitor.remove_watches_under(&full);
        }
        let parent_path = path_from_bytes(dir_bytes);
        self.refresh_entry_meta(root_id, parent_id, &parent_path)?;
        self.refresh_root_count(root_id);
        Ok(())
    }

    fn apply_move(
        &mut self,
        root_id: RootId,
        from_dir: &Path,
        from_abs: &[u8],
        to_dir: &Path,
        to_abs: &[u8],
    ) -> Result<(), CoordinatorError> {
        let from_dir_bytes = from_dir.as_os_str().as_bytes();
        let to_dir_bytes = to_dir.as_os_str().as_bytes();
        let Some(from_parent) = self.resolve_abs(root_id, from_dir_bytes) else {
            // Source outside indexed scope: destination may be a new entry.
            return self.apply_create_or_update(root_id, to_dir, to_abs);
        };
        let from_name = strip_child(from_abs, from_dir_bytes);
        let to_name = strip_child(to_abs, to_dir_bytes);
        let source = self.existing_child(root_id, from_parent, from_name);
        let to_parent = self.resolve_abs(root_id, to_dir_bytes);
        let (Some(to_parent), Some((source_id, source_entry))) = (to_parent, source) else {
            // Moved out of watched scope or not indexed at source.
            if source.is_some() {
                self.apply_delete_by_abs(root_id, from_dir_bytes, from_abs)?;
            } else if to_parent.is_some() {
                self.apply_create_or_update(root_id, to_dir, to_abs)?;
            }
            return Ok(());
        };
        if !self.policy_allows(root_id, to_abs, to_name) {
            if source.is_some() {
                self.apply_delete_by_abs(root_id, from_dir_bytes, from_abs)?;
            }
            return Ok(());
        }
        // If destination already has a different indexed entry, remove it.
        let recursive = self.recursive_folder_sizes_enabled();
        let source_obj = self
            .manager
            .writer()
            .objects()
            .get(source_entry.object_id)
            .copied()
            .unwrap_or_default();
        let source_contribution = folder_size_contribution(recursive, &source_obj);
        let mut ops = Vec::new();
        let mut dest_contribution = 0i128;
        if let Some((dest_id, dest_entry)) = self.existing_child(root_id, to_parent, to_name)
            && dest_id != source_id
        {
            let dest_obj = self
                .manager
                .writer()
                .objects()
                .get(dest_entry.object_id)
                .copied()
                .unwrap_or_default();
            dest_contribution = folder_size_contribution(recursive, &dest_obj);
            ops.push(MutationOp::RemoveSubtree { path_id: dest_id });
        }
        ops.push(MutationOp::RenamePath {
            path_id: source_id,
            new_parent_id: to_parent,
            new_name: to_name.to_vec(),
        });
        let batch = MutationBatch { ops };
        self.commit_persisted(root_id, &batch)?;
        if recursive {
            if dest_contribution != 0 {
                self.adjust_directory_ancestors(root_id, to_parent, -dest_contribution)?;
            }
            if source_contribution != 0 && from_parent != to_parent {
                self.adjust_directory_ancestors(root_id, from_parent, -source_contribution)?;
                self.adjust_directory_ancestors(root_id, to_parent, source_contribution)?;
            }
        }
        let from_path = path_from_bytes(from_abs);
        let to_path = path_from_bytes(to_abs);
        if let Some(monitor) = self.monitors.get_mut(&root_id) {
            monitor.remove_watches_under(&path_from_bytes(to_abs));
            monitor.rewrite_watches_under(&from_path, &to_path);
        }
        // If the destination is a directory that was not previously watched,
        // install its watch before enumerating any newly arriving children.
        let is_dir = self
            .manager
            .writer()
            .snapshot()
            .live_entry(source_id)
            .and_then(|e| self.manager.writer().objects().get(e.object_id))
            .is_some_and(|m| m.kind == FileKind::Dir);
        if is_dir {
            self.ensure_directory_watched(root_id, &to_path);
        }
        self.refresh_entry_meta(root_id, from_parent, from_dir)?;
        self.refresh_entry_meta(root_id, to_parent, to_dir)?;
        self.refresh_root_count(root_id);
        Ok(())
    }
}

fn scanned_directory_paths(scanned: &ScannedRoot) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (idx, entry) in scanned.entries.iter().enumerate() {
        if entry.meta.kind == FileKind::Dir && !entry.incomplete {
            out.push(absolute_subtree_path(&scanned.path, &scanned.entries, idx));
        }
    }
    out
}

fn absolute_subtree_path(
    root: &[u8],
    entries: &[leapsearch_types::ScannedEntry],
    index: usize,
) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut current = Some(index);
    while let Some(idx) = current {
        let entry = &entries[idx];
        parts.push(&entry.name);
        current = entry.parent;
    }
    let mut out = root.to_vec();
    for part in parts.iter().rev() {
        if !out.ends_with(b"/") {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RootConfig;
    use leapsearch_types::{ScannedEntry, ScannedRoot, ValidField};

    #[test]
    fn oversized_root_scan_commits_as_checkpoint_not_journal_frame() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let cache = temp.path().join("cache");
        std::fs::create_dir(&root).unwrap();
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let manager = RootManager::new(config, b"/home/test".to_vec()).unwrap();
        let mut coordinator = Coordinator::new(manager);
        coordinator.enable_cache(&cache, false).unwrap();

        // More than the 4 MiB journal frame payload limit.
        let entries = (0..20_000u64)
            .map(|i| ScannedEntry {
                name: format!("file-{i:06}-{}", "x".repeat(100)).into_bytes(),
                parent: None,
                meta: ObjectMeta {
                    ino: i + 100,
                    kind: FileKind::File,
                    size: i,
                    validity: ValidField::KIND | ValidField::SIZE,
                    ..ObjectMeta::default()
                },
                incomplete: false,
            })
            .collect();
        let scanned = ScannedRoot {
            path: root.as_os_str().as_encoded_bytes().to_vec(),
            root_meta: ObjectMeta {
                ino: 1,
                kind: FileKind::Dir,
                validity: ValidField::KIND,
                ..ObjectMeta::default()
            },
            entries,
            stats: ScanStats::default(),
            cancelled: false,
        };
        let record = RootRecord::new(RootId(0), root.as_os_str().as_encoded_bytes().to_vec());
        let batch = coordinator
            .manager
            .writer()
            .plan_root_scan(record, &scanned)
            .unwrap();
        assert!(batch_size_hint(&batch) > MAX_FRAME_PAYLOAD);
        coordinator.commit_persisted(RootId(0), &batch).unwrap();
        assert_eq!(coordinator.snapshot().live_path_count(), 20_001);
        assert!(
            temp.path().join("cache").join("snapshot.a").exists()
                || temp.path().join("cache").join("snapshot.b").exists()
        );
        let journal_len = std::fs::metadata(journal_path(&cache)).unwrap().len();
        assert_eq!(journal_len, 24, "journal should only hold a fresh header");
        let report = load_latest(&cache, FOLD_VERSION).unwrap();
        assert_eq!(report.replayed_frames, 0);
        assert_eq!(report.writer.snapshot().live_path_count(), 20_001);
    }

    #[test]
    fn reconcile_publishes_live_progress_and_clears_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for i in 0..3000 {
            std::fs::create_dir(root.join(format!("dir-{i:04}"))).unwrap();
        }
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let manager = RootManager::new(config, b"/home/test".to_vec()).unwrap();
        let mut coordinator = Coordinator::new(manager);
        let progress = coordinator.progress_handle();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let thread_barrier = Arc::clone(&barrier);
        let handle = std::thread::spawn(move || {
            thread_barrier.wait();
            let result = coordinator.reconcile_root(RootId(0));
            (coordinator, result)
        });
        barrier.wait();
        let mut saw_progress = false;
        for _ in 0..20_000 {
            {
                let list = progress.lock().unwrap();
                if list.iter().any(|entry| {
                    entry.root_id == RootId(0)
                        && entry.stage == ScanStage::Scanning
                        && entry.stats.entries_seen <= 3000
                }) {
                    saw_progress = true;
                    break;
                }
            }
            std::thread::yield_now();
        }
        let (coordinator, result) = handle.join().unwrap();
        let outcome = result.unwrap();
        assert_eq!(outcome.entries_indexed, 3001);
        assert!(saw_progress, "scan progress was never published");
        assert!(progress.lock().unwrap().is_empty());
        assert!(coordinator.progress().is_empty());
    }
    #[test]
    fn scan_cancel_token_aborts_mid_scan_without_committing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for i in 0..1200 {
            std::fs::create_dir(root.join(format!("dir-{i:04}"))).unwrap();
        }
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let manager = RootManager::new(config, b"/home/test".to_vec()).unwrap();
        let mut coordinator = Coordinator::new(manager);
        let cancel = CancelToken::new();
        coordinator.set_scan_cancel(cancel.clone());
        let progress = coordinator.progress_handle();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let thread_barrier = Arc::clone(&barrier);
        let handle = std::thread::spawn(move || {
            thread_barrier.wait();
            let result = coordinator.reconcile_root(RootId(0));
            (coordinator, result)
        });
        barrier.wait();
        let mut saw_active = false;
        for _ in 0..100_000 {
            {
                let list = progress.lock().unwrap();
                if list
                    .iter()
                    .any(|entry| entry.root_id == RootId(0) && entry.stats.entries_seen > 0)
                {
                    saw_active = true;
                    break;
                }
            }
            std::thread::yield_now();
        }
        assert!(saw_active, "scan never reported progress");
        cancel.cancel();
        let (coordinator, result) = handle.join().unwrap();
        let outcome = result.unwrap();
        assert!(
            outcome.cancelled,
            "cancelled scan must not commit: {outcome:?}"
        );
        assert_eq!(outcome.snapshot_version, None);
        assert_eq!(coordinator.snapshot().live_path_count(), 0);
        let status = coordinator.manager().status(RootId(0)).unwrap();
        assert!(status.cancelled);
    }

    #[test]
    fn daily_rescan_schedule_uses_local_time_and_dst() {
        use jiff::tz::TimeZone;
        let ny = TimeZone::get("America/New_York").unwrap();
        // 2026-01-15T12:00:00Z is 07:00 EST.
        let now: i64 = "2026-01-15T12:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        // 08:00 local is one hour away (would be 20 hours in UTC).
        assert_eq!(
            next_local_daily_delay_at(now, 8, 0, &ny),
            Some(Duration::from_secs(3600))
        );
        // 03:00 local already passed -> next day 03:00 is 20 hours away.
        assert_eq!(
            next_local_daily_delay_at(now, 3, 0, &ny),
            Some(Duration::from_secs(20 * 3600))
        );
        // DST spring-forward (2026-03-08): 03:00 local next day is 19 hours
        // from 07:00 EST on March 7 because clocks jump from 02:00 to 03:00.
        let dst_now: i64 = "2026-03-07T12:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        assert_eq!(
            next_local_daily_delay_at(dst_now, 3, 0, &ny),
            Some(Duration::from_secs(19 * 3600))
        );
        // Nonexistent local 02:30 on spring-forward day resolves to a future
        // instant rather than panicking or returning zero.
        let gap_now: i64 = "2026-03-08T06:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        let gap_delay = next_local_daily_delay_at(gap_now, 2, 30, &ny).unwrap();
        assert!(
            gap_delay > Duration::from_secs(1800) && gap_delay <= Duration::from_secs(24 * 3600)
        );
    }
}

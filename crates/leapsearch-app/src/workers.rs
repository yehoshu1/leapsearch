//! Background engine worker runtime.
//!
//! The UI thread never scans, monitors, persists or runs long queries. A
//! [`MonitorRuntime`] owns the coordinator on a dedicated worker thread:
//! initial reconciliation, inotify polling, periodic reconciliation and
//! checkpointing all happen there. Callers publish/read snapshots through
//! short mutex sections and stop the worker explicitly (or on drop).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use leapsearch_fs::bytes::escape_display;
use leapsearch_index::{IndexSnapshot, IndexWriter, MutationBatch, MutationOp};
use leapsearch_persist::reset_cache;
pub use leapsearch_query::SortKey;
pub use leapsearch_query::{OperatorPrecedence, RunMeta};

/// Parses `query` for validation in dialogs without touching an index.
pub fn validate_query_text(query: &str) -> Result<(), QueryError> {
    leapsearch_query::parse_query(query).map(|_| ())
}
pub use leapsearch_query::FastSortPolicy;
use leapsearch_query::{QueryEngine, QueryError, QueryOptions, ResultRow};
use leapsearch_types::{
    CancelToken, FileKind, ObjectId, ObjectMeta, PathFlags, PathId, RootId, RootRecord,
    SnapshotVersion, Timestamp, ValidField,
};

use crate::config::{AppConfig, save_config_file};
use crate::coordinator::{Coordinator, CoordinatorError};
use crate::status::{EngineStatus, RootProgress};

/// Poll interval used by the monitor worker between inotify reads.
pub const DEFAULT_MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Default periodic checkpoint interval for an idle engine.
pub const DEFAULT_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Error reported by background worker operations.
#[derive(Debug)]
pub enum WorkerError {
    /// Underlying coordinator failure.
    Coordinator(CoordinatorError),
    /// Worker thread panicked or could not be started.
    Thread(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Coordinator(err) => write!(f, "{err}"),
            Self::Thread(msg) => write!(f, "engine worker error: {msg}"),
        }
    }
}

impl std::error::Error for WorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Coordinator(err) => Some(err),
            Self::Thread(_) => None,
        }
    }
}

impl From<CoordinatorError> for WorkerError {
    fn from(err: CoordinatorError) -> Self {
        Self::Coordinator(err)
    }
}

enum MonitorCommand {
    RescanAll,
    CheckpointNow,
}

/// A running background monitor/reconciliation worker.
pub struct MonitorRuntime {
    coordinator: Arc<Mutex<Coordinator>>,
    published: Arc<Mutex<Arc<IndexSnapshot>>>,
    published_status: Arc<Mutex<EngineStatus>>,
    progress: Arc<Mutex<Vec<RootProgress>>>,
    command_tx: Sender<MonitorCommand>,
    stop: Arc<AtomicBool>,
    checkpoint_on_stop: Arc<AtomicBool>,
    scan_cancel: CancelToken,
    handle: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl MonitorRuntime {
    /// Starts the worker loop. When `initial_reconcile` is true the worker
    /// runs `reconcile_all` before entering the poll loop (still off the UI
    /// thread). `checkpoint_interval` controls periodic checkpoints; `None`
    /// disables periodic checkpoints.
    pub fn start(
        coordinator: Coordinator,
        initial_reconcile: bool,
        poll_interval: Duration,
        checkpoint_interval: Option<Duration>,
    ) -> Result<Self, WorkerError> {
        let progress = coordinator.progress_handle();
        let mut coordinator = coordinator;
        let scan_cancel = CancelToken::new();
        coordinator.set_scan_cancel(scan_cancel.clone());
        let coordinator = Arc::new(Mutex::new(coordinator));
        let initial_snapshot = {
            let guard = coordinator
                .lock()
                .map_err(|_| WorkerError::Thread("coordinator lock poisoned".to_owned()))?;
            guard.snapshot()
        };
        let initial_status = {
            let guard = coordinator
                .lock()
                .map_err(|_| WorkerError::Thread("coordinator lock poisoned".to_owned()))?;
            guard.manager().engine_status()
        };
        let published = Arc::new(Mutex::new(initial_snapshot));
        let published_status = Arc::new(Mutex::new(initial_status));
        let (command_tx, command_rx): (Sender<MonitorCommand>, Receiver<MonitorCommand>) =
            mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let checkpoint_on_stop = Arc::new(AtomicBool::new(true));
        let last_error = Arc::new(Mutex::new(None));
        let thread_coordinator = Arc::clone(&coordinator);
        let thread_published = Arc::clone(&published);
        let thread_published_status = Arc::clone(&published_status);
        let thread_stop = Arc::clone(&stop);
        let thread_checkpoint = Arc::clone(&checkpoint_on_stop);
        let thread_error = Arc::clone(&last_error);
        let handle = thread::Builder::new()
            .name("leapsearch-monitor".to_owned())
            .spawn(move || {
                if initial_reconcile {
                    let mut guard = match thread_coordinator.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    for (_, result) in guard.reconcile_all() {
                        if let Err(err) = result {
                            *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(err.to_string());
                        }
                    }
                }
                let mut last_checkpoint = Instant::now();
                while !thread_stop.load(Ordering::Acquire) {
                    let mut rescan_requested = false;
                    let mut checkpoint_requested = false;
                    while let Ok(command) = command_rx.try_recv() {
                        match command {
                            MonitorCommand::RescanAll => rescan_requested = true,
                            MonitorCommand::CheckpointNow => checkpoint_requested = true,
                        }
                    }
                    {
                        let mut guard = match thread_coordinator.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        if rescan_requested {
                            for (_, result) in guard.reconcile_all() {
                                if let Err(err) = result {
                                    *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                        Some(err.to_string());
                                }
                            }
                        }
                        if !thread_stop.load(Ordering::Acquire)
                            && let Err(err) = guard.poll_all(poll_interval)
                        {
                            *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(err.to_string());
                        }
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let _ = guard.tick(Instant::now());
                        if checkpoint_requested {
                            if let Err(err) = guard.checkpoint() {
                                *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(err.to_string());
                            }
                            last_checkpoint = Instant::now();
                        } else if let Some(interval) = checkpoint_interval
                            && last_checkpoint.elapsed() >= interval
                        {
                            if let Err(err) = guard.checkpoint() {
                                *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(err.to_string());
                            }
                            last_checkpoint = Instant::now();
                        }
                        let snapshot = guard.snapshot();
                        let status = guard.manager().engine_status();
                        *thread_published.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
                        *thread_published_status
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = status;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                // Final orderly checkpoint on shutdown/quit. Reconfigure reuses
                // the live coordinator and cache writer, so it skips this costly
                // snapshot write and returns immediately.
                if thread_checkpoint.load(Ordering::Acquire) {
                    let mut guard = match thread_coordinator.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if let Err(err) = guard.checkpoint() {
                        *thread_error.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(err.to_string());
                    }
                }
            })
            .map_err(|err| WorkerError::Thread(err.to_string()))?;
        Ok(Self {
            coordinator,
            published,
            published_status,
            progress,
            command_tx,
            stop,
            checkpoint_on_stop,
            scan_cancel,
            handle: Some(handle),
            last_error,
        })
    }

    /// Requests a full reconciliation of every configured root off the UI
    /// thread.
    pub fn request_rescan(&self) {
        let _ = self.command_tx.send(MonitorCommand::RescanAll);
    }

    /// Requests an off-UI-thread checkpoint of the current index snapshot/journal.
    pub fn request_checkpoint(&self) {
        let _ = self.command_tx.send(MonitorCommand::CheckpointNow);
    }

    /// Shared coordinator handle (short lock sections only).
    #[must_use]
    pub fn coordinator(&self) -> Arc<Mutex<Coordinator>> {
        Arc::clone(&self.coordinator)
    }

    /// Reads the most recently published immutable snapshot without waiting
    /// on the coordinator's filesystem/scan work.
    #[must_use]
    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        self.published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Reads the most recently published aggregate status.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        self.published_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Currently active root scan progress (cheap shared snapshot).
    #[must_use]
    pub fn progress(&self) -> Vec<RootProgress> {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Last background error message, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|guard| guard.clone())
    }

    /// Stops the monitor worker for an in-place runtime reconfiguration and
    /// returns the live coordinator without writing a final checkpoint or
    /// reloading the cache. Active scans are cancelled cooperatively.
    pub fn stop_for_reconfigure(mut self) -> Result<Coordinator, WorkerError> {
        self.stop.store(true, Ordering::Release);
        self.checkpoint_on_stop.store(false, Ordering::Release);
        self.scan_cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .map_err(|_| WorkerError::Thread("monitor worker panicked".to_owned()))?;
        }
        let shared = Arc::clone(&self.coordinator);
        drop(self);
        let shared = Arc::try_unwrap(shared)
            .map_err(|_| WorkerError::Thread("coordinator still shared".to_owned()))?;
        shared
            .into_inner()
            .map_err(|_| WorkerError::Thread("coordinator lock poisoned".to_owned()))
    }

    /// Requests shutdown and waits for the worker's final checkpoint.
    pub fn stop(&mut self) -> Result<(), WorkerError> {
        self.stop.store(true, Ordering::Release);
        // Abort any active directory scan cooperatively before joining; the
        // monitor thread may hold the coordinator mutex for a large tree.
        self.scan_cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .map_err(|_| WorkerError::Thread("monitor worker panicked".to_owned()))?;
        }
        if let Some(err) = self.last_error() {
            return Err(WorkerError::Thread(err));
        }
        Ok(())
    }
}

impl Drop for MonitorRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.scan_cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Search options exposed to the UI adapter (converted to query options).
#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// Case-sensitive matching (raw byte equality for names/paths).
    pub case_sensitive: bool,
    /// Sort field (ignored when fuzzy terms are present).
    pub sort: SortKey,
    /// Descending sort direction.
    pub descending: bool,
    /// Requested page size (clamped by the query engine).
    pub page_size: usize,
    /// Soft evaluation budget.
    pub budget: Option<Duration>,
    /// Test/deterministic anchor for `now` time filters.
    pub now_unix_nanos: Option<i128>,
    /// List every indexed entry (Everything-style empty search box) instead of
    /// evaluating a query expression.
    pub browse_all: bool,
    /// Whole-word matching for text terms.
    pub whole_word: bool,
    /// Diacritic-sensitive matching.
    pub match_diacritics: bool,
    /// AND/OR operator precedence.
    pub operator_precedence: leapsearch_query::OperatorPrecedence,
    /// Bundled run metadata keyed by raw full path bytes (config sidecar).
    pub run_metadata: Arc<std::collections::HashMap<Vec<u8>, RunMeta>>,
    /// Treat AND/OR/NOT as literal text.
    pub allow_literal_operators: bool,
    /// Allow parentheses for boolean grouping.
    pub allow_round_bracket_grouping: bool,
    /// Expand $VAR/${VAR} in query text.
    pub expand_environment_variables: bool,
    /// Wildcards match the whole filename.
    pub whole_filename_wildcards: bool,
    /// Bare terms containing `/` default to path scope.
    pub match_path_with_separator: bool,
    /// Use fast ASCII folding for ASCII query text.
    pub fast_ascii_search: bool,
    /// Treat backslashes in plain/wildcard terms as `/` separators.
    pub backslash_as_separator: bool,
    /// Enabled derived fast-sort orders.
    pub fast_sorts: FastSortPolicy,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            sort: SortKey::Path,
            descending: false,
            page_size: 100,
            budget: Some(leapsearch_query::DEFAULT_BUDGET),
            now_unix_nanos: None,
            browse_all: false,
            whole_word: false,
            match_diacritics: false,
            operator_precedence: leapsearch_query::OperatorPrecedence::AndThenOr,
            run_metadata: Arc::new(std::collections::HashMap::new()),
            allow_literal_operators: false,
            allow_round_bracket_grouping: true,
            expand_environment_variables: false,
            whole_filename_wildcards: true,
            match_path_with_separator: true,
            fast_ascii_search: true,
            backslash_as_separator: false,
            fast_sorts: FastSortPolicy::default(),
        }
    }
}

impl SearchOptions {
    fn to_query_options(&self) -> QueryOptions {
        QueryOptions {
            case_sensitive: self.case_sensitive,
            sort: self.sort,
            descending: self.descending,
            page_size: self.page_size,
            budget: self.budget,
            now_unix_nanos: self.now_unix_nanos,
            whole_word: self.whole_word,
            match_diacritics: self.match_diacritics,
            operator_precedence: self.operator_precedence,
            run_metadata: Arc::clone(&self.run_metadata),
            allow_literal_operators: self.allow_literal_operators,
            allow_round_bracket_grouping: self.allow_round_bracket_grouping,
            expand_environment_variables: self.expand_environment_variables,
            whole_filename_wildcards: self.whole_filename_wildcards,
            match_path_with_separator: self.match_path_with_separator,
            fast_ascii_search: self.fast_ascii_search,
            backslash_as_separator: self.backslash_as_separator,
            fast_sorts: self.fast_sorts,
        }
    }
}

/// Display-safe search row produced by the app adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRow {
    /// Raw path bytes (used for filesystem actions, never shell-interpolated).
    pub raw_path: Vec<u8>,
    /// Escaped display name.
    pub name: String,
    /// Escaped display path.
    pub path: String,
    /// File kind.
    pub kind: FileKind,
    /// Size when valid metadata supplied it.
    pub size: Option<u64>,
    /// Modification time when valid.
    pub mtime: Option<Timestamp>,
    /// Status-change timestamp when valid.
    pub ctime: Option<Timestamp>,
    /// Creation/birth timestamp when reported by the filesystem.
    pub btime: Option<Timestamp>,
    /// Last access timestamp when reported by the filesystem.
    pub atime: Option<Timestamp>,
    /// Raw permission/mode bits when reported.
    pub mode: Option<u32>,
}

/// Parse or query error with byte span for UI highlighting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchErrorInfo {
    /// Diagnostic message.
    pub message: String,
    /// Start byte offset in the query text.
    pub span_start: usize,
    /// End byte offset in the query text.
    pub span_end: usize,
}

/// One result page (or a parse/query error) ready for the UI.
#[derive(Debug, Clone)]
pub struct SearchPage {
    /// Rows in this page.
    pub rows: Vec<SearchRow>,
    /// Matched count (or verified prefix count when incomplete).
    pub total_matches: usize,
    /// Planner estimate for result count.
    pub total_estimate: usize,
    /// Whether evaluation finished within budget.
    pub complete: bool,
    /// Whether the soft budget stopped evaluation.
    pub budget_exhausted: bool,
    /// Why evaluation was incomplete.
    pub incomplete_reason: Option<String>,
    /// Parse/compile error, when the query was invalid.
    pub error: Option<SearchErrorInfo>,
    /// Query generation (snapshot version).
    pub generation: u64,
    /// Elapsed evaluation time.
    pub elapsed: Duration,
    /// Total size of all matched entries when known (browse-all mode).
    pub total_size: Option<u64>,
}

impl SearchPage {
    fn from_error(error: &QueryError, generation: u64, elapsed: Duration) -> Self {
        Self {
            rows: Vec::new(),
            total_matches: 0,
            total_estimate: 0,
            complete: false,
            budget_exhausted: false,
            incomplete_reason: None,
            error: Some(SearchErrorInfo {
                message: error.message.clone(),
                span_start: error.span.start,
                span_end: error.span.end,
            }),
            generation,
            elapsed,
            total_size: None,
        }
    }
}

/// Caches a derived query engine for the most recently seen snapshot.
pub struct QueryService {
    cached: Mutex<Option<(SnapshotVersion, Arc<QueryEngine>)>>,
}

impl Default for QueryService {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryService {
    /// Creates an empty query service.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cached: Mutex::new(None),
        }
    }

    /// Returns the derived query engine for `snapshot`, rebuilding it when the
    /// snapshot version changes. Expensive index construction runs on the
    /// calling (worker) thread, never the UI thread.
    #[must_use]
    pub fn engine_for(&self, snapshot: Arc<IndexSnapshot>) -> Arc<QueryEngine> {
        let version = snapshot.version();
        let mut guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_version, engine)) = guard.as_ref()
            && *cached_version == version
            && engine.snapshot().version() == version
        {
            return Arc::clone(engine);
        }
        let engine = Arc::new(QueryEngine::new(snapshot));
        *guard = Some((version, Arc::clone(&engine)));
        engine
    }

    /// Runs one page of `query` against `snapshot`, converting errors and
    /// rows into UI-safe values.
    #[must_use]
    pub fn search_page(
        &self,
        snapshot: Arc<IndexSnapshot>,
        query: &str,
        options: &SearchOptions,
    ) -> SearchPage {
        let started = Instant::now();
        if options.browse_all {
            return self.browse_page(snapshot, options, started);
        }
        let engine = self.engine_for(Arc::clone(&snapshot));
        let generation = engine.generation();
        let session = match engine.start_session(query, options.to_query_options()) {
            Ok(session) => session,
            Err(err) => return SearchPage::from_error(&err, generation, started.elapsed()),
        };
        let mut session = session;
        let cancel = CancelToken::new();
        match session.execute_page(0, &cancel) {
            Ok(page) => SearchPage {
                rows: page.rows.into_iter().map(convert_row).collect(),
                total_matches: page.total_matches,
                total_estimate: page.total_estimate,
                complete: page.complete,
                budget_exhausted: page.budget_exhausted,
                incomplete_reason: page.incomplete_reason,
                error: None,
                generation: page.generation,
                elapsed: started.elapsed(),
                total_size: None,
            },
            Err(err) => SearchPage::from_error(&err, generation, started.elapsed()),
        }
    }

    /// Returns every matched row (bounded only by the snapshot) for export.
    #[must_use]
    pub fn search_all_page(
        &self,
        snapshot: Arc<IndexSnapshot>,
        query: &str,
        options: &SearchOptions,
    ) -> SearchPage {
        let started = Instant::now();
        if options.browse_all {
            let mut all_options = options.clone();
            all_options.page_size = usize::MAX;
            return self.browse_page(snapshot, &all_options, started);
        }
        let engine = self.engine_for(Arc::clone(&snapshot));
        let generation = engine.generation();
        let mut query_options = options.to_query_options();
        query_options.budget = None;
        let cancel = CancelToken::new();
        match engine.search_all(query, query_options, &cancel) {
            Ok(result) => SearchPage {
                rows: result.rows.into_iter().map(convert_row).collect(),
                total_matches: result.total_matches,
                total_estimate: result.total_matches,
                complete: result.complete,
                budget_exhausted: result.budget_exhausted,
                incomplete_reason: None,
                error: None,
                generation,
                elapsed: started.elapsed(),
                total_size: None,
            },
            Err(err) => SearchPage::from_error(&err, generation, started.elapsed()),
        }
    }
}

struct BrowseCandidate {
    path_id: PathId,
    object_id: ObjectId,
    name: Vec<u8>,
    kind: FileKind,
    size: Option<u64>,
    mtime: Option<Timestamp>,
    ctime: Option<Timestamp>,
    btime: Option<Timestamp>,
    atime: Option<Timestamp>,
    mode: Option<u32>,
    run_count: Option<u64>,
    date_run: Option<i64>,
    uid: Option<u32>,
    gid: Option<u32>,
    sort_key: Option<Vec<u8>>,
    sort_path: Option<Vec<u8>>,
}

impl QueryService {
    fn browse_page(
        &self,
        snapshot: Arc<IndexSnapshot>,
        options: &SearchOptions,
        started: Instant,
    ) -> SearchPage {
        let generation = snapshot.version().0;
        let path_sort = matches!(options.sort, SortKey::Path);
        let mut full_paths: Vec<Option<Vec<u8>>> = Vec::new();
        let mut candidates: Vec<BrowseCandidate> = Vec::with_capacity(snapshot.live_path_count());
        for (path_id, entry) in snapshot.paths().iter_live() {
            if path_sort {
                let idx = path_id.0 as usize;
                if full_paths.len() <= idx {
                    full_paths.resize(idx + 1, None);
                }
            }
            if entry.flags.contains(PathFlags::ROOT_RECORD) {
                if path_sort
                    && let Some(root) = snapshot.root_for_path_id(path_id)
                    && let Some(slot) = full_paths.get_mut(path_id.0 as usize)
                {
                    *slot = Some(root.path.clone());
                }
                continue;
            }
            let Some(name) = snapshot.name_bytes(entry) else {
                continue;
            };
            let Some(meta) = snapshot.object(entry.object_id) else {
                continue;
            };
            let sort_key = match options.sort {
                SortKey::Name => Some(leapsearch_types::fold::fold_bytes(
                    name,
                    options.case_sensitive,
                )),
                SortKey::Extension => Some(
                    leapsearch_query::extension_of_pub(name)
                        .unwrap_or_default()
                        .to_ascii_lowercase(),
                ),
                SortKey::Type => Some(leapsearch_query::type_category_pub(meta.kind, name)),
                SortKey::Path
                | SortKey::Size
                | SortKey::Modified
                | SortKey::Created
                | SortKey::Accessed
                | SortKey::Attributes
                | SortKey::RunCount
                | SortKey::DateRun => None,
            };
            let sort_path = if path_sort {
                let Some(parent_path) = full_paths
                    .get(entry.parent_id.0 as usize)
                    .and_then(|p| p.as_ref())
                    .cloned()
                else {
                    continue;
                };
                let mut path = parent_path;
                if !path.ends_with(b"/") {
                    path.push(b'/');
                }
                path.extend_from_slice(name);
                if let Some(slot) = full_paths.get_mut(idx(path_id)) {
                    *slot = Some(path.clone());
                }
                Some(leapsearch_types::fold::fold_bytes(
                    &path,
                    options.case_sensitive,
                ))
            } else {
                None
            };
            candidates.push(BrowseCandidate {
                path_id,
                object_id: entry.object_id,
                name: name.to_vec(),
                kind: meta.kind,
                size: meta.has(ValidField::SIZE).then_some(meta.size),
                mtime: meta.has(ValidField::MTIME).then_some(meta.mtime),
                ctime: meta.has(ValidField::CTIME).then_some(meta.ctime),
                btime: meta.has(ValidField::BTIME).then_some(meta.btime),
                atime: meta.has(ValidField::ATIME).then_some(meta.atime),
                mode: meta.has(ValidField::MODE).then_some(meta.mode),
                run_count: if matches!(options.sort, SortKey::RunCount | SortKey::DateRun) {
                    let mut full_path = Vec::new();
                    if snapshot.reconstruct_path(path_id, &mut full_path).is_ok() {
                        options.run_metadata.get(&full_path).map(|meta| meta.count)
                    } else {
                        None
                    }
                } else {
                    None
                },
                date_run: if matches!(options.sort, SortKey::RunCount | SortKey::DateRun) {
                    let mut full_path = Vec::new();
                    if snapshot.reconstruct_path(path_id, &mut full_path).is_ok() {
                        options
                            .run_metadata
                            .get(&full_path)
                            .map(|meta| meta.last_run_unix)
                    } else {
                        None
                    }
                } else {
                    None
                },
                uid: meta.has(ValidField::UID).then_some(meta.uid),
                gid: meta.has(ValidField::GID).then_some(meta.gid),
                sort_key,
                sort_path,
            });
        }
        let total_size: u64 = candidates
            .iter()
            .filter(|c| c.kind != FileKind::Dir)
            .filter_map(|c| c.size)
            .sum();
        candidates.sort_by(|a, b| {
            let primary = match options.sort {
                SortKey::Name => a.sort_key.cmp(&b.sort_key),
                SortKey::Path => a.sort_path.cmp(&b.sort_path),
                SortKey::Size => match (a.size, b.size) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::Modified => match (a.mtime, b.mtime) {
                    (Some(x), Some(y)) => (x.sec, x.nsec).cmp(&(y.sec, y.nsec)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::Created => match (a.btime, b.btime) {
                    (Some(x), Some(y)) => (x.sec, x.nsec).cmp(&(y.sec, y.nsec)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::Extension | SortKey::Type => a.sort_key.cmp(&b.sort_key),
                SortKey::Accessed => match (a.atime, b.atime) {
                    (Some(x), Some(y)) => (x.sec, x.nsec).cmp(&(y.sec, y.nsec)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::Attributes => match (a.mode, b.mode) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::RunCount => match (a.run_count, b.run_count) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
                SortKey::DateRun => match (a.date_run, b.date_run) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                },
            };
            let tie = a
                .name
                .cmp(&b.name)
                .then_with(|| a.path_id.0.cmp(&b.path_id.0));
            if options.descending {
                primary.reverse().then_with(|| tie)
            } else {
                primary.then_with(|| tie)
            }
        });
        let page_size = if options.page_size == usize::MAX {
            usize::MAX
        } else {
            options.page_size.clamp(1, 500)
        };
        let total_matches = candidates.len();
        let mut rows = Vec::with_capacity(page_size.min(total_matches));
        for c in candidates.iter().take(page_size) {
            let mut path = Vec::new();
            if snapshot.reconstruct_path(c.path_id, &mut path).is_err() {
                continue;
            }
            rows.push(ResultRow {
                path_id: c.path_id,
                object_id: c.object_id,
                name: c.name.clone(),
                path,
                kind: c.kind,
                size: c.size,
                mtime: c.mtime,
                ctime: c.ctime,
                btime: c.btime,
                atime: c.atime,
                mode: c.mode,
                uid: c.uid,
                gid: c.gid,
            });
        }
        SearchPage {
            rows: rows.into_iter().map(convert_row).collect(),
            total_matches,
            total_estimate: total_matches,
            complete: true,
            budget_exhausted: false,
            incomplete_reason: None,
            error: None,
            generation,
            elapsed: started.elapsed(),
            total_size: Some(total_size),
        }
    }
}

fn idx(path_id: PathId) -> usize {
    path_id.0 as usize
}

fn convert_row(row: leapsearch_query::ResultRow) -> SearchRow {
    SearchRow {
        name: escape_display(&row.name),
        path: escape_display(&row.path),
        raw_path: row.path,
        kind: row.kind,
        size: row.size,
        mtime: row.mtime,
        ctime: row.ctime,
        btime: row.btime,
        atime: row.atime,
        mode: row.mode,
    }
}

/// Whether two configs differ in fields owned by the engine/monitor runtime.
/// UI, theme, query-syntax, history, bookmark and sidecar settings are applied
/// by the UI without touching the filesystem monitor or cache snapshot.
fn runtime_config_changed(a: &AppConfig, b: &AppConfig) -> bool {
    // Database location is consumed once when the runtime opens its cache; a
    // change is persisted for the next start without restarting this monitor.
    let mut a_indexes = a.indexes.clone();
    let mut b_indexes = b.indexes.clone();
    a_indexes.database_location = String::new();
    b_indexes.database_location = String::new();
    a.roots != b.roots
        || a.exclude != b.exclude
        || a_indexes != b_indexes
        || a.reconcile_interval_secs != b.reconcile_interval_secs
        || a.checkpoint_period_secs != b.checkpoint_period_secs
        || a.journal_fsync_secs != b.journal_fsync_secs
        || a.checkpoint_journal_bytes != b.checkpoint_journal_bytes
}

/// Owns the background monitor worker and query cache together.
pub struct EngineRuntime {
    monitor: Mutex<Option<MonitorRuntime>>,
    last_snapshot: Mutex<Option<Arc<IndexSnapshot>>>,
    last_status: Mutex<Option<EngineStatus>>,
    query: QueryService,
    cache_dir: Option<PathBuf>,
    home: Vec<u8>,
    poll_interval: Duration,
    config: Mutex<AppConfig>,
    progress: Mutex<Arc<Mutex<Vec<RootProgress>>>>,
}

impl EngineRuntime {
    /// Starts the background engine worker and initial reconciliation.
    pub fn start(
        coordinator: Coordinator,
        initial_reconcile: bool,
        poll_interval: Duration,
        checkpoint_interval: Option<Duration>,
    ) -> Result<Self, WorkerError> {
        let cache_dir = coordinator.cache_dir().map(Path::to_path_buf);
        let home = coordinator.manager().home().to_vec();
        let config = coordinator.manager().config().clone();
        let progress = coordinator.progress_handle();
        let monitor = MonitorRuntime::start(
            coordinator,
            initial_reconcile,
            poll_interval,
            checkpoint_interval,
        )?;
        Ok(Self {
            monitor: Mutex::new(Some(monitor)),
            last_snapshot: Mutex::new(None),
            last_status: Mutex::new(None),
            query: QueryService::new(),
            cache_dir,
            home,
            poll_interval,
            config: Mutex::new(config),
            progress: Mutex::new(progress),
        })
    }

    /// Applies a validated configuration. UI/display/sidecar-only changes
    /// update the stored config immediately; runtime-relevant changes update
    /// the live coordinator in place (cancelling an active scan cooperatively)
    /// and start a new monitor, without checkpointing/reloading the cache.
    pub fn reconfigure(&self, new_config: AppConfig) -> Result<(), WorkerError> {
        let old_config = self.current_config();
        if !runtime_config_changed(&old_config, &new_config) {
            *self.config.lock().unwrap_or_else(|p| p.into_inner()) = new_config;
            return Ok(());
        }
        let old_monitor = self
            .monitor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let mut coordinator = match old_monitor {
            Some(monitor) => {
                let snapshot = monitor.snapshot();
                let status = monitor.status();
                *self.last_snapshot.lock().unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
                *self.last_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status);
                monitor.stop_for_reconfigure()?
            }
            None => {
                let cache_dir = self.cache_dir.clone().ok_or_else(|| {
                    WorkerError::Thread("persistent cache not attached".to_owned())
                })?;
                let (coordinator, _report) =
                    Coordinator::open_recovered(&cache_dir, old_config, self.home.clone())?;
                coordinator
            }
        };
        coordinator.apply_config(new_config.clone())?;
        coordinator.set_reconcile_intervals(
            Duration::from_secs(new_config.reconcile_interval_secs.max(1)),
            Duration::from_secs(30),
        );
        let checkpoint_interval = Some(Duration::from_secs(
            new_config.checkpoint_period_secs.max(1),
        ));
        let monitor =
            MonitorRuntime::start(coordinator, true, self.poll_interval, checkpoint_interval)?;
        *self.monitor.lock().unwrap_or_else(|p| p.into_inner()) = Some(monitor);
        *self.config.lock().unwrap_or_else(|p| p.into_inner()) = new_config;
        Ok(())
    }

    /// Drops the cache and performs a fresh full scan with the current
    /// configuration.
    pub fn rebuild(&self) -> Result<(), WorkerError> {
        let cache_dir = self
            .cache_dir
            .clone()
            .ok_or_else(|| WorkerError::Thread("persistent cache not attached".to_owned()))?;
        let config = self.current_config();
        self.stop_current_monitor_for_reconfigure();
        reset_cache(&cache_dir).map_err(|err| WorkerError::Thread(err.to_string()))?;
        let (mut coordinator, _report) =
            Coordinator::open_recovered(&cache_dir, config.clone(), self.home.clone())?;
        coordinator.set_reconcile_intervals(
            Duration::from_secs(config.reconcile_interval_secs.max(1)),
            Duration::from_secs(30),
        );
        let checkpoint_interval = Some(Duration::from_secs(config.checkpoint_period_secs.max(1)));
        let monitor =
            MonitorRuntime::start(coordinator, true, self.poll_interval, checkpoint_interval)?;
        *self.monitor.lock().unwrap_or_else(|p| p.into_inner()) = Some(monitor);
        Ok(())
    }

    /// Currently active root scan progress.
    #[must_use]
    pub fn progress(&self) -> Vec<RootProgress> {
        let handle = self
            .progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        handle.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn stop_current_monitor_for_reconfigure(&self) {
        let monitor = self
            .monitor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(monitor) = monitor {
            let snapshot = monitor.snapshot();
            let status = monitor.status();
            *self.last_snapshot.lock().unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
            *self.last_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status);
            let _ = monitor.stop_for_reconfigure();
        }
    }

    /// Requests a background rescan of all roots.
    pub fn request_rescan(&self) {
        let guard = self.monitor.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(monitor) = guard.as_ref() {
            monitor.request_rescan();
        }
    }

    /// Requests an off-UI-thread checkpoint without rescanning roots.
    pub fn request_checkpoint(&self) {
        let guard = self.monitor.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(monitor) = guard.as_ref() {
            monitor.request_checkpoint();
        }
    }

    /// Configuration currently applied to this runtime.
    #[must_use]
    pub fn current_config(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Most recent snapshot (published by the background worker).
    #[must_use]
    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        let guard = self.monitor.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(monitor) = guard.as_ref() {
            let snapshot = monitor.snapshot();
            *self.last_snapshot.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(Arc::clone(&snapshot));
            return snapshot;
        }
        drop(guard);
        if let Some(snapshot) = self
            .last_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return snapshot;
        }
        Arc::new(IndexSnapshot::new(
            SnapshotVersion(0),
            leapsearch_index::PathTable::new(),
            leapsearch_index::ObjectTable::new(),
            leapsearch_index::NameArena::new(),
        ))
    }

    /// Most recent aggregate engine status.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        let guard = self.monitor.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(monitor) = guard.as_ref() {
            let status = monitor.status();
            *self.last_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.clone());
            return status;
        }
        drop(guard);
        self.last_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_default()
    }

    /// Executes one page against a pinned snapshot (off the UI thread).
    #[must_use]
    pub fn search_page_on(
        &self,
        snapshot: Arc<IndexSnapshot>,
        query: &str,
        options: &SearchOptions,
    ) -> SearchPage {
        self.query.search_page(snapshot, query, options)
    }

    /// Runs a full-result search against an explicit snapshot for export.
    #[must_use]
    pub fn query_all_rows(
        &self,
        snapshot: Arc<IndexSnapshot>,
        query: &str,
        options: &SearchOptions,
    ) -> SearchPage {
        self.query.search_all_page(snapshot, query, options)
    }

    /// Convenience search against the latest published snapshot.
    #[must_use]
    pub fn search_page(&self, query: &str, options: &SearchOptions) -> SearchPage {
        let snapshot = self.snapshot();
        self.search_page_on(snapshot, query, options)
    }

    /// Last background error reported by the worker thread, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        let guard = self.monitor.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().and_then(MonitorRuntime::last_error)
    }

    /// Stops the worker and performs a final checkpoint.
    pub fn stop(&self) -> Result<(), WorkerError> {
        let monitor = self
            .monitor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut monitor) = monitor {
            let snapshot = monitor.snapshot();
            let status = monitor.status();
            *self.last_snapshot.lock().unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
            *self.last_status.lock().unwrap_or_else(|p| p.into_inner()) = Some(status);
            monitor.stop()?;
        }
        Ok(())
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// UI-facing search backend: either a live background runtime or a fixed
/// snapshot (used for headless demos/tests where no filesystem access is
/// desired).
#[derive(Clone)]
pub enum SearchBackend {
    /// Live engine runtime.
    Runtime(Arc<EngineRuntime>),
    /// Fixed in-memory snapshot.
    Fixed {
        /// Pinned snapshot.
        snapshot: Arc<IndexSnapshot>,
        /// Shared query cache.
        query: Arc<QueryService>,
    },
}

impl SearchBackend {
    /// Creates a backend over a live runtime.
    #[must_use]
    pub fn runtime(runtime: Arc<EngineRuntime>) -> Self {
        Self::Runtime(runtime)
    }

    /// Creates a backend over a fixed snapshot.
    #[must_use]
    pub fn fixed(snapshot: Arc<IndexSnapshot>) -> Self {
        Self::Fixed {
            snapshot,
            query: Arc::new(QueryService::new()),
        }
    }

    /// Executes a search page against the pinned/latest snapshot.
    #[must_use]
    pub fn search_page(&self, query: &str, options: &SearchOptions) -> SearchPage {
        match self {
            Self::Runtime(runtime) => runtime.search_page(query, options),
            Self::Fixed {
                snapshot,
                query: service,
            } => service.search_page(Arc::clone(snapshot), query, options),
        }
    }

    /// Pins a snapshot for an off-thread search request.
    #[must_use]
    pub fn pin_snapshot(&self) -> Arc<IndexSnapshot> {
        match self {
            Self::Runtime(runtime) => runtime.snapshot(),
            Self::Fixed { snapshot, .. } => Arc::clone(snapshot),
        }
    }

    /// Runs a search returning every matched row for export.
    #[must_use]
    pub fn search_all_rows(&self, query: &str, options: &SearchOptions) -> SearchPage {
        match self {
            Self::Runtime(runtime) => {
                let snapshot = runtime.snapshot();
                runtime.query_all_rows(snapshot, query, options)
            }
            Self::Fixed {
                snapshot,
                query: service,
            } => service.search_all_page(Arc::clone(snapshot), query, options),
        }
    }

    /// Runs a search against an already pinned snapshot.
    #[must_use]
    pub fn search_page_on(
        &self,
        snapshot: Arc<IndexSnapshot>,
        query: &str,
        options: &SearchOptions,
    ) -> SearchPage {
        match self {
            Self::Runtime(runtime) => runtime.search_page_on(snapshot, query, options),
            Self::Fixed { query: service, .. } => service.search_page(snapshot, query, options),
        }
    }

    /// Current published snapshot version (changes after indexing commits).
    #[must_use]
    pub fn snapshot_version(&self) -> u64 {
        match self {
            Self::Runtime(runtime) => runtime.status().snapshot_version.0,
            Self::Fixed { snapshot, .. } => snapshot.version().0,
        }
    }

    /// Currently active root scan progress (empty for fixed demo backends).
    #[must_use]
    pub fn progress(&self) -> Vec<RootProgress> {
        match self {
            Self::Runtime(runtime) => runtime.progress(),
            Self::Fixed { .. } => Vec::new(),
        }
    }

    /// Number of indexed live paths reported by the published status (cheap;
    /// does not walk the path table on the UI thread).
    #[must_use]
    pub fn indexed_count(&self) -> usize {
        match self {
            Self::Runtime(runtime) => {
                let status = runtime.status();
                let total: u64 = status.roots.iter().map(|root| root.entries_indexed).sum();
                usize::try_from(total).unwrap_or(usize::MAX)
            }
            Self::Fixed { snapshot, .. } => snapshot.live_path_count(),
        }
    }

    /// UI-friendly status summary.
    #[must_use]
    pub fn status_text(&self) -> String {
        match self {
            Self::Runtime(runtime) => {
                let status = runtime.status();
                let degraded = status
                    .roots
                    .iter()
                    .filter(|root| !root.is_complete())
                    .count();
                if status.roots.is_empty() {
                    "no roots configured".to_owned()
                } else if degraded == 0 {
                    format!(
                        "{} root{} monitored",
                        status.roots.len(),
                        if status.roots.len() == 1 { "" } else { "s" }
                    )
                } else {
                    format!("{degraded}/{} root(s) degraded", status.roots.len())
                }
            }
            Self::Fixed { snapshot, .. } => {
                format!("memory snapshot · v{}", snapshot.version().0)
            }
        }
    }

    /// Persists `new_config` (when a path is supplied) and applies it to the
    /// live runtime. Fixed demo backends only validate/accept it in memory.
    pub fn apply_config(
        &self,
        config_path: Option<&Path>,
        new_config: &AppConfig,
    ) -> Result<(), String> {
        if let Some(path) = config_path {
            save_config_file(path, new_config).map_err(|err| err.to_string())?;
        }
        match self {
            Self::Runtime(runtime) => runtime
                .reconfigure(new_config.clone())
                .map_err(|err| err.to_string()),
            Self::Fixed { .. } => Ok(()),
        }
    }

    /// Rebuilds the on-disk cache from scratch (fixed backends are a no-op).
    pub fn rebuild_cache(&self) -> Result<(), String> {
        match self {
            Self::Runtime(runtime) => runtime.rebuild().map_err(|err| err.to_string()),
            Self::Fixed { .. } => Ok(()),
        }
    }

    /// Requests a background rescan of all roots (no-op for fixed backends).
    pub fn request_rescan(&self) {
        if let Self::Runtime(runtime) = self {
            runtime.request_rescan();
        }
    }

    /// Requests an off-UI-thread checkpoint without rescanning (no-op for
    /// fixed in-memory demo backends).
    pub fn request_checkpoint(&self) {
        if let Self::Runtime(runtime) = self {
            runtime.request_checkpoint();
        }
    }

    /// Whether this backend is backed by a live filesystem runtime.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Runtime(_))
    }

    /// Stops a live runtime (no-op for fixed backends).
    pub fn stop(&self) {
        if let Self::Runtime(runtime) = self {
            let _ = runtime.stop();
        }
    }
}

/// Builds a deterministic in-memory demo snapshot for headless UI scenes and
/// tests (no filesystem access).
#[must_use]
pub fn demo_snapshot(count: usize) -> Arc<IndexSnapshot> {
    let mut writer = IndexWriter::new();
    writer.set_fold_version(leapsearch_types::fold::FOLD_VERSION);
    let root = RootRecord::new(RootId(0), b"/home/me".to_vec());
    let mut ops = Vec::with_capacity(count * 2 + 600);
    let mut next_object = 0u32;
    let mut next_path = 0u32;
    let mut push_object = |ops: &mut Vec<MutationOp>, meta: ObjectMeta| -> ObjectId {
        let id = ObjectId(next_object);
        next_object += 1;
        ops.push(MutationOp::PutObject {
            object_id: id,
            meta,
        });
        id
    };
    let base_time = 1_735_689_600i64;
    let dir_meta = |ino: u64| ObjectMeta {
        ino,
        kind: FileKind::Dir,
        size: 4096,
        mtime: Timestamp {
            sec: base_time + (ino as i64) * 43,
            nsec: 0,
        },
        ctime: Timestamp {
            sec: base_time + (ino as i64) * 59,
            nsec: 0,
        },
        validity: ValidField::KIND | ValidField::SIZE | ValidField::MTIME | ValidField::CTIME,
        ..ObjectMeta::default()
    };
    let root_obj = push_object(&mut ops, dir_meta(1));
    let root_path = PathId(next_path);
    next_path += 1;
    ops.push(MutationOp::AddPath {
        path_id: root_path,
        parent_id: PathId::NONE,
        object_id: root_obj,
        name: Vec::new(),
        flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
    });
    let mut root_record = root;
    root_record.root_path_id = root_path;
    ops.push(MutationOp::UpsertRoot { root: root_record });
    let mut project_paths = Vec::with_capacity(500);
    for project in 0..500u64 {
        let name = format!("project-{project:03}").into_bytes();
        let obj = push_object(&mut ops, dir_meta(100 + project));
        let pid = PathId(next_path);
        next_path += 1;
        ops.push(MutationOp::AddPath {
            path_id: pid,
            parent_id: root_path,
            object_id: obj,
            name,
            flags: PathFlags::LIVE | PathFlags::KIND_DIR,
        });
        project_paths.push(pid);
    }
    let stems = ["report", "invoice", "photo", "notes", "archive"];
    let exts = ["rs", "txt", "md", "jpg", "pdf", "json"];
    for i in 0..count {
        let stem = stems[i % stems.len()];
        let ext = exts[i % exts.len()];
        let name = format!("{stem}-{i:06}.{ext}").into_bytes();
        let size = ((i as u64).wrapping_mul(131)) % 10_000_000;
        let meta = ObjectMeta {
            ino: 1_000_000 + i as u64,
            kind: FileKind::File,
            size,
            mtime: Timestamp {
                sec: base_time + (i as i64) * 37,
                nsec: 0,
            },
            ctime: Timestamp {
                sec: base_time + (i as i64) * 53,
                nsec: 0,
            },
            validity: ValidField::KIND | ValidField::SIZE | ValidField::MTIME | ValidField::CTIME,
            ..ObjectMeta::default()
        };
        let obj = push_object(&mut ops, meta);
        let pid = PathId(next_path);
        next_path += 1;
        ops.push(MutationOp::AddPath {
            path_id: pid,
            parent_id: project_paths[i % project_paths.len()],
            object_id: obj,
            name,
            flags: PathFlags::LIVE | PathFlags::KIND_FILE,
        });
    }
    let batch = MutationBatch { ops };
    writer.apply_batch(&batch).expect("demo batch is valid");
    writer.snapshot()
}

/// A fixed backend over the deterministic demo snapshot.
#[must_use]
pub fn demo_backend(count: usize) -> SearchBackend {
    SearchBackend::fixed(demo_snapshot(count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, RootConfig};
    use crate::runtime::RootManager;
    use leapsearch_types::RootId;

    #[test]
    fn query_service_preserves_raw_invalid_utf8_paths_and_escapes_display() {
        let mut writer = IndexWriter::new();
        writer.set_fold_version(leapsearch_types::fold::FOLD_VERSION);
        let root = RootRecord::new(RootId(0), b"/tmp/raw".to_vec());
        let raw_name = b"bad\xffname.txt".to_vec();
        let ops = vec![
            MutationOp::PutObject {
                object_id: ObjectId(0),
                meta: ObjectMeta {
                    ino: 1,
                    kind: FileKind::Dir,
                    validity: ValidField::KIND,
                    ..ObjectMeta::default()
                },
            },
            MutationOp::PutObject {
                object_id: ObjectId(1),
                meta: ObjectMeta {
                    ino: 2,
                    kind: FileKind::File,
                    size: 7,
                    validity: ValidField::KIND | ValidField::SIZE,
                    ..ObjectMeta::default()
                },
            },
            MutationOp::AddPath {
                path_id: PathId(0),
                parent_id: PathId::NONE,
                object_id: ObjectId(0),
                name: Vec::new(),
                flags: PathFlags::LIVE | PathFlags::ROOT_RECORD | PathFlags::KIND_DIR,
            },
            MutationOp::AddPath {
                path_id: PathId(1),
                parent_id: PathId(0),
                object_id: ObjectId(1),
                name: raw_name.clone(),
                flags: PathFlags::LIVE | PathFlags::KIND_FILE | PathFlags::NAME_INVALID_UTF8,
            },
        ];
        let mut root_record = root;
        root_record.root_path_id = PathId(0);
        let mut ops = ops;
        ops.push(MutationOp::UpsertRoot { root: root_record });
        writer.apply_batch(&MutationBatch { ops }).unwrap();
        let snapshot = writer.snapshot();
        let service = QueryService::new();
        let page = service.search_page(snapshot.clone(), "bad", &SearchOptions::default());
        assert!(page.error.is_none());
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].name, "bad\\xffname.txt");
        assert_eq!(page.rows[0].raw_path, b"/tmp/raw/bad\xffname.txt".to_vec());
        // Raw byte escape in the query matches the invalid byte sequence.
        let escaped = service.search_page(snapshot.clone(), "bad\\xff", &SearchOptions::default());
        assert_eq!(escaped.rows.len(), 1);
        // Metadata filters work through the UI-facing adapter.
        let filtered = service.search_page(snapshot, "size:>5 ext:txt", &SearchOptions::default());
        assert_eq!(filtered.rows.len(), 1);
    }

    #[test]
    fn engine_reconfigure_cancels_inflight_scan_and_restarts_monitor() {
        let temp = tempfile::tempdir().unwrap();
        let root_a = temp.path().join("root-a");
        let root_b = temp.path().join("root-b");
        let cache = temp.path().join("cache");
        std::fs::create_dir(&root_a).unwrap();
        std::fs::create_dir(&root_b).unwrap();
        for i in 0..1200 {
            std::fs::create_dir(root_a.join(format!("dir-{i:04}"))).unwrap();
        }
        std::fs::write(root_b.join("new-root.txt"), b"new").unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root_a.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let (coordinator, _) =
            Coordinator::open_recovered(&cache, config.clone(), home.clone()).unwrap();
        let runtime =
            EngineRuntime::start(coordinator, true, Duration::from_millis(5), None).unwrap();
        let mut saw_active = false;
        for _ in 0..200_000 {
            if runtime
                .progress()
                .iter()
                .any(|entry| entry.stats.entries_seen > 0)
            {
                saw_active = true;
                break;
            }
            std::thread::yield_now();
        }
        assert!(saw_active, "initial scan never reported progress");
        let mut new_config = config;
        new_config.roots = vec![RootConfig::from_raw_path(
            0,
            root_b.as_os_str().as_encoded_bytes(),
            &[],
        )];
        runtime.reconfigure(new_config).unwrap();
        assert_eq!(runtime.current_config().roots.len(), 1);
        assert_eq!(
            runtime.current_config().roots[0].raw_path().unwrap(),
            root_b.as_os_str().as_encoded_bytes()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = runtime.snapshot();
            if snapshot.live_path_count() >= 2
                && snapshot.roots().iter().any(|root| {
                    root.root_path_id != PathId::NONE
                        && snapshot.live_entry(root.root_path_id).is_some()
                })
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new monitor did not scan replaced root: count={}",
                snapshot.live_path_count()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        runtime.stop().unwrap();
    }

    #[test]
    fn monitor_stop_cancels_an_active_initial_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for i in 0..1500 {
            std::fs::create_dir(root.join(format!("dir-{i:04}"))).unwrap();
        }
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let manager = RootManager::new(config, b"/home/test".to_vec()).unwrap();
        let coordinator = Coordinator::new(manager);
        let progress = coordinator.progress_handle();
        let mut runtime =
            MonitorRuntime::start(coordinator, true, Duration::from_millis(5), None).unwrap();
        let mut saw_active = false;
        for _ in 0..200_000 {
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
        assert!(saw_active, "monitor scan never reported progress");
        runtime.stop().unwrap();
        // The scan was aborted before commit, so no root entries were published.
        assert_eq!(
            runtime.snapshot().live_path_count(),
            0,
            "stop must cancel and discard an in-flight scan"
        );
    }

    #[test]
    fn worker_scans_monitors_and_checkpoints_off_thread() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let cache = temp.path().join("cache");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("one.txt"), b"one").unwrap();
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let manager = RootManager::new(config, b"/home/test".to_vec()).unwrap();
        let mut coordinator = Coordinator::new(manager);
        coordinator.enable_cache(&cache, false).unwrap();
        let runtime = MonitorRuntime::start(
            coordinator,
            true,
            Duration::from_millis(5),
            Some(Duration::from_secs(60)),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = runtime.snapshot();
            if snapshot.live_path_count() >= 2 {
                assert!(snapshot.roots().iter().any(|r| r.root_id == RootId(0)));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not finish initial scan: count={} status={:?} err={:?}",
                snapshot.live_path_count(),
                runtime.status(),
                runtime.last_error()
            );
            thread::sleep(Duration::from_millis(5));
        }
        let coordinator = runtime.coordinator();
        {
            let guard = coordinator.lock().unwrap();
            let status = guard.manager().status(RootId(0)).unwrap();
            assert_eq!(
                status.coverage,
                crate::status::RootCoverage::IndexedAndMonitored,
                "detail={:?} errors={} skipped={}",
                status.detail,
                status.errors,
                status.skipped_mounts
            );
        }
        let mut runtime = runtime;
        runtime.stop().unwrap();
        assert!(cache.join("snapshot.a").exists() || cache.join("snapshot.b").exists());
    }
}

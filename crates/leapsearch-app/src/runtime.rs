//! Application root manager.
//!
//! The manager owns the single mutable [`IndexWriter`] during root
//! indexing. It scans configured roots with the fd-relative scanner, applies
//! planned mutation batches atomically, and records per-root coverage status.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use leapsearch_index::{IndexError, IndexWriter, MutationBatch};
use leapsearch_types::fold::FOLD_VERSION;
use leapsearch_types::{CancelToken, PathId, RootId, ScanStats, SnapshotVersion};

use crate::config::{AppConfig, ConfigError, MetadataPolicy, RootConfig};
use crate::reconcile::{
    RootScanError, RootScanSummary, plan_root_scan_with_settings, root_record_from_config,
};
use crate::status::{EngineStatus, RootCoverage, RootStatus};

/// Error from root-manager operations.
#[derive(Debug)]
pub enum RootManagerError {
    /// Configuration validation or decoding failed.
    Config(ConfigError),
    /// A requested root identifier is not configured.
    UnknownRoot(RootId),
    /// Filesystem scan or batch planning failed.
    Scan(RootScanError),
    /// Applying the mutation batch failed.
    Index(IndexError),
}

impl fmt::Display for RootManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(err) => write!(f, "configuration error: {err}"),
            Self::UnknownRoot(id) => write!(f, "unknown root {id}"),
            Self::Scan(err) => write!(f, "{err}"),
            Self::Index(err) => write!(f, "index update failed: {err}"),
        }
    }
}

impl std::error::Error for RootManagerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(err) => Some(err),
            Self::UnknownRoot(_) => None,
            Self::Scan(err) => Some(err),
            Self::Index(err) => Some(err),
        }
    }
}

impl From<ConfigError> for RootManagerError {
    fn from(err: ConfigError) -> Self {
        Self::Config(err)
    }
}

impl From<RootScanError> for RootManagerError {
    fn from(err: RootScanError) -> Self {
        Self::Scan(err)
    }
}

impl From<IndexError> for RootManagerError {
    fn from(err: IndexError) -> Self {
        Self::Index(err)
    }
}

/// Owns configured roots, the mutable index writer, and coverage statuses.
pub struct RootManager {
    config: AppConfig,
    home: Vec<u8>,
    metadata_policy: MetadataPolicy,
    writer: IndexWriter,
    statuses: BTreeMap<RootId, RootStatus>,
}

fn count_root_entries(writer: &IndexWriter, root_id: RootId) -> u64 {
    let Some(record) = writer
        .roots()
        .iter()
        .find(|record| record.root_id == root_id)
    else {
        return 0;
    };
    let mut count = 0u64;
    let mut stack = vec![record.root_path_id];
    while let Some(id) = stack.pop() {
        if writer
            .paths()
            .get(id)
            .is_some_and(|entry| entry.flags.contains(leapsearch_types::PathFlags::LIVE))
        {
            count += 1;
        }
        stack.extend_from_slice(writer.children_of(id));
    }
    count
}

impl RootManager {
    /// Creates a manager with an empty index and indexing statuses for all
    /// configured roots.
    pub fn new(config: AppConfig, home: Vec<u8>) -> Result<Self, ConfigError> {
        let config = config.normalized()?;
        let metadata_policy = MetadataPolicy::from_settings(&config.indexes);
        let mut statuses = BTreeMap::new();
        for root in &config.roots {
            let root_id = RootId(root.id);
            let root_path = root.raw_path().unwrap_or_default();
            statuses.insert(root_id, RootStatus::indexing(root_id, root_path));
        }
        let mut writer = IndexWriter::new();
        writer.set_fold_version(FOLD_VERSION);
        Ok(Self {
            config,
            home,
            metadata_policy,
            writer,
            statuses,
        })
    }

    /// Creates a manager over an already loaded writer snapshot (for example
    /// after crash recovery). Roots present in the loaded writer are marked
    /// `ReconciliationRequired`.
    pub fn with_writer(
        config: AppConfig,
        home: Vec<u8>,
        writer: IndexWriter,
    ) -> Result<Self, ConfigError> {
        let config = config.normalized()?;
        let metadata_policy = MetadataPolicy::from_settings(&config.indexes);
        let mut statuses = BTreeMap::new();
        for root in &config.roots {
            let root_id = RootId(root.id);
            let root_path = root.raw_path().unwrap_or_default();
            let mut status = RootStatus::indexing(root_id, root_path);
            if writer
                .roots()
                .iter()
                .any(|record| record.root_id == root_id)
            {
                status.coverage = RootCoverage::ReconciliationRequired;
                status.entries_indexed = count_root_entries(&writer, root_id);
                status.detail = Some("loaded snapshot requires reconciliation".to_owned());
            }
            statuses.insert(root_id, status);
        }
        Ok(Self {
            config,
            home,
            metadata_policy,
            writer,
            statuses,
        })
    }

    /// Normalized configuration in effect.
    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Raw home bytes used for `~` expansion.
    #[must_use]
    pub fn home(&self) -> &[u8] {
        &self.home
    }

    /// Updates the configured roots and metadata policy in place without
    /// reopening the cache snapshot or rebuilding lookup tables. Callers are
    /// expected to trigger reconciliation/rescan for affected roots.
    pub(crate) fn apply_config(&mut self, config: AppConfig) -> Result<(), ConfigError> {
        let config = config.normalized()?;
        self.metadata_policy = MetadataPolicy::from_settings(&config.indexes);
        let wanted: Vec<RootId> = config.roots.iter().map(|root| RootId(root.id)).collect();
        self.statuses.retain(|root_id, _| wanted.contains(root_id));
        for root in &config.roots {
            let root_id = RootId(root.id);
            let root_path = root.raw_path().unwrap_or_default();
            self.statuses
                .entry(root_id)
                .or_insert_with(|| RootStatus::indexing(root_id, root_path));
        }
        self.config = config;
        Ok(())
    }

    /// Current write-side index state.
    #[must_use]
    pub fn writer(&self) -> &IndexWriter {
        &self.writer
    }

    /// Publishes the current index state as an immutable snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<leapsearch_index::IndexSnapshot> {
        self.writer.snapshot()
    }

    /// Applies an externally planned batch atomically (journal replay,
    /// monitor updates, reconciliation).
    pub fn commit_batch(&mut self, batch: &MutationBatch) -> Result<SnapshotVersion, IndexError> {
        self.writer.apply_batch(batch)
    }

    /// Configured root entry for `root_id`, if any.
    #[must_use]
    pub fn root_config(&self, root_id: RootId) -> Option<&RootConfig> {
        self.config
            .roots
            .iter()
            .find(|root| RootId(root.id) == root_id)
    }

    /// Recorded write-side journal frame sequence.
    #[must_use]
    pub fn frame_seq(&self) -> u64 {
        self.writer.frame_seq()
    }

    /// Updates the journal frame sequence after appending a persisted batch.
    pub fn set_frame_seq(&mut self, frame_seq: u64) {
        self.writer.set_frame_seq(frame_seq);
    }

    /// Replaces the coverage state for a root and records a diagnostic.
    pub fn set_coverage(
        &mut self,
        root_id: RootId,
        coverage: RootCoverage,
        detail: Option<String>,
    ) {
        if let Some(status) = self.status_mut(root_id) {
            status.coverage = coverage;
            status.detail = detail;
        }
    }

    /// Mutable access to one root's status record (for monitor and
    /// coordinator bookkeeping).
    pub fn status_mut(&mut self, root_id: RootId) -> Option<&mut RootStatus> {
        if !self.statuses.contains_key(&root_id) {
            let path = self
                .config
                .roots
                .iter()
                .find(|root| RootId(root.id) == root_id)
                .and_then(|root| root.raw_path().ok())
                .unwrap_or_default();
            self.statuses
                .insert(root_id, RootStatus::indexing(root_id, path));
        }
        self.statuses.get_mut(&root_id)
    }

    /// Counts live path entries belonging to the indexed subtree of a root,
    /// including the root record itself.
    #[must_use]
    pub fn indexed_entries_for_root(&self, root_id: RootId) -> u64 {
        count_root_entries(&self.writer, root_id)
    }

    /// Last recorded status for `root_id`.
    #[must_use]
    pub fn status(&self, root_id: RootId) -> Option<&RootStatus> {
        self.statuses.get(&root_id)
    }

    /// Effective metadata collection policy for scans and events.
    #[must_use]
    pub fn metadata_policy(&self) -> MetadataPolicy {
        self.metadata_policy
    }

    /// All recorded statuses.
    pub fn statuses(&self) -> impl Iterator<Item = &RootStatus> {
        self.statuses.values()
    }

    /// Builds a UI-safe aggregate status snapshot.
    #[must_use]
    pub fn engine_status(&self) -> EngineStatus {
        let mut roots = Vec::with_capacity(self.config.roots.len());
        for root in &self.config.roots {
            let root_id = RootId(root.id);
            if let Some(status) = self.statuses.get(&root_id) {
                roots.push(status.clone());
            }
        }
        let reconciliation_required = roots.iter().any(|status| !status.is_complete());
        EngineStatus {
            roots,
            snapshot_version: self.writer.version(),
            reconciliation_required,
        }
    }

    /// Scans one configured root by ID and commits its batch when complete.
    ///
    /// Existing roots are replaced atomically. A cancelled scan never commits
    /// partial results; the prior snapshot and indexed entries stay intact.
    pub fn scan_root(
        &mut self,
        root_id: RootId,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(RootId, &ScanStats),
    ) -> Result<RootScanSummary, RootManagerError> {
        let cfg = self
            .config
            .roots
            .iter()
            .find(|root| RootId(root.id) == root_id)
            .cloned()
            .ok_or(RootManagerError::UnknownRoot(root_id))?;
        self.scan_root_config(root_id, &cfg, cancel, progress)
    }

    fn scan_root_config(
        &mut self,
        root_id: RootId,
        cfg: &RootConfig,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(RootId, &ScanStats),
    ) -> Result<RootScanSummary, RootManagerError> {
        let root_path = match root_record_from_config(cfg, &self.home) {
            Ok((record, _)) => record.path,
            Err(err) => {
                let status = self
                    .statuses
                    .entry(root_id)
                    .or_insert_with(|| RootStatus::indexing(root_id, Vec::new()));
                status.coverage = RootCoverage::Error;
                status.detail = Some(err.to_string());
                return Err(RootManagerError::Scan(err));
            }
        };
        {
            let status = self
                .statuses
                .entry(root_id)
                .or_insert_with(|| RootStatus::indexing(root_id, root_path.clone()));
            status.root_path.clone_from(&root_path);
            status.coverage = RootCoverage::Indexing;
            status.cancelled = false;
            status.detail = None;
        }

        let replace = self
            .writer
            .roots()
            .iter()
            .any(|record| record.root_id == root_id);
        let plan = match plan_root_scan_with_settings(
            &self.writer,
            &self.config,
            cfg,
            &self.home,
            &self.metadata_policy,
            replace,
            cancel,
            progress,
        ) {
            Ok(plan) => plan,
            Err(err) => {
                let status = self
                    .statuses
                    .entry(root_id)
                    .or_insert_with(|| RootStatus::indexing(root_id, root_path));
                status.coverage = RootCoverage::Error;
                status.detail = Some(err.to_string());
                return Err(RootManagerError::Scan(err));
            }
        };

        if plan.cancelled {
            let status = self
                .statuses
                .entry(root_id)
                .or_insert_with(|| RootStatus::indexing(root_id, root_path));
            status.errors = plan.stats.errors;
            status.skipped_mounts = plan.stats.skipped_mounts;
            status.cancelled = true;
            status.coverage = RootCoverage::Indexing;
            status.detail = Some("scan cancelled".to_owned());
            return Ok(RootScanSummary {
                root_id,
                root_path_id: None,
                stats: plan.stats,
                entries_indexed: status.entries_indexed,
                cancelled: true,
                snapshot_version: None,
            });
        }

        let Some(batch) = plan.batch else {
            return Err(RootManagerError::Scan(RootScanError::Index(
                IndexError::MissingRoot(root_id),
            )));
        };
        let version = match self.writer.apply_batch(&batch) {
            Ok(version) => version,
            Err(err) => {
                let status = self
                    .statuses
                    .entry(root_id)
                    .or_insert_with(|| RootStatus::indexing(root_id, root_path));
                status.coverage = RootCoverage::Error;
                status.detail = Some(err.to_string());
                return Err(RootManagerError::Index(err));
            }
        };
        let root_path_id = self
            .writer
            .roots()
            .iter()
            .find(|record| record.root_id == root_id)
            .map(|record| record.root_path_id);
        let entries_indexed = plan.entries_scanned as u64 + 1;
        let incomplete = plan.stats.errors > 0 || plan.stats.skipped_mounts > 0;
        let status = self
            .statuses
            .entry(root_id)
            .or_insert_with(|| RootStatus::indexing(root_id, root_path));
        status.coverage = if incomplete {
            RootCoverage::PartiallyMonitored
        } else {
            RootCoverage::IndexedAndMonitored
        };
        status.entries_indexed = entries_indexed;
        status.errors = plan.stats.errors;
        status.skipped_mounts = plan.stats.skipped_mounts;
        status.cancelled = false;
        status.detail = incomplete
            .then(|| "some directories or mount boundaries were not fully indexed".to_owned());
        Ok(RootScanSummary {
            root_id,
            root_path_id,
            stats: plan.stats,
            entries_indexed,
            cancelled: false,
            snapshot_version: Some(version),
        })
    }

    /// Scans every configured root in configuration order.
    pub fn scan_all(
        &mut self,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(RootId, &ScanStats),
    ) -> Vec<(RootId, Result<RootScanSummary, RootManagerError>)> {
        let ids: Vec<RootId> = self
            .config
            .roots
            .iter()
            .map(|root| RootId(root.id))
            .collect();
        let mut outcomes = Vec::with_capacity(ids.len());
        for root_id in ids {
            let result = self.scan_root(root_id, cancel, progress);
            outcomes.push((root_id, result));
        }
        outcomes
    }

    /// Looks up a live path ID inside the writer for `(parent, raw name)`.
    #[must_use]
    pub fn child(&self, parent: PathId, name: &[u8]) -> Option<PathId> {
        self.writer.child(parent, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn normalization_is_applied_before_scanning() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let mut config =
            AppConfig::default_with_home(dir.path().to_str().unwrap().as_bytes()).unwrap();
        let child = RootConfig::from_raw_path(1, root.to_str().unwrap().as_bytes(), &[]);
        config.roots.push(child);
        // First root (`dir`) is an ancestor of `root` and is dropped.
        let manager =
            RootManager::new(config, dir.path().as_os_str().as_encoded_bytes().to_vec()).unwrap();
        assert_eq!(manager.config().roots.len(), 1);
        assert_eq!(manager.config().roots[0].id, 1);
        assert!(manager.status(RootId(1)).is_some());
        assert!(manager.status(RootId(0)).is_none());
    }

    #[test]
    fn manager_from_loaded_writer_marks_reconciliation_required() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"x").unwrap();
        let home = dir.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        let mut original = RootManager::new(config.clone(), home.clone()).unwrap();
        let cancel = CancelToken::new();
        original
            .scan_root(RootId(0), &cancel, &mut |_, _| {})
            .unwrap();
        let snapshot = original.snapshot();
        let writer = IndexWriter::from_snapshot(&snapshot);
        let loaded = RootManager::with_writer(config, home, writer).unwrap();
        let status = loaded.status(RootId(0)).unwrap();
        assert_eq!(status.coverage, RootCoverage::ReconciliationRequired);
        assert!(!status.is_complete());
        assert_eq!(loaded.snapshot().version(), snapshot.version());
        assert_eq!(loaded.snapshot().live_path_count(), 2);
        assert!(loaded.engine_status().reconciliation_required);
    }

    #[test]
    fn unknown_root_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig::default_with_home(dir.path().to_str().unwrap().as_bytes()).unwrap();
        let mut manager =
            RootManager::new(config, dir.path().as_os_str().as_encoded_bytes().to_vec()).unwrap();
        let cancel = CancelToken::new();
        let result = manager.scan_root(RootId(42), &cancel, &mut |_, _| {});
        assert!(matches!(
            result,
            Err(RootManagerError::UnknownRoot(RootId(42)))
        ));
    }
    #[test]
    fn scan_respects_indexes_metadata_policy_and_recent_changes() {
        use crate::coordinator::Coordinator;
        use leapsearch_types::{FileKind, ValidField};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("payload.bin");
        std::fs::write(&file, b"payload").unwrap();
        let home = dir.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.roots = vec![RootConfig::from_raw_path(
            0,
            root.as_os_str().as_encoded_bytes(),
            &[],
        )];
        config.indexes.index_file_size = false;
        config.indexes.index_folder_size = false;
        config.indexes.index_date_created = false;
        config.indexes.index_date_modified = false;
        config.indexes.index_date_accessed = false;
        config.indexes.index_attributes = false;
        config.indexes.index_recent_changes = false;
        let cancel = CancelToken::new();
        let mut manager = RootManager::new(config.clone(), home.clone()).unwrap();
        manager
            .scan_root(RootId(0), &cancel, &mut |_, _| {})
            .unwrap();
        let snapshot = manager.snapshot();
        let mut file_meta = None;
        for (path_id, _) in snapshot.paths().iter_live() {
            let Some(entry) = snapshot.live_entry(path_id) else {
                continue;
            };
            let Some(name) = snapshot.name_bytes(entry) else {
                continue;
            };
            if name == b"payload.bin" {
                file_meta = snapshot.object(entry.object_id).copied();
            }
        }
        let meta = file_meta.expect("file indexed");
        assert_eq!(meta.kind, FileKind::File);
        assert!(!meta.has(ValidField::SIZE));
        assert!(!meta.has(ValidField::MTIME));
        assert!(!meta.has(ValidField::BTIME));
        assert!(!meta.has(ValidField::ATIME));
        assert!(!meta.has(ValidField::MODE));

        // With live monitoring disabled, reconciliation reports limited monitoring
        // and still indexes using periodic reconciliation only.
        let coordinator = Coordinator::new(manager);
        let mut coordinator = coordinator;
        let outcome = coordinator.reconcile_root(RootId(0)).unwrap();
        assert!(outcome.snapshot_version.is_some());
        let status = coordinator.manager().status(RootId(0)).unwrap();
        assert_eq!(status.coverage, RootCoverage::UnsupportedLimitedMonitoring);
        assert!(status.is_complete());
        assert!(
            status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("periodic reconciliation"))
        );

        // Enabling the flags collects the fields again on the next scan.
        config.indexes.index_file_size = true;
        config.indexes.index_date_created = true;
        config.indexes.index_date_modified = true;
        config.indexes.index_date_accessed = true;
        config.indexes.index_attributes = true;
        config.indexes.index_recent_changes = true;
        let mut manager = RootManager::new(config, home).unwrap();
        manager
            .scan_root(RootId(0), &cancel, &mut |_, _| {})
            .unwrap();
        let snapshot = manager.snapshot();
        let mut found = None;
        for (path_id, _) in snapshot.paths().iter_live() {
            let entry = snapshot.live_entry(path_id).unwrap();
            if snapshot.name_bytes(entry) == Some(b"payload.bin") {
                found = snapshot.object(entry.object_id).copied();
            }
        }
        let meta = found.expect("file indexed");
        assert!(meta.has(ValidField::SIZE));
        assert_eq!(meta.size, 7);
        assert!(meta.has(ValidField::MTIME));
        assert!(meta.has(ValidField::BTIME));
        assert!(meta.has(ValidField::ATIME));
        assert!(meta.has(ValidField::MODE));
        assert!(manager.metadata_policy().recent_changes);
    }
    #[test]
    fn global_excludes_per_root_name_filters_and_schedules_apply_to_scans() {
        use crate::coordinator::Coordinator;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("excluded")).unwrap();
        std::fs::write(root.join("keep.rs"), b"k").unwrap();
        std::fs::write(root.join("blocked.rs"), b"b").unwrap();
        std::fs::write(root.join("notes.txt"), b"n").unwrap();
        std::fs::write(root.join("skip.tmp"), b"t").unwrap();
        std::fs::write(root.join(".hidden.rs"), b"h").unwrap();
        std::fs::write(root.join("sub/keep.rs"), b"ks").unwrap();
        std::fs::write(root.join("excluded/secret.rs"), b"s").unwrap();
        let home = dir.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        let mut root_cfg = RootConfig::from_raw_path(0, root.as_os_str().as_encoded_bytes(), &[]);
        root_cfg.include_hidden = true;
        root_cfg.include_only_files = vec!["*.rs".to_owned()];
        root_cfg.exclude_files = vec!["blocked*".to_owned()];
        root_cfg.monitor_changes = false;
        root_cfg.rescan_schedule = crate::config::RescanSchedule::Hours;
        root_cfg.rescan_every_hours = 6;
        config.roots = vec![root_cfg];
        config.exclude.enable_exclude_list = true;
        config.exclude.exclude_hidden = true;
        config.exclude.folders = vec![format!("{}/excluded/**", root.display())];
        config.exclude.exclude_files = vec!["*.tmp".to_owned()];
        config.exclude.include_only_files = vec!["keep*".to_owned()];

        let cancel = CancelToken::new();
        let mut manager = RootManager::new(config.clone(), home.clone()).unwrap();
        manager
            .scan_root(RootId(0), &cancel, &mut |_, _| {})
            .unwrap();
        let snapshot = manager.snapshot();
        let mut files = Vec::new();
        for (path_id, _) in snapshot.paths().iter_live() {
            let Some(entry) = snapshot.live_entry(path_id) else {
                continue;
            };
            if entry.flags.contains(leapsearch_types::PathFlags::KIND_FILE) {
                let mut full = Vec::new();
                snapshot.reconstruct_path(path_id, &mut full).unwrap();
                files.push(String::from_utf8_lossy(&full).into_owned());
            }
        }
        files.sort();
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(
            files.iter().all(|path| path.ends_with("keep.rs")),
            "{files:?}"
        );
        assert!(files.iter().any(|path| path.ends_with("sub/keep.rs")));
        assert!(!files.iter().any(|path| path.contains("secret.rs")));
        assert!(!files.iter().any(|path| path.contains("blocked.rs")));
        assert!(!files.iter().any(|path| path.contains("skip.tmp")));
        assert!(!files.iter().any(|path| path.contains(".hidden.rs")));
        assert!(!files.iter().any(|path| path.contains("notes.txt")));

        // Root-level monitor_changes disables watches and uses reconciliation.
        let mut coordinator = Coordinator::new(manager);
        coordinator.reconcile_root(RootId(0)).unwrap();
        let status = coordinator.manager().status(RootId(0)).unwrap();
        assert_eq!(status.coverage, RootCoverage::UnsupportedLimitedMonitoring);
        assert!(
            status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("Options → Folders"))
        );
        // Hours schedule produces a future automatic reconciliation.
        let next = coordinator.next_reconcile(RootId(0)).unwrap();
        let delta = next.saturating_duration_since(std::time::Instant::now());
        assert!(
            delta > std::time::Duration::from_secs(5 * 3600)
                && delta <= std::time::Duration::from_secs(6 * 3600),
            "{delta:?}"
        );
    }
}

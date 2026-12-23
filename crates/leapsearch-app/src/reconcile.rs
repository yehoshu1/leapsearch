//! Root scanning and reconciliation planning.
//!
//! This module turns a configured [`RootConfig`] into scanner policy, runs
//! the fd-relative scanner, and plans an atomic index mutation without
//! mutating the live writer. Committing the returned batch is the
//! coordinator's responsibility.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use leapsearch_fs::exclude::{ExclusionSet, PatternError};
use leapsearch_fs::scan::{ScanOptions, scan_root};
use leapsearch_index::{IndexError, IndexWriter, MutationBatch};
use leapsearch_types::{
    CancelToken, PathId, RootId, RootRecord, ScanStats, ScannedRoot, SnapshotVersion,
};

use crate::config::{AppConfig, ConfigError, MetadataPolicy, RootConfig};

/// Default maximum traversal depth for a root scan.
pub const DEFAULT_MAX_SCAN_DEPTH: usize = 256;

/// Failure while scanning or planning a root update.
#[derive(Debug)]
pub enum RootScanError {
    /// The root configuration could not be decoded or validated.
    Config(ConfigError),
    /// An exclusion pattern failed to compile.
    Pattern(PatternError),
    /// The root directory could not be opened or enumerated.
    Io { root_id: RootId, source: io::Error },
    /// The scanned result could not be turned into an index batch.
    Index(IndexError),
}

impl fmt::Display for RootScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(err) => write!(f, "invalid root configuration: {err}"),
            Self::Pattern(err) => write!(f, "invalid exclusion pattern: {err}"),
            Self::Io { root_id, source } => write!(f, "failed to scan root {root_id}: {source}"),
            Self::Index(err) => write!(f, "failed to plan root mutation: {err}"),
        }
    }
}

impl std::error::Error for RootScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(err) => Some(err),
            Self::Pattern(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            Self::Index(err) => Some(err),
        }
    }
}

impl From<ConfigError> for RootScanError {
    fn from(err: ConfigError) -> Self {
        Self::Config(err)
    }
}

impl From<PatternError> for RootScanError {
    fn from(err: PatternError) -> Self {
        Self::Pattern(err)
    }
}

impl From<IndexError> for RootScanError {
    fn from(err: IndexError) -> Self {
        Self::Index(err)
    }
}

/// Result of scanning one root and planning its index update.
#[derive(Debug)]
pub struct RootScanPlan {
    /// Root record with its path bytes and policy fields (its `root_path_id`
    /// is still `NONE`; the batch's `UpsertRoot` assigns it).
    pub root_record: RootRecord,
    /// Planned mutation, or `None` when the scan was cancelled before commit.
    pub batch: Option<MutationBatch>,
    /// Scanner statistics.
    pub stats: ScanStats,
    /// Number of scanned filesystem entries (excluding the root directory).
    pub entries_scanned: usize,
    /// Whether cancellation stopped the scan early.
    pub cancelled: bool,
}

/// Summary returned after a root scan commits or is cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootScanSummary {
    /// Root identifier.
    pub root_id: RootId,
    /// Root path table record, when committed.
    pub root_path_id: Option<PathId>,
    /// Scanner statistics collected before completion/cancellation.
    pub stats: ScanStats,
    /// Number of entries indexed (root record plus filesystem entries).
    pub entries_indexed: u64,
    /// Whether cancellation stopped the scan before commit.
    pub cancelled: bool,
    /// Snapshot version after committing, when committed.
    pub snapshot_version: Option<SnapshotVersion>,
}

fn expand_home_pattern(pattern: &[u8], home: &[u8]) -> Vec<u8> {
    if pattern.first() == Some(&b'~') && (pattern.len() == 1 || pattern[1] == b'/') {
        let mut expanded = Vec::with_capacity(home.len() + pattern.len());
        expanded.extend_from_slice(home);
        if pattern.len() > 1 {
            if !expanded.is_empty() && !expanded.ends_with(b"/") {
                expanded.push(b'/');
            }
            expanded.extend_from_slice(&pattern[2..]);
        }
        expanded
    } else {
        pattern.to_vec()
    }
}

/// Builds the `RootRecord` and compiled exclusion set for a configured root.
///
/// Leading `~` patterns expand against `home` (raw bytes).
pub fn root_record_from_config(
    root: &RootConfig,
    home: &[u8],
) -> Result<(RootRecord, ExclusionSet), RootScanError> {
    let raw_path = root.raw_path().map_err(RootScanError::Config)?;
    let raw_exclusions: Vec<Vec<u8>> = root
        .exclusions
        .iter()
        .map(|pattern| pattern.as_bytes().to_vec())
        .collect();
    let compiled = ExclusionSet::new(&raw_exclusions, home)?;
    let exclusions: Vec<Vec<u8>> = raw_exclusions
        .iter()
        .map(|pattern| expand_home_pattern(pattern, home))
        .collect();
    let record = RootRecord {
        root_id: RootId(root.id),
        path: raw_path,
        root_path_id: PathId::NONE,
        cross_mounts: root.cross_mounts,
        follow_symlinks: root.follow_symlinks,
        include_hidden: root.include_hidden,
        exclusions,
    };
    Ok((record, compiled))
}

impl RootConfig {
    /// Converts this root configuration into scanner options using `home` for
    /// exclusion expansion.
    pub fn scan_options(&self, home: &[u8]) -> Result<ScanOptions, RootScanError> {
        let (_, exclusions) = root_record_from_config(self, home)?;
        Ok(ScanOptions {
            cross_mounts: self.cross_mounts,
            follow_symlinks: self.follow_symlinks,
            include_hidden: self.include_hidden,
            exclusions,
            max_depth: DEFAULT_MAX_SCAN_DEPTH,
            include_only_files: Vec::new(),
            exclude_files: ExclusionSet::default(),
        })
    }
}

/// Scans the filesystem for `root` without touching the index.
///
/// `progress` receives scanner statistics with the configured root ID.
pub fn scan_root_config(
    root: &RootConfig,
    home: &[u8],
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<(RootRecord, ScannedRoot), RootScanError> {
    scan_root_config_with_policy(root, home, &MetadataPolicy::all(), cancel, progress)
}

/// Scans a configured root and applies a metadata collection policy before
/// the scan is planned into the index.
pub fn scan_root_config_with_policy(
    root: &RootConfig,
    home: &[u8],
    policy: &MetadataPolicy,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<(RootRecord, ScannedRoot), RootScanError> {
    let (record, exclusions) = root_record_from_config(root, home)?;
    let root_id = record.root_id;
    let path = PathBuf::from(OsString::from_vec(record.path.clone()));
    let options = ScanOptions {
        cross_mounts: record.cross_mounts,
        follow_symlinks: record.follow_symlinks,
        include_hidden: record.include_hidden,
        exclusions,
        max_depth: DEFAULT_MAX_SCAN_DEPTH,
        include_only_files: Vec::new(),
        exclude_files: ExclusionSet::default(),
    };
    let mut on_stats = |stats: &ScanStats| progress(root_id, stats);
    let mut scanned = scan_root(&path, &options, &mut on_stats, cancel)
        .map_err(|source| RootScanError::Io { root_id, source })?;
    policy.apply_to_scanned(&mut scanned);
    Ok((record, scanned))
}

/// Builds effective scanner options merging global Exclude settings and the
/// per-root filters/monitoring policy.
pub fn scan_options_for_root(
    config: &AppConfig,
    root: &RootConfig,
    home: &[u8],
) -> Result<ScanOptions, RootScanError> {
    let (record, mut exclusions) = root_record_from_config(root, home)?;
    let mut patterns: Vec<Vec<u8>> = record.exclusions.clone();
    if config.exclude.enable_exclude_list {
        patterns.extend(config.exclude.folders.iter().map(|p| p.as_bytes().to_vec()));
    }
    if config.exclude.exclude_system {
        for system in [b"/proc".as_slice(), b"/sys", b"/dev", b"/run"] {
            patterns.push(system.to_vec());
        }
    }
    if !patterns.is_empty() {
        exclusions = ExclusionSet::new(&patterns, home)?;
    }
    let mut include_sets = Vec::new();
    if !config.exclude.include_only_files.is_empty() {
        let owned: Vec<Vec<u8>> = config
            .exclude
            .include_only_files
            .iter()
            .map(|p| p.as_bytes().to_vec())
            .collect();
        include_sets.push(ExclusionSet::new(&owned, home)?);
    }
    if !root.include_only_files.is_empty() {
        let owned: Vec<Vec<u8>> = root
            .include_only_files
            .iter()
            .map(|p| p.as_bytes().to_vec())
            .collect();
        include_sets.push(ExclusionSet::new(&owned, home)?);
    }
    let mut exclude_patterns: Vec<Vec<u8>> = root
        .exclude_files
        .iter()
        .map(|p| p.as_bytes().to_vec())
        .collect();
    exclude_patterns.extend(
        config
            .exclude
            .exclude_files
            .iter()
            .map(|p| p.as_bytes().to_vec()),
    );
    let exclude_files = if exclude_patterns.is_empty() {
        ExclusionSet::default()
    } else {
        ExclusionSet::new(&exclude_patterns, home)?
    };
    Ok(ScanOptions {
        cross_mounts: record.cross_mounts,
        follow_symlinks: record.follow_symlinks,
        include_hidden: record.include_hidden && !config.exclude.exclude_hidden,
        exclusions,
        max_depth: DEFAULT_MAX_SCAN_DEPTH,
        include_only_files: include_sets,
        exclude_files,
    })
}

/// Scans a root using the merged global/per-root Exclude and name filters.
pub fn scan_root_config_with_settings(
    config: &AppConfig,
    root: &RootConfig,
    home: &[u8],
    policy: &MetadataPolicy,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<(RootRecord, ScannedRoot), RootScanError> {
    let (record, _) = root_record_from_config(root, home)?;
    let options = scan_options_for_root(config, root, home)?;
    let root_id = record.root_id;
    let path = PathBuf::from(OsString::from_vec(record.path.clone()));
    let mut on_stats = |stats: &ScanStats| progress(root_id, stats);
    let mut scanned = scan_root(&path, &options, &mut on_stats, cancel)
        .map_err(|source| RootScanError::Io { root_id, source })?;
    policy.apply_to_scanned(&mut scanned);
    Ok((record, scanned))
}

#[allow(clippy::too_many_arguments)]
pub fn plan_root_scan_with_settings(
    writer: &IndexWriter,
    config: &AppConfig,
    root: &RootConfig,
    home: &[u8],
    policy: &MetadataPolicy,
    replace: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<RootScanPlan, RootScanError> {
    let (record, scanned) =
        scan_root_config_with_settings(config, root, home, policy, cancel, progress)?;
    let entries_scanned = scanned.entries.len();
    let stats = scanned.stats;
    if scanned.cancelled {
        return Ok(RootScanPlan {
            root_record: record,
            batch: None,
            stats,
            entries_scanned,
            cancelled: true,
        });
    }
    let batch = if replace {
        writer.plan_root_replacement(record.clone(), &scanned)?
    } else {
        writer.plan_root_scan(record.clone(), &scanned)?
    };
    Ok(RootScanPlan {
        root_record: record,
        batch: Some(batch),
        stats,
        entries_scanned,
        cancelled: false,
    })
}

/// Scans a configured root and plans an index batch against `writer`.
///
/// When `replace` is true an existing root with the same identifier is
/// replaced atomically (old subtree removed, new tree appended). When the
/// scan is cancelled `RootScanPlan::batch` is `None` and the writer is not
/// modified.
pub fn plan_root_scan(
    writer: &IndexWriter,
    root: &RootConfig,
    home: &[u8],
    replace: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<RootScanPlan, RootScanError> {
    plan_root_scan_with_policy(
        writer,
        root,
        home,
        &MetadataPolicy::all(),
        replace,
        cancel,
        progress,
    )
}

/// Like [`plan_root_scan`] with an explicit metadata collection policy.
#[allow(clippy::too_many_arguments)]
pub fn plan_root_scan_with_policy(
    writer: &IndexWriter,
    root: &RootConfig,
    home: &[u8],
    policy: &MetadataPolicy,
    replace: bool,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(RootId, &ScanStats),
) -> Result<RootScanPlan, RootScanError> {
    let (record, scanned) = scan_root_config_with_policy(root, home, policy, cancel, progress)?;
    let entries_scanned = scanned.entries.len();
    let stats = scanned.stats;
    if scanned.cancelled {
        return Ok(RootScanPlan {
            root_record: record,
            batch: None,
            stats,
            entries_scanned,
            cancelled: true,
        });
    }
    let batch = if replace {
        writer.plan_root_replacement(record.clone(), &scanned)?
    } else {
        writer.plan_root_scan(record.clone(), &scanned)?
    };
    Ok(RootScanPlan {
        root_record: record,
        batch: Some(batch),
        stats,
        entries_scanned,
        cancelled: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(id: u32, path: &[u8]) -> RootConfig {
        RootConfig::from_raw_path(id, path, &[])
    }

    #[test]
    fn record_carries_policy_and_expanded_compile_handles_home() {
        let mut cfg = root(2, b"/home/me/work");
        cfg.cross_mounts = true;
        cfg.include_hidden = false;
        cfg.exclusions = vec!["~/.cache/**".to_owned()];
        let (record, exclusions) = root_record_from_config(&cfg, b"/home/me").unwrap();
        assert_eq!(record.root_id, RootId(2));
        assert_eq!(record.path, b"/home/me/work");
        assert_eq!(record.root_path_id, PathId::NONE);
        assert!(record.cross_mounts);
        assert!(!record.include_hidden);
        assert_eq!(record.exclusions, vec![b"/home/me/.cache/**".to_vec()]);
        assert!(exclusions.is_excluded(b"/home/me/.cache"));
        assert!(exclusions.is_excluded(b"/home/me/.cache/sub/file"));
    }

    #[test]
    fn options_use_compiled_exclusions() {
        let mut cfg = root(0, b"/tmp/root");
        cfg.exclusions = vec!["**/lost+found".to_owned()];
        let options = cfg.scan_options(b"/home/any").unwrap();
        assert!(!options.cross_mounts);
        assert!(options.include_hidden);
        assert_eq!(options.max_depth, DEFAULT_MAX_SCAN_DEPTH);
        assert!(options.exclusions.is_excluded(b"/tmp/root/a/lost+found"));
        assert!(!options.exclusions.is_excluded(b"/tmp/root/a/lostfound"));
    }

    #[test]
    fn bad_exclusion_is_reported_as_pattern_error() {
        let mut cfg = root(0, b"/tmp/root");
        cfg.exclusions = vec![String::new()];
        assert!(matches!(
            root_record_from_config(&cfg, b"/home/any"),
            Err(RootScanError::Pattern(_))
        ));
    }
}

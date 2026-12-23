//! Per-root coverage status and aggregate engine status.
//!
//! The status types mirror the degraded-mode table in the architecture plan.
//! They are plain data so a UI thread can consume coalesced snapshots without
//! touching index or filesystem state directly.

use std::fmt;

use leapsearch_types::{RootId, ScanStats, SnapshotVersion};

/// Stage of an in-progress root scan/reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStage {
    /// Traversing the filesystem.
    Scanning,
    /// Planning/applying the batch to the index writer.
    Committing,
    /// Writing the snapshot checkpoint for an oversized scan batch.
    SavingSnapshot,
}

impl fmt::Display for ScanStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Scanning => "scanning",
            Self::Committing => "committing",
            Self::SavingSnapshot => "saving snapshot",
        })
    }
}

/// Live progress for one root scan/reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootProgress {
    /// Root being scanned.
    pub root_id: RootId,
    /// Raw root path bytes (diagnostic; escape before display).
    pub root_path: Vec<u8>,
    /// Current stage.
    pub stage: ScanStage,
    /// Latest scanner statistics.
    pub stats: ScanStats,
}

/// Coverage state of one configured root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RootCoverage {
    /// An initial or reconciliation scan is in progress.
    Indexing,
    /// The initial scan committed and monitoring coverage is complete.
    IndexedAndMonitored,
    /// Some directories lack complete coverage (permissions, limits, mount
    /// skips, or missing watches); reconciliation is scheduled.
    PartiallyMonitored,
    /// Event loss, a journal gap, crash recovery, or an incomplete scan
    /// requires reconciliation; the prior snapshot stays searchable.
    ReconciliationRequired,
    /// The root's mount or path is unavailable.
    Offline,
    /// The filesystem lacks dependable live notification; rely on periodic
    /// reconciliation.
    UnsupportedLimitedMonitoring,
    /// The root could not be scanned or read.
    Error,
}

impl fmt::Display for RootCoverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Indexing => "indexing",
            Self::IndexedAndMonitored => "indexed and monitored",
            Self::PartiallyMonitored => "partially monitored",
            Self::ReconciliationRequired => "reconciliation required",
            Self::Offline => "offline",
            Self::UnsupportedLimitedMonitoring => "limited monitoring",
            Self::Error => "error",
        })
    }
}

/// Last known status for one configured root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootStatus {
    /// Configured root identifier.
    pub root_id: RootId,
    /// Raw root path bytes (diagnostic only; UI escapes before display).
    pub root_path: Vec<u8>,
    /// Current coverage state.
    pub coverage: RootCoverage,
    /// Indexed entries belonging to this root after the latest commit
    /// (includes the root directory record itself when indexed).
    pub entries_indexed: u64,
    /// Errors observed during the latest scan.
    pub errors: u64,
    /// Excluded mount boundaries skipped during the latest scan.
    pub skipped_mounts: u64,
    /// Whether the latest scan was cancelled before completion.
    pub cancelled: bool,
    /// Short non-path diagnostic text, when useful.
    pub detail: Option<String>,
}

impl RootStatus {
    /// Creates an initial `Indexing` status for a root.
    #[must_use]
    pub fn indexing(root_id: RootId, root_path: Vec<u8>) -> Self {
        Self {
            root_id,
            root_path,
            coverage: RootCoverage::Indexing,
            entries_indexed: 0,
            errors: 0,
            skipped_mounts: 0,
            cancelled: false,
            detail: None,
        }
    }

    /// Whether this status represents complete scan coverage.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        matches!(
            self.coverage,
            RootCoverage::IndexedAndMonitored | RootCoverage::UnsupportedLimitedMonitoring
        )
    }
}

/// Coalesced engine status for the UI and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineStatus {
    /// Per-root statuses in configuration order.
    pub roots: Vec<RootStatus>,
    /// Snapshot version the statuses were reported against.
    pub snapshot_version: SnapshotVersion,
    /// True when some work requires reconciliation before claiming freshness.
    pub reconciliation_required: bool,
}

impl EngineStatus {
    /// Creates an empty status snapshot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            roots: Vec::new(),
            snapshot_version: SnapshotVersion(0),
            reconciliation_required: false,
        }
    }

    /// Looks up a root status by identifier.
    #[must_use]
    pub fn root(&self, id: RootId) -> Option<&RootStatus> {
        self.roots.iter().find(|status| status.root_id == id)
    }
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_states_and_lookup() {
        let mut status = RootStatus::indexing(RootId(3), b"/home/me".to_vec());
        assert!(!status.is_complete());
        assert_eq!(status.coverage.to_string(), "indexing");
        status.coverage = RootCoverage::IndexedAndMonitored;
        assert!(status.is_complete());
        status.coverage = RootCoverage::PartiallyMonitored;
        assert!(!status.is_complete());
        let engine = EngineStatus {
            roots: vec![status],
            snapshot_version: SnapshotVersion(4),
            reconciliation_required: true,
        };
        assert_eq!(engine.root(RootId(3)).map(|s| s.root_id), Some(RootId(3)));
        assert!(engine.root(RootId(9)).is_none());
    }
}

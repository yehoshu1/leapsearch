//! User-visible coverage states for a configured root.

use std::fmt;

/// How current the index is for one root.
///
/// The UI must show these states instead of silently presenting an
/// incomplete index as fully current.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CoverageState {
    /// Initial or reconciliation scan is in progress.
    #[default]
    Indexing,
    /// Scan committed and every indexed directory is watched.
    IndexedAndMonitored,
    /// Some directories could not be watched (limits/permissions).
    PartiallyMonitored,
    /// Overflow, journal gap, unresolved rename or crash recovery pending.
    ReconciliationRequired,
    /// The root's mount is currently unavailable.
    Offline,
    /// The filesystem cannot provide dependable local notifications.
    UnsupportedLimitedMonitoring,
    /// The root is unreadable or persistently failing.
    Error,
}

impl CoverageState {
    /// Whether searches may serve the last valid snapshot for this state.
    #[must_use]
    pub const fn serves_last_snapshot(self) -> bool {
        matches!(
            self,
            Self::Indexing
                | Self::PartiallyMonitored
                | Self::ReconciliationRequired
                | Self::Offline
                | Self::UnsupportedLimitedMonitoring
        )
    }

    /// Short label suitable for a status bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Indexing => "Indexing",
            Self::IndexedAndMonitored => "Indexed & monitored",
            Self::PartiallyMonitored => "Partially monitored",
            Self::ReconciliationRequired => "Reconciliation required",
            Self::Offline => "Offline",
            Self::UnsupportedLimitedMonitoring => "Limited monitoring",
            Self::Error => "Error",
        }
    }
}

impl fmt::Display for CoverageState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_monitored_current_state_is_not_degraded() {
        assert!(!CoverageState::IndexedAndMonitored.serves_last_snapshot());
        for state in [
            CoverageState::Indexing,
            CoverageState::PartiallyMonitored,
            CoverageState::ReconciliationRequired,
            CoverageState::Offline,
            CoverageState::UnsupportedLimitedMonitoring,
        ] {
            assert!(state.serves_last_snapshot(), "{state:?}");
        }
        assert!(!CoverageState::Error.serves_last_snapshot());
    }
}

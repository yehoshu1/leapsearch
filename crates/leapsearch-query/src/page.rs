//! Query options, result rows, result sets and result pages.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use leapsearch_types::{FileKind, ObjectId, PathId, Timestamp};

use crate::ast::{OperatorPrecedence, Query};

/// Column used for non-fuzzy result ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortKey {
    Name,
    #[default]
    Path,
    Size,
    Modified,
    Created,
    Accessed,
    Attributes,
    Extension,
    Type,
    RunCount,
    DateRun,
}

/// User run metadata supplied for sorting (config sidecar, not snapshot data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunMeta {
    pub count: u64,
    pub last_run_unix: i64,
}

/// Maximum accepted page size.
pub const MAX_PAGE_SIZE: usize = 500;
/// Default page size.
pub const DEFAULT_PAGE_SIZE: usize = 100;
/// Default per-evaluation budget.
pub const DEFAULT_BUDGET: Duration = Duration::from_millis(250);

/// Which derived fast-sort index orders may be used for result sorting.
///
/// Disabling a flag falls back to comparison sorting over the verified rows
/// while preserving identical ordering semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastSortPolicy {
    pub size: bool,
    pub date_created: bool,
    pub date_modified: bool,
    pub date_accessed: bool,
    pub attributes: bool,
    pub path: bool,
    pub extension: bool,
}

impl Default for FastSortPolicy {
    fn default() -> Self {
        Self {
            size: true,
            date_created: true,
            date_modified: true,
            date_accessed: true,
            attributes: true,
            path: true,
            extension: true,
        }
    }
}

impl FastSortPolicy {
    /// Whether the given sort key has an enabled derived fast-sort order.
    #[must_use]
    pub const fn allows(self, sort: SortKey) -> bool {
        match sort {
            SortKey::Size => self.size,
            SortKey::Created => self.date_created,
            SortKey::Modified => self.date_modified,
            SortKey::Accessed => self.date_accessed,
            SortKey::Attributes => self.attributes,
            SortKey::Path => self.path,
            SortKey::Extension => self.extension,
            SortKey::Name | SortKey::Type | SortKey::RunCount | SortKey::DateRun => false,
        }
    }
}

/// Session/query options. `page_size` is clamped to `1..=500`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryOptions {
    pub case_sensitive: bool,
    pub sort: SortKey,
    pub descending: bool,
    pub page_size: usize,
    /// Soft deadline per query evaluation/page step; `None` disables it.
    pub budget: Option<Duration>,
    /// Test hook for `now`-relative time filters; captured once per session
    /// when absent.
    pub now_unix_nanos: Option<i128>,
    /// Require text terms to match whole words (word boundaries).
    pub whole_word: bool,
    /// Whether diacritics/combining marks distinguish matches.
    pub match_diacritics: bool,
    /// AND/OR precedence for mixed boolean expressions.
    pub operator_precedence: OperatorPrecedence,
    /// Bundled run metadata keyed by raw full path bytes.
    pub run_metadata: Arc<HashMap<Vec<u8>, RunMeta>>,
    /// Treat uppercase AND/OR/NOT as literal text instead of operators.
    pub allow_literal_operators: bool,
    /// Allow `(`/`)` grouping instead of literal parentheses.
    pub allow_round_bracket_grouping: bool,
    /// Expand `$VAR` / `${VAR}` from the process environment in query text.
    pub expand_environment_variables: bool,
    /// Wildcard patterns must match the entire filename.
    pub whole_filename_wildcards: bool,
    /// Bare terms containing `/` default to path scope.
    pub match_path_with_separator: bool,
    /// Use the fast ASCII folding path for ASCII query text.
    pub fast_ascii_search: bool,
    /// Treat backslashes in plain/wildcard terms as `/` path separators.
    pub backslash_as_separator: bool,
    /// Derived index orders enabled for fast result sorting.
    pub fast_sorts: FastSortPolicy,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            sort: SortKey::Path,
            descending: false,
            page_size: DEFAULT_PAGE_SIZE,
            budget: Some(DEFAULT_BUDGET),
            now_unix_nanos: None,
            whole_word: false,
            match_diacritics: true,
            operator_precedence: OperatorPrecedence::AndThenOr,
            run_metadata: Arc::new(HashMap::new()),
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

impl QueryOptions {
    pub(crate) fn clamped_page_size(&self) -> usize {
        self.page_size.clamp(1, MAX_PAGE_SIZE)
    }
}

/// One verified search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultRow {
    pub path_id: PathId,
    pub object_id: ObjectId,
    pub name: Vec<u8>,
    pub path: Vec<u8>,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub mtime: Option<Timestamp>,
    pub ctime: Option<Timestamp>,
    pub btime: Option<Timestamp>,
    pub atime: Option<Timestamp>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

/// Complete (or budget-bounded partial) result set returned by
/// [`QueryEngine::search`](crate::QueryEngine::search).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResult {
    pub query: Query,
    pub rows: Vec<ResultRow>,
    pub total_matches: usize,
    pub complete: bool,
    pub budget_exhausted: bool,
}

/// One bounded page from a [`QuerySession`](crate::QuerySession).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultPage {
    pub session_id: u64,
    pub generation: u64,
    pub page_index: usize,
    pub page_size: usize,
    pub rows: Vec<ResultRow>,
    pub total_matches: usize,
    pub total_estimate: usize,
    pub complete: bool,
    pub budget_exhausted: bool,
    pub incomplete_reason: Option<String>,
    pub elapsed: Duration,
}

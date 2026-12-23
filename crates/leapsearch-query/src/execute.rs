//! Query engine, evaluation, sessions and paged execution.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use leapsearch_index::{IndexSnapshot, PostingList};
use leapsearch_types::CancelToken;
use leapsearch_types::fold::{contains_folded, starts_with_folded};

use crate::ast::{QueryError, Scope, TextMode};
use crate::derived::{DerivedIndex, EntryData};
use crate::fuzzy::{FuzzyScore, match_bytes, match_chars};
use crate::page::{
    FastSortPolicy, QueryOptions, QueryResult, ResultPage, ResultRow, RunMeta, SortKey,
};
use crate::parser::current_unix_nanos;
use crate::plan::{
    CompiledExpr, CompiledFilter, CompiledText, build_plan, compile_expr, has_fuzzy,
};
use crate::rank::{MatchRow, sort_matches};
use crate::regex_cache::RegexCache;
use leapsearch_types::fold::fold_bytes_policy;

/// Pinned-snapshot query engine.
#[derive(Debug)]
pub struct QueryEngine {
    snapshot: Arc<IndexSnapshot>,
    derived: DerivedIndex,
    regex_cache: RegexCache,
    next_session_id: AtomicU64,
}

struct EvalOutcome {
    rows: Vec<ResultRow>,
    complete: bool,
    budget_exhausted: bool,
    incomplete_reason: Option<String>,
}

fn parse_with_options(
    query: &str,
    now: i128,
    options: &QueryOptions,
) -> Result<crate::ast::Query, crate::ast::QueryError> {
    crate::parser::parse_query_with_options(
        query,
        now,
        crate::parser::ParseOptions {
            precedence: options.operator_precedence,
            allow_literal_operators: options.allow_literal_operators,
            allow_round_bracket_grouping: options.allow_round_bracket_grouping,
            expand_environment_variables: options.expand_environment_variables,
            whole_filename_wildcards: options.whole_filename_wildcards,
            match_path_with_separator: options.match_path_with_separator,
            backslash_as_separator: options.backslash_as_separator,
        },
    )
}

impl QueryEngine {
    /// Creates an engine over an immutable snapshot, building derived indexes.
    #[must_use]
    pub fn new(snapshot: Arc<IndexSnapshot>) -> Self {
        let derived = DerivedIndex::build(&snapshot);
        Self {
            snapshot,
            derived,
            regex_cache: RegexCache::default(),
            next_session_id: AtomicU64::new(1),
        }
    }

    /// Snapshot pinned by this engine.
    #[must_use]
    pub fn snapshot(&self) -> &Arc<IndexSnapshot> {
        &self.snapshot
    }

    /// Snapshot generation used to tag result pages.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.snapshot.version().0
    }

    /// Starts a query session pinned to this engine's snapshot.
    pub fn start_session(
        self: &Arc<Self>,
        query: &str,
        options: QueryOptions,
    ) -> Result<QuerySession, QueryError> {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let generation = self.generation();
        let page_size = options.clamped_page_size();
        let now = options.now_unix_nanos.unwrap_or_else(current_unix_nanos);
        let parsed = parse_with_options(query, now, &options)?;
        let Some(expr) = parsed.expr.as_ref() else {
            return Ok(QuerySession {
                session_id,
                generation,
                page_size,
                rows: Vec::new(),
                total_matches: 0,
                complete: true,
                budget_exhausted: false,
                incomplete_reason: None,
                explain: vec!["empty query: no results".to_owned()],
                next_page_index: 0,
            });
        };
        let compiled = compile_expr(
            expr,
            options.case_sensitive,
            options.whole_word,
            options.match_diacritics,
            options.whole_filename_wildcards,
            options.fast_ascii_search,
            &self.regex_cache,
        )?;
        let plan = build_plan(
            &compiled,
            &self.derived,
            options.case_sensitive,
            options.match_diacritics,
        );
        let mut explain = plan.explain;
        if let Some(note) =
            self.derived
                .fast_sort_explain(options.sort, options.descending, options.fast_sorts)
        {
            explain.push(note);
        }
        let fuzzy_mode = has_fuzzy(&compiled);
        let deadline = options
            .budget
            .and_then(|budget| Instant::now().checked_add(budget));
        let outcome = self.evaluate(
            &compiled,
            plan.candidate.as_ref(),
            options.case_sensitive,
            fuzzy_mode,
            options.sort,
            options.descending,
            options.fast_sorts,
            &options.run_metadata,
            deadline,
            None,
        );
        let total_matches = outcome.rows.len();
        Ok(QuerySession {
            session_id,
            generation,
            page_size,
            rows: outcome.rows,
            total_matches,
            complete: outcome.complete,
            budget_exhausted: outcome.budget_exhausted,
            incomplete_reason: outcome.incomplete_reason,
            explain,
            next_page_index: 0,
        })
    }

    /// Convenience: evaluates every verified match up to the budget without
    /// paging.
    pub fn search(&self, query: &str, options: QueryOptions) -> Result<QueryResult, QueryError> {
        let cancel = CancelToken::new();
        self.search_all(query, options, &cancel)
    }

    /// Like [`Self::search`] with an explicit cancellation token.
    pub fn search_all(
        &self,
        query: &str,
        options: QueryOptions,
        cancel: &CancelToken,
    ) -> Result<QueryResult, QueryError> {
        let now = options.now_unix_nanos.unwrap_or_else(current_unix_nanos);
        let parsed = parse_with_options(query, now, &options)?;
        let Some(expr) = parsed.expr.as_ref() else {
            return Ok(QueryResult {
                query: parsed,
                rows: Vec::new(),
                total_matches: 0,
                complete: true,
                budget_exhausted: false,
            });
        };
        let compiled = compile_expr(
            expr,
            options.case_sensitive,
            options.whole_word,
            options.match_diacritics,
            options.whole_filename_wildcards,
            options.fast_ascii_search,
            &self.regex_cache,
        )?;
        let plan = build_plan(
            &compiled,
            &self.derived,
            options.case_sensitive,
            options.match_diacritics,
        );
        let fuzzy_mode = has_fuzzy(&compiled);
        let deadline = options
            .budget
            .and_then(|budget| Instant::now().checked_add(budget));
        let outcome = self.evaluate(
            &compiled,
            plan.candidate.as_ref(),
            options.case_sensitive,
            fuzzy_mode,
            options.sort,
            options.descending,
            options.fast_sorts,
            &options.run_metadata,
            deadline,
            Some(cancel),
        );
        let total_matches = outcome.rows.len();
        Ok(QueryResult {
            query: parsed,
            rows: outcome.rows,
            total_matches,
            complete: outcome.complete,
            budget_exhausted: outcome.budget_exhausted,
        })
    }

    /// Returns plan explain notes for a query without executing it.
    pub fn explain(&self, query: &str, options: &QueryOptions) -> Result<Vec<String>, QueryError> {
        let now = options.now_unix_nanos.unwrap_or_else(current_unix_nanos);
        let parsed = parse_with_options(query, now, options)?;
        let Some(expr) = parsed.expr.as_ref() else {
            return Ok(vec!["empty query: no results".to_owned()]);
        };
        let compiled = compile_expr(
            expr,
            options.case_sensitive,
            options.whole_word,
            options.match_diacritics,
            options.whole_filename_wildcards,
            options.fast_ascii_search,
            &self.regex_cache,
        )?;
        let plan = build_plan(
            &compiled,
            &self.derived,
            options.case_sensitive,
            options.match_diacritics,
        );
        let mut explain = plan.explain;
        if let Some(note) =
            self.derived
                .fast_sort_explain(options.sort, options.descending, options.fast_sorts)
        {
            explain.push(note);
        }
        Ok(explain)
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate(
        &self,
        compiled: &CompiledExpr,
        candidate: Option<&PostingList>,
        case_sensitive: bool,
        fuzzy_mode: bool,
        sort: SortKey,
        descending: bool,
        fast_sorts: FastSortPolicy,
        run_metadata: &HashMap<Vec<u8>, RunMeta>,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> EvalOutcome {
        let mut matches: Vec<MatchRow> = Vec::new();
        let mut interrupted: Option<(bool, &'static str)> = None;
        if cancel.is_some_and(CancelToken::is_cancelled) {
            interrupted = Some((false, "cancelled"));
        }
        if interrupted.is_none() {
            if let Some(list) = candidate {
                for (index, id) in list.iter().enumerate() {
                    if let Some(reason) = interruption(index, deadline, cancel) {
                        interrupted = Some(reason);
                        break;
                    }
                    let Some(entry_index) = self
                        .derived
                        .id_to_index
                        .get(id.0 as usize)
                        .copied()
                        .flatten()
                    else {
                        continue;
                    };
                    let entry = &self.derived.entries[entry_index];
                    if let Some(score) = eval_node(compiled, entry, case_sensitive) {
                        matches.push(MatchRow {
                            row: entry.to_row(),
                            fuzzy: score,
                        });
                    }
                }
            } else {
                for (index, entry) in self.derived.entries.iter().enumerate() {
                    if let Some(reason) = interruption(index, deadline, cancel) {
                        interrupted = Some(reason);
                        break;
                    }
                    if let Some(score) = eval_node(compiled, entry, case_sensitive) {
                        matches.push(MatchRow {
                            row: entry.to_row(),
                            fuzzy: score,
                        });
                    }
                }
            }
        }
        let (complete, budget_exhausted, incomplete_reason) = match interrupted {
            Some((budget, reason)) => (false, budget, Some(reason.to_owned())),
            None => (true, false, None),
        };
        if !fuzzy_mode
            && fast_sorts.allows(sort)
            && let Some(ranks) = self.derived.fast_sort_ranks(sort, descending)
        {
            let id_map = &self.derived.id_to_index;
            matches.sort_unstable_by_key(|matched| {
                id_map
                    .get(matched.row.path_id.0 as usize)
                    .copied()
                    .flatten()
                    .and_then(|index| ranks.get(index).copied())
                    .unwrap_or(u32::MAX)
            });
        } else {
            sort_matches(&mut matches, sort, descending, fuzzy_mode, run_metadata);
        }
        let rows = matches.into_iter().map(|matched| matched.row).collect();
        EvalOutcome {
            rows,
            complete,
            budget_exhausted,
            incomplete_reason,
        }
    }
}

fn interruption(
    processed: usize,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
) -> Option<(bool, &'static str)> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Some((false, "cancelled"));
    }
    if processed.is_multiple_of(64)
        && let Some(deadline) = deadline
        && Instant::now() >= deadline
    {
        return Some((true, "time budget exhausted"));
    }
    None
}

fn eval_node(node: &CompiledExpr, entry: &EntryData, case_sensitive: bool) -> Option<FuzzyScore> {
    match node {
        CompiledExpr::And(children) => {
            let mut total = FuzzyScore::default();
            for child in children {
                let score = eval_node(child, entry, case_sensitive)?;
                total.accumulate(&score);
            }
            Some(total)
        }
        CompiledExpr::Or(children) => {
            let mut matched = false;
            let mut total = FuzzyScore::default();
            for child in children {
                if let Some(score) = eval_node(child, entry, case_sensitive) {
                    matched = true;
                    total.accumulate(&score);
                }
            }
            matched.then_some(total)
        }
        CompiledExpr::Not(inner) => {
            if eval_node(inner, entry, case_sensitive).is_some() {
                None
            } else {
                Some(FuzzyScore::default())
            }
        }
        CompiledExpr::Text(text) => eval_text(text, entry, case_sensitive),
        CompiledExpr::Filter(filter) => {
            eval_filter(filter, entry, case_sensitive).then_some(FuzzyScore::default())
        }
    }
}

fn eval_text(text: &CompiledText, entry: &EntryData, case_sensitive: bool) -> Option<FuzzyScore> {
    let raw_target = match text.scope {
        Scope::Name => entry.name.as_slice(),
        Scope::Path => entry.path.as_slice(),
    };
    let folded_target = match text.scope {
        Scope::Name => entry.folded_name_for(text.match_diacritics, text.fast_ascii_search),
        Scope::Path => entry.folded_path_for(text.match_diacritics, text.fast_ascii_search),
    };
    let case_target = if case_sensitive {
        raw_target
    } else {
        folded_target
    };
    let valid_utf8 = match text.scope {
        Scope::Name => entry.name_valid_utf8,
        Scope::Path => entry.path_valid_utf8,
    };
    match text.mode {
        TextMode::Substring => {
            if text.whole_word {
                contains_whole_word(case_target, &text.folded_pattern)
                    .then_some(FuzzyScore::default())
            } else {
                contains_folded(case_target, &text.folded_pattern).then_some(FuzzyScore::default())
            }
        }
        TextMode::Prefix => {
            if text.whole_word {
                starts_with_whole_word(case_target, &text.folded_pattern)
                    .then_some(FuzzyScore::default())
            } else {
                starts_with_folded(case_target, &text.folded_pattern)
                    .then_some(FuzzyScore::default())
            }
        }
        TextMode::Regex => {
            let regex = if valid_utf8 {
                text.regex_valid.as_deref()
            } else {
                text.regex_invalid.as_deref()
            }?;
            regex.is_match(raw_target).then_some(FuzzyScore::default())
        }
        TextMode::Wildcard => {
            wildcard_match(&text.folded_pattern, case_target, text.wildcard_whole)
                .then_some(FuzzyScore::default())
        }
        TextMode::Fuzzy => {
            if valid_utf8 && let Some(pattern_chars) = text.fuzzy_chars.as_deref() {
                let text_str = std::str::from_utf8(case_target).ok()?;
                let entry_chars: Vec<char> = text_str.chars().collect();
                match_chars(pattern_chars, &entry_chars)
            } else if !valid_utf8 {
                match_bytes(&text.fuzzy_bytes, case_target)
            } else {
                // Valid UTF-8 entry but raw-byte (invalid UTF-8) query pattern.
                let target = if case_sensitive {
                    raw_target.to_vec()
                } else if text.fast_ascii_search {
                    fold_bytes_policy(raw_target, false, text.match_diacritics)
                } else {
                    crate::derived::fold_bytes_canonical(raw_target, text.match_diacritics)
                };
                match_bytes(&text.fuzzy_bytes, &target)
            }
        }
    }
}

fn wildcard_match(pattern: &[u8], text: &[u8], whole: bool) -> bool {
    if whole {
        return wildcard_match_at(pattern, text, true);
    }
    (0..=text.len()).any(|start| wildcard_match_at(pattern, &text[start..], false))
}

fn wildcard_match_at(pattern: &[u8], text: &[u8], must_consume_all: bool) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    loop {
        if pi == pattern.len() {
            return !must_consume_all || ti == text.len();
        }
        if pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
            continue;
        }
        if ti < text.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
            continue;
        }
        if let Some(star_pos) = star
            && mark < text.len()
        {
            mark += 1;
            ti = mark;
            pi = star_pos + 1;
            continue;
        }
        return false;
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn char_before(bytes: &[u8], index: usize) -> Option<char> {
    if index == 0 {
        return None;
    }
    for back in 1..=4usize.min(index) {
        let start = index - back;
        if let Ok(text) = std::str::from_utf8(&bytes[start..index]) {
            let mut chars = text.chars();
            if let Some(ch) = chars.next()
                && chars.next().is_none()
                && ch.len_utf8() == back
            {
                return Some(ch);
            }
        }
    }
    None
}

fn char_after(bytes: &[u8], index: usize) -> Option<char> {
    if index >= bytes.len() {
        return None;
    }
    for len in 1..=4usize.min(bytes.len() - index) {
        if let Ok(text) = std::str::from_utf8(&bytes[index..index + len]) {
            let mut chars = text.chars();
            if let Some(ch) = chars.next()
                && chars.next().is_none()
                && ch.len_utf8() == len
            {
                return Some(ch);
            }
        }
    }
    None
}

fn boundary_char(bytes: &[u8], index: usize, before: bool) -> Option<char> {
    let ch = if before {
        char_before(bytes, index)
    } else {
        char_after(bytes, index)
    };
    if ch.is_some() {
        return ch;
    }
    let raw_index = if before { index.checked_sub(1)? } else { index };
    let byte = *bytes.get(raw_index)?;
    Some(if byte.is_ascii() {
        byte as char
    } else {
        '\u{fffd}'
    })
}

fn has_word_boundaries(target: &[u8], start: usize, end: usize) -> bool {
    let left =
        boundary_char(target, start, true).is_none_or(|ch| !is_word_char(ch) || ch == '\u{fffd}');
    let right =
        boundary_char(target, end, false).is_none_or(|ch| !is_word_char(ch) || ch == '\u{fffd}');
    left && right
}

fn contains_whole_word(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let mut offset = 0;
    while offset + needle.len() <= haystack.len() {
        let Some(pos) = haystack[offset..]
            .windows(needle.len())
            .position(|window| window == needle)
        else {
            return false;
        };
        let start = offset + pos;
        let end = start + needle.len();
        if has_word_boundaries(haystack, start, end) {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn starts_with_whole_word(haystack: &[u8], prefix: &[u8]) -> bool {
    if !haystack.starts_with(prefix) {
        return false;
    }
    has_word_boundaries(haystack, 0, prefix.len())
}

fn eval_filter(filter: &CompiledFilter, entry: &EntryData, case_sensitive: bool) -> bool {
    match filter {
        CompiledFilter::Ext(items) => {
            let ext = if case_sensitive {
                entry.raw_ext.as_deref()
            } else {
                entry.folded_ext.as_deref()
            };
            ext.is_some_and(|ext| items.iter().any(|item| item.as_slice() == ext))
        }
        CompiledFilter::Kind(kinds) => kinds.contains(&entry.kind),
        CompiledFilter::Size(spec) => entry
            .size
            .is_some_and(|value| spec.op.matches(i128::from(value))),
        CompiledFilter::Mtime(spec) => entry
            .mtime_nanos
            .is_some_and(|value| spec.op.matches(value)),
        CompiledFilter::Ctime(spec) => entry
            .ctime_nanos
            .is_some_and(|value| spec.op.matches(value)),
        CompiledFilter::Uid(spec) => entry
            .uid
            .is_some_and(|value| spec.op.matches(i128::from(value))),
        CompiledFilter::Gid(spec) => entry
            .gid
            .is_some_and(|value| spec.op.matches(i128::from(value))),
    }
}

/// A paged query cursor pinned to one snapshot generation.
#[derive(Debug)]
pub struct QuerySession {
    session_id: u64,
    generation: u64,
    page_size: usize,
    rows: Vec<ResultRow>,
    total_matches: usize,
    complete: bool,
    budget_exhausted: bool,
    incomplete_reason: Option<String>,
    explain: Vec<String>,
    next_page_index: usize,
}

impl QuerySession {
    /// Session identifier, unique per engine.
    #[must_use]
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Snapshot generation pinned by this session.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Number of verified matches known to the session.
    #[must_use]
    pub fn total_matches(&self) -> usize {
        self.total_matches
    }

    /// Clamped page size.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Number of pages covering the verified matches.
    #[must_use]
    pub fn page_count(&self) -> usize {
        if self.total_matches == 0 {
            0
        } else {
            self.total_matches.div_ceil(self.page_size)
        }
    }

    /// Executes one page by index. Out-of-range indices return a
    /// [`QueryError`] (except page 0 of an empty result set, which returns an
    /// empty complete page).
    pub fn execute_page(
        &mut self,
        page_index: usize,
        cancel: &CancelToken,
    ) -> Result<ResultPage, QueryError> {
        let started = Instant::now();
        if cancel.is_cancelled() {
            self.next_page_index = page_index.saturating_add(1);
            return Ok(ResultPage {
                session_id: self.session_id,
                generation: self.generation,
                page_index,
                page_size: self.page_size,
                rows: Vec::new(),
                total_matches: self.total_matches,
                total_estimate: self.total_matches,
                complete: false,
                budget_exhausted: false,
                incomplete_reason: Some("cancelled".to_owned()),
                elapsed: started.elapsed(),
            });
        }
        if self.total_matches == 0 {
            if page_index != 0 {
                return Err(QueryError::new(
                    format!("page index {page_index} out of range (no pages)"),
                    0..0,
                ));
            }
            self.next_page_index = 1;
            return Ok(ResultPage {
                session_id: self.session_id,
                generation: self.generation,
                page_index,
                page_size: self.page_size,
                rows: Vec::new(),
                total_matches: 0,
                total_estimate: 0,
                complete: self.complete,
                budget_exhausted: self.budget_exhausted,
                incomplete_reason: self.incomplete_reason.clone(),
                elapsed: started.elapsed(),
            });
        }
        let page_count = self.page_count();
        if page_index >= page_count {
            return Err(QueryError::new(
                format!("page index {page_index} out of range (page_count {page_count})"),
                0..0,
            ));
        }
        let start = page_index
            .checked_mul(self.page_size)
            .ok_or_else(|| QueryError::new("page offset overflow", 0..0))?;
        let end = start.saturating_add(self.page_size).min(self.total_matches);
        let rows = self.rows[start..end].to_vec();
        self.next_page_index = page_index.saturating_add(1);
        Ok(ResultPage {
            session_id: self.session_id,
            generation: self.generation,
            page_index,
            page_size: self.page_size,
            rows,
            total_matches: self.total_matches,
            total_estimate: self.total_matches,
            complete: self.complete,
            budget_exhausted: self.budget_exhausted,
            incomplete_reason: self.incomplete_reason.clone(),
            elapsed: started.elapsed(),
        })
    }

    /// Returns the next sequential page.
    pub fn next_page(&mut self, cancel: &CancelToken) -> Result<ResultPage, QueryError> {
        let index = self.next_page_index;
        if self.total_matches == 0 {
            if index > 0 {
                return Err(QueryError::new("no more pages", 0..0));
            }
        } else if index >= self.page_count() {
            return Err(QueryError::new("no more pages", 0..0));
        }
        self.execute_page(index, cancel)
    }

    /// Chosen candidate sources and estimated sizes (no user paths).
    #[must_use]
    pub fn parse_plan_explain(&self) -> Vec<String> {
        self.explain.clone()
    }
}

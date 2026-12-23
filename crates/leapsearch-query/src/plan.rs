//! Query compilation, planning and explain notes.

use std::ops::Bound;
use std::sync::Arc;

use crate::derived::fold_bytes_canonical;
use leapsearch_index::{PostingList, SortedColumn};
use leapsearch_types::fold::{ascii_fold_bytes, fold_bytes, fold_bytes_policy, is_valid_utf8};
use regex::bytes::Regex;

use crate::ast::{Expr, Filter, QueryError, RangeSpec, Scope, TextMode, TextTerm};
use crate::derived::DerivedIndex;
use crate::regex_cache::RegexCache;

/// Compiled text leaf: pre-folded pattern and cached regexes.
#[derive(Debug)]
pub(crate) struct CompiledText {
    pub scope: Scope,
    pub mode: TextMode,
    pub whole_word: bool,
    pub match_diacritics: bool,
    pub fast_ascii_search: bool,
    pub wildcard_whole: bool,
    pub folded_pattern: Vec<u8>,
    pub fuzzy_chars: Option<Vec<char>>,
    pub fuzzy_bytes: Vec<u8>,
    pub regex_valid: Option<Arc<Regex>>,
    pub regex_invalid: Option<Arc<Regex>>,
}

/// Compiled filter leaf; extension values are pre-folded for the session's
/// case policy.
#[derive(Debug)]
pub(crate) enum CompiledFilter {
    Ext(Vec<Vec<u8>>),
    Kind(Vec<leapsearch_types::FileKind>),
    Size(RangeSpec),
    Mtime(RangeSpec),
    Ctime(RangeSpec),
    Uid(RangeSpec),
    Gid(RangeSpec),
}

/// Compiled expression tree used for exact evaluation.
#[derive(Debug)]
pub(crate) enum CompiledExpr {
    And(Vec<CompiledExpr>),
    Or(Vec<CompiledExpr>),
    Not(Box<CompiledExpr>),
    Text(CompiledText),
    Filter(CompiledFilter),
}

/// Resolved candidate source plus human-readable explain notes.
#[derive(Debug)]
pub(crate) struct PlanInfo {
    pub candidate: Option<PostingList>,
    pub explain: Vec<String>,
}

/// Compiles an AST into prepared leaves for one session's case policy.
pub(crate) fn compile_expr(
    expr: &Expr,
    case_sensitive: bool,
    whole_word: bool,
    match_diacritics: bool,
    whole_filename_wildcards: bool,
    fast_ascii_search: bool,
    regex_cache: &RegexCache,
) -> Result<CompiledExpr, QueryError> {
    match expr {
        Expr::And(children) => {
            let mut compiled = Vec::with_capacity(children.len());
            for child in children {
                compiled.push(compile_expr(
                    child,
                    case_sensitive,
                    whole_word,
                    match_diacritics,
                    whole_filename_wildcards,
                    fast_ascii_search,
                    regex_cache,
                )?);
            }
            Ok(CompiledExpr::And(compiled))
        }
        Expr::Or(children) => {
            let mut compiled = Vec::with_capacity(children.len());
            for child in children {
                compiled.push(compile_expr(
                    child,
                    case_sensitive,
                    whole_word,
                    match_diacritics,
                    whole_filename_wildcards,
                    fast_ascii_search,
                    regex_cache,
                )?);
            }
            Ok(CompiledExpr::Or(compiled))
        }
        Expr::Not(inner) => Ok(CompiledExpr::Not(Box::new(compile_expr(
            inner,
            case_sensitive,
            whole_word,
            match_diacritics,
            whole_filename_wildcards,
            fast_ascii_search,
            regex_cache,
        )?))),
        Expr::Text(term) => Ok(CompiledExpr::Text(compile_text(
            term,
            case_sensitive,
            whole_word,
            match_diacritics,
            whole_filename_wildcards,
            fast_ascii_search,
            regex_cache,
        )?)),
        Expr::Filter(filter) => Ok(CompiledExpr::Filter(match filter {
            Filter::Ext(items) => CompiledFilter::Ext(
                items
                    .iter()
                    .map(|item| fold_bytes(item, case_sensitive))
                    .collect(),
            ),
            Filter::Kind(kinds) => CompiledFilter::Kind(kinds.clone()),
            Filter::Size(spec) => CompiledFilter::Size(spec.clone()),
            Filter::Mtime(spec) => CompiledFilter::Mtime(spec.clone()),
            Filter::Ctime(spec) => CompiledFilter::Ctime(spec.clone()),
            Filter::Uid(spec) => CompiledFilter::Uid(spec.clone()),
            Filter::Gid(spec) => CompiledFilter::Gid(spec.clone()),
        })),
    }
}

fn compile_text(
    term: &TextTerm,
    case_sensitive: bool,
    whole_word: bool,
    match_diacritics: bool,
    whole_filename_wildcards: bool,
    fast_ascii_search: bool,
    regex_cache: &RegexCache,
) -> Result<CompiledText, QueryError> {
    let folded_pattern = if case_sensitive {
        term.pattern.clone()
    } else if fast_ascii_search {
        fold_bytes_policy(&term.pattern, false, match_diacritics)
    } else {
        fold_bytes_canonical(&term.pattern, match_diacritics)
    };
    let pattern_valid = is_valid_utf8(&term.pattern);
    let fuzzy_chars = if term.mode == TextMode::Fuzzy && pattern_valid {
        std::str::from_utf8(&folded_pattern)
            .ok()
            .map(|text| text.chars().collect())
    } else {
        None
    };
    let fuzzy_bytes = if case_sensitive {
        term.pattern.clone()
    } else if match_diacritics {
        ascii_fold_bytes(&term.pattern)
    } else {
        fold_bytes_policy(&term.pattern, false, false)
    };
    let (regex_valid, regex_invalid) = if term.mode == TextMode::Regex {
        let valid = regex_cache
            .get_or_compile(&term.pattern, case_sensitive, true)
            .map_err(|message| {
                QueryError::new(format!("invalid regex: {message}"), 0..term.pattern.len())
            })?;
        let invalid = regex_cache
            .get_or_compile(&term.pattern, case_sensitive, false)
            .ok();
        (Some(valid), invalid)
    } else {
        (None, None)
    };
    Ok(CompiledText {
        scope: term.scope,
        mode: term.mode,
        whole_word,
        match_diacritics,
        fast_ascii_search,
        wildcard_whole: whole_filename_wildcards,
        folded_pattern,
        fuzzy_chars,
        fuzzy_bytes,
        regex_valid,
        regex_invalid,
    })
}

/// Returns whether any leaf in the compiled tree is a fuzzy text term.
pub(crate) fn has_fuzzy(node: &CompiledExpr) -> bool {
    match node {
        CompiledExpr::And(children) | CompiledExpr::Or(children) => children.iter().any(has_fuzzy),
        CompiledExpr::Not(inner) => has_fuzzy(inner),
        CompiledExpr::Text(text) => text.mode == TextMode::Fuzzy,
        CompiledExpr::Filter(_) => false,
    }
}

/// Builds candidate sources and explain notes for a compiled expression.
pub(crate) fn build_plan(
    node: &CompiledExpr,
    index: &DerivedIndex,
    case_sensitive: bool,
    match_diacritics: bool,
) -> PlanInfo {
    let (candidate, mut explain, _) = plan_node(node, index, case_sensitive, match_diacritics);
    if candidate.is_none() {
        explain.push(format!(
            "candidate domain: full scan of {} entries",
            index.entries.len()
        ));
    }
    PlanInfo { candidate, explain }
}

fn plan_node(
    node: &CompiledExpr,
    index: &DerivedIndex,
    case_sensitive: bool,
    match_diacritics: bool,
) -> (Option<PostingList>, Vec<String>, usize) {
    let domain = index.entries.len();
    match node {
        CompiledExpr::Text(text) => {
            let scope_label = match text.scope {
                Scope::Name => "name",
                Scope::Path => "path",
            };
            let indexes_safe = case_sensitive || match_diacritics;
            let (candidate, mut notes, estimate) = match text.mode {
                TextMode::Substring => {
                    if indexes_safe && text.folded_pattern.len() >= 3 {
                        let trigram = match text.scope {
                            Scope::Name => index.trigram_name(case_sensitive),
                            Scope::Path => index.trigram_path(case_sensitive),
                        };
                        let candidates =
                            trigram.candidates(&text.folded_pattern).unwrap_or_default();
                        let estimate = candidates.len();
                        let note = format!(
                            "{scope_label} substring trigram postings -> estimated {estimate}"
                        );
                        (Some(candidates), vec![note], estimate)
                    } else {
                        let note = format!(
                            "{scope_label} substring full scan -> estimated {domain} (fold policy)"
                        );
                        (None, vec![note], domain)
                    }
                }
                TextMode::Prefix => {
                    if indexes_safe {
                        let prefix_index = match text.scope {
                            Scope::Name => index.prefix_name(case_sensitive),
                            Scope::Path => index.prefix_path(case_sensitive),
                        };
                        let candidates = prefix_index.range_prefix(&text.folded_pattern);
                        let estimate = candidates.len();
                        let note = format!(
                            "{scope_label} prefix sorted key range -> estimated {estimate}"
                        );
                        (Some(candidates), vec![note], estimate)
                    } else {
                        let note = format!(
                            "{scope_label} prefix full scan -> estimated {domain} (fold policy)"
                        );
                        (None, vec![note], domain)
                    }
                }
                TextMode::Regex => {
                    let note = format!("{scope_label} regex -> full scan estimated {domain}");
                    (None, vec![note], domain)
                }
                TextMode::Fuzzy => {
                    let note = format!("{scope_label} fuzzy -> full scan estimated {domain}");
                    (None, vec![note], domain)
                }
                TextMode::Wildcard => {
                    let note = format!("{scope_label} wildcard -> full scan estimated {domain}");
                    (None, vec![note], domain)
                }
            };
            if !text.fast_ascii_search {
                let suffix = " (fast ASCII disabled: canonical Unicode folding)";
                for note in &mut notes {
                    note.push_str(suffix);
                }
            }
            (candidate, notes, estimate)
        }
        CompiledExpr::Filter(filter) => {
            if let CompiledFilter::Kind(kinds) = filter {
                let mut note = format!("kind filter -> full scan estimated {domain}");
                note.push_str(&format!(" ({} kinds)", kinds.len()));
                return (None, vec![note], domain);
            }
            let (candidates, note) = match filter {
                CompiledFilter::Kind(_) => unreachable!("handled above"),
                CompiledFilter::Ext(items) => {
                    let mut union = PostingList::new();
                    for item in items {
                        if let Some(list) = index.ext(case_sensitive).get(item) {
                            union = union.union(list);
                        }
                    }
                    let estimate = union.len();
                    (
                        union,
                        format!(
                            "ext postings union of {} extension values -> estimated {estimate}",
                            items.len()
                        ),
                    )
                }
                CompiledFilter::Size(spec) => {
                    let list = column_candidates(&index.size_col, spec);
                    let estimate = list.len();
                    (list, format!("size sorted column -> estimated {estimate}"))
                }
                CompiledFilter::Mtime(spec) => {
                    let list = column_candidates(&index.mtime_col, spec);
                    let estimate = list.len();
                    (list, format!("mtime sorted column -> estimated {estimate}"))
                }
                CompiledFilter::Ctime(spec) => {
                    let list = column_candidates(&index.ctime_col, spec);
                    let estimate = list.len();
                    (list, format!("ctime sorted column -> estimated {estimate}"))
                }
                CompiledFilter::Uid(spec) => {
                    let list = column_candidates(&index.uid_col, spec);
                    let estimate = list.len();
                    (list, format!("uid sorted column -> estimated {estimate}"))
                }
                CompiledFilter::Gid(spec) => {
                    let list = column_candidates(&index.gid_col, spec);
                    let estimate = list.len();
                    (list, format!("gid sorted column -> estimated {estimate}"))
                }
            };
            let estimate = candidates.len();
            (Some(candidates), vec![note], estimate)
        }
        CompiledExpr::And(children) => {
            let mut notes = Vec::new();
            let mut intersection: Option<PostingList> = None;
            let mut estimates = Vec::new();
            for child in children {
                let (candidate, mut child_notes, estimate) =
                    plan_node(child, index, case_sensitive, match_diacritics);
                notes.append(&mut child_notes);
                estimates.push(estimate);
                if let Some(list) = candidate {
                    let Some(acc) = intersection.as_ref() else {
                        intersection = Some(list);
                        continue;
                    };
                    if acc.is_empty() {
                        continue;
                    }
                    intersection = Some(acc.intersect(&list));
                }
            }
            let estimate = intersection.as_ref().map_or(domain, PostingList::len);
            if estimates.len() > 1 {
                notes.push(format!(
                    "AND intersection of prunable children -> estimated {estimate}"
                ));
            }
            (intersection, notes, estimate)
        }
        CompiledExpr::Or(children) => {
            let mut notes = Vec::new();
            let mut lists = Vec::new();
            let mut has_full_scan = false;
            for child in children {
                let (candidate, mut child_notes, _) =
                    plan_node(child, index, case_sensitive, match_diacritics);
                notes.append(&mut child_notes);
                match candidate {
                    Some(list) => lists.push(list),
                    None => has_full_scan = true,
                }
            }
            if has_full_scan {
                notes.push(format!(
                    "OR includes full-scan branch -> full scan estimated {domain}"
                ));
                (None, notes, domain)
            } else {
                let mut union = PostingList::new();
                for list in &lists {
                    union = union.union(list);
                }
                let estimate = union.len();
                notes.push(format!(
                    "OR union of {} candidate sets -> estimated {estimate}",
                    lists.len()
                ));
                (Some(union), notes, estimate)
            }
        }
        CompiledExpr::Not(_) => {
            let note = format!("NOT -> complement filter over full domain estimated {domain}");
            (None, vec![note], domain)
        }
    }
}

fn column_candidates(column: &SortedColumn, spec: &RangeSpec) -> PostingList {
    use crate::ast::RangeOp;
    match &spec.op {
        RangeOp::Eq(v) => column.eq(*v),
        RangeOp::Gt(v) => column.gt(*v),
        RangeOp::Ge(v) => column.ge(*v),
        RangeOp::Lt(v) => column.lt(*v),
        RangeOp::Le(v) => column.le(*v),
        RangeOp::Range { lo, hi } => column.range(
            lo.map_or(Bound::Unbounded, Bound::Included),
            hi.map_or(Bound::Unbounded, Bound::Included),
        ),
    }
}

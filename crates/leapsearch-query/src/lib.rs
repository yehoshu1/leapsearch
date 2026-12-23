//! Query grammar, planning, matching, ranking and paging.
//!
//! The public API is re-exported at the crate root: [`parse_query`],
//! [`Query`], [`QueryEngine`], [`QuerySession`], [`QueryOptions`],
//! [`ResultRow`], [`ResultPage`], [`QueryResult`] and [`QueryError`].

pub mod ast;
pub mod execute;
pub mod fuzzy;
pub mod lexer;
pub mod page;
pub mod parser;
pub mod plan;
pub mod rank;
pub mod regex_cache;
pub mod unicode;

mod derived;

pub use ast::{
    Expr, Filter, OperatorPrecedence, Query, QueryError, RangeOp, RangeSpec, Scope, TextMode,
    TextTerm,
};
pub use execute::{QueryEngine, QuerySession};
pub use fuzzy::{FuzzyScore, fuzzy_match};
pub use page::{
    DEFAULT_BUDGET, DEFAULT_PAGE_SIZE, FastSortPolicy, MAX_PAGE_SIZE, QueryOptions, QueryResult,
    ResultPage, ResultRow, RunMeta, SortKey,
};
pub use parser::{
    ParseOptions, parse_query, parse_query_at, parse_query_with_options,
    parse_query_with_precedence,
};
pub use regex_cache::RegexCache;

/// Extension bytes of a filename without the leading dot.
#[must_use]
pub fn extension_of_pub(name: &[u8]) -> Option<Vec<u8>> {
    rank::extension_of(name).map(<[u8]>::to_vec)
}

/// Coarse type category used for Type sorting.
#[must_use]
pub fn type_category_pub(kind: leapsearch_types::FileKind, name: &[u8]) -> Vec<u8> {
    rank::type_category(kind, name, false)
}

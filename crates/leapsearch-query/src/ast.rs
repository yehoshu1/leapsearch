//! Typed query AST and parser error type.

use std::fmt;
use std::ops::Range;

/// Operator precedence for mixed AND/OR expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OperatorPrecedence {
    /// AND binds tighter than OR (leapsearch default).
    #[default]
    AndThenOr,
    /// OR binds tighter than AND (Everything default).
    OrThenAnd,
}

/// A parsed query together with the original input text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// `None` for an empty or whitespace-only query.
    pub expr: Option<Expr>,
    /// Original query text as supplied by the caller.
    pub original: String,
}

/// Boolean/text/filter expression tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Text(TextTerm),
    Filter(Filter),
}

/// Which name representation a text term matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Filename only.
    Name,
    /// Full absolute path bytes.
    Path,
}

/// Text matching mode for a [`TextTerm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextMode {
    Substring,
    Prefix,
    Regex,
    Fuzzy,
    /// Glob pattern with `*` and `?` wildcards.
    Wildcard,
}

/// One text matching leaf. `pattern` holds the raw bytes after query-level
/// unescaping (for regex terms, the regex syntax text with backslashes kept).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TextTerm {
    pub scope: Scope,
    pub mode: TextMode,
    pub pattern: Vec<u8>,
}

/// Metadata filter leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    /// Extension list (OR); items are stored without a leading dot.
    Ext(Vec<Vec<u8>>),
    /// File kind list (OR).
    Kind(Vec<leapsearch_types::FileKind>),
    Size(RangeSpec),
    Mtime(RangeSpec),
    Ctime(RangeSpec),
    Uid(RangeSpec),
    Gid(RangeSpec),
}

/// Numeric or timestamp range specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeSpec {
    pub op: RangeOp,
}

/// Comparison or inclusive range operation over `i128` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeOp {
    Eq(i128),
    Gt(i128),
    Ge(i128),
    Lt(i128),
    Le(i128),
    /// Inclusive range; `None` means unbounded on that side.
    Range {
        lo: Option<i128>,
        hi: Option<i128>,
    },
}

impl RangeOp {
    /// Evaluates the operation against one value.
    #[must_use]
    pub fn matches(&self, value: i128) -> bool {
        match self {
            Self::Eq(v) => value == *v,
            Self::Gt(v) => value > *v,
            Self::Ge(v) => value >= *v,
            Self::Lt(v) => value < *v,
            Self::Le(v) => value <= *v,
            Self::Range { lo, hi } => {
                lo.is_none_or(|bound| value >= bound) && hi.is_none_or(|bound| value <= bound)
            }
        }
    }
}

/// Parse or compile error with a byte span into the original query text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub message: String,
    pub span: Range<usize>,
}

impl QueryError {
    /// Creates an error with a message and byte span.
    #[must_use]
    pub fn new(message: impl Into<String>, span: Range<usize>) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (at bytes {}..{})",
            self.message, self.span.start, self.span.end
        )
    }
}

impl std::error::Error for QueryError {}

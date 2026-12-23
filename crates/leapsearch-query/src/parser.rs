//! Query parser: lexing-aware recursive descent with byte spans.

use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ast::{
    Expr, Filter, OperatorPrecedence, Query, QueryError, RangeOp, RangeSpec, Scope, TextMode,
    TextTerm,
};
use crate::lexer::{hex_pair, is_term_delimiter_char};
use crate::regex_cache::compile_bounded;

/// Current wall-clock time as nanoseconds since the Unix epoch.
#[must_use]
pub(crate) fn current_unix_nanos() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    }
}

/// Parses query text using the current wall clock as the `now` anchor.
///
/// Regex syntax is validated here so compile errors carry a precise byte span
/// over the pattern.
pub fn parse_query(input: &str) -> Result<Query, QueryError> {
    parse_query_at(input, current_unix_nanos())
}

/// Parses query text with an explicit `now` anchor in Unix nanoseconds.
///
/// Used by sessions so `now±...` time filters resolve against one captured
/// timestamp for the whole session.
pub fn parse_query_at(input: &str, now_unix_nanos: i128) -> Result<Query, QueryError> {
    parse_query_with_precedence(input, now_unix_nanos, OperatorPrecedence::AndThenOr)
}

/// Parses query text with an explicit `now` anchor and AND/OR precedence.
pub fn parse_query_with_precedence(
    input: &str,
    now_unix_nanos: i128,
    precedence: OperatorPrecedence,
) -> Result<Query, QueryError> {
    parse_query_with_options(
        input,
        now_unix_nanos,
        ParseOptions {
            precedence,
            allow_literal_operators: false,
            allow_round_bracket_grouping: true,
            expand_environment_variables: false,
            whole_filename_wildcards: true,
            match_path_with_separator: false,
            backslash_as_separator: false,
        },
    )
}

/// Parser-facing subset of query options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    pub precedence: OperatorPrecedence,
    pub allow_literal_operators: bool,
    pub allow_round_bracket_grouping: bool,
    pub expand_environment_variables: bool,
    pub whole_filename_wildcards: bool,
    pub match_path_with_separator: bool,
    /// Treat unescaped backslashes in plain/wildcard terms as `/` separators.
    pub backslash_as_separator: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            precedence: OperatorPrecedence::AndThenOr,
            allow_literal_operators: false,
            allow_round_bracket_grouping: true,
            expand_environment_variables: false,
            whole_filename_wildcards: true,
            match_path_with_separator: true,
            backslash_as_separator: false,
        }
    }
}

/// Parses query text with the full feature flag set used by the app.
pub fn parse_query_with_options(
    input: &str,
    now_unix_nanos: i128,
    options: ParseOptions,
) -> Result<Query, QueryError> {
    let expanded = options
        .expand_environment_variables
        .then(|| expand_environment_variables(input));
    let base = expanded.as_deref().unwrap_or(input);
    let escaped = (!options.allow_round_bracket_grouping).then(|| escape_grouping_chars(base));
    let parsed_input = escaped.as_deref().unwrap_or(base);
    let mut parser = Parser {
        input: parsed_input,
        pos: 0,
        now_unix_nanos,
        precedence: options.precedence,
        allow_literal_operators: options.allow_literal_operators,
        whole_filename_wildcards: options.whole_filename_wildcards,
        match_path_with_separator: options.match_path_with_separator,
        backslash_as_separator: options.backslash_as_separator,
    };
    let expr = parser.parse_top()?;
    Ok(Query {
        expr,
        original: base.to_owned(),
    })
}

fn escape_grouping_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        match ch {
            '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Expands `$VAR` / `${VAR}` from the environment, leaving unknown
/// variables and escaped dollar signs unchanged.
fn expand_environment_variables(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push('\\');
            let ch = input[i + 1..].chars().next().unwrap_or('\\');
            out.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        if bytes[i] == b'$' {
            if bytes.get(i + 1) == Some(&b'{')
                && let Some(close_rel) = input[i + 2..].find('}')
            {
                let name = &input[i + 2..i + 2 + close_rel];
                if is_env_name(name)
                    && let Ok(value) = std::env::var(name)
                {
                    out.push_str(&value);
                    i += 2 + close_rel + 1;
                    continue;
                }
            } else if i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
            {
                let mut end = i + 2;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                let name = &input[i + 1..end];
                if let Ok(value) = std::env::var(name) {
                    out.push_str(&value);
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('$');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefixKind {
    Default,
    Name,
    Path,
    Regex,
    RegexName,
    RegexPath,
    Fuzzy,
    FuzzyName,
    FuzzyPath,
    Ext,
    Kind,
    Size,
    Mtime,
    Ctime,
    Uid,
    Gid,
}

const PREFIXES: &[(&str, PrefixKind)] = &[
    ("name:fuzzy:", PrefixKind::FuzzyName),
    ("path:fuzzy:", PrefixKind::FuzzyPath),
    ("name:re:", PrefixKind::RegexName),
    ("path:re:", PrefixKind::RegexPath),
    ("fuzzy:", PrefixKind::Fuzzy),
    ("name:", PrefixKind::Name),
    ("path:", PrefixKind::Path),
    ("ext:", PrefixKind::Ext),
    ("kind:", PrefixKind::Kind),
    ("size:", PrefixKind::Size),
    ("mtime:", PrefixKind::Mtime),
    ("ctime:", PrefixKind::Ctime),
    ("re:", PrefixKind::Regex),
    ("uid:", PrefixKind::Uid),
    ("gid:", PrefixKind::Gid),
];

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    now_unix_nanos: i128,
    precedence: OperatorPrecedence,
    allow_literal_operators: bool,
    whole_filename_wildcards: bool,
    match_path_with_separator: bool,
    backslash_as_separator: bool,
}

struct ParsedPattern {
    bytes: Vec<u8>,
    span: Range<usize>,
    trailing_star_unescaped: bool,
    has_wildcards: bool,
}

impl<'a> Parser<'a> {
    fn peek_char(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek_char() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn at_keyword(&self, keyword: &str) -> bool {
        if self.allow_literal_operators && matches!(keyword, "AND" | "OR" | "NOT") {
            return false;
        }
        let rest = &self.input[self.pos..];
        let Some(after) = rest.strip_prefix(keyword) else {
            return false;
        };
        match after.chars().next() {
            None => true,
            Some(ch) => ch.is_whitespace() || ch == '(' || ch == ')' || ch == '"',
        }
    }

    fn parse_top(&mut self) -> Result<Option<Expr>, QueryError> {
        self.skip_ws();
        if self.pos >= self.input.len() {
            return Ok(None);
        }
        let expr = self.parse_expression()?;
        self.skip_ws();
        if self.pos < self.input.len() {
            let start = self.pos;
            let ch = self
                .peek_char()
                .expect("position below input length implies a char");
            let end = start + ch.len_utf8();
            if ch == ')' {
                return Err(QueryError::new("unmatched ')'", start..end));
            }
            return Err(QueryError::new(
                format!("unexpected character {ch:?}"),
                start..end,
            ));
        }
        Ok(Some(expr))
    }

    fn parse_expression(&mut self) -> Result<Expr, QueryError> {
        match self.precedence {
            OperatorPrecedence::AndThenOr => self.parse_or(),
            OperatorPrecedence::OrThenAnd => self.parse_and_of_or(),
        }
    }

    /// OR binds tighter than AND: `a OR b c` parses as `(a OR b) AND c`.
    fn parse_and_of_or(&mut self) -> Result<Expr, QueryError> {
        let first = self.parse_or_of_and()?;
        let mut items = vec![first];
        loop {
            self.skip_ws();
            if self.pos >= self.input.len() || self.peek_char() == Some(')') {
                break;
            }
            if self.at_keyword("AND") {
                let op_start = self.pos;
                self.pos += 3;
                self.skip_ws();
                if self.pos >= self.input.len()
                    || self.peek_char() == Some(')')
                    || self.at_keyword("AND")
                    || self.at_keyword("OR")
                {
                    return Err(QueryError::new(
                        "expected expression after AND",
                        op_start..op_start + 3,
                    ));
                }
                items.push(self.parse_or_of_and()?);
            } else if self.at_keyword("OR") {
                // Handled inside parse_or_of_and; a leading OR is an error.
                let op_start = self.pos;
                self.pos += 2;
                self.skip_ws();
                if self.pos >= self.input.len()
                    || self.peek_char() == Some(')')
                    || self.at_keyword("AND")
                    || self.at_keyword("OR")
                {
                    return Err(QueryError::new(
                        "expected expression after OR",
                        op_start..op_start + 2,
                    ));
                }
                items.push(self.parse_or_of_and()?);
            } else {
                items.push(self.parse_or_of_and()?);
            }
        }
        Ok(make_and(items))
    }

    fn parse_or_of_and(&mut self) -> Result<Expr, QueryError> {
        let first = self.parse_unary()?;
        let mut items = vec![first];
        loop {
            self.skip_ws();
            if self.pos >= self.input.len() || !self.at_keyword("OR") {
                break;
            }
            let op_start = self.pos;
            self.pos += 2;
            self.skip_ws();
            if self.pos >= self.input.len()
                || self.peek_char() == Some(')')
                || self.at_keyword("OR")
                || self.at_keyword("AND")
            {
                return Err(QueryError::new(
                    "expected expression after OR",
                    op_start..op_start + 2,
                ));
            }
            items.push(self.parse_unary()?);
        }
        Ok(make_or(items))
    }

    fn parse_or(&mut self) -> Result<Expr, QueryError> {
        let first = self.parse_and()?;
        let mut items = vec![first];
        loop {
            self.skip_ws();
            if self.pos >= self.input.len() || !self.at_keyword("OR") {
                break;
            }
            let op_start = self.pos;
            self.pos += 2;
            self.skip_ws();
            if self.pos >= self.input.len()
                || self.peek_char() == Some(')')
                || self.at_keyword("OR")
                || self.at_keyword("AND")
            {
                return Err(QueryError::new(
                    "expected expression after OR",
                    op_start..op_start + 2,
                ));
            }
            items.push(self.parse_and()?);
        }
        Ok(make_or(items))
    }

    fn parse_and(&mut self) -> Result<Expr, QueryError> {
        let first = self.parse_unary()?;
        let mut items = vec![first];
        loop {
            self.skip_ws();
            if self.pos >= self.input.len() || self.peek_char() == Some(')') {
                break;
            }
            if self.at_keyword("OR") {
                break;
            }
            if self.at_keyword("AND") {
                let op_start = self.pos;
                self.pos += 3;
                self.skip_ws();
                if self.pos >= self.input.len()
                    || self.peek_char() == Some(')')
                    || self.at_keyword("OR")
                    || self.at_keyword("AND")
                {
                    return Err(QueryError::new(
                        "expected expression after AND",
                        op_start..op_start + 3,
                    ));
                }
                items.push(self.parse_unary()?);
            } else {
                items.push(self.parse_unary()?);
            }
        }
        Ok(make_and(items))
    }

    fn parse_unary(&mut self) -> Result<Expr, QueryError> {
        self.skip_ws();
        if self.pos >= self.input.len() {
            return Err(QueryError::new("expected expression", self.pos..self.pos));
        }
        if self.at_keyword("NOT") {
            let op_start = self.pos;
            self.pos += 3;
            self.skip_ws();
            if self.pos >= self.input.len() || self.peek_char() == Some(')') {
                return Err(QueryError::new(
                    "expected expression after NOT",
                    op_start..op_start + 3,
                ));
            }
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        if self.peek_char() == Some('-') {
            let dash_start = self.pos;
            let after = self.input[self.pos + 1..].chars().next();
            if after.is_none() || after.is_some_and(char::is_whitespace) || after == Some(')') {
                return Err(QueryError::new(
                    "expected term after '-'",
                    dash_start..dash_start + 1,
                ));
            }
            self.pos += 1;
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, QueryError> {
        self.skip_ws();
        if self.pos >= self.input.len() {
            return Err(QueryError::new("expected expression", self.pos..self.pos));
        }
        let ch = self.peek_char().expect("checked non-empty");
        if ch == ')' {
            let start = self.pos;
            return Err(QueryError::new(
                "unexpected ')'",
                start..start + ch.len_utf8(),
            ));
        }
        if ch == '(' {
            let open_start = self.pos;
            self.pos += 1;
            self.skip_ws();
            if self.pos >= self.input.len() {
                return Err(QueryError::new(
                    "unterminated group",
                    open_start..self.input.len(),
                ));
            }
            if self.peek_char() == Some(')') {
                let close_end = self.pos + 1;
                return Err(QueryError::new("empty group", open_start..close_end));
            }
            let inner = self.parse_expression()?;
            self.skip_ws();
            if self.pos >= self.input.len() {
                return Err(QueryError::new(
                    "unterminated group: missing ')'",
                    open_start..self.input.len(),
                ));
            }
            if self.peek_char() != Some(')') {
                let start = self.pos;
                let next = self.peek_char().expect("not at end");
                return Err(QueryError::new(
                    "expected ')' to close group",
                    open_start..start + next.len_utf8(),
                ));
            }
            self.pos += 1;
            return Ok(inner);
        }
        if self.at_keyword("AND") {
            return Err(QueryError::new(
                "unexpected operator AND",
                self.pos..self.pos + 3,
            ));
        }
        if self.at_keyword("OR") {
            return Err(QueryError::new(
                "unexpected operator OR",
                self.pos..self.pos + 2,
            ));
        }
        if self.at_keyword("NOT") {
            // parse_unary normally consumes NOT, so reaching here means the
            // keyword appeared where a primary was impossible; handle anyway.
            return self.parse_unary();
        }
        self.parse_term()
    }

    fn parse_term(&mut self) -> Result<Expr, QueryError> {
        let mut kind = PrefixKind::Default;
        let rest = &self.input[self.pos..];
        for (prefix, candidate) in PREFIXES {
            if rest.starts_with(prefix) {
                kind = *candidate;
                self.pos += prefix.len();
                break;
            }
        }
        match kind {
            PrefixKind::Default | PrefixKind::Name | PrefixKind::Path => {
                let pat = self.parse_plain_pattern()?;
                let scope = match kind {
                    PrefixKind::Name => Scope::Name,
                    PrefixKind::Path => Scope::Path,
                    _ if self.match_path_with_separator && pat.bytes.contains(&b'/') => Scope::Path,
                    _ => Scope::Name,
                };
                self.build_substring_or_prefix(scope, pat)
            }
            PrefixKind::Regex | PrefixKind::RegexName | PrefixKind::RegexPath => {
                let scope = match kind {
                    PrefixKind::RegexName => Scope::Name,
                    PrefixKind::RegexPath => Scope::Path,
                    _ => Scope::Name,
                };
                let pat = self.parse_regex_pattern()?;
                if pat.bytes.is_empty() {
                    return Err(QueryError::new("empty regex pattern", pat.span));
                }
                if let Err(err) = compile_bounded(&pat.bytes, false, true) {
                    return Err(QueryError::new(format!("invalid regex: {err}"), pat.span));
                }
                Ok(Expr::Text(TextTerm {
                    scope,
                    mode: TextMode::Regex,
                    pattern: pat.bytes,
                }))
            }
            PrefixKind::Fuzzy | PrefixKind::FuzzyName | PrefixKind::FuzzyPath => {
                let scope = match kind {
                    PrefixKind::FuzzyName => Scope::Name,
                    PrefixKind::FuzzyPath => Scope::Path,
                    _ => Scope::Name,
                };
                let pat = self.parse_plain_pattern()?;
                if pat.bytes.is_empty() {
                    return Err(QueryError::new("empty fuzzy pattern", pat.span));
                }
                Ok(Expr::Text(TextTerm {
                    scope,
                    mode: TextMode::Fuzzy,
                    pattern: pat.bytes,
                }))
            }
            PrefixKind::Ext => {
                let pat = self.parse_plain_pattern()?;
                if pat.bytes.is_empty() {
                    return Err(QueryError::new("missing extension", pat.span));
                }
                let mut items = Vec::new();
                for part in pat.bytes.split(|byte| *byte == b',') {
                    let trimmed = part.strip_prefix(b".").unwrap_or(part);
                    if trimmed.is_empty() {
                        return Err(QueryError::new("empty extension in ext list", pat.span));
                    }
                    items.push(trimmed.to_vec());
                }
                Ok(Expr::Filter(Filter::Ext(items)))
            }
            PrefixKind::Kind => {
                use leapsearch_types::FileKind;
                let pat = self.parse_plain_pattern()?;
                if pat.bytes.is_empty() {
                    return Err(QueryError::new("missing file kind", pat.span));
                }
                let mut kinds = Vec::new();
                for part in pat.bytes.split(|byte| *byte == b',') {
                    let value = String::from_utf8_lossy(part).to_ascii_lowercase();
                    let kind = match value.as_str() {
                        "dir" | "dirs" | "folder" | "folders" | "directory" | "d" => FileKind::Dir,
                        "file" | "files" | "f" => FileKind::File,
                        "symlink" | "symlinks" | "link" | "l" => FileKind::Symlink,
                        "other" | "special" | "o" => FileKind::Other,
                        _ => {
                            return Err(QueryError::new(
                                format!("unknown file kind {value:?}"),
                                pat.span,
                            ));
                        }
                    };
                    if !kinds.contains(&kind) {
                        kinds.push(kind);
                    }
                }
                Ok(Expr::Filter(Filter::Kind(kinds)))
            }
            PrefixKind::Size => {
                let value = self.parse_value_text()?;
                let spec = parse_numeric_spec(&value.text, NumericKind::Size)
                    .map_err(|message| QueryError::new(message, value.span))?;
                Ok(Expr::Filter(Filter::Size(spec)))
            }
            PrefixKind::Uid => {
                let value = self.parse_value_text()?;
                let spec = parse_numeric_spec(&value.text, NumericKind::U32)
                    .map_err(|message| QueryError::new(message, value.span))?;
                Ok(Expr::Filter(Filter::Uid(spec)))
            }
            PrefixKind::Gid => {
                let value = self.parse_value_text()?;
                let spec = parse_numeric_spec(&value.text, NumericKind::U32)
                    .map_err(|message| QueryError::new(message, value.span))?;
                Ok(Expr::Filter(Filter::Gid(spec)))
            }
            PrefixKind::Mtime => {
                let value = self.parse_value_text()?;
                let spec = parse_time_spec(&value.text, self.now_unix_nanos)
                    .map_err(|message| QueryError::new(message, value.span))?;
                Ok(Expr::Filter(Filter::Mtime(spec)))
            }
            PrefixKind::Ctime => {
                let value = self.parse_value_text()?;
                let spec = parse_time_spec(&value.text, self.now_unix_nanos)
                    .map_err(|message| QueryError::new(message, value.span))?;
                Ok(Expr::Filter(Filter::Ctime(spec)))
            }
        }
    }

    fn build_substring_or_prefix(
        &self,
        scope: Scope,
        mut pat: ParsedPattern,
    ) -> Result<Expr, QueryError> {
        if pat.has_wildcards {
            let star_count = pat.bytes.iter().filter(|b| **b == b'*').count();
            let question_count = pat.bytes.iter().filter(|b| **b == b'?').count();
            if self.whole_filename_wildcards
                && pat.trailing_star_unescaped
                && star_count == 1
                && question_count == 0
            {
                pat.bytes.pop();
                if pat.bytes.is_empty() {
                    return Err(QueryError::new("empty prefix pattern", pat.span));
                }
                return Ok(Expr::Text(TextTerm {
                    scope,
                    mode: TextMode::Prefix,
                    pattern: pat.bytes,
                }));
            }
            if pat.bytes.is_empty() {
                return Err(QueryError::new("empty pattern", pat.span));
            }
            return Ok(Expr::Text(TextTerm {
                scope,
                mode: TextMode::Wildcard,
                pattern: pat.bytes,
            }));
        }
        if pat.bytes.is_empty() {
            return Err(QueryError::new("empty pattern", pat.span));
        }
        Ok(Expr::Text(TextTerm {
            scope,
            mode: TextMode::Substring,
            pattern: pat.bytes,
        }))
    }

    fn parse_value_text(&mut self) -> Result<ValueText, QueryError> {
        let pat = self.parse_plain_pattern()?;
        if pat.bytes.is_empty() {
            return Err(QueryError::new("missing value", pat.span));
        }
        let text = std::str::from_utf8(&pat.bytes)
            .map_err(|_| QueryError::new("value must be valid UTF-8", pat.span.clone()))?;
        Ok(ValueText {
            text: text.to_owned(),
            span: pat.span,
        })
    }

    /// Parses an unquoted or quoted plain (non-regex) pattern, applying query
    /// escapes (`\xNN`, `\\`, `\"`, and escaped punctuation/whitespace).
    fn parse_plain_pattern(&mut self) -> Result<ParsedPattern, QueryError> {
        if self.peek_char() == Some('"') {
            let quote_start = self.pos;
            self.pos += 1;
            let content_start = self.pos;
            let mut bytes = Vec::new();
            let mut last_star = false;
            let mut has_wildcards = false;
            loop {
                let Some(ch) = self.peek_char() else {
                    return Err(QueryError::new(
                        "unterminated quoted string",
                        quote_start..self.input.len(),
                    ));
                };
                if ch == '"' {
                    let content_end = self.pos;
                    self.pos += 1;
                    self.check_after_quote(quote_start)?;
                    return Ok(ParsedPattern {
                        bytes,
                        span: content_start..content_end,
                        trailing_star_unescaped: last_star,
                        has_wildcards,
                    });
                }
                if ch == '\\' {
                    if self.backslash_is_separator() {
                        self.pos += 1;
                        bytes.push(b'/');
                    } else {
                        let emitted = self.parse_plain_escape()?;
                        bytes.extend_from_slice(&emitted);
                    }
                    last_star = false;
                } else {
                    self.pos += ch.len_utf8();
                    last_star = ch == '*';
                    if ch == '*' || ch == '?' {
                        has_wildcards = true;
                    }
                    push_char(&mut bytes, ch);
                }
            }
        }
        let content_start = self.pos;
        let mut bytes = Vec::new();
        let mut last_star = false;
        let mut has_wildcards = false;
        while let Some(ch) = self.peek_char() {
            if is_term_delimiter_char(ch) {
                break;
            }
            if ch == '\\' {
                if self.backslash_is_separator() {
                    self.pos += 1;
                    bytes.push(b'/');
                } else {
                    let emitted = self.parse_plain_escape()?;
                    bytes.extend_from_slice(&emitted);
                }
                last_star = false;
            } else {
                self.pos += ch.len_utf8();
                last_star = ch == '*';
                if ch == '*' || ch == '?' {
                    has_wildcards = true;
                }
                push_char(&mut bytes, ch);
            }
        }
        let content_end = self.pos;
        Ok(ParsedPattern {
            bytes,
            span: content_start..content_end,
            trailing_star_unescaped: last_star,
            has_wildcards,
        })
    }

    /// Parses a regex pattern preserving regex backslashes; quoted patterns
    /// end at the matching quote, unquoted patterns end at whitespace or an
    /// unmatched `)` (parentheses inside the regex are balanced).
    fn parse_regex_pattern(&mut self) -> Result<ParsedPattern, QueryError> {
        if self.peek_char() == Some('"') {
            let quote_start = self.pos;
            self.pos += 1;
            let content_start = self.pos;
            let mut bytes = Vec::new();
            loop {
                let Some(ch) = self.peek_char() else {
                    return Err(QueryError::new(
                        "unterminated quoted regex",
                        quote_start..self.input.len(),
                    ));
                };
                if ch == '"' {
                    let content_end = self.pos;
                    self.pos += 1;
                    self.check_after_quote(quote_start)?;
                    return Ok(ParsedPattern {
                        bytes,
                        span: content_start..content_end,
                        trailing_star_unescaped: false,
                        has_wildcards: false,
                    });
                }
                if ch == '\\' {
                    let esc_start = self.pos;
                    self.pos += 1;
                    let Some(next) = self.peek_char() else {
                        return Err(QueryError::new(
                            "dangling escape in regex",
                            esc_start..self.input.len(),
                        ));
                    };
                    bytes.push(b'\\');
                    self.pos += next.len_utf8();
                    push_char(&mut bytes, next);
                } else {
                    self.pos += ch.len_utf8();
                    push_char(&mut bytes, ch);
                }
            }
        }
        let content_start = self.pos;
        let mut bytes = Vec::new();
        let mut paren_depth: usize = 0;
        let mut in_class = false;
        while let Some(ch) = self.peek_char() {
            if ch.is_whitespace() {
                break;
            }
            if ch == '\\' {
                let esc_start = self.pos;
                self.pos += 1;
                let Some(next) = self.peek_char() else {
                    return Err(QueryError::new(
                        "dangling escape in regex",
                        esc_start..self.input.len(),
                    ));
                };
                bytes.push(b'\\');
                self.pos += next.len_utf8();
                push_char(&mut bytes, next);
                continue;
            }
            if in_class {
                if ch == ']' {
                    in_class = false;
                }
            } else if ch == '(' {
                paren_depth += 1;
            } else if ch == ')' {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            } else if ch == '[' {
                in_class = true;
            }
            self.pos += ch.len_utf8();
            push_char(&mut bytes, ch);
        }
        let content_end = self.pos;
        Ok(ParsedPattern {
            bytes,
            span: content_start..content_end,
            trailing_star_unescaped: false,
            has_wildcards: false,
        })
    }

    /// Whether a backslash at `self.pos` should act as a `/` path separator
    /// under `backslash_as_separator`. Syntax escapes (`\\`, `\"`, escaped
    /// whitespace/parentheses, and `\xNN`) stay escapes; other backslashes
    /// become path separators.
    fn backslash_is_separator(&self) -> bool {
        if !self.backslash_as_separator {
            return false;
        }
        let rest = &self.input[self.pos + 1..];
        let Some(next) = rest.chars().next() else {
            return true;
        };
        if matches!(next, '\\' | '"' | '(' | ')') || next.is_whitespace() {
            return false;
        }
        if next == 'x' && hex_pair(rest.as_bytes(), 1).is_some() {
            return false;
        }
        true
    }

    /// Parses one backslash escape in a plain pattern. The parser position is
    /// at the backslash on entry and after the escape on return.
    fn parse_plain_escape(&mut self) -> Result<Vec<u8>, QueryError> {
        let esc_start = self.pos;
        self.pos += 1;
        let Some(ch) = self.peek_char() else {
            return Err(QueryError::new(
                "dangling escape",
                esc_start..self.input.len(),
            ));
        };
        if ch == 'x' {
            self.pos += 1;
            let input_bytes = self.input.as_bytes();
            let Some(byte) = hex_pair(input_bytes, self.pos) else {
                let end = (self.pos + 2).min(self.input.len());
                return Err(QueryError::new("invalid \\x escape", esc_start..end));
            };
            self.pos += 2;
            return Ok(vec![byte]);
        }
        self.pos += ch.len_utf8();
        let mut out = Vec::new();
        push_char(&mut out, ch);
        Ok(out)
    }

    fn check_after_quote(&mut self, quote_start: usize) -> Result<(), QueryError> {
        if let Some(next) = self.peek_char()
            && !is_term_delimiter_char(next)
        {
            let start = self.pos;
            return Err(QueryError::new(
                "unexpected character after closing quote",
                quote_start..start + next.len_utf8(),
            ));
        }
        Ok(())
    }
}

struct ValueText {
    text: String,
    span: Range<usize>,
}

fn push_char(out: &mut Vec<u8>, ch: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

fn make_and(mut items: Vec<Expr>) -> Expr {
    let mut flat = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match item {
            Expr::And(children) => flat.extend(children),
            other => flat.push(other),
        }
    }
    let mut deduped: Vec<Expr> = Vec::with_capacity(flat.len());
    for item in flat {
        if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    if deduped.len() == 1 {
        deduped.pop().expect("length one")
    } else {
        Expr::And(deduped)
    }
}

fn make_or(mut items: Vec<Expr>) -> Expr {
    let mut flat = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match item {
            Expr::Or(children) => flat.extend(children),
            other => flat.push(other),
        }
    }
    let mut deduped: Vec<Expr> = Vec::with_capacity(flat.len());
    for item in flat {
        if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    if deduped.len() == 1 {
        deduped.pop().expect("length one")
    } else {
        Expr::Or(deduped)
    }
}

#[derive(Clone, Copy)]
enum NumericKind {
    Size,
    U32,
}

fn parse_numeric_spec(text: &str, kind: NumericKind) -> Result<RangeSpec, String> {
    let parse_value = |raw: &str| -> Result<i128, String> {
        match kind {
            NumericKind::Size => parse_size_value(raw),
            NumericKind::U32 => parse_u32_value(raw),
        }
    };
    if text.is_empty() {
        return Err("empty numeric value".to_owned());
    }
    if let Some(rest) = text.strip_prefix("..") {
        if rest.is_empty() {
            return Err("empty range bounds".to_owned());
        }
        let hi = parse_value(rest)?;
        return Ok(RangeSpec {
            op: RangeOp::Range {
                lo: None,
                hi: Some(hi),
            },
        });
    }
    if let Some(index) = text.find("..") {
        let left = &text[..index];
        let right = &text[index + 2..];
        if left.is_empty() {
            return Err("empty range lower bound".to_owned());
        }
        let lo = parse_value(left)?;
        let hi = if right.is_empty() {
            None
        } else {
            Some(parse_value(right)?)
        };
        return Ok(RangeSpec {
            op: RangeOp::Range { lo: Some(lo), hi },
        });
    }
    let op = if let Some(rest) = text.strip_prefix(">=") {
        RangeOp::Ge(parse_non_empty(rest, ">=", parse_value)?)
    } else if let Some(rest) = text.strip_prefix("<=") {
        RangeOp::Le(parse_non_empty(rest, "<=", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('>') {
        RangeOp::Gt(parse_non_empty(rest, ">", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('<') {
        RangeOp::Lt(parse_non_empty(rest, "<", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('=') {
        RangeOp::Eq(parse_non_empty(rest, "=", parse_value)?)
    } else {
        RangeOp::Eq(parse_value(text)?)
    };
    Ok(RangeSpec { op })
}

fn parse_non_empty(
    rest: &str,
    op: &str,
    parse_value: impl Fn(&str) -> Result<i128, String>,
) -> Result<i128, String> {
    if rest.is_empty() {
        return Err(format!("missing value after '{op}'"));
    }
    parse_value(rest)
}

fn parse_digits_i128(raw: &str) -> Result<i128, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid numeric value '{raw}'"));
    }
    let mut value: i128 = 0;
    for byte in raw.bytes() {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(i128::from(byte - b'0')))
            .ok_or_else(|| format!("numeric value '{raw}' overflows"))?;
    }
    Ok(value)
}

fn parse_size_value(raw: &str) -> Result<i128, String> {
    if raw.is_empty() {
        return Err("empty size value".to_owned());
    }
    let bytes = raw.as_bytes();
    let (digits, multiplier) = match bytes[bytes.len() - 1] {
        b'K' => (&raw[..raw.len() - 1], 1i128 << 10),
        b'M' => (&raw[..raw.len() - 1], 1i128 << 20),
        b'G' => (&raw[..raw.len() - 1], 1i128 << 30),
        b'T' => (&raw[..raw.len() - 1], 1i128 << 40),
        _ => (raw, 1i128),
    };
    let value = parse_digits_i128(digits)?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("size value '{raw}' overflows"))
}

fn parse_u32_value(raw: &str) -> Result<i128, String> {
    let value = parse_digits_i128(raw)?;
    if value > i128::from(u32::MAX) {
        return Err(format!("value '{raw}' exceeds u32 range"));
    }
    Ok(value)
}

fn parse_time_spec(text: &str, now_nanos: i128) -> Result<RangeSpec, String> {
    if text.is_empty() {
        return Err("empty time value".to_owned());
    }
    if let Some(rest) = text.strip_prefix("..") {
        if rest.is_empty() {
            return Err("empty time range bounds".to_owned());
        }
        let hi = parse_time_value(rest, now_nanos)?;
        return Ok(RangeSpec {
            op: RangeOp::Range {
                lo: None,
                hi: Some(hi),
            },
        });
    }
    if let Some(index) = text.find("..") {
        let left = &text[..index];
        let right = &text[index + 2..];
        if left.is_empty() {
            return Err("empty time range lower bound".to_owned());
        }
        let lo = parse_time_value(left, now_nanos)?;
        let hi = if right.is_empty() {
            None
        } else {
            Some(parse_time_value(right, now_nanos)?)
        };
        return Ok(RangeSpec {
            op: RangeOp::Range { lo: Some(lo), hi },
        });
    }
    let parse_value = |raw: &str| parse_time_value(raw, now_nanos);
    let op = if let Some(rest) = text.strip_prefix(">=") {
        RangeOp::Ge(parse_non_empty(rest, ">=", parse_value)?)
    } else if let Some(rest) = text.strip_prefix("<=") {
        RangeOp::Le(parse_non_empty(rest, "<=", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('>') {
        RangeOp::Gt(parse_non_empty(rest, ">", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('<') {
        RangeOp::Lt(parse_non_empty(rest, "<", parse_value)?)
    } else if let Some(rest) = text.strip_prefix('=') {
        RangeOp::Eq(parse_non_empty(rest, "=", parse_value)?)
    } else {
        RangeOp::Eq(parse_value(text)?)
    };
    Ok(RangeSpec { op })
}

/// Parses one time value into Unix nanoseconds.
///
/// Accepted forms: RFC3339 timestamps (with `Z` or numeric offsets),
/// `YYYY-MM-DD` (treated as UTC midnight; no local timezone database is
/// consulted), and `now` optionally followed by `+`/`-<number><s|m|h|d|w>`.
fn parse_time_value(text: &str, now_nanos: i128) -> Result<i128, String> {
    if text.is_empty() {
        return Err("empty time value".to_owned());
    }
    if let Some(rest) = text.strip_prefix("now") {
        if rest.is_empty() {
            return Ok(now_nanos);
        }
        let (sign, offset) = if let Some(after) = rest.strip_prefix('+') {
            (1i128, after)
        } else if let Some(after) = rest.strip_prefix('-') {
            (-1i128, after)
        } else {
            return Err(format!("invalid now offset '{text}'"));
        };
        if offset.is_empty() {
            return Err(format!("missing offset in '{text}'"));
        }
        let Some(unit) = offset.chars().last() else {
            return Err(format!("missing offset in '{text}'"));
        };
        let digits = &offset[..offset.len() - unit.len_utf8()];
        let amount = parse_digits_i128(digits)?;
        let unit_nanos: i128 = match unit {
            's' => 1_000_000_000,
            'm' => 60 * 1_000_000_000,
            'h' => 3600 * 1_000_000_000,
            'd' => 86_400 * 1_000_000_000,
            'w' => 604_800 * 1_000_000_000,
            _ => return Err(format!("invalid time unit in '{text}'")),
        };
        let delta = amount
            .checked_mul(unit_nanos)
            .ok_or_else(|| format!("time offset '{text}' overflows"))?;
        return now_nanos
            .checked_add(sign * delta)
            .ok_or_else(|| format!("time value '{text}' overflows"));
    }
    if is_date_only(text) {
        let (year, month, day) = parse_date(text)?;
        return civil_to_nanos(year, month, day, 0, 0, 0, 0, 0);
    }
    parse_rfc3339(text)
}

fn is_date_only(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn parse_date(text: &str) -> Result<(i64, u32, u32), String> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 {
        return Err(format!("invalid date '{text}'"));
    }
    let year = parse_fixed_digits(&bytes[0..4])? as i64;
    let month = parse_fixed_digits(&bytes[5..7])?;
    let day = parse_fixed_digits(&bytes[8..10])?;
    validate_civil(year, month, day)?;
    Ok((year, month, day))
}

fn parse_fixed_digits(bytes: &[u8]) -> Result<u32, String> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err("invalid timestamp digits".to_owned());
    }
    let mut value = 0u32;
    for &byte in bytes {
        value = value * 10 + u32::from(byte - b'0');
    }
    Ok(value)
}

fn validate_civil(year: i64, month: u32, day: u32) -> Result<(), String> {
    if !(1..=12).contains(&month) {
        return Err(format!("month {month} out of range"));
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => unreachable!("month validated above"),
    };
    if day == 0 || day > max_day {
        return Err(format!("day {day} out of range"));
    }
    Ok(())
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[allow(clippy::too_many_arguments)]
fn civil_to_nanos(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
    offset_seconds: i64,
) -> Result<i128, String> {
    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)
        .and_then(|v| v.checked_add(i64::from(hour) * 3600))
        .and_then(|v| v.checked_add(i64::from(minute) * 60))
        .and_then(|v| v.checked_add(i64::from(second)))
        .and_then(|v| v.checked_sub(offset_seconds))
        .ok_or_else(|| "timestamp out of range".to_owned())?;
    Ok(i128::from(seconds) * 1_000_000_000 + i128::from(nanos))
}

fn parse_rfc3339(text: &str) -> Result<i128, String> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return Err(format!("invalid timestamp '{text}'"));
    }
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!("invalid timestamp '{text}'"));
    }
    if bytes[10] != b'T' && bytes[10] != b't' {
        return Err(format!("invalid timestamp '{text}'"));
    }
    let (year, month, day) = parse_date(&text[..10])?;
    if bytes[13] != b':' || bytes[16] != b':' {
        return Err(format!("invalid timestamp '{text}'"));
    }
    let hour = parse_fixed_digits(&bytes[11..13])?;
    let minute = parse_fixed_digits(&bytes[14..16])?;
    let second = parse_fixed_digits(&bytes[17..19])?;
    if hour > 23 || minute > 59 || second > 60 {
        return Err(format!("invalid time in '{text}'"));
    }
    let mut pos = 19usize;
    let mut nanos = 0u32;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == frac_start {
            return Err(format!("invalid fractional seconds in '{text}'"));
        }
        let frac = &bytes[frac_start..pos];
        let mut scale = 100_000_000u32;
        for &digit in frac.iter().take(9) {
            nanos += u32::from(digit - b'0') * scale;
            scale /= 10;
        }
    }
    if pos >= bytes.len() {
        return Err(format!("missing timezone in '{text}'"));
    }
    let offset_seconds = match bytes[pos] {
        b'Z' | b'z' => {
            pos += 1;
            0i64
        }
        b'+' | b'-' => {
            let sign = if bytes[pos] == b'+' { 1i64 } else { -1i64 };
            pos += 1;
            if pos + 5 != bytes.len() || bytes[pos + 2] != b':' {
                return Err(format!("invalid timezone offset in '{text}'"));
            }
            let off_hour = parse_fixed_digits(&bytes[pos..pos + 2])?;
            let off_min = parse_fixed_digits(&bytes[pos + 3..pos + 5])?;
            if off_hour > 23 || off_min > 59 {
                return Err(format!("invalid timezone offset in '{text}'"));
            }
            pos += 5;
            sign * (i64::from(off_hour) * 3600 + i64::from(off_min) * 60)
        }
        _ => return Err(format!("invalid timezone in '{text}'")),
    };
    if pos != bytes.len() {
        return Err(format!("trailing characters in timestamp '{text}'"));
    }
    civil_to_nanos(
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset_seconds,
    )
}

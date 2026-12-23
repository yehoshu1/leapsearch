//! Raw-byte glob exclusion patterns shared by scanning and reconciliation.
//!
//! Patterns are matched against full absolute path bytes, component by
//! component. Matching is byte-exact and ASCII case-sensitive. Wildcards never
//! cross a `/`: `*` matches any bytes inside one component (including none),
//! `?` matches exactly one byte, and a component that is exactly `**` matches
//! zero or more whole path components.

use std::fmt;

/// Error returned when an exclusion pattern cannot be compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError {
    message: String,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PatternError {}

impl PatternError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(u8),
    AnyOne,
    Star,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Component {
    DoubleStar,
    Glob(Vec<Token>),
}

/// One compiled exclusion pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    components: Vec<Component>,
}

impl Pattern {
    /// Compiles `pattern` bytes, expanding a leading `~` component against
    /// `home` (`~` alone becomes `home`, `~/x` becomes `home + "/x"`; other
    /// tildes are literal).
    pub fn new(pattern: &[u8], home: &[u8]) -> Result<Self, PatternError> {
        if pattern.is_empty() {
            return Err(PatternError::new("exclusion pattern must not be empty"));
        }
        if pattern.contains(&0) || home.contains(&0) {
            return Err(PatternError::new(
                "exclusion pattern must not contain a NUL byte",
            ));
        }

        let expanded = expand_home(pattern, home);
        let components = expanded
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .map(|part| {
                if part == b"**" {
                    Component::DoubleStar
                } else {
                    Component::Glob(compile_component(part))
                }
            })
            .collect();
        Ok(Self { components })
    }

    /// Returns whether this pattern matches `abs_path` (raw bytes, normally
    /// absolute and already normalized so it contains no `//`).
    #[must_use]
    pub fn is_match(&self, abs_path: &[u8]) -> bool {
        let path: Vec<&[u8]> = abs_path
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .collect();
        let m = path.len();
        let mut previous = vec![false; m + 1];
        previous[0] = true;

        for component in &self.components {
            let mut current = vec![false; m + 1];
            match component {
                Component::DoubleStar => {
                    let mut any = false;
                    for (slot, matched) in current.iter_mut().zip(previous.iter()) {
                        any |= *matched;
                        *slot = any;
                    }
                }
                Component::Glob(tokens) => {
                    for j in 1..=m {
                        if previous[j - 1] && component_matches(tokens, path[j - 1]) {
                            current[j] = true;
                        }
                    }
                }
            }
            previous = current;
        }
        previous[m]
    }
}

fn expand_home(pattern: &[u8], home: &[u8]) -> Vec<u8> {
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

fn compile_component(component: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::with_capacity(component.len());
    let mut index = 0;
    while index < component.len() {
        match component[index] {
            b'\\' => {
                if index + 1 < component.len() {
                    tokens.push(Token::Literal(component[index + 1]));
                    index += 2;
                } else {
                    tokens.push(Token::Literal(b'\\'));
                    index += 1;
                }
            }
            b'*' => {
                tokens.push(Token::Star);
                index += 1;
            }
            b'?' => {
                tokens.push(Token::AnyOne);
                index += 1;
            }
            byte => {
                tokens.push(Token::Literal(byte));
                index += 1;
            }
        }
    }
    tokens
}

fn component_matches(tokens: &[Token], name: &[u8]) -> bool {
    let len = name.len();
    let mut previous = vec![false; len + 1];
    previous[0] = true;
    for token in tokens {
        let mut current = vec![false; len + 1];
        match token {
            Token::Literal(expected) => {
                for i in 1..=len {
                    if previous[i - 1] && name[i - 1] == *expected {
                        current[i] = true;
                    }
                }
            }
            Token::AnyOne => {
                current[1..].copy_from_slice(&previous[..len]);
            }
            Token::Star => {
                current[0] = previous[0];
                for i in 1..=len {
                    current[i] = previous[i] || current[i - 1];
                }
            }
        }
        previous = current;
    }
    previous[len]
}

/// A set of compiled exclusion patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExclusionSet {
    patterns: Vec<Pattern>,
}

impl ExclusionSet {
    /// Compiles all patterns, expanding leading `~` against `home`.
    ///
    /// Returns an error for an empty pattern or any pattern containing a NUL
    /// byte.
    pub fn new(patterns: &[Vec<u8>], home: &[u8]) -> Result<Self, PatternError> {
        let mut compiled = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            compiled.push(Pattern::new(pattern, home)?);
        }
        Ok(Self { patterns: compiled })
    }

    /// Whether no patterns are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Number of configured patterns.
    #[must_use]
    pub fn len(&self) -> usize {
        self.patterns.len()
    }

    /// Returns whether `abs_path` matches any pattern in the set.
    #[must_use]
    pub fn is_excluded(&self, abs_path: &[u8]) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.is_match(abs_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(patterns: &[&[u8]], home: &[u8]) -> ExclusionSet {
        let owned: Vec<Vec<u8>> = patterns.iter().map(|p| p.to_vec()).collect();
        ExclusionSet::new(&owned, home).unwrap()
    }

    #[test]
    fn star_matches_within_one_component() {
        let ex = set(&[b"/tmp/*"], b"");
        assert!(ex.is_excluded(b"/tmp/a"));
        assert!(ex.is_excluded(b"/tmp/.hidden"));
        assert!(!ex.is_excluded(b"/tmp/a/b"));
        assert!(!ex.is_excluded(b"/tmp"));
        assert!(!ex.is_excluded(b"/other/a"));
    }

    #[test]
    fn question_mark_matches_exactly_one_byte() {
        let ex = set(&[b"/tmp/a?c"], b"");
        assert!(ex.is_excluded(b"/tmp/abc"));
        assert!(ex.is_excluded(b"/tmp/a\xffc"));
        assert!(!ex.is_excluded(b"/tmp/ac"));
        assert!(!ex.is_excluded(b"/tmp/abbc"));
    }

    #[test]
    fn double_star_matches_zero_or_more_components() {
        let ex = set(&[b"/a/**/b"], b"");
        assert!(ex.is_excluded(b"/a/b"));
        assert!(ex.is_excluded(b"/a/x/b"));
        assert!(ex.is_excluded(b"/a/x/y/b"));
        assert!(!ex.is_excluded(b"/a/xb"));
        assert!(!ex.is_excluded(b"/x/a/b"));
    }

    #[test]
    fn trailing_double_star_matches_directory_and_descendants() {
        let ex = set(&[b"~/.cache/**"], b"/home/u");
        assert!(ex.is_excluded(b"/home/u/.cache"));
        assert!(ex.is_excluded(b"/home/u/.cache/foo"));
        assert!(ex.is_excluded(b"/home/u/.cache/foo/bar"));
        assert!(!ex.is_excluded(b"/home/u/.cachefoo"));
        assert!(!ex.is_excluded(b"/home/u/other"));
    }

    #[test]
    fn leading_double_star_matches_lost_found_at_any_depth() {
        let ex = set(&[b"**/lost+found"], b"");
        assert!(ex.is_excluded(b"/lost+found"));
        assert!(ex.is_excluded(b"/mnt/lost+found"));
        assert!(ex.is_excluded(b"/mnt/a/b/lost+found"));
        assert!(!ex.is_excluded(b"/mnt/a/lost+found/child"));
        assert!(!ex.is_excluded(b"/mnt/a/lost+foundx"));
    }

    #[test]
    fn tilde_expansion() {
        let home = b"/home/u";
        let ex = set(&[b"~", b"~/x", b"/tmp/~literal"], home);
        assert!(ex.is_excluded(b"/home/u"));
        assert!(ex.is_excluded(b"/home/u/x"));
        assert!(!ex.is_excluded(b"/home/u/x/y"));
        assert!(ex.is_excluded(b"/tmp/~literal"));
        assert!(!ex.is_excluded(b"/home/u/literal"));
    }

    #[test]
    fn escapes_make_wildcards_literal() {
        let ex = set(
            &[b"/tmp/\\*", b"/tmp/\\?", b"/tmp/a\\\\b", b"/tmp/\\*\\*"],
            b"",
        );
        assert!(ex.is_excluded(b"/tmp/*"));
        assert!(!ex.is_excluded(b"/tmp/anything"));
        assert!(ex.is_excluded(b"/tmp/?"));
        assert!(!ex.is_excluded(b"/tmp/a"));
        assert!(ex.is_excluded(b"/tmp/a\\b"));
        assert!(ex.is_excluded(b"/tmp/**"));
        // Escaped `\*\*` is a literal component, not a double-star.
        assert!(!ex.is_excluded(b"/tmp/**/child"));
    }

    #[test]
    fn invalid_utf8_bytes_are_matched_exactly() {
        let ex = set(&[b"/data/\xff*"], b"");
        assert!(ex.is_excluded(b"/data/\xffname"));
        assert!(ex.is_excluded(b"/data/\xff"));
        assert!(!ex.is_excluded(b"/data/\xfename"));
        assert!(!ex.is_excluded(b"/data/name"));
    }

    #[test]
    fn empty_pattern_and_nul_are_errors() {
        assert!(ExclusionSet::new(&[Vec::new()], b"/home/u").is_err());
        assert!(ExclusionSet::new(&[b"/tmp/\0bad".to_vec()], b"/home/u").is_err());
        let err = Pattern::new(b"", b"").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn absolute_patterns_are_anchored() {
        let ex = set(&[b"/proc"], b"");
        assert!(ex.is_excluded(b"/proc"));
        assert!(ex.is_excluded(b"/proc/"));
        assert!(!ex.is_excluded(b"/procx"));
        assert!(!ex.is_excluded(b"/foo/proc"));
    }

    #[test]
    fn repeated_slashes_are_normalized() {
        let ex = set(&[b"//tmp///foo//"], b"");
        assert!(ex.is_excluded(b"/tmp/foo"));
        assert!(ex.is_excluded(b"//tmp//foo/"));
    }

    #[test]
    fn empty_set_matches_nothing_and_reports_length() {
        let empty = ExclusionSet::new(&[], b"/home/u").unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(!empty.is_excluded(b"/anything"));

        let two = set(&[b"/a", b"/b"], b"");
        assert!(!two.is_empty());
        assert_eq!(two.len(), 2);
        assert!(two.is_excluded(b"/a"));
        assert!(two.is_excluded(b"/b"));
    }
}

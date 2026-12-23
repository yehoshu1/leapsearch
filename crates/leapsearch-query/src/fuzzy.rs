//! Deterministic subsequence fuzzy matching and scoring.
//!
//! Score model (documented so ranking is reproducible):
//!
//! * every matched character: `+10`
//! * match at start of string or after `/`, `_`, `-`, `.`: `+20`
//! * consecutive match right after the previous match: `+15`
//! * each skipped character between matches: `-2`
//! * each character before the first match: `-1`
//!
//! Ties are broken by shorter span (last - first + 1), then earlier start.
//! The engine adds path bytes and `PathId` as final deterministic tie-breaks.

use leapsearch_types::fold::{ascii_fold_bytes, fold_bytes};

const BASE_SCORE: i64 = 10;
const BOUNDARY_BONUS: i64 = 20;
const CONSECUTIVE_BONUS: i64 = 15;
const GAP_PENALTY: i64 = 2;
const LEADING_GAP_PENALTY: i64 = 1;

/// Score of one fuzzy match, including its deterministic tie-break fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FuzzyScore {
    pub score: i64,
    pub span: usize,
    pub start: usize,
}

impl FuzzyScore {
    /// Adds another matched fuzzy term into an aggregate score.
    pub fn accumulate(&mut self, other: &Self) {
        self.score += other.score;
        self.span += other.span;
        self.start += other.start;
    }
}

/// Returns whether a scalar/byte is a component boundary predecessor.
fn boundary_element<T: Copy + PartialEq>(value: T, boundaries: &[T]) -> bool {
    boundaries.contains(&value)
}

/// Core O(pattern * text) dynamic program maximizing score and tie-breaks.
fn best_subsequence<T>(pattern: &[T], text: &[T], boundaries: &[T]) -> Option<FuzzyScore>
where
    T: Copy + PartialEq,
{
    let m = pattern.len();
    let n = text.len();
    if m == 0 || n == 0 || m > n {
        return None;
    }

    let boundary_at = |i: usize| -> bool {
        if i == 0 {
            return true;
        }
        boundary_element(text[i - 1], boundaries)
    };

    // dp[i] = (score, start) for matching pattern[0..=j] ending at text[i].
    let mut prev: Vec<Option<(i64, usize)>> = vec![None; n];
    for i in 0..n {
        if text[i] == pattern[0] {
            let mut score = BASE_SCORE;
            if boundary_at(i) {
                score += BOUNDARY_BONUS;
            }
            score -= LEADING_GAP_PENALTY * i as i64;
            prev[i] = Some((score, i));
        }
    }

    for &pattern_char in &pattern[1..] {
        let mut next: Vec<Option<(i64, usize)>> = vec![None; n];
        // Best previous state over k <= i-2 of score + GAP_PENALTY * k.
        let mut prefix_best: Option<(i64, usize)> = None;
        for i in 0..n {
            if i >= 2
                && let Some((prev_score, prev_start)) = prev[i - 2]
            {
                let adjusted = prev_score + GAP_PENALTY * (i as i64 - 2);
                let better = match prefix_best {
                    None => true,
                    Some((best_adj, best_start)) => {
                        adjusted > best_adj || (adjusted == best_adj && prev_start > best_start)
                    }
                };
                if better {
                    prefix_best = Some((adjusted, prev_start));
                }
            }
            if text[i] != pattern_char {
                continue;
            }
            let mut boundary_bonus = 0;
            if boundary_at(i) {
                boundary_bonus = BOUNDARY_BONUS;
            }
            let mut best: Option<(i64, usize)> = None;
            let mut consider = |candidate: (i64, usize)| {
                let better = match best {
                    None => true,
                    Some((best_score, best_start)) => {
                        candidate.0 > best_score
                            || (candidate.0 == best_score && candidate.1 > best_start)
                    }
                };
                if better {
                    best = Some(candidate);
                }
            };
            if i >= 1
                && let Some((prev_score, prev_start)) = prev[i - 1]
            {
                consider((
                    prev_score + BASE_SCORE + boundary_bonus + CONSECUTIVE_BONUS,
                    prev_start,
                ));
            }
            if let Some((adjusted, prev_start)) = prefix_best {
                let score = adjusted + BASE_SCORE + boundary_bonus - GAP_PENALTY * (i as i64 - 1);
                consider((score, prev_start));
            }
            next[i] = best;
        }
        prev = next;
    }

    let mut best_final: Option<FuzzyScore> = None;
    for (i, state) in prev.iter().enumerate() {
        let Some((score, start)) = *state else {
            continue;
        };
        let candidate = FuzzyScore {
            score,
            span: i - start + 1,
            start,
        };
        let better = match best_final {
            None => true,
            Some(current) => {
                candidate.score > current.score
                    || (candidate.score == current.score
                        && (candidate.span < current.span
                            || (candidate.span == current.span && candidate.start < current.start)))
            }
        };
        if better {
            best_final = Some(candidate);
        }
    }
    best_final
}

/// Matches folded scalar sequences (valid UTF-8 path).
#[must_use]
pub fn match_chars(pattern: &[char], text: &[char]) -> Option<FuzzyScore> {
    best_subsequence(pattern, text, &['/', '_', '-', '.'])
}

/// Matches ASCII-folded/raw byte sequences (invalid UTF-8 path).
#[must_use]
pub fn match_bytes(pattern: &[u8], text: &[u8]) -> Option<FuzzyScore> {
    best_subsequence(pattern, text, b"/_-.")
}

/// Convenience fuzzy matcher applying the full Unicode/invalid-byte policy.
#[must_use]
pub fn fuzzy_match(pattern: &[u8], entry: &[u8], case_sensitive: bool) -> Option<FuzzyScore> {
    let both_utf8 = std::str::from_utf8(pattern).is_ok() && std::str::from_utf8(entry).is_ok();
    if both_utf8 {
        let folded_pattern = fold_bytes(pattern, case_sensitive);
        let folded_entry = fold_bytes(entry, case_sensitive);
        let p: Vec<char> = std::str::from_utf8(&folded_pattern).ok()?.chars().collect();
        let t: Vec<char> = std::str::from_utf8(&folded_entry).ok()?.chars().collect();
        match_chars(&p, &t)
    } else {
        let p = if case_sensitive {
            pattern.to_vec()
        } else {
            ascii_fold_bytes(pattern)
        };
        let t = if case_sensitive {
            entry.to_vec()
        } else {
            ascii_fold_bytes(entry)
        };
        match_bytes(&p, &t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence_in_order_only() {
        assert!(fuzzy_match(b"lsp", b"LanguageServerProtocol.rs", false).is_some());
        assert!(fuzzy_match(b"LSP", b"LanguageServerProtocol.rs", true).is_some());
        assert!(fuzzy_match(b"lsp", b"LanguageServerProtocol.rs", true).is_none());
        assert!(fuzzy_match(b"psl", b"LanguageServerProtocol.rs", false).is_none());
        assert!(fuzzy_match(b"xyz", b"abc", false).is_none());
        assert!(fuzzy_match(b"", b"abc", false).is_none());
        assert!(fuzzy_match(b"abcd", b"abc", false).is_none());
    }

    #[test]
    fn consecutive_and_boundary_outperform_scattered() {
        let consecutive = fuzzy_match(b"rep", b"report.rs", false).unwrap();
        let scattered = fuzzy_match(b"rep", b"rxexpxort.rs", false).unwrap();
        assert!(consecutive.score > scattered.score);
        assert!(consecutive.span < scattered.span);

        let boundary = fuzzy_match(b"b", b"foo-bar", false).unwrap();
        let middle = fuzzy_match(b"b", b"foobar", false).unwrap();
        // Both have same span; boundary gets the bonus.
        assert!(boundary.score > middle.score);
    }

    #[test]
    fn prefers_shorter_span_and_earlier_start() {
        let tight = fuzzy_match(b"ab", b"axxx_ab", false).unwrap();
        let loose = fuzzy_match(b"ab", b"axxxabbbb", false).unwrap();
        assert!(tight.score >= loose.score);
        let early = fuzzy_match(b"x", b"x---x", false).unwrap();
        assert_eq!(early.start, 0);
        assert_eq!(early.span, 1);
    }

    #[test]
    fn unicode_case_and_invalid_bytes() {
        let hit = fuzzy_match("CAFÉ".as_bytes(), "Café".as_bytes(), false).unwrap();
        assert!(hit.score > 0);
        assert!(fuzzy_match("CAFÉ".as_bytes(), "Café".as_bytes(), true).is_none());
        assert!(fuzzy_match(b"BAD", b"bad\xffname", true).is_none());
        assert!(fuzzy_match(b"BAD", b"bad\xffname", false).is_some());
        assert!(fuzzy_match(b"BN", b"bad\xffname", false).is_some());
    }

    #[test]
    fn accumulate_sums_scores() {
        let mut total = FuzzyScore::default();
        let a = FuzzyScore {
            score: 10,
            span: 2,
            start: 0,
        };
        let b = FuzzyScore {
            score: 20,
            span: 3,
            start: 1,
        };
        total.accumulate(&a);
        total.accumulate(&b);
        assert_eq!(
            total,
            FuzzyScore {
                score: 30,
                span: 5,
                start: 1
            }
        );
    }
}

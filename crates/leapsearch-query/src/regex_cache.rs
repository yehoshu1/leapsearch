//! Bounded LRU cache for compiled byte regexes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use regex::bytes::{Regex, RegexBuilder};

/// Regex compile limits chosen for interactive query use.
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;
/// DFA cache limit passed to the regex engine.
pub const REGEX_DFA_SIZE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RegexKey {
    pattern: Vec<u8>,
    case_sensitive: bool,
    unicode: bool,
}

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<RegexKey, Arc<Regex>>,
    order: VecDeque<RegexKey>,
}

/// Thread-safe bounded LRU cache keyed by pattern bytes, case policy and
/// Unicode mode.
#[derive(Debug)]
pub struct RegexCache {
    inner: Mutex<CacheInner>,
    capacity: usize,
}

impl Default for RegexCache {
    fn default() -> Self {
        Self::new(64)
    }
}

impl RegexCache {
    /// Creates a cache holding at most `capacity` compiled regexes.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
            capacity: capacity.max(1),
        }
    }

    /// Number of currently cached regexes.
    #[must_use]
    pub fn len(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.map.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a compiled regex, compiling and inserting on a miss.
    pub fn get_or_compile(
        &self,
        pattern: &[u8],
        case_sensitive: bool,
        unicode: bool,
    ) -> Result<Arc<Regex>, String> {
        let key = RegexKey {
            pattern: pattern.to_vec(),
            case_sensitive,
            unicode,
        };
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(found) = inner.map.get(&key).cloned() {
                if let Some(pos) = inner.order.iter().position(|existing| existing == &key) {
                    inner.order.remove(pos);
                }
                inner.order.push_back(key);
                return Ok(found);
            }
        }
        let compiled = Arc::new(compile_bounded(pattern, case_sensitive, unicode)?);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(found) = inner.map.get(&key).cloned() {
            return Ok(found);
        }
        while inner.map.len() >= self.capacity {
            if let Some(evicted) = inner.order.pop_front() {
                inner.map.remove(&evicted);
            } else {
                break;
            }
        }
        inner.order.push_back(key.clone());
        inner.map.insert(key, Arc::clone(&compiled));
        Ok(compiled)
    }
}

/// Converts raw pattern bytes into a UTF-8 regex pattern string, escaping any
/// invalid UTF-8 bytes as `\xHH`.
#[must_use]
pub fn pattern_bytes_to_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let mut out = String::new();
            let mut remaining = bytes;
            while !remaining.is_empty() {
                match std::str::from_utf8(remaining) {
                    Ok(valid) => {
                        out.push_str(valid);
                        break;
                    }
                    Err(err) => {
                        let valid_len = err.valid_up_to();
                        if valid_len > 0 {
                            out.push_str(
                                std::str::from_utf8(&remaining[..valid_len])
                                    .expect("validated prefix is UTF-8"),
                            );
                        }
                        let invalid_len = err.error_len().unwrap_or(remaining.len() - valid_len);
                        for &byte in &remaining[valid_len..valid_len + invalid_len] {
                            out.push_str(&format!("\\x{byte:02x}"));
                        }
                        remaining = &remaining[valid_len + invalid_len..];
                    }
                }
            }
            out
        }
    }
}

/// Compiles a byte regex with the interactive limits applied.
pub fn compile_bounded(
    pattern: &[u8],
    case_sensitive: bool,
    unicode: bool,
) -> Result<Regex, String> {
    let text = pattern_bytes_to_string(pattern);
    let mut builder = RegexBuilder::new(&text);
    builder
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .unicode(unicode)
        .case_insensitive(!case_sensitive);
    builder.build().map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_and_respects_case_policy() {
        let cache = RegexCache::new(2);
        let ci = cache.get_or_compile(b"foo", false, true).unwrap();
        assert!(ci.is_match(b"FOO"));
        let cs = cache.get_or_compile(b"foo", true, true).unwrap();
        assert!(!cs.is_match(b"FOO"));
        assert!(
            crate::regex_cache::RegexCache::get_or_compile(&cache, b"bar", false, true).is_ok()
        );
        // Second lookup reuses cached regexes; capacity eviction keeps len <= 2.
        assert_eq!(cache.len(), 2);
        assert!(cache.get_or_compile(b"[", false, true).is_err());
    }

    #[test]
    fn unicode_mode_matters_for_byte_patterns() {
        let cache = RegexCache::new(4);
        let uni = cache.get_or_compile(b"\\xff", false, true).unwrap();
        assert!(uni.is_match("ÿ".as_bytes()));
        assert!(!uni.is_match(b"\xff"));
        let raw = cache.get_or_compile(b"\\xff", false, false).unwrap();
        assert!(raw.is_match(b"\xff"));
        assert!(!raw.is_match("ÿ".as_bytes()));
    }

    #[test]
    fn invalid_utf8_patterns_are_escaped() {
        assert_eq!(pattern_bytes_to_string(b"ab\xffc"), "ab\\xffc");
        assert_eq!(pattern_bytes_to_string(b"caf\xc3\xa9"), "café");
        let cache = RegexCache::default();
        assert!(cache.is_empty());
        let re = cache.get_or_compile(b"ab\xffc", false, false).unwrap();
        assert!(re.is_match(b"xxab\xffcyy"));
        assert!(!cache.is_empty());
    }

    #[test]
    fn evicts_least_recently_used() {
        let cache = RegexCache::new(2);
        let _ = cache.get_or_compile(b"a", false, true).unwrap();
        let _ = cache.get_or_compile(b"b", false, true).unwrap();
        let _ = cache.get_or_compile(b"a", false, true).unwrap(); // touch a
        let _ = cache.get_or_compile(b"c", false, true).unwrap(); // evicts b
        assert_eq!(cache.len(), 2);
        let inner = cache.inner.lock().unwrap();
        assert!(inner.map.contains_key(&RegexKey {
            pattern: b"a".to_vec(),
            case_sensitive: false,
            unicode: true
        }));
        assert!(!inner.map.contains_key(&RegexKey {
            pattern: b"b".to_vec(),
            case_sensitive: false,
            unicode: true
        }));
    }
}

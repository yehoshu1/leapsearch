//! Persistent search and run history (separate user-private sidecar file).
//!
//! History is bound to the configured XDG/config directory, pruned by the
//! retention settings, and never mixed into the index snapshot or cache.
//! Raw filesystem paths are stored as hex to preserve arbitrary bytes.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::HistorySettings;

/// File name of the history sidecar inside the config directory.
pub const HISTORY_FILE_NAME: &str = "history.toml";

/// One remembered search query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SearchHistoryEntry {
    pub query: String,
    pub searched_unix: i64,
    pub count: u64,
}

/// One remembered opened/executed path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RunHistoryEntry {
    /// Raw path bytes encoded as lowercase hex.
    pub path_hex: String,
    /// Escaped display form for menus/logs.
    pub display: String,
    pub ran_unix: i64,
    pub count: u64,
}

impl RunHistoryEntry {
    /// Decodes the raw path bytes.
    #[must_use]
    pub fn raw_path(&self) -> Option<Vec<u8>> {
        decode_hex(&self.path_hex)
    }
}

/// Persistent search/run history document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryStore {
    pub search: Vec<SearchHistoryEntry>,
    pub run: Vec<RunHistoryEntry>,
}

/// Returns the history sidecar path inside `config_dir`.
#[must_use]
pub fn history_path(config_dir: &Path) -> PathBuf {
    config_dir.join(HISTORY_FILE_NAME)
}

impl HistoryStore {
    /// Loads history from `path`. Missing or corrupt files yield an empty
    /// store; corrupt files are renamed to `.corrupt` when possible.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => match toml::from_slice::<Self>(&bytes) {
                Ok(mut store) => {
                    store.search.retain(|entry| !entry.query.is_empty());
                    store.run.retain(|entry| entry.raw_path().is_some());
                    store
                }
                Err(_) => {
                    let mut quarantine = path.as_os_str().to_os_string();
                    quarantine.push(".corrupt");
                    let _ = fs::rename(path, PathBuf::from(quarantine));
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Atomically saves history with private permissions.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let text = toml::to_string_pretty(self)
            .map_err(|err| std::io::Error::other(format!("history serialize: {err}")))?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Records a search, honoring settings and retention; returns true when
    /// the entry was added or updated.
    pub fn record_search(
        &mut self,
        query: &str,
        now_unix: i64,
        settings: &HistorySettings,
    ) -> bool {
        if !settings.enable_search_history || query.trim().is_empty() {
            return false;
        }
        if let Some(existing) = self.search.iter_mut().find(|entry| entry.query == query) {
            existing.count = existing.count.saturating_add(1);
            existing.searched_unix = now_unix;
        } else {
            self.search.push(SearchHistoryEntry {
                query: query.to_owned(),
                searched_unix: now_unix,
                count: 1,
            });
        }
        self.prune(now_unix, settings);
        true
    }

    /// Records an opened/executed path.
    pub fn record_run(
        &mut self,
        raw_path: &[u8],
        display: &str,
        now_unix: i64,
        settings: &HistorySettings,
    ) -> bool {
        if !settings.enable_run_history {
            return false;
        }
        let hex = encode_hex(raw_path);
        if let Some(existing) = self.run.iter_mut().find(|entry| entry.path_hex == hex) {
            existing.count = existing.count.saturating_add(1);
            existing.ran_unix = now_unix;
            existing.display = display.to_owned();
        } else {
            self.run.push(RunHistoryEntry {
                path_hex: hex,
                display: display.to_owned(),
                ran_unix: now_unix,
                count: 1,
            });
        }
        self.prune(now_unix, settings);
        true
    }

    /// Removes entries older than the configured retention windows.
    pub fn prune(&mut self, now_unix: i64, settings: &HistorySettings) {
        let search_cutoff = if settings.enable_search_history && settings.search_history_days > 0 {
            now_unix.saturating_sub(i64::from(settings.search_history_days) * 86_400)
        } else {
            i64::MIN
        };
        if !settings.enable_search_history || settings.search_history_days == 0 {
            if !settings.enable_search_history {
                self.search.clear();
            }
        } else {
            self.search
                .retain(|entry| entry.searched_unix >= search_cutoff);
        }
        let run_cutoff = if settings.enable_run_history && settings.run_history_days > 0 {
            now_unix.saturating_sub(i64::from(settings.run_history_days) * 86_400)
        } else {
            i64::MIN
        };
        if !settings.enable_run_history {
            self.run.clear();
        } else if settings.run_history_days > 0 {
            self.run.retain(|entry| entry.ran_unix >= run_cutoff);
        }
        // Bound total size as a safety net against runaway history files.
        self.search
            .sort_by_key(|entry| std::cmp::Reverse(entry.searched_unix));
        self.search.truncate(500);
        self.run
            .sort_by_key(|entry| std::cmp::Reverse(entry.ran_unix));
        self.run.truncate(500);
    }

    /// Clears search history only.
    pub fn clear_search(&mut self) {
        self.search.clear();
    }

    /// Clears run history only.
    pub fn clear_run(&mut self) {
        self.run.clear();
    }

    /// Search history entries newest first.
    #[must_use]
    pub fn recent_searches(&self) -> Vec<&SearchHistoryEntry> {
        let mut out: Vec<_> = self.search.iter().collect();
        out.sort_by_key(|entry| std::cmp::Reverse(entry.searched_unix));
        out
    }

    /// Run history entries newest first.
    #[must_use]
    pub fn recent_runs(&self) -> Vec<&RunHistoryEntry> {
        let mut out: Vec<_> = self.run.iter().collect();
        out.sort_by_key(|entry| std::cmp::Reverse(entry.ran_unix));
        out
    }
}

/// Bookmark import/export document (TOML).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct BookmarkFile {
    bookmarks: Vec<crate::config::BookmarkConfig>,
}

/// Export bookmarks to a private TOML file (0600, atomic temp+rename).
pub fn export_bookmarks(
    path: &Path,
    bookmarks: &[crate::config::BookmarkConfig],
) -> Result<usize, String> {
    let text = toml::to_string_pretty(&BookmarkFile {
        bookmarks: bookmarks.to_vec(),
    })
    .map_err(|err| format!("bookmark serialize failed: {err}"))?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|err| err.to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| err.to_string())?;
        file.write_all(text.as_bytes())
            .map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|err| err.to_string())?;
    Ok(bookmarks.len())
}

/// Import bookmarks from a TOML export file or a simple `name<TAB>query`
/// text list. Blank lines and `#` comments are ignored; invalid rows are
/// reported with a line number.
pub fn import_bookmarks(path: &Path) -> Result<Vec<crate::config::BookmarkConfig>, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if let Ok(file) = toml::from_str::<BookmarkFile>(&text)
        && !file.bookmarks.is_empty()
    {
        let mut out = Vec::new();
        for bookmark in file.bookmarks {
            if bookmark.name.trim().is_empty() || bookmark.query.trim().is_empty() {
                return Err("imported bookmark has an empty name or query".to_owned());
            }
            out.push(bookmark);
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, query) = line.split_once('\t').ok_or_else(|| {
            format!(
                "line {}: expected name<TAB>query (or a TOML bookmark export)",
                line_index + 1
            )
        })?;
        let name = name.trim();
        let query = query.trim();
        if name.is_empty() || query.is_empty() {
            return Err(format!(
                "line {}: empty bookmark name or query",
                line_index + 1
            ));
        }
        out.push(crate::config::BookmarkConfig {
            name: name.to_owned(),
            query: query.to_owned(),
            filter: String::new(),
            sort: crate::config::SortField::Name,
            sort_descending: false,
            view: crate::config::ViewMode::Details,
        });
    }
    if out.is_empty() {
        return Err("no bookmarks found in import file".to_owned());
    }
    Ok(out)
}

/// Encodes raw bytes as lowercase hex for config/sidecar storage.
#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Decodes lowercase/uppercase hex bytes.
#[must_use]
pub fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for index in (0..bytes.len()).step_by(2) {
        let high = hex_digit(bytes[index])?;
        let low = hex_digit(bytes[index + 1])?;
        out.push((high << 4) | low);
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Increments/sets run counts in a config map keyed by hex path.
pub fn update_run_count(
    map: &mut BTreeMap<String, crate::config::RunCountRecord>,
    raw_path: &[u8],
    now_unix: i64,
    absolute_count: Option<u64>,
) {
    let key = encode_hex(raw_path);
    let entry = map.entry(key).or_default();
    if let Some(count) = absolute_count {
        entry.count = count;
    } else {
        entry.count = entry.count.saturating_add(1);
    }
    entry.last_run_unix = now_unix;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_roundtrip_and_private_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cfg").join(HISTORY_FILE_NAME);
        let settings = HistorySettings::default();
        let mut store = HistoryStore::default();
        assert!(store.record_search("report", 1000, &settings));
        assert!(store.record_run(
            b"/tmp/bad\xffname".as_slice(),
            "bad\\xffname",
            1001,
            &settings
        ));
        store.save(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = HistoryStore::load(&path);
        assert_eq!(loaded.search.len(), 1);
        assert_eq!(loaded.search[0].query, "report");
        assert_eq!(loaded.run.len(), 1);
        assert_eq!(loaded.run[0].raw_path().unwrap(), b"/tmp/bad\xffname");
    }

    #[test]
    fn retention_and_disabled_settings_prune() {
        let mut store = HistoryStore::default();
        let mut settings = HistorySettings {
            search_history_days: 1,
            run_history_days: 1,
            ..HistorySettings::default()
        };
        store.record_search("old", 10, &settings);
        store.record_search("new", 3 * 86_400, &settings);
        store.record_run(b"/tmp/old", "old", 10, &settings);
        store.record_run(b"/tmp/new", "new", 3 * 86_400, &settings);
        assert_eq!(store.search.len(), 1);
        assert_eq!(store.search[0].query, "new");
        assert_eq!(store.run.len(), 1);

        settings.enable_search_history = false;
        settings.enable_run_history = false;
        store.prune(4 * 86_400, &settings);
        assert!(store.search.is_empty());
        assert!(store.run.is_empty());
        assert!(!store.record_search("x", 5 * 86_400, &settings));
    }

    #[test]
    fn corrupt_history_is_quarantined_and_missing_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(HISTORY_FILE_NAME);
        assert_eq!(HistoryStore::load(&path), HistoryStore::default());
        fs::write(&path, "not = [valid").unwrap();
        assert_eq!(HistoryStore::load(&path), HistoryStore::default());
        assert!(!path.exists());
        assert!(temp.path().join("history.toml.corrupt").exists());
    }

    #[test]
    fn recent_ordering_and_run_counts() {
        let mut store = HistoryStore::default();
        let settings = HistorySettings::default();
        store.record_search("a", 1, &settings);
        store.record_search("b", 2, &settings);
        store.record_search("a", 3, &settings);
        let recent = store.recent_searches();
        assert_eq!(recent[0].query, "a");
        assert_eq!(recent[0].count, 2);

        let mut map = BTreeMap::new();
        update_run_count(&mut map, b"/tmp/a", 10, None);
        update_run_count(&mut map, b"/tmp/a", 20, None);
        update_run_count(&mut map, b"/tmp/a", 30, Some(7));
        let record = map.get(&encode_hex(b"/tmp/a")).unwrap();
        assert_eq!(record.count, 7);
        assert_eq!(record.last_run_unix, 30);
    }
    #[test]
    fn bookmark_export_import_roundtrip_and_text_list() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bookmarks.toml");
        let bookmarks = vec![
            crate::config::BookmarkConfig {
                name: "Reports".to_owned(),
                query: "report ext:pdf".to_owned(),
                filter: "Documents".to_owned(),
                sort: crate::config::SortField::DateModified,
                sort_descending: true,
                view: crate::config::ViewMode::Details,
            },
            crate::config::BookmarkConfig {
                name: "Code".to_owned(),
                query: "ext:rs".to_owned(),
                filter: String::new(),
                sort: crate::config::SortField::Name,
                sort_descending: false,
                view: crate::config::ViewMode::MediumThumbnails,
            },
        ];
        assert_eq!(export_bookmarks(&path, &bookmarks).unwrap(), 2);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let imported = import_bookmarks(&path).unwrap();
        assert_eq!(imported, bookmarks);

        let text_path = temp.path().join("list.txt");
        fs::write(&text_path, "# bookmarks\nReports\treport\nCode\text:rs\n").unwrap();
        let imported = import_bookmarks(&text_path).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0].name, "Reports");
        assert_eq!(imported[1].query, "ext:rs");

        fs::write(&text_path, "missing-tab\n").unwrap();
        assert!(import_bookmarks(&text_path).unwrap_err().contains("line 1"));
        assert!(import_bookmarks(&temp.path().join("missing.toml")).is_err());
    }
}

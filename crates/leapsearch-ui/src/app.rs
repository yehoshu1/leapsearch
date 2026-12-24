//! Rune desktop UI shell for leapsearch.
//!
//! Layout follows the classic Everything search window: menu bar, full-width
//! search field, multi-column virtualised result table and status bar. File
//! scanning, monitoring, persistence and query evaluation all run through
//! `leapsearch-app` workers or `rune::Latest` background tasks; the UI thread
//! only renders state and handles input.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anomaly_rune_ui::{
    AboutLink, AboutPane, Button, ButtonSize, ButtonTone, Callout, Channel, DensityProfile,
    EmptyState, ModalPanel, ModalWidth, Paint, SettingsRow, SettingsSection, StatusPill,
    SurfaceLevel, Tone, UpdateStatus, surface,
};
use leapsearch_app::config::{
    AppConfig, COLUMN_MAX_WIDTH, ContextMenuVisibility, FilterConfig, RootConfig, RunCountRecord,
    SingleClickOpen, SortField, ViewMode, WindowSizePreset, XdgDirs, column_min_width,
    home_dir_bytes, load_or_create_config,
};
use leapsearch_app::coordinator::Coordinator;
use leapsearch_app::instance::{InstanceAcquisition, acquire_or_activate_with};
use leapsearch_app::ipc::{ActivationServer, IpcRequest};
use leapsearch_app::platform;
use leapsearch_app::platform::{ConflictPolicy, LinuxDesktop, OpenWithApp, PlatformCapabilities};
use leapsearch_app::status::{RootProgress, ScanStage};
use leapsearch_app::system::MountView;
use leapsearch_app::updates::{self, InstallChannel, UpdateCheck, UpdateTools};
use leapsearch_app::userdata::{HistoryStore, history_path, update_run_count};
use leapsearch_app::workers::{
    EngineRuntime, FastSortPolicy, MonitorRuntime, OperatorPrecedence, RunMeta, SearchBackend,
    SearchOptions, SearchPage, SortKey, demo_backend,
};
use leapsearch_types::{FileKind, Timestamp};
use rune::tok::{self, type_};
use rune::{
    Align, App, AppHandle, AppSpec, ClipboardContent, Color, Cursor, Cx, Drag, DragItem, El,
    GrowthSpec, Key, KeyEvent, Latest, Phase, ScrollSpec, Side, TextEdit, Tx, WakeKey,
    WindowHandle, col, el, icon, row, text, text_input,
};
use rune_kit::{ScrollBar, ScrollBarStyle};

use rune_theme_opencode::icons;

use crate::commands::{self, CommandId, EntryAction, MenuEntry};
use crate::options::{OptionsPage, OptionsState};
use crate::views;

/// Height of one result row, in points.
pub const ROW_HEIGHT: f32 = 24.0;
/// Height of the table header row.
pub const HEADER_HEIGHT: f32 = 28.0;
/// Height of a menu-bar item and the overall top chrome strip, including
/// balanced breathing room above/below and before the menu bar. The extra
/// point accounts for the border-bottom painted inside the strip.
const MENU_BAR_HEIGHT: f32 = 28.0;
const MENU_BAR_PAD_TOP: f32 = 8.0;
const MENU_BAR_PAD_BOTTOM: f32 = 8.0;
const MENU_BAR_PAD_X: f32 = 8.0;
const MENU_BAR_TOTAL_HEIGHT: f32 = MENU_BAR_HEIGHT + MENU_BAR_PAD_TOP + MENU_BAR_PAD_BOTTOM + 1.0;
/// Gap between a menu item's box and its dropdown so the dropdown starts
/// flush with the bottom edge of the padded menu strip.
const MENU_DROPDOWN_GAP: f32 = MENU_BAR_PAD_BOTTOM + 1.0;
/// Height of the search field strip.
const SEARCH_BAR_HEIGHT: f32 = 44.0;
/// Maximum width of the history-suggestion popover under the search field.
const SUGGESTIONS_WIDTH: f32 = 480.0;
/// Responsive thumbnail-grid cell sizes (width, height) for each view mode.
const MEDIUM_TILE: (f32, f32) = (128.0, 130.0);
const LARGE_TILE: (f32, f32) = (220.0, 212.0);
const EXTRA_LARGE_TILE: (f32, f32) = (360.0, 332.0);
/// Synthetic corpus size used by headless scenes/tests.
pub const DEMO_ROWS: usize = 20_000;
/// Maximum rows delivered per result page (query engine clamps at 500).
pub const PAGE_SIZE: usize = 500;
/// Poll interval for the live monitor worker.
pub const MONITOR_POLL: Duration = Duration::from_millis(25);
/// Window size approximating a comfortable Everything window.
pub const WINDOW_SIZE: (f32, f32) = (1100.0, 720.0);

const MENUS: [(&str, MenuKind); 9] = [
    ("File", MenuKind::File),
    ("Edit", MenuKind::Edit),
    ("View", MenuKind::View),
    ("Search", MenuKind::Search),
    ("Index", MenuKind::Index),
    ("History", MenuKind::History),
    ("Bookmarks", MenuKind::Bookmarks),
    ("Tools", MenuKind::Tools),
    ("Help", MenuKind::Help),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    File,
    Edit,
    View,
    Search,
    Index,
    History,
    Bookmarks,
    Tools,
    Help,
}

impl MenuKind {
    fn id(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Edit => "edit",
            Self::View => "view",
            Self::Search => "search",
            Self::Index => "index",
            Self::History => "history",
            Self::Bookmarks => "bookmarks",
            Self::Tools => "tools",
            Self::Help => "help",
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuAction {
    OpenSettings,
    RescanAll,
    RebuildCache,
    Quit,
    ClearSearch,
    CopySelectedPath,
    CopySelectedName,
    ToggleCase,
    ToggleRegex,
    ToggleFuzzy,
    TogglePath,
    ClearHistory,
    BookmarkCurrent,
    ClearBookmarks,
    OpenConfig,
    RevealCache,
    RevealSelected,
    Shortcuts,
    About,
}

/// One displayed search result row.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub path: String,
    pub raw_path: Vec<u8>,
    pub size: u64,
    pub kind: FileKind,
    pub mtime: Option<Timestamp>,
    pub ctime: Option<Timestamp>,
    pub btime: Option<Timestamp>,
    pub atime: Option<Timestamp>,
    pub mode: Option<u32>,
}

/// One editable root row in the settings panel.
#[derive(Clone)]
pub struct SettingsRoot {
    pub id: u32,
    pub path: TextEdit,
    pub original_display: String,
    pub raw_path: Vec<u8>,
    pub exclusions: TextEdit,
    pub cross_mounts: bool,
    pub include_hidden: bool,
    pub follow_symlinks: bool,
    pub monitor_changes: bool,
    pub buffer_size_kb: TextEdit,
    pub rescan_on_full_buffer: bool,
    pub rescan_schedule: leapsearch_app::config::RescanSchedule,
    pub rescan_daily_at: TextEdit,
    pub rescan_every_hours: TextEdit,
    pub include_only_files: TextEdit,
    pub exclude_files: TextEdit,
}

/// Editable settings state shown in the settings panel.
#[derive(Clone)]
pub struct SettingsState {
    pub roots: Vec<SettingsRoot>,
    pub error: Option<String>,
}

impl SettingsState {
    pub fn from_config(config: &AppConfig) -> Self {
        let roots = config
            .roots
            .iter()
            .map(|root| {
                let raw_path = root.raw_path().unwrap_or_default();
                let path = String::from_utf8_lossy(&raw_path).into_owned();
                SettingsRoot {
                    id: root.id,
                    path: TextEdit::new(path.clone()),
                    original_display: path,
                    raw_path,
                    exclusions: TextEdit::new(root.exclusions.join("; ")),
                    cross_mounts: root.cross_mounts,
                    include_hidden: root.include_hidden,
                    follow_symlinks: root.follow_symlinks,
                    monitor_changes: root.monitor_changes,
                    buffer_size_kb: TextEdit::new(root.buffer_size_kb.to_string()),
                    rescan_on_full_buffer: root.rescan_on_full_buffer,
                    rescan_schedule: root.rescan_schedule,
                    rescan_daily_at: TextEdit::new(root.rescan_daily_at.clone()),
                    rescan_every_hours: TextEdit::new(root.rescan_every_hours.to_string()),
                    include_only_files: TextEdit::new(root.include_only_files.join("; ")),
                    exclude_files: TextEdit::new(root.exclude_files.join("; ")),
                }
            })
            .collect();
        Self { roots, error: None }
    }
}

type ThumbnailResultPayload = (String, Result<Arc<[u8]>, String>);
type PreviewTextResultPayload = (String, Result<String, String>);

/// Result of a bookmark import/export worker task.
#[derive(Debug, Clone)]
pub enum BookmarkIoResult {
    Imported(Vec<leapsearch_app::config::BookmarkConfig>),
    Exported(usize),
}

/// Answer wrapper tagged with the UI request generation.
struct SearchPayload {
    generation: u64,
    page: SearchPage,
}

/// Confirmation dialog action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    TrashSelected,
    RebuildCache,
    ClearSearchHistory,
    ClearRunHistory,
}

/// Advanced search form fields.
pub struct AdvancedFields {
    pub text: TextEdit,
    pub path: TextEdit,
    pub ext: TextEdit,
    pub size: TextEdit,
    pub mtime: TextEdit,
    pub ctime: TextEdit,
    pub uid: TextEdit,
    pub gid: TextEdit,
    pub kind: TextEdit,
    pub match_case: bool,
    pub whole_word: bool,
    pub match_path: bool,
    pub diacritics: bool,
    pub regex: bool,
}

impl AdvancedFields {
    pub fn new() -> Self {
        Self {
            text: TextEdit::new(""),
            path: TextEdit::new(""),
            ext: TextEdit::new(""),
            size: TextEdit::new(""),
            mtime: TextEdit::new(""),
            ctime: TextEdit::new(""),
            uid: TextEdit::new(""),
            gid: TextEdit::new(""),
            kind: TextEdit::new(""),
            match_case: false,
            whole_word: false,
            match_path: false,
            diacritics: false,
            regex: false,
        }
    }
}

/// In-window modal overlay dialogs (beyond Options and menus).
#[allow(clippy::large_enum_variant)]
pub enum OverlayDialog {
    Confirm {
        title: String,
        message: String,
        action: ConfirmAction,
    },
    Properties {
        title: String,
        lines: Vec<String>,
        loading: bool,
    },
    Rename {
        index: usize,
        edit: TextEdit,
        error: Option<String>,
    },
    GoToPath {
        edit: TextEdit,
        error: Option<String>,
    },
    Export {
        path: TextEdit,
        selected_only: bool,
        format: usize,
        include_header: bool,
        escape_paths: bool,
        error: Option<String>,
        result: Option<String>,
    },
    AdvancedSearch {
        fields: AdvancedFields,
        preview: Option<String>,
        error: Option<String>,
    },
    Filters {
        name: TextEdit,
        query: TextEdit,
        editing: Option<usize>,
        error: Option<String>,
    },
    Bookmarks {
        name: TextEdit,
        query: TextEdit,
        editing: Option<usize>,
        error: Option<String>,
        io_path: TextEdit,
        message: Option<String>,
    },
    AddBookmark {
        name: TextEdit,
        query: TextEdit,
    },
    AddFilter {
        name: TextEdit,
        query: TextEdit,
    },
    OpenFileList {
        path: TextEdit,
        error: Option<String>,
    },
    FileListEditor {
        path: TextEdit,
        content: TextEdit,
        error: Option<String>,
    },
    Destination {
        move_paths: bool,
        path: TextEdit,
        conflict: ConflictPolicy,
        error: Option<String>,
    },
    RunCount {
        path_hex: String,
        display: String,
        edit: TextEdit,
        error: Option<String>,
    },
    UpdateAvailable {
        version: String,
        can_install: bool,
        installing: bool,
        error: Option<String>,
    },
}

/// Clipboard copy variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyKind {
    Name,
    Path,
    FullName,
    Json,
    UriList,
}

/// One open context menu and its built entries.
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub entries: Vec<MenuEntry>,
    pub focus: Vec<usize>,
    pub help: String,
}

/// Read-only virtual file list loaded from a newline-delimited path list.
#[derive(Clone)]
pub struct VirtualFileList {
    pub name: String,
    pub path: PathBuf,
    pub entries: Vec<Row>,
    pub error: Option<String>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn escape_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out
}

fn path_from_bytes(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif", ".ico",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn is_text_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".txt", ".md", ".log", ".json", ".jsonl", ".csv", ".tsv", ".toml", ".yaml", ".yml", ".rs",
        ".c", ".h", ".cpp", ".py", ".js", ".ts", ".sh", ".conf", ".ini", ".xml", ".html", ".css",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Cache key by raw path + mtime + size (metadata changes invalidate).
#[must_use]
pub fn thumbnail_key(row: &Row) -> String {
    format!(
        "{}|{}|{}|{}",
        leapsearch_app::userdata::encode_hex(&row.raw_path),
        row.mtime
            .map_or(String::new(), |ts| format!("{}.{}", ts.sec, ts.nsec)),
        row.size,
        row.mode.unwrap_or(0)
    )
}

fn thumbnail_cache_file(cache_dir: Option<&Path>, key: &str) -> Option<PathBuf> {
    let dir = cache_dir?.join("thumbnails");
    // Stable FNV-1a hash for a filesystem-safe cache file name.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(dir.join(format!("{hash:016x}.bin")))
}

/// Worker: reads image bytes for a thumbnail, using the rebuildable disk cache.
fn read_thumbnail_bytes(raw_path: &[u8], cache_file: Option<&Path>) -> Result<Arc<[u8]>, String> {
    if let Some(cache) = cache_file
        && let Ok(bytes) = std::fs::read(cache)
        && !bytes.is_empty()
    {
        return Ok(bytes.into());
    }
    let path = path_from_bytes(raw_path);
    let meta = std::fs::metadata(path).map_err(|err| format!("thumbnail read failed: {err}"))?;
    if meta.len() > 16 * 1024 * 1024 {
        return Err("image too large for thumbnail".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|err| format!("thumbnail read failed: {err}"))?;
    if let Some(cache) = cache_file {
        if let Some(parent) = cache.parent() {
            let _ = std::fs::create_dir_all(parent);
            let _ = std::fs::set_permissions(
                parent,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            );
        }
        let _ = std::fs::write(cache, &bytes);
        let _ =
            std::fs::set_permissions(cache, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    }
    Ok(bytes.into())
}

/// Worker: reads a bounded UTF-8-safe text preview (never indexes content).
fn read_text_preview(raw_path: &[u8]) -> Result<String, String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path_from_bytes(raw_path))
        .map_err(|err| format!("preview read failed: {err}"))?;
    let mut buffer = vec![0u8; 8192];
    let read = file
        .read(&mut buffer)
        .map_err(|err| format!("preview read failed: {err}"))?;
    buffer.truncate(read);
    let lossy = String::from_utf8_lossy(&buffer);
    let mut out = String::new();
    for ch in lossy.chars() {
        if out.chars().count() >= 2000 {
            out.push('…');
            break;
        }
        match ch {
            '\n' | '\t' => out.push(ch),
            '\r' => out.push('\n'),
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Builds the worker-facing run metadata map from persisted config counts.
fn build_run_meta(config: &AppConfig) -> Arc<std::collections::HashMap<Vec<u8>, RunMeta>> {
    let mut map = std::collections::HashMap::with_capacity(config.run_counts.len());
    for (key, record) in &config.run_counts {
        if let Some(raw) = leapsearch_app::userdata::decode_hex(key) {
            map.insert(
                raw,
                RunMeta {
                    count: record.count,
                    last_run_unix: record.last_run_unix,
                },
            );
        }
    }
    Arc::new(map)
}

/// Parses a plain path-list document into result rows (worker-side helper).
pub fn parse_file_list(bytes: &[u8]) -> Vec<Row> {
    let mut rows = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let start = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .unwrap_or(line.len());
        let trimmed_raw = &line[start..];
        if trimmed_raw.is_empty() || trimmed_raw[0] == b'#' {
            continue;
        }
        let trimmed = unescape_list_line(trimmed_raw);
        let is_dir = trimmed.ends_with(b"/");
        let name_bytes = trimmed
            .split(|b| *b == b'/')
            .rev()
            .find(|part| !part.is_empty())
            .unwrap_or(trimmed.as_slice());
        rows.push(Row {
            name: escape_bytes(name_bytes),
            path: escape_bytes(&trimmed),
            raw_path: trimmed,
            size: 0,
            kind: if is_dir {
                FileKind::Dir
            } else {
                FileKind::File
            },
            mtime: None,
            ctime: None,
            btime: None,
            atime: None,
            mode: None,
        });
    }
    rows
}

/// Decodes `\\` and `\xNN` escapes produced by the file list editor.
fn unescape_list_line(line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if line[index] == b'\\' && index + 1 < line.len() {
            match line[index + 1] {
                b'\\' => {
                    out.push(b'\\');
                    index += 2;
                    continue;
                }
                b'x' if index + 3 < line.len() => {
                    if let (Some(high), Some(low)) =
                        (hex_val(line[index + 2]), hex_val(line[index + 3]))
                    {
                        out.push((high << 4) | low);
                        index += 4;
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(line[index]);
        index += 1;
    }
    out
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Filters virtual file list rows by a case-insensitive substring query.
pub fn filter_virtual_rows(entries: &[Row], query: &str, path_scope: bool) -> Vec<Row> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|row| {
            let hay = if path_scope {
                row.path.to_ascii_lowercase()
            } else {
                row.name.to_ascii_lowercase()
            };
            hay.contains(&query)
        })
        .cloned()
        .collect()
}

/// Active drag of a result-table column boundary.
#[derive(Clone, Debug)]
pub(crate) struct ColumnResizeState {
    left: String,
    right: String,
    actual: Vec<(String, f32)>,
    pending: usize,
    normalized: bool,
    path_auto: bool,
    start_left: f32,
    start_right: f32,
    orig_widths: BTreeMap<String, u32>,
    changed: bool,
}

/// UI state for the search window.
pub struct SearchState {
    input: TextEdit,
    /// Last query text submitted/committed (used when search-as-you-type is off).
    committed_input: String,
    last_request_key: String,
    last_requested_version: u64,
    last_request_instant: Instant,
    force_refresh: bool,
    had_active_scan: bool,
    generation: u64,
    pub rows: Vec<Row>,
    pub total_matches: usize,
    pub total_size: Option<u64>,
    pub status: String,
    pub error: Option<String>,
    pub coverage: String,
    pub indexed_text: String,
    pub scan_progress: Vec<RootProgress>,
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub fuzzy_mode: bool,
    pub path_scope: bool,
    pub whole_word: bool,
    pub match_diacritics: bool,
    pub active_filter: Option<String>,
    pub active_filter_query: String,
    pub sort_key: SortKey,
    pub sort_descending: bool,
    pub selected_row: Option<usize>,
    pub selected_rows: BTreeSet<usize>,
    selection_anchor: Option<usize>,
    pub open_menu: Option<MenuKind>,
    pub menu_path: Vec<usize>,
    pub menu_help: String,
    menu_hover_switch: bool,
    pub(crate) shift_held: bool,
    pub context_menu: Option<ContextMenuState>,
    pub dialog: Option<OverlayDialog>,
    pub history: Vec<String>,
    pub run_history: Vec<String>,
    pub bookmarks: Vec<String>,
    pub config: AppConfig,
    pub home: Vec<u8>,
    pub config_path: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub settings_open: bool,
    pub settings: SettingsState,
    pub options: OptionsState,
    pub onboarding: bool,
    pub info: Option<(String, String)>,
    pub show_preview: bool,
    pub view_mode: ViewMode,
    pub on_top: String,
    pub(crate) window_focused: bool,
    pub suggestions_dismissed_for: Option<String>,
    pub suggestion_highlighted: Option<usize>,
    suggestion_text: String,
    pub(crate) column_resize: Option<ColumnResizeState>,
    pub(crate) last_resize_click: Option<(String, Instant)>,
    pub(crate) settings_saving: bool,
    settings_save_requested: bool,
    settings_close_after_save: bool,
    settings_result: Latest<Result<(), String>>,
    pub(crate) rebuild_pending: bool,
    rebuild_requested: bool,
    rebuild_result: Latest<Result<(), String>>,
    pending_config: Option<AppConfig>,
    config_save_requested: bool,
    config_save_result: Latest<Result<(), String>>,
    pending_relaunch: bool,
    update_status: UpdateStatus,
    update_detail: Option<String>,
    update_info: Option<UpdateCheck>,
    update_tools: UpdateTools,
    update_channel_override: Option<InstallChannel>,
    update_check_requested: bool,
    update_checking: bool,
    update_checked_this_session: bool,
    update_startup_armed: bool,
    update_check_result: Latest<Result<UpdateCheck, String>>,
    update_apply_result: Latest<Result<String, String>>,
    update_installing: bool,
    pending_quit: bool,
    pending_copy: Option<ClipboardContent>,
    latest: Latest<SearchPayload>,
    sidecar_dirty: bool,
    sidecar_saving: bool,
    sidecar_result: Latest<Result<(), String>>,
    history_store: HistoryStore,
    history_dir: Option<PathBuf>,
    pub(crate) mounts: Vec<MountView>,
    mounts_requested: bool,
    mounts_result: Latest<Result<Vec<MountView>, String>>,
    open_with_apps: Vec<OpenWithApp>,
    open_with_requested: bool,
    open_with_result: Latest<Vec<OpenWithApp>>,
    pub(crate) clipboard_files: Option<Vec<PathBuf>>,
    clipboard_cut: bool,
    desktop: LinuxDesktop,
    file_op_result: Latest<Result<String, String>>,
    properties_result: Latest<Result<Vec<String>, String>>,
    export_result: Latest<Result<String, String>>,
    virtual_list_request: Option<PathBuf>,
    virtual_result: Latest<Result<VirtualFileList, String>>,
    virtual_query_result: Latest<(u64, Vec<Row>)>,
    pub active_file_list: Option<VirtualFileList>,
    image_cache: Arc<rune::ImageCache>,
    thumbnail_images: HashMap<String, rune::Image>,
    thumbnail_requested: HashSet<String>,
    thumbnail_inflight: Option<String>,
    thumbnail_result: Latest<ThumbnailResultPayload>,
    preview_text_cache: HashMap<String, String>,
    preview_text_requested: HashSet<String>,
    preview_text_inflight: Option<String>,
    preview_text_result: Latest<PreviewTextResultPayload>,
    bookmark_io_result: Latest<Result<BookmarkIoResult, String>>,
    file_list_append_result: Latest<Result<(PathBuf, usize), String>>,
    file_list_watch_result: Latest<Result<(PathBuf, u64, u64), String>>,
    file_list_watch_inflight: bool,
    file_list_watch_due: Option<Instant>,
    file_list_watch_fingerprint: Option<(PathBuf, u64, u64)>,
    run_meta: Arc<std::collections::HashMap<Vec<u8>, RunMeta>>,
    registered_globals: HashMap<String, (String, Option<rune::ShortcutId>)>,
    pending_window_close: bool,
    window_seq: u32,
    pub handle_slot: Arc<std::sync::Mutex<Option<AppHandle<SearchState>>>>,
    window_slot: Arc<std::sync::Mutex<Option<WindowHandle>>>,
    applied_window_size: Option<WindowSizePreset>,
    applied_on_top: Option<bool>,
    applied_font_family: String,
    applied_tray_policy: Option<crate::tray::TrayPolicy>,
    last_single_open: Option<(usize, Instant)>,
    backend: SearchBackend,
}

impl SearchState {
    /// Initial demo state used by headless scenes/tests (no filesystem I/O).
    pub fn init() -> Self {
        let home = b"/home/me".to_vec();
        let config = AppConfig::default_with_home(&home).expect("demo home is valid");
        Self::with_backend(demo_backend(DEMO_ROWS), config, None, None, home, false)
    }

    /// Creates state over an explicit backend with defaults.
    pub fn with_backend(
        backend: SearchBackend,
        config: AppConfig,
        config_path: Option<PathBuf>,
        cache_dir: Option<PathBuf>,
        home: Vec<u8>,
        onboarding: bool,
    ) -> Self {
        let status = backend.status_text();
        let indexed = format!("{} indexed", format_count(backend.indexed_count() as u64));
        let settings = SettingsState::from_config(&config);
        let options = OptionsState::new(&config);
        let history_dir = config_path
            .as_ref()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        let history_store = history_dir
            .as_ref()
            .map(|dir| HistoryStore::load(&history_path(dir)))
            .unwrap_or_default();
        let history: Vec<String> = if config.history.enable_search_history {
            history_store
                .recent_searches()
                .into_iter()
                .take(20)
                .rev()
                .map(|entry| entry.query.clone())
                .collect()
        } else {
            Vec::new()
        };
        let run_history: Vec<String> = if config.history.enable_run_history {
            history_store
                .recent_runs()
                .into_iter()
                .take(20)
                .map(|entry| entry.display.clone())
                .collect()
        } else {
            Vec::new()
        };
        let run_meta = build_run_meta(&config);
        let initial_font_family = config.fonts_colors.font_family.clone();
        let default_file_list_request = {
            let configured = config.home.default_file_list.trim();
            (!configured.is_empty()).then(|| PathBuf::from(configured))
        };
        let bookmarks = config
            .bookmarks
            .iter()
            .map(|bookmark| bookmark.query.clone())
            .collect();
        let view_mode = config.home.default_view;
        let show_preview = config.view.show_preview;
        let mut sort_key = SortKey::Name;
        if let Some(key) = commands::sort_field_to_key(config.home.default_sort) {
            sort_key = key;
        }
        let toggle_on =
            |value: leapsearch_app::config::ToggleDefault, last: Option<bool>| match value {
                leapsearch_app::config::ToggleDefault::Enabled => true,
                leapsearch_app::config::ToggleDefault::Disabled => false,
                leapsearch_app::config::ToggleDefault::UseLastValue => last.unwrap_or(false),
            };
        let case_sensitive = toggle_on(config.home.match_case, config.home.last_match_case);
        let whole_word = toggle_on(
            config.home.match_whole_word,
            config.home.last_match_whole_word,
        );
        let path_scope = toggle_on(config.home.match_path, config.home.last_match_path);
        let match_diacritics = toggle_on(
            config.home.match_diacritics,
            config.home.last_match_diacritics,
        );
        let regex_mode = toggle_on(config.home.match_regex, config.home.last_match_regex);
        let mut available_filters = commands::builtin_filters();
        available_filters.extend(config.filters.iter().cloned());
        let default_filter = available_filters.into_iter().find(|filter| {
            filter
                .name
                .eq_ignore_ascii_case(&config.home.default_filter)
        });
        let (active_filter, active_filter_query) = match default_filter {
            Some(filter) if !filter.query.is_empty() => (Some(filter.name), filter.query),
            _ => (None, String::new()),
        };
        let committed_input = config.home.default_search.clone();
        Self {
            input: TextEdit::new(config.home.default_search.clone()),
            committed_input,
            last_request_key: "\u{0}uninitialized".to_owned(),
            last_requested_version: u64::MAX,
            last_request_instant: Instant::now(),
            force_refresh: false,
            had_active_scan: false,
            generation: 0,
            rows: Vec::new(),
            total_matches: 0,
            total_size: None,
            status: "Type to search".to_owned(),
            error: None,
            coverage: status,
            indexed_text: indexed,
            scan_progress: Vec::new(),
            case_sensitive,
            regex_mode,
            fuzzy_mode: false,
            path_scope,
            whole_word,
            match_diacritics,
            active_filter,
            active_filter_query,
            sort_key,
            sort_descending: config.home.sort_descending,
            selected_row: None,
            selected_rows: BTreeSet::new(),
            selection_anchor: None,
            open_menu: None,
            menu_path: Vec::new(),
            menu_help: String::new(),
            menu_hover_switch: false,
            shift_held: false,
            context_menu: None,
            dialog: None,
            history,
            run_history,
            bookmarks,
            config,
            home,
            config_path,
            cache_dir,
            settings_open: false,
            settings,
            options,
            onboarding,
            info: None,
            show_preview,
            view_mode,
            on_top: "Never".to_owned(),
            window_focused: true,
            suggestions_dismissed_for: None,
            suggestion_highlighted: None,
            suggestion_text: String::new(),
            column_resize: None,
            last_resize_click: None,
            settings_saving: false,
            settings_save_requested: false,
            settings_close_after_save: true,
            settings_result: Latest::default(),
            rebuild_pending: false,
            rebuild_requested: false,
            rebuild_result: Latest::default(),
            pending_config: None,
            config_save_requested: false,
            config_save_result: Latest::default(),
            pending_relaunch: false,
            update_status: UpdateStatus::UpToDate,
            update_detail: Some(
                "Not checked yet · use Check now to query GitHub releases.".to_owned(),
            ),
            update_info: None,
            update_tools: UpdateTools::default(),
            update_channel_override: None,
            update_check_requested: false,
            update_checking: false,
            update_checked_this_session: false,
            update_startup_armed: false,
            update_check_result: Latest::default(),
            update_apply_result: Latest::default(),
            update_installing: false,
            pending_quit: false,
            pending_copy: None,
            latest: Latest::default(),
            sidecar_dirty: false,
            sidecar_saving: false,
            sidecar_result: Latest::default(),
            history_store,
            history_dir,
            mounts: Vec::new(),
            mounts_requested: false,
            mounts_result: Latest::default(),
            open_with_apps: Vec::new(),
            open_with_requested: false,
            open_with_result: Latest::default(),
            clipboard_files: None,
            clipboard_cut: false,
            desktop: LinuxDesktop::default(),
            file_op_result: Latest::default(),
            properties_result: Latest::default(),
            export_result: Latest::default(),
            virtual_list_request: default_file_list_request,
            virtual_result: Latest::default(),
            virtual_query_result: Latest::default(),
            active_file_list: None,
            image_cache: Arc::new(rune::ImageCache::new(Arc::new(|| {}))),
            thumbnail_images: HashMap::new(),
            thumbnail_requested: HashSet::new(),
            thumbnail_inflight: None,
            thumbnail_result: Latest::default(),
            preview_text_cache: HashMap::new(),
            preview_text_requested: HashSet::new(),
            preview_text_inflight: None,
            preview_text_result: Latest::default(),
            bookmark_io_result: Latest::default(),
            file_list_append_result: Latest::default(),
            file_list_watch_result: Latest::default(),
            file_list_watch_inflight: false,
            file_list_watch_due: None,
            file_list_watch_fingerprint: None,
            run_meta,
            registered_globals: HashMap::new(),
            pending_window_close: false,
            window_seq: 1,
            handle_slot: Arc::new(std::sync::Mutex::new(None)),
            window_slot: Arc::new(std::sync::Mutex::new(None)),
            applied_window_size: None,
            applied_on_top: None,
            applied_font_family: initial_font_family,
            applied_tray_policy: None,
            last_single_open: None,
            backend,
        }
    }

    /// Text currently used to build queries (live input or committed search).
    fn search_input(&self) -> &str {
        if self.config.ui.search_as_you_type {
            &self.input.text
        } else {
            &self.committed_input
        }
    }

    /// Replaces the search text and commits it immediately for programmatic actions.
    fn set_search_text(&mut self, text: String) {
        self.input.text = text.clone();
        self.committed_input = text;
    }

    /// Clears both live and committed search text.
    fn clear_search_text(&mut self) {
        self.input.text.clear();
        self.committed_input.clear();
        self.reset_suggestions();
    }

    /// Commits the live search input (Enter when search-as-you-type is off).
    pub(crate) fn submit_search_input(&mut self) {
        self.committed_input = self.input.text.clone();
        self.last_request_key = "\u{0}submit".to_owned();
    }

    /// Current tray policy derived from live UI settings.
    #[must_use]
    pub(crate) fn tray_policy(&self) -> crate::tray::TrayPolicy {
        crate::tray::TrayPolicy::from_config(&self.config)
    }

    /// Whether a single click opens the result immediately.
    #[must_use]
    pub(crate) fn single_click_opens(&self) -> bool {
        self.config.ui.single_click_open == SingleClickOpen::Open
    }

    /// Opens a result on a single click (deduplicating a double-click pair).
    pub(crate) fn open_row_from_single_click(&mut self, index: usize) {
        if !self.single_click_opens() || index >= self.rows.len() {
            return;
        }
        let now = Instant::now();
        if self.last_single_open.is_some_and(|(last, at)| {
            last == index && now.saturating_duration_since(at) < Duration::from_millis(500)
        }) {
            self.last_single_open = None;
            return;
        }
        self.last_single_open = Some((index, now));
        if !self.selected_rows.contains(&index) {
            self.select_single(index);
        }
        self.open_selected_items();
    }

    fn options(&self) -> SearchOptions {
        let operator_precedence = match self.config.search.operator_precedence {
            leapsearch_app::config::OperatorPrecedence::AndThenOr => OperatorPrecedence::AndThenOr,
            leapsearch_app::config::OperatorPrecedence::OrThenAnd => OperatorPrecedence::OrThenAnd,
        };
        SearchOptions {
            case_sensitive: self.case_sensitive,
            sort: self.sort_key,
            descending: self.sort_descending,
            page_size: PAGE_SIZE,
            browse_all: self.search_input().trim().is_empty()
                && self.active_filter_query.is_empty()
                && !self.config.results.hide_results_when_search_empty,
            whole_word: self.whole_word,
            match_diacritics: self.match_diacritics,
            operator_precedence,
            run_metadata: Arc::clone(&self.run_meta),
            allow_literal_operators: self.config.search.allow_literal_operators,
            allow_round_bracket_grouping: self.config.search.allow_round_bracket_grouping,
            expand_environment_variables: self.config.search.expand_environment_variables,
            whole_filename_wildcards: self.config.search.match_whole_filename_wildcards,
            match_path_with_separator: self.config.search.match_path_with_separator,
            fast_ascii_search: self.config.search.fast_ascii_search,
            backslash_as_separator: self.config.search.backslash_as_separator,
            fast_sorts: FastSortPolicy {
                size: self.config.indexes.fast_size_sort,
                date_created: self.config.indexes.fast_date_created_sort,
                date_modified: self.config.indexes.fast_date_modified_sort,
                date_accessed: self.config.indexes.fast_date_accessed_sort,
                attributes: self.config.indexes.fast_attributes_sort,
                path: self.config.indexes.fast_path_sort,
                extension: self.config.indexes.fast_extension_sort,
            },
            ..SearchOptions::default()
        }
    }

    fn request_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.search_input(),
            self.case_sensitive,
            self.regex_mode,
            self.fuzzy_mode,
            self.path_scope,
            self.whole_word,
            self.match_diacritics,
            self.active_filter_query,
            self.sort_key,
            self.sort_descending,
            self.view_mode_label(),
            self.config.results.hide_results_when_search_empty,
            self.config.search.allow_literal_operators,
            self.config.search.allow_round_bracket_grouping,
            self.config.search.expand_environment_variables,
            self.config.search.match_whole_filename_wildcards,
            self.config.search.match_path_with_separator,
            self.config.search.fast_ascii_search,
            self.config.search.backslash_as_separator,
            self.config.indexes.fast_size_sort,
            self.config.indexes.fast_date_created_sort,
            self.config.indexes.fast_date_modified_sort,
            self.config.indexes.fast_date_accessed_sort,
            self.config.indexes.fast_attributes_sort,
            self.config.indexes.fast_path_sort,
            self.config.indexes.fast_extension_sort,
            self.config.results.open_path_double_click,
            self.config.results.auto_scroll_view,
            self.config.results.load_icon_priority as u8,
            self.config.results.load_thumbnail_priority as u8,
            self.config.results.load_extended_priority as u8
        )
    }

    /// Human-readable live scan progress for the status bar.
    #[must_use]
    pub fn scan_progress_text(&self) -> String {
        format_scan_progress(&self.scan_progress)
    }

    fn effective_query(&self) -> String {
        let base = if self.search_input().trim().is_empty() {
            String::new()
        } else {
            compose_query(
                self.search_input(),
                self.case_sensitive,
                self.regex_mode,
                self.fuzzy_mode,
                self.path_scope,
            )
        };
        let filter = self.active_filter_query.trim();
        if filter.is_empty() {
            base
        } else if base.is_empty() {
            filter.to_owned()
        } else {
            format!("({base}) ({filter})")
        }
    }

    fn apply_page(&mut self, page: SearchPage) {
        self.total_matches = page.total_matches;
        self.total_size = page.total_size;
        if let Some(error) = page.error {
            self.rows.clear();
            self.total_size = None;
            self.selected_row = None;
            self.error = Some(format!(
                "query error at bytes {}..{}: {}",
                error.span_start, error.span_end, error.message
            ));
            self.status = "Query error".to_owned();
            return;
        }
        self.error = None;
        self.rows = page
            .rows
            .into_iter()
            .map(|row| Row {
                name: row.name,
                path: row.path,
                raw_path: row.raw_path,
                size: row.size.unwrap_or(0),
                kind: row.kind,
                mtime: row.mtime,
                ctime: row.ctime,
                btime: row.btime,
                atime: row.atime,
                mode: row.mode,
            })
            .collect();
        use leapsearch_app::config::ResultFocus;
        let reset_selection = self.config.results.clear_selection_on_search
            || self.config.results.result_list_focus == ResultFocus::Reset;
        if reset_selection
            || (self.config.results.result_list_focus == ResultFocus::Clamp
                && self
                    .selected_row
                    .is_some_and(|index| index >= self.rows.len()))
        {
            self.selected_row = None;
            self.selected_rows.clear();
            self.selection_anchor = None;
        } else {
            self.selected_rows.retain(|index| *index < self.rows.len());
        }
        if !page.complete {
            let reason = page.incomplete_reason.unwrap_or_else(|| {
                if page.budget_exhausted {
                    "budget"
                } else {
                    "incomplete"
                }
                .to_owned()
            });
            self.status = format!(
                "{} matches (incomplete: {}) in {:.2?}",
                page.total_matches, reason, page.elapsed
            );
        } else if self.search_input().trim().is_empty() {
            if self.config.results.hide_results_when_search_empty {
                self.status = "Type to search".to_owned();
            } else if page.total_matches == 0 {
                self.status = "No indexed files yet".to_owned();
            } else {
                self.status = format!(
                    "{} indexed entries · {:.2?}",
                    format_count(page.total_matches as u64),
                    page.elapsed
                );
            }
        } else {
            self.status = format!("{} matches in {:.2?}", page.total_matches, page.elapsed);
        }
        let query = self.search_input().trim().to_owned();
        if self.config.history.enable_search_history
            && !query.is_empty()
            && self.history.last().is_none_or(|last| last != &query)
        {
            self.history.push(query.clone());
            if self.history.len() > 20 {
                self.history.remove(0);
            }
            if self
                .history_store
                .record_search(&query, now_unix(), &self.config.history)
            {
                self.sidecar_dirty = true;
            }
        }
    }

    fn refresh_engine_summary(&mut self) {
        self.coverage = self.backend.status_text();
        self.indexed_text = format!("{} indexed", self.backend.indexed_count());
    }

    /// Opens the settings panel from the tray menu.
    pub fn open_settings_from_tray(&mut self) {
        self.open_settings();
    }

    /// Requests a rescan from the tray menu.
    pub fn rescan_from_tray(&mut self) {
        self.backend.request_rescan();
        self.status = "Rescanning all roots…".to_owned();
    }

    fn open_settings(&mut self) {
        self.open_options(OptionsPage::Folders);
    }

    /// Opens the Options dialog on a specific page.
    pub fn open_options(&mut self, page: OptionsPage) {
        self.settings = SettingsState::from_config(&self.config);
        self.options = OptionsState::new(&self.config);
        self.options.page = page;
        self.options.scroll_top_pending = true;
        self.settings_open = true;
        self.open_menu = None;
        self.menu_path.clear();
        self.context_menu = None;
        self.options.error = None;
        self.info = None;
        if matches!(page, OptionsPage::Mounts | OptionsPage::Filesystems) {
            self.request_mounts();
        }
    }

    fn open_info(&mut self, title: &str, body: String) {
        self.info = Some((title.to_owned(), body));
        self.open_menu = None;
        self.settings_open = false;
        self.onboarding = false;
    }

    fn view_mode_label(&self) -> &'static str {
        match self.view_mode {
            ViewMode::Details => "Details",
            ViewMode::MediumThumbnails => "Medium Thumbnails",
            ViewMode::LargeThumbnails => "Large Thumbnails",
            ViewMode::ExtraLargeThumbnails => "Extra Large Thumbnails",
        }
    }

    pub(crate) fn window_size_label(&self) -> &'static str {
        match self.config.view.window_size {
            WindowSizePreset::Small => "Small",
            WindowSizePreset::Medium => "Medium",
            WindowSizePreset::Large => "Large",
            WindowSizePreset::AutoFit => "Auto Fit",
        }
    }

    pub(crate) fn on_top_label(&self) -> &str {
        self.on_top.as_str()
    }

    /// Arms one update check for the desktop startup path.
    pub fn arm_startup_update_check(&mut self) {
        self.update_startup_armed = true;
    }

    /// Queues an off-thread check of the latest GitHub release.
    pub fn request_update_check(&mut self) {
        if self.update_checking || self.update_installing {
            return;
        }
        self.update_checking = true;
        self.update_check_requested = true;
        self.update_status = UpdateStatus::Checking;
        self.update_detail = None;
        self.status = "Checking for updates…".to_owned();
        self.error = None;
    }

    /// Returns `Some(can_install)` when a newer release is available.
    #[must_use]
    pub(crate) fn update_available_action(&self) -> Option<bool> {
        matches!(self.update_status, UpdateStatus::Available { .. }).then(|| {
            self.update_info
                .as_ref()
                .is_some_and(|check| check.can_install)
        })
    }

    /// Whether an update check is currently running off the UI thread.
    #[must_use]
    pub(crate) fn update_checking(&self) -> bool {
        self.update_checking
    }

    /// Whether an update download/install is currently running off the UI thread.
    #[must_use]
    pub(crate) fn update_installing(&self) -> bool {
        self.update_installing
    }

    /// Current update status line and tone for Options and About.
    #[must_use]
    pub(crate) fn update_status_line(&self) -> (String, Tone) {
        if let Some(detail) = &self.update_detail {
            let tone = if self.update_info.is_none() && !self.update_checked_this_session {
                Tone::Muted
            } else {
                match &self.update_status {
                    UpdateStatus::UpToDate => Tone::Success,
                    UpdateStatus::Checking | UpdateStatus::Downloading => Tone::Muted,
                    UpdateStatus::Available { .. } => Tone::Accent,
                    UpdateStatus::Disabled { .. } => Tone::Muted,
                    UpdateStatus::Failed { .. } => Tone::Danger,
                }
            };
            return (detail.clone(), tone);
        }
        match &self.update_status {
            UpdateStatus::UpToDate => ("Up to date".to_owned(), Tone::Success),
            UpdateStatus::Checking => ("Checking for updates…".to_owned(), Tone::Muted),
            UpdateStatus::Downloading => ("Downloading update…".to_owned(), Tone::Muted),
            UpdateStatus::Available { version } => {
                (format!("Version {version} is available"), Tone::Accent)
            }
            UpdateStatus::Disabled { reason } => (reason.clone(), Tone::Muted),
            UpdateStatus::Failed { reason } => (reason.clone(), Tone::Danger),
        }
    }

    /// Handles the About/Options update action for the current status.
    pub fn handle_update_action(&mut self) {
        match self.update_status.clone() {
            UpdateStatus::Available { .. } => {
                if self
                    .update_info
                    .as_ref()
                    .is_some_and(|check| check.can_install)
                {
                    self.start_update_install();
                } else {
                    self.open_update_release_page();
                }
            }
            UpdateStatus::UpToDate
            | UpdateStatus::Failed { .. }
            | UpdateStatus::Disabled { .. } => self.request_update_check(),
            UpdateStatus::Checking | UpdateStatus::Downloading => {}
        }
    }

    /// Starts downloading, verifying and installing the available release.
    pub fn start_update_install(&mut self) {
        let Some(check) = self.update_info.clone() else {
            return;
        };
        if !check.available {
            return;
        }
        if !check.can_install {
            self.open_update_release_page();
            return;
        }
        if self.update_installing {
            return;
        }
        self.update_installing = true;
        let version = check.latest_version().to_owned();
        self.update_status = UpdateStatus::Downloading;
        self.update_detail = Some(format!(
            "Downloading and installing LeapSearch v{version} through {}…",
            check.channel.label()
        ));
        if let Some(OverlayDialog::UpdateAvailable {
            installing, error, ..
        }) = &mut self.dialog
        {
            *installing = true;
            *error = None;
        }
        self.status = format!("Installing LeapSearch v{version}…");
        let tools = self.update_tools.clone();
        self.update_apply_result
            .request("update-install", move |_| {
                updates::install_update(&check, &tools)
            });
    }

    /// Opens the GitHub release page for manual installation.
    pub fn open_update_release_page(&mut self) {
        let url = self
            .update_info
            .as_ref()
            .map(|check| check.release.html_url.trim())
            .filter(|url| url.starts_with("https://github.com/yehoshu1/leapsearch/"))
            .unwrap_or(updates::RELEASE_PAGE_URL)
            .to_owned();
        let desktop = self.desktop.clone();
        self.status = "Opening GitHub release page…".to_owned();
        self.file_op_result.request(url, move |url| {
            desktop
                .open_url(&url)
                .map_err(|err| format!("open release page failed: {err}"))?;
            Ok(format!("Opened release page: {url}"))
        });
    }

    /// Dismisses the update prompt while keeping the available status.
    pub fn dismiss_update_prompt(&mut self) {
        self.dialog = None;
        if let Some(check) = &self.update_info
            && check.available
        {
            self.status = format!("Update available: v{}", check.latest_version());
        }
    }

    fn apply_update_check(&mut self, check: UpdateCheck) {
        if !check.available {
            let version = check.latest_version().to_owned();
            self.update_detail = Some(format!(
                "Up to date · LeapSearch v{version} is the latest release."
            ));
            self.update_status = UpdateStatus::UpToDate;
            self.update_info = Some(check);
            self.status = format!("LeapSearch v{version} is up to date");
            if matches!(self.dialog, Some(OverlayDialog::UpdateAvailable { .. })) {
                self.dialog = None;
            }
            return;
        }
        let version = check.latest_version().to_owned();
        let can_install = check.can_install;
        let channel = check.channel.label();
        self.update_detail = Some(if can_install {
            format!("LeapSearch v{version} is available · {channel} update")
        } else {
            format!("LeapSearch v{version} is available · open GitHub to update this {channel}")
        });
        self.update_status = UpdateStatus::Available {
            version: version.clone(),
        };
        self.update_info = Some(check);
        if self.config.updates.auto_update && can_install {
            self.start_update_install();
            return;
        }
        self.status = format!("Update available: v{version}");
        match &mut self.dialog {
            Some(OverlayDialog::UpdateAvailable {
                version: prompt_version,
                can_install: prompt_can_install,
                installing,
                error,
            }) if !*installing => {
                *prompt_version = version;
                *prompt_can_install = can_install;
                *error = None;
            }
            Some(_) => {}
            None if !self.settings_open => {
                self.dialog = Some(OverlayDialog::UpdateAvailable {
                    version,
                    can_install,
                    installing: false,
                    error: None,
                });
            }
            None => {}
        }
    }

    /// Copies selected rows as files for desktop file managers and other apps, with
    /// plain-text path fallbacks and Linux file-manager clipboard markers.
    pub fn copy_selected_files(&mut self, cut: bool) {
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.status = "Select one or more results first".to_owned();
            return;
        }
        let files: Vec<PathBuf> = rows
            .iter()
            .map(|row| PathBuf::from(path_from_bytes(&row.raw_path)))
            .collect();
        let text = rows
            .iter()
            .map(|row| {
                if self.config.results.double_quote_copy_path {
                    format!("\"{}\"", row.path.replace('"', "\\\""))
                } else {
                    row.path.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let uris: Vec<String> = rows
            .iter()
            .map(|row| platform::file_uri(&row.raw_path))
            .collect();
        let gnome_files = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n"));
        let mut content = ClipboardContent::new(text)
            .with_files(files.clone())
            .with_type("x-special/gnome-copied-files", gnome_files.into_bytes());
        if cut {
            content = content.with_type("application/x-kde-cutselection", b"1".to_vec());
        }
        self.pending_copy = Some(content);
        self.clipboard_files = Some(files);
        self.clipboard_cut = cut;
        self.status = if cut {
            format!("Cut {} item(s)", rows.len())
        } else {
            format!("Copied {} item(s)", rows.len())
        };
    }

    /// Builds the OS drag-out payload for a result row or thumbnail tile. Dragging a
    /// selected row carries the whole selection; dragging an unselected row carries just it.
    pub(crate) fn drag_item_for_row(&self, i: usize) -> Option<DragItem> {
        if i >= self.rows.len() {
            return None;
        }
        let mut indices: Vec<usize> = if self.selected_rows.contains(&i) {
            self.selected_rows
                .iter()
                .copied()
                .filter(|&index| index < self.rows.len())
                .collect()
        } else {
            Vec::new()
        };
        if indices.is_empty() {
            indices.push(i);
        }
        indices.sort_unstable();
        indices.dedup();
        let rows: Vec<&Row> = indices.into_iter().map(|index| &self.rows[index]).collect();
        let text = rows
            .iter()
            .map(|row| row.path.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut item = DragItem::new().text(text);
        for row in rows {
            item = item.file(PathBuf::from(path_from_bytes(&row.raw_path)));
        }
        Some(item)
    }

    /// Copies selected rows in the requested textual form.
    pub fn copy_selected_text(&mut self, kind: CopyKind) {
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.status = "Select one or more results first".to_owned();
            return;
        }
        let quote = self.config.results.double_quote_copy_path;
        let quote_path = |path: &str| {
            if quote {
                format!("\"{}\"", path.replace('"', "\\\""))
            } else {
                path.to_owned()
            }
        };
        let text = match kind {
            CopyKind::Name => rows
                .iter()
                .map(|row| row.name.clone())
                .collect::<Vec<_>>()
                .join("\n"),
            CopyKind::Path | CopyKind::FullName => rows
                .iter()
                .map(|row| quote_path(&row.path))
                .collect::<Vec<_>>()
                .join("\n"),
            CopyKind::Json => rows
                .iter()
                .map(|row| {
                    format!(
                        "{{\"name\":\"{}\",\"path\":\"{}\",\"size\":{},\"kind\":\"{:?}\"}}",
                        json_escape(&row.name),
                        json_escape(&row.path),
                        row.size,
                        row.kind
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            CopyKind::UriList => rows
                .iter()
                .map(|row| platform::file_uri(&row.raw_path))
                .collect::<Vec<_>>()
                .join("\n"),
        };
        self.pending_copy = Some(ClipboardContent::new(text));
        self.clipboard_files = Some(
            rows.iter()
                .map(|r| PathBuf::from(path_from_bytes(&r.raw_path)))
                .collect(),
        );
        self.clipboard_cut = false;
        self.status = match kind {
            CopyKind::Name => "Copied name".to_owned(),
            CopyKind::Path | CopyKind::FullName => "Copied path".to_owned(),
            CopyKind::Json => "Copied as JSON".to_owned(),
            CopyKind::UriList => "Copied URI list".to_owned(),
        };
    }

    fn record_run_rows(&mut self, rows: &[Row]) {
        if !self.config.history.enable_run_history {
            return;
        }
        let now = now_unix();
        for row in rows {
            if self.run_history.last().is_none_or(|last| last != &row.path) {
                self.run_history.push(row.path.clone());
                if self.run_history.len() > 20 {
                    self.run_history.remove(0);
                }
            }
            if self
                .history_store
                .record_run(&row.raw_path, &row.path, now, &self.config.history)
            {
                self.sidecar_dirty = true;
            }
            update_run_count(&mut self.config.run_counts, &row.raw_path, now, None);
        }
        if !rows.is_empty() {
            self.rebuild_run_meta();
            self.config_save_requested = true;
        }
    }

    /// Opens the selected result(s) with the default desktop application.
    pub fn open_selected_items(&mut self) {
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.status = "Select one or more results first".to_owned();
            return;
        }
        self.record_run_rows(&rows);
        let paths: Vec<PathBuf> = rows
            .iter()
            .map(|row| PathBuf::from(path_from_bytes(&row.raw_path)))
            .collect();
        let desktop = self.desktop.clone();
        let count = paths.len();
        self.file_op_result.request(paths, move |paths| {
            for path in &paths {
                desktop
                    .open_path(path)
                    .map_err(|err| format!("open failed: {err}"))?;
            }
            Ok(format!("Opened {} item(s)", count))
        });
        if self.config.results.close_window_on_execute {
            self.pending_window_close = true;
        }
    }

    /// Reveals selected result(s) in the file manager.
    pub fn reveal_selected_items(&mut self) {
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.status = "Select a result to reveal".to_owned();
            return;
        }
        let paths: Vec<PathBuf> = rows
            .iter()
            .map(|row| PathBuf::from(path_from_bytes(&row.raw_path)))
            .collect();
        let desktop = self.desktop.clone();
        self.file_op_result.request(paths, move |paths| {
            let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            desktop
                .reveal_paths(&refs)
                .map_err(|err| format!("reveal failed: {err}"))?;
            Ok("Revealed in file manager".to_owned())
        });
    }

    fn target_directory(&self) -> Option<PathBuf> {
        if let Some(index) = self.selected_row
            && let Some(row) = self.rows.get(index)
        {
            let path = PathBuf::from(path_from_bytes(&row.raw_path));
            if row.kind == FileKind::Dir {
                return Some(path);
            }
            if let Some(parent) = path.parent() {
                return Some(parent.to_path_buf());
            }
        }
        self.config
            .roots
            .first()
            .and_then(|root| root.raw_path().ok())
            .map(|bytes| PathBuf::from(path_from_bytes(&bytes)))
            .or_else(|| self.cache_dir.clone())
    }

    /// Opens the Copy/Move to Folder destination dialog.
    pub fn open_destination_dialog(&mut self, move_paths: bool) {
        if self.selected_rows_clone().is_empty() {
            self.status = "Select one or more results first".to_owned();
            return;
        }
        let default_path = self.home.clone();
        self.dialog = Some(OverlayDialog::Destination {
            move_paths,
            path: TextEdit::new(String::from_utf8_lossy(&default_path).into_owned()),
            conflict: ConflictPolicy::Rename,
            error: None,
        });
    }

    fn perform_transfer(
        &mut self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        move_paths: bool,
        policy: ConflictPolicy,
    ) {
        let desktop = self.desktop.clone();
        self.backend.request_rescan();
        self.file_op_result.request(
            (desktop, sources, destination, move_paths, policy),
            move |args| {
                let (desktop, sources, destination, move_paths, policy) = args;
                let refs: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
                let cancel = leapsearch_types::CancelToken::new();
                let outcome = desktop
                    .transfer_paths(&refs, &destination, move_paths, policy, &cancel, |_, _| {})
                    .map_err(|err| {
                        format!("{} failed: {err}", if move_paths { "move" } else { "copy" })
                    })?;
                Ok(format!(
                    "{} {} item(s) ({} skipped)",
                    if move_paths { "Moved" } else { "Copied" },
                    outcome.copied.len(),
                    outcome.skipped.len()
                ))
            },
        );
    }

    fn submit_destination(&mut self, path: String, move_paths: bool, policy: ConflictPolicy) {
        let destination = PathBuf::from(path.trim());
        if path.trim().is_empty() {
            if let Some(OverlayDialog::Destination { error, .. }) = &mut self.dialog {
                *error = Some("Destination folder must not be empty.".to_owned());
            }
            return;
        }
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.dialog = None;
            self.status = "Select one or more results first".to_owned();
            return;
        }
        let sources: Vec<PathBuf> = rows
            .iter()
            .map(|row| PathBuf::from(path_from_bytes(&row.raw_path)))
            .collect();
        self.dialog = None;
        self.perform_transfer(sources, destination, move_paths, policy);
    }

    /// Pastes internally copied/cut clipboard files into the target folder.
    pub fn paste_clipboard(&mut self) {
        let Some(files) = self.clipboard_files.take() else {
            self.status = "Clipboard has no copied files".to_owned();
            return;
        };
        let destination = self
            .target_directory()
            .unwrap_or_else(|| PathBuf::from("/"));
        let move_paths = self.clipboard_cut;
        if !move_paths {
            self.clipboard_files = Some(files.clone());
        } else {
            self.clipboard_cut = false;
        }
        self.perform_transfer(files, destination, move_paths, ConflictPolicy::Rename);
    }

    fn open_trash_confirm(&mut self) {
        if self.rows.is_empty() || self.selected_rows_clone().is_empty() {
            self.status = "Select one or more results first".to_owned();
            return;
        }
        self.dialog = Some(OverlayDialog::Confirm {
            title: "Delete to Trash".to_owned(),
            message: format!(
                "Move {} selected item(s) to the Linux trash?\n\nItems are never permanently deleted by LeapSearch.",
                self.selected_rows_clone().len()
            ),
            action: ConfirmAction::TrashSelected,
        });
    }

    fn submit_confirm(&mut self, action: ConfirmAction) {
        self.dialog = None;
        match action {
            ConfirmAction::TrashSelected => {
                let rows = self.selected_rows_clone();
                let paths: Vec<PathBuf> = rows
                    .iter()
                    .map(|row| PathBuf::from(path_from_bytes(&row.raw_path)))
                    .collect();
                if paths.is_empty() {
                    return;
                }
                let desktop = self.desktop.clone();
                self.backend.request_rescan();
                self.file_op_result
                    .request((desktop, paths), move |(desktop, paths)| {
                        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
                        desktop
                            .trash_paths(&refs)
                            .map_err(|err| format!("trash failed: {err}"))?;
                        Ok(format!("Moved {} item(s) to trash", refs.len()))
                    });
            }
            ConfirmAction::RebuildCache => self.start_rebuild(),
            ConfirmAction::ClearSearchHistory => self.clear_search_history(),
            ConfirmAction::ClearRunHistory => self.clear_run_history(),
        }
    }

    fn open_rename_dialog(&mut self) {
        let indices = self.selected_indices();
        let Some(index) = indices.first().copied() else {
            self.status = "Select a result to rename".to_owned();
            return;
        };
        if self.active_file_list.is_some() {
            self.status = "File list entries are read-only and cannot be renamed".to_owned();
            return;
        }
        if indices.len() != 1 {
            self.status = "Select exactly one item to rename".to_owned();
            return;
        }
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        self.dialog = Some(OverlayDialog::Rename {
            index,
            edit: rename_text_edit(
                &row.name,
                self.config.results.do_not_select_extension_rename,
            ),
            error: None,
        });
    }

    fn submit_rename(&mut self, index: usize, new_name: String) {
        let Some(row) = self.rows.get(index).cloned() else {
            self.dialog = None;
            return;
        };
        let bytes = new_name.into_bytes();
        if let Err(err) = platform::validate_file_name(&bytes) {
            if let Some(OverlayDialog::Rename { error, .. }) = &mut self.dialog {
                *error = Some(err.to_string());
            }
            return;
        }
        let path = PathBuf::from(path_from_bytes(&row.raw_path));
        let desktop = self.desktop.clone();
        self.backend.request_rescan();
        self.dialog = None;
        self.selected_rows.clear();
        self.selected_row = None;
        self.file_op_result
            .request((desktop, path, bytes), move |(desktop, path, bytes)| {
                let target = desktop
                    .rename_path(&path, &bytes)
                    .map_err(|err| format!("rename failed: {err}"))?;
                Ok(format!("Renamed to {}", target.display()))
            });
    }

    fn open_properties(&mut self) {
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            self.status = "Select a result for properties".to_owned();
            return;
        };
        let raw = row.raw_path.clone();
        self.dialog = Some(OverlayDialog::Properties {
            title: format!("Properties — {}", row.name),
            lines: Vec::new(),
            loading: true,
        });
        self.properties_result.request(raw, move |raw| {
            let path = path_from_bytes(&raw);
            platform::describe_file_properties(path)
                .map_err(|err| format!("properties unavailable: {err}"))
        });
    }

    fn request_open_with(&mut self) {
        if self.open_with_requested {
            return;
        }
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            return;
        };
        let path = PathBuf::from(path_from_bytes(&row.raw_path));
        let desktop = self.desktop.clone();
        self.open_with_requested = true;
        self.open_with_result
            .request(path, move |path| desktop.list_open_with(&path));
    }

    fn launch_open_with(&mut self, app_index: usize) {
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            return;
        };
        let Some(app) = self.open_with_apps.get(app_index).cloned() else {
            self.status = "Application is no longer available".to_owned();
            return;
        };
        let path = PathBuf::from(path_from_bytes(&row.raw_path));
        let desktop = self.desktop.clone();
        self.record_run_rows(&rows[..1]);
        self.file_op_result
            .request((desktop, app, path), move |(desktop, app, path)| {
                desktop
                    .launch_open_with(&app, &path)
                    .map_err(|err| format!("open with failed: {err}"))?;
                Ok(format!("Opened with {}", app.name))
            });
    }

    fn set_wallpaper_selected(&mut self) {
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            self.status = "Select an image first".to_owned();
            return;
        };
        let path = PathBuf::from(path_from_bytes(&row.raw_path));
        let desktop = self.desktop.clone();
        self.file_op_result
            .request((desktop, path), move |(desktop, path)| {
                desktop
                    .set_wallpaper(&path)
                    .map_err(|err| format!("wallpaper failed: {err}"))?;
                Ok("Desktop background updated".to_owned())
            });
    }

    fn print_selected(&mut self) {
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.status = "Select a file to print".to_owned();
            return;
        }
        let path = PathBuf::from(path_from_bytes(&rows[0].raw_path));
        let desktop = self.desktop.clone();
        self.file_op_result
            .request((desktop, path), move |(desktop, path)| {
                desktop
                    .print_file(&path)
                    .map_err(|err| format!("print failed: {err}"))?;
                Ok("Sent to printer".to_owned())
            });
    }

    fn create_link_selected(&mut self) {
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            self.status = "Select an item to link".to_owned();
            return;
        };
        let target = PathBuf::from(path_from_bytes(&row.raw_path));
        let parent = target
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .to_path_buf();
        let link_name = format!("{} link", row.name);
        let link_path = parent.join(link_name);
        let desktop = self.desktop.clone();
        self.backend.request_rescan();
        self.file_op_result.request(
            (desktop, target, link_path),
            move |(desktop, target, link_path)| {
                desktop
                    .create_symlink(&target, &link_path)
                    .map_err(|err| format!("create link failed: {err}"))?;
                Ok(format!("Created link {}", link_path.display()))
            },
        );
    }

    fn open_terminal_selected(&mut self) {
        let directory = self
            .target_directory()
            .unwrap_or_else(|| PathBuf::from("/"));
        let desktop = self.desktop.clone();
        self.file_op_result
            .request((desktop, directory), move |(desktop, directory)| {
                desktop
                    .open_terminal(&directory)
                    .map_err(|err| format!("terminal failed: {err}"))?;
                Ok(format!("Opened terminal in {}", directory.display()))
            });
    }

    fn open_run_count_dialog(&mut self) {
        let rows = self.selected_rows_clone();
        let Some(row) = rows.first() else {
            self.status = "Select a result first".to_owned();
            return;
        };
        let key = leapsearch_app::userdata::encode_hex(&row.raw_path);
        let count = self
            .config
            .run_counts
            .get(&key)
            .map(|record| record.count)
            .unwrap_or(0);
        self.dialog = Some(OverlayDialog::RunCount {
            path_hex: key,
            display: row.path.clone(),
            edit: TextEdit::new(count.to_string()),
            error: None,
        });
    }

    fn submit_run_count(&mut self, path_hex: String, count_text: String) {
        let Ok(count) = count_text.trim().parse::<u64>() else {
            if let Some(OverlayDialog::RunCount { error, .. }) = &mut self.dialog {
                *error = Some("Run count must be a non-negative whole number.".to_owned());
            }
            return;
        };
        self.config.run_counts.insert(
            path_hex,
            RunCountRecord {
                count,
                last_run_unix: now_unix(),
            },
        );
        self.config_save_requested = true;
        self.rebuild_run_meta();
        self.dialog = None;
        self.status = format!("Run count set to {count}");
    }

    /// Opens the Go To Path dialog.
    pub fn open_goto_path(&mut self) {
        self.dialog = Some(OverlayDialog::GoToPath {
            edit: TextEdit::new(""),
            error: None,
        });
    }

    fn submit_goto_path(&mut self, path: String) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            if let Some(OverlayDialog::GoToPath { error, .. }) = &mut self.dialog {
                *error = Some("Enter a folder or path to search under.".to_owned());
            }
            return;
        }
        self.set_search_text(format!("path:{}", quote_query_term(trimmed)));
        self.active_filter = None;
        self.active_filter_query.clear();
        self.dialog = None;
        self.selected_row = None;
        self.selected_rows.clear();
    }

    /// Opens the Export dialog.
    pub fn open_export_dialog(&mut self) {
        let default = format!("{}/LeapSearch-export.txt", self.home_dir_display());
        self.dialog = Some(OverlayDialog::Export {
            path: TextEdit::new(default),
            selected_only: false,
            format: 0,
            include_header: true,
            escape_paths: true,
            error: None,
            result: None,
        });
        self.open_menu = None;
    }

    fn home_dir_display(&self) -> String {
        String::from_utf8_lossy(&self.home).into_owned()
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_export(
        &mut self,
        path: String,
        selected_only: bool,
        format_index: usize,
        include_header: bool,
        escape_paths: bool,
    ) {
        if path.trim().is_empty() {
            if let Some(OverlayDialog::Export { error, .. }) = &mut self.dialog {
                *error = Some("Export path must not be empty.".to_owned());
            }
            return;
        }
        let rows = if selected_only {
            self.selected_rows_clone()
        } else {
            self.rows.clone()
        };
        let total_matches = self.total_matches;
        if selected_only && rows.is_empty() {
            if let Some(OverlayDialog::Export { error, .. }) = &mut self.dialog {
                *error = Some("No selected results to export.".to_owned());
            }
            return;
        }
        if !selected_only && total_matches > rows.len() {
            // Export must cover every matched result, not only the mounted page.
            let query = self.effective_query();
            let options = self.options();
            let backend = self.backend.clone();
            let path_for_worker = PathBuf::from(path.trim());
            let cancel = leapsearch_types::CancelToken::new();
            let _ = cancel;
            self.export_result.request(
                (
                    backend,
                    query,
                    options,
                    path_for_worker,
                    format_index,
                    include_header,
                    escape_paths,
                ),
                |(backend, query, options, path, format_index, include_header, escape_paths)| {
                    let page = backend.search_all_rows(&query, &options);
                    if let Some(error) = page.error {
                        return Err(format!(
                            "query error at bytes {}..{}: {}",
                            error.span_start, error.span_end, error.message
                        ));
                    }
                    let rows: Vec<Row> = page
                        .rows
                        .into_iter()
                        .map(|row| Row {
                            name: row.name,
                            path: row.path,
                            raw_path: row.raw_path,
                            size: row.size.unwrap_or(0),
                            kind: row.kind,
                            mtime: row.mtime,
                            ctime: row.ctime,
                            btime: row.btime,
                            atime: row.atime,
                            mode: row.mode,
                        })
                        .collect();
                    write_export(&path, &rows, format_index, include_header, escape_paths)
                },
            );
            self.status = "Exporting results…".to_owned();
        } else {
            let path_for_worker = PathBuf::from(path.trim());
            self.export_result.request(
                (
                    rows,
                    path_for_worker,
                    format_index,
                    include_header,
                    escape_paths,
                ),
                move |(rows, path, format_index, include_header, escape_paths)| {
                    write_export(&path, &rows, format_index, include_header, escape_paths)
                },
            );
            if let Some(OverlayDialog::Export { result, error, .. }) = &mut self.dialog {
                *result = Some("Exporting results…".to_owned());
                *error = None;
            }
        }
    }

    /// Opens the Advanced Search dialog.
    pub fn open_advanced_search(&mut self) {
        self.dialog = Some(OverlayDialog::AdvancedSearch {
            fields: AdvancedFields::new(),
            preview: None,
            error: None,
        });
        self.open_menu = None;
    }

    fn submit_advanced_search(
        &mut self,
        query: String,
        match_case: bool,
        whole: bool,
        path: bool,
        diacritics: bool,
        regex: bool,
    ) {
        self.case_sensitive = match_case;
        self.whole_word = whole;
        self.path_scope = path;
        self.match_diacritics = diacritics;
        self.regex_mode = regex;
        self.set_search_text(query);
        self.dialog = None;
        self.selected_row = None;
        self.selected_rows.clear();
    }

    fn open_add_filter_dialog(&mut self) {
        let query = self.effective_query();
        self.dialog = Some(OverlayDialog::AddFilter {
            name: TextEdit::new(""),
            query: TextEdit::new(query),
        });
        self.open_menu = None;
    }

    fn open_organize_filters(&mut self) {
        self.dialog = Some(OverlayDialog::Filters {
            name: TextEdit::new(""),
            query: TextEdit::new(""),
            editing: None,
            error: None,
        });
        self.open_menu = None;
    }

    fn open_organize_bookmarks(&mut self) {
        self.dialog = Some(OverlayDialog::Bookmarks {
            name: TextEdit::new(""),
            query: TextEdit::new(""),
            editing: None,
            error: None,
            io_path: TextEdit::new(""),
            message: None,
        });
        self.open_menu = None;
    }

    fn open_open_file_list_dialog(&mut self) {
        self.dialog = Some(OverlayDialog::OpenFileList {
            path: TextEdit::new(""),
            error: None,
        });
        self.open_menu = None;
    }

    fn build_context_entries(&self) -> Vec<MenuEntry> {
        use commands::{MenuEntry, MenuItem};
        let rows = self.selected_rows_clone();
        let first = rows.first();
        let is_dir = first.is_some_and(|row| row.kind == FileKind::Dir);
        let is_file = first.is_some_and(|row| row.kind == FileKind::File);
        let file_type = first.map(|row| {
            platform::mime_type_for_path(Path::new(&row.path), row.kind == FileKind::Dir)
        });
        let is_image = file_type
            .as_deref()
            .is_some_and(|mime| mime.starts_with("image/"));
        let caps = self.capabilities();
        let make = |key: &str, label: &str, cmd: CommandId, enabled: bool, reason: &str| {
            let mut item = commands::context_item(key, label, cmd, enabled, reason);
            if let MenuEntry::Item(MenuItem { shortcut, .. }) = &mut item {
                *shortcut = None;
            }
            item
        };
        let visible = |id: &str, _shift: bool| -> bool {
            let policy = self
                .config
                .context_menu
                .items
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.visibility)
                .unwrap_or(ContextMenuVisibility::Show);
            match policy {
                ContextMenuVisibility::Show => true,
                ContextMenuVisibility::ShiftOnly => self.shift_held,
                ContextMenuVisibility::Hide => false,
            }
        };
        let mut entries = Vec::new();
        let sel = !rows.is_empty();
        if visible("open", false) {
            entries.push(make(
                "context-open",
                "Open",
                CommandId::OpenSelected,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("open_path", false) {
            entries.push(make(
                "context-open-path",
                "Open Path",
                CommandId::OpenSelectedPath,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("open_containing_folder", false) {
            entries.push(make(
                "context-open-containing",
                "Open Containing Folder",
                CommandId::OpenContainingFolder,
                sel,
                "Select one or more results first.",
            ));
        }
        let mut open_with_children: Vec<MenuEntry> = self
            .open_with_apps
            .iter()
            .enumerate()
            .map(|(index, app)| {
                MenuEntry::Item(MenuItem {
                    key: format!("context-open-with-{index}"),
                    label: commands::escape_label(&app.name),
                    shortcut: None,
                    enabled: true,
                    disabled_reason: None,
                    checked: false,
                    radio: false,
                    submenu: Vec::new(),
                    action: EntryAction::OpenWith(index),
                    help: format!("Open with {}", app.name),
                })
            })
            .collect();
        open_with_children.push(MenuEntry::Item(MenuItem {
            key: "context-open-with-default".to_owned(),
            label: if open_with_children.is_empty() {
                "Open With…".to_owned()
            } else {
                "Other…".to_owned()
            },
            shortcut: None,
            enabled: sel,
            disabled_reason: (!sel).then(|| "Select a result first.".to_owned()),
            checked: false,
            radio: false,
            submenu: Vec::new(),
            action: EntryAction::Command(CommandId::OpenWithDefault),
            help: "Open with the system default application.".to_owned(),
        }));
        if visible("open_with", false) {
            entries.push(MenuEntry::Item(MenuItem {
                key: "context-open-with".to_owned(),
                label: "Open With".to_owned(),
                shortcut: None,
                enabled: sel,
                disabled_reason: (!sel).then(|| "Select a result first.".to_owned()),
                checked: false,
                radio: false,
                submenu: open_with_children,
                action: EntryAction::None,
                help: "Choose an application from XDG desktop entries.".to_owned(),
            }));
        }
        entries.push(MenuEntry::Separator);
        for (id, key, label, cmd) in [
            (
                "copy_name",
                "context-copy-name",
                "Copy Name",
                CommandId::CopyName,
            ),
            (
                "copy_path",
                "context-copy-path",
                "Copy Path",
                CommandId::CopyPath,
            ),
            (
                "copy_full_name",
                "context-copy-full-name",
                "Copy Full Name",
                CommandId::CopyFullName,
            ),
            (
                "copy_json",
                "context-copy-json",
                "Copy as JSON",
                CommandId::CopyJson,
            ),
            (
                "copy_uri_list",
                "context-copy-uri",
                "Copy as URI List",
                CommandId::CopyUriList,
            ),
        ] {
            if visible(id, false) {
                entries.push(make(
                    key,
                    label,
                    cmd,
                    sel,
                    "Select one or more results first.",
                ));
            }
        }
        entries.push(MenuEntry::Separator);
        if visible("cut", false) {
            entries.push(make(
                "context-cut",
                "Cut",
                CommandId::Cut,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("copy", false) {
            entries.push(make(
                "context-copy",
                "Copy",
                CommandId::Copy,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("paste", false) {
            entries.push(make(
                "context-paste",
                "Paste",
                CommandId::Paste,
                self.clipboard_files.is_some(),
                "Copy files first to paste them.",
            ));
        }
        entries.push(MenuEntry::Separator);
        if visible("copy_to_folder", false) {
            entries.push(make(
                "context-copy-to-folder",
                "Copy to Folder…",
                CommandId::CopyToFolder,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("move_to_folder", false) {
            entries.push(make(
                "context-move-to-folder",
                "Move to Folder…",
                CommandId::MoveToFolder,
                sel,
                "Select one or more results first.",
            ));
        }
        if visible("bookmark", false) {
            entries.push(make(
                "context-bookmark",
                "Pin to Bookmarks",
                CommandId::AddBookmarkCurrent,
                sel,
                "Select a result first.",
            ));
        }
        if visible("run_count", false) {
            entries.push(make(
                "context-run-count",
                "Set Run Count…",
                CommandId::SetRunCount,
                sel,
                "Select a result first.",
            ));
        }
        entries.push(MenuEntry::Separator);
        if visible("open_terminal", false) {
            entries.push(make(
                "context-terminal",
                "Open Terminal Here",
                CommandId::OpenTerminal,
                sel && (is_dir || first.is_some()),
                "Select a folder first.",
            ));
        }
        if visible("create_link", false) {
            entries.push(make(
                "context-create-link",
                "Create Link Here",
                CommandId::CreateLink,
                sel && self.active_file_list.is_none(),
                "Select an indexed item first.",
            ));
        }
        if visible("set_wallpaper", false) {
            entries.push(make(
                "context-wallpaper",
                "Set as Desktop Background",
                CommandId::SetWallpaper,
                is_image && caps.wallpaper && self.active_file_list.is_none(),
                if !is_image {
                    "Only image files can be set as the desktop background."
                } else {
                    "No supported wallpaper backend is available."
                },
            ));
        }
        if visible("print", false) {
            entries.push(make(
                "context-print",
                "Print",
                CommandId::PrintSelected,
                sel && is_file && caps.print && self.active_file_list.is_none(),
                if !is_file {
                    "Select a regular file to print."
                } else {
                    "Printing requires the lp command."
                },
            ));
        }
        // Shift-only custom commands and configured custom commands.
        let shift = self.shift_held;
        for (index, custom) in self.config.context_menu.custom.iter().enumerate() {
            let show = match custom.visibility {
                ContextMenuVisibility::Show => true,
                ContextMenuVisibility::ShiftOnly => shift,
                ContextMenuVisibility::Hide => false,
            };
            if show {
                entries.push(MenuEntry::Item(MenuItem {
                    key: format!("context-custom-{index}"),
                    label: commands::escape_label(&custom.label),
                    shortcut: None,
                    enabled: sel,
                    disabled_reason: (!sel).then(|| "Select a result first.".to_owned()),
                    checked: false,
                    radio: false,
                    submenu: Vec::new(),
                    action: EntryAction::CustomContext(index),
                    help: "Run custom context command (argv only).".to_owned(),
                }));
            }
        }
        entries.push(MenuEntry::Separator);
        if visible("rename", false) {
            entries.push(make(
                "context-rename",
                "Rename",
                CommandId::RenameSelected,
                rows.len() == 1 && self.active_file_list.is_none(),
                "Select exactly one indexed item to rename.",
            ));
        }
        if visible("delete", false) {
            entries.push(make(
                "context-delete",
                "Delete (Move to Trash)",
                CommandId::TrashSelected,
                sel && self.active_file_list.is_none() && caps.trash,
                if self.active_file_list.is_some() {
                    "File list entries are read-only."
                } else if !sel {
                    "Select one or more results first."
                } else {
                    "gio is required to move files to the trash."
                },
            ));
        }
        if visible("properties", false) {
            entries.push(make(
                "context-properties",
                "Properties",
                CommandId::Properties,
                sel,
                "Select a result first.",
            ));
        }
        entries
    }

    fn capabilities(&self) -> PlatformCapabilities {
        platform::capabilities(&self.desktop)
    }

    fn refresh_context_entries(&mut self) {
        if self.context_menu.is_none() {
            return;
        }
        let entries = self.build_context_entries();
        if let Some(context) = &mut self.context_menu {
            context.entries = entries;
        }
    }

    /// Opens the result context menu at window coordinates.
    pub fn open_context_menu(&mut self, row: Option<usize>, x: f32, y: f32) {
        if let Some(index) = row {
            if !self.selected_rows.contains(&index) {
                self.select_single(index);
            } else {
                self.selected_row = Some(index);
            }
        }
        self.open_menu = None;
        self.menu_path.clear();
        let entries = self.build_context_entries();
        let _ = row;
        self.context_menu = Some(ContextMenuState {
            x,
            y,
            entries,
            focus: Vec::new(),
            help: String::new(),
        });
        if !self.selected_rows_clone().is_empty() && self.open_with_apps.is_empty() {
            self.request_open_with();
        }
    }

    pub(crate) fn invoke_command(&mut self, command: CommandId) {
        self.open_menu = None;
        self.menu_path.clear();
        self.context_menu = None;
        match command {
            CommandId::NewWindow => {
                let handle = self
                    .handle_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(handle) = handle {
                    self.window_seq = self.window_seq.saturating_add(1);
                    let spec = rune::SharedWindowSpec::new(
                        format!("leapsearch-{}", self.window_seq),
                        "LeapSearch",
                        WINDOW_SIZE,
                        view,
                    );
                    let _ = handle.open_shared_window(spec);
                    self.status = "Opened new search window".to_owned();
                } else {
                    self.status = "New search window requested".to_owned();
                }
            }
            CommandId::OpenFileList => self.open_open_file_list_dialog(),
            CommandId::EditFileList => self.open_file_list_editor(),
            CommandId::CloseFileList => self.close_file_list(),
            CommandId::CloseWindow => {
                self.pending_window_close = true;
            }
            CommandId::Export => self.open_export_dialog(),
            CommandId::Quit => self.pending_quit = true,
            CommandId::Cut => self.copy_selected_files(true),
            CommandId::Copy => self.copy_selected_files(false),
            CommandId::Paste => self.paste_clipboard(),
            CommandId::CopyToFolder => self.open_destination_dialog(false),
            CommandId::MoveToFolder => self.open_destination_dialog(true),
            CommandId::SelectAll => self.select_all_rows(),
            CommandId::InvertSelection => self.invert_selection(),
            CommandId::CopyName => self.copy_selected_text(CopyKind::Name),
            CommandId::CopyPath => self.copy_selected_text(CopyKind::Path),
            CommandId::CopyFullName => self.copy_selected_text(CopyKind::FullName),
            CommandId::CopyJson => self.copy_selected_text(CopyKind::Json),
            CommandId::CopyUriList => self.copy_selected_text(CopyKind::UriList),
            CommandId::TogglePreview => self.show_preview = !self.show_preview,
            CommandId::ToggleStatusBar => {
                self.config.view.show_status_bar = !self.config.view.show_status_bar;
                self.config_save_requested = true;
            }
            CommandId::ViewDetails => self.set_view_mode(ViewMode::Details),
            CommandId::ViewMediumThumbnails => self.set_view_mode(ViewMode::MediumThumbnails),
            CommandId::ViewLargeThumbnails => self.set_view_mode(ViewMode::LargeThumbnails),
            CommandId::ViewExtraLargeThumbnails => self.set_view_mode(ViewMode::ExtraLargeThumbnails),
            CommandId::WindowSmall => self.set_window_size(WindowSizePreset::Small),
            CommandId::WindowMedium => self.set_window_size(WindowSizePreset::Medium),
            CommandId::WindowLarge => self.set_window_size(WindowSizePreset::Large),
            CommandId::WindowAutoFit => self.set_window_size(WindowSizePreset::AutoFit),
            CommandId::Zoom100 => self.set_zoom(100),
            CommandId::Zoom125 => self.set_zoom(125),
            CommandId::Zoom150 => self.set_zoom(150),
            CommandId::Zoom200 => self.set_zoom(200),
            CommandId::SortName => self.set_sort(SortKey::Name),
            CommandId::SortPath => self.set_sort(SortKey::Path),
            CommandId::SortSize => self.set_sort(SortKey::Size),
            CommandId::SortExtension => self.set_sort(SortKey::Extension),
            CommandId::SortType => self.set_sort(SortKey::Type),
            CommandId::SortModified => self.set_sort(SortKey::Modified),
            CommandId::SortCreated => self.set_sort(SortKey::Created),
            CommandId::SortAccessed => self.set_sort(SortKey::Accessed),
            CommandId::SortAttributes => self.set_sort(SortKey::Attributes),
            CommandId::SortRunCount => self.set_sort(SortKey::RunCount),
            CommandId::SortDateRun => self.set_sort(SortKey::DateRun),
            CommandId::SortFileListFilename => self.set_sort(SortKey::Name),
            CommandId::SortAscending => self.sort_descending = false,
            CommandId::SortDescending => self.sort_descending = true,
            CommandId::GoToPath => self.open_goto_path(),
            CommandId::GoToParentFolder => {
                let rows = self.selected_rows_clone();
                if let Some(row) = rows.first() {
                    let path = PathBuf::from(path_from_bytes(&row.raw_path));
                    let parent = path.parent().unwrap_or(&path).to_path_buf();
                    self.set_search_text(format!(
                        "path:{}",
                        quote_query_term(&parent.to_string_lossy())
                    ));
                    self.active_filter = None;
                    self.active_filter_query.clear();
                }
            }
            CommandId::GoToHomeFolder => {
                self.set_search_text(format!(
                    "path:{}",
                    quote_query_term(&String::from_utf8_lossy(&self.home))
                ));
                self.active_filter = None;
                self.active_filter_query.clear();
            }
            CommandId::GoToRootList => {
                self.clear_search_text();
                self.active_filter = None;
                self.active_filter_query.clear();
                self.close_file_list_if_any();
                self.status = "Showing indexed roots".to_owned();
            }
            CommandId::Refresh => {
                self.backend.request_rescan();
                if let Some(list) = &self.active_file_list {
                    self.virtual_list_request = Some(list.path.clone());
                }
                self.status = "Refreshing in background…".to_owned();
            }
            CommandId::OnTopAlways => {
                self.on_top = "Always".to_owned();
                self.status = "Window stays on top".to_owned();
            }
            CommandId::OnTopWhileSearching => {
                self.on_top = "While Searching".to_owned();
                self.status = "Window stays on top while searching".to_owned();
            }
            CommandId::OnTopNever => {
                self.on_top = "Never".to_owned();
                self.status = "Always-on-top disabled".to_owned();
            }
            CommandId::ToggleCase => {
                self.case_sensitive = !self.case_sensitive;
                self.config.home.last_match_case = Some(self.case_sensitive);
                self.config_save_requested = true;
            }
            CommandId::ToggleWholeWord => {
                self.whole_word = !self.whole_word;
                self.config.home.last_match_whole_word = Some(self.whole_word);
                self.config_save_requested = true;
            }
            CommandId::TogglePath => {
                self.path_scope = !self.path_scope;
                self.config.home.last_match_path = Some(self.path_scope);
                self.config_save_requested = true;
            }
            CommandId::ToggleDiacritics => {
                self.match_diacritics = !self.match_diacritics;
                self.config.home.last_match_diacritics = Some(self.match_diacritics);
                self.config_save_requested = true;
            }
            CommandId::ToggleRegex => {
                self.regex_mode = !self.regex_mode;
                self.config.home.last_match_regex = Some(self.regex_mode);
                self.config_save_requested = true;
            }
            CommandId::ToggleFuzzy => self.fuzzy_mode = !self.fuzzy_mode,
            CommandId::AdvancedSearch => self.open_advanced_search(),
            CommandId::AddFilter => self.open_add_filter_dialog(),
            CommandId::OrganizeFilters => self.open_organize_filters(),
            CommandId::FilterNone => self.apply_filter("Everything", ""),
            CommandId::AddRoot => self.open_options(OptionsPage::Folders),
            CommandId::RescanCurrentRoot | CommandId::RescanAll => self.start_rescan_all(),
            CommandId::RebuildCache => {
                self.dialog = Some(OverlayDialog::Confirm {
                    title: "Rebuild Cache".to_owned(),
                    message: "Discard the cache and rebuild the index from disk?\n\nUser configuration is never deleted by a cache rebuild.".to_owned(),
                    action: ConfirmAction::RebuildCache,
                });
            }
            CommandId::MountsFilesystems => self.open_options(OptionsPage::Mounts),
            CommandId::CheckpointNow => self.request_checkpoint(),
            CommandId::IndexSettings => self.open_options(OptionsPage::Indexes),
            CommandId::ClearSearchHistory => {
                self.dialog = Some(OverlayDialog::Confirm {
                    title: "Clear Search History".to_owned(),
                    message: "Remove every remembered search?".to_owned(),
                    action: ConfirmAction::ClearSearchHistory,
                });
            }
            CommandId::ClearRunHistory => {
                self.dialog = Some(OverlayDialog::Confirm {
                    title: "Clear Run History".to_owned(),
                    message: "Remove every remembered opened path and run count?".to_owned(),
                    action: ConfirmAction::ClearRunHistory,
                });
            }
            CommandId::HistoryOptions => self.open_options(OptionsPage::History),
            CommandId::BookmarkCurrent => self.open_add_bookmark_dialog(),
            CommandId::OrganizeBookmarks => self.open_organize_bookmarks(),
            CommandId::OpenOptions => self.open_options(OptionsPage::Folders),
            CommandId::OpenConfigFolder => {
                if let Some(path) = self.config_path.as_ref() {
                    let target = path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| path.clone());
                    let desktop = self.desktop.clone();
                    self.file_op_result
                        .request((desktop, target), move |(desktop, target)| {
                            desktop
                                .open_path(&target)
                                .map_err(|err| format!("failed to open config folder: {err}"))?;
                            Ok(format!("Opened {}", target.display()))
                        });
                } else {
                    self.status = "No config folder in demo mode".to_owned();
                }
            }
            CommandId::OpenCacheFolder => {
                if let Some(path) = self.cache_dir.clone() {
                    let desktop = self.desktop.clone();
                    self.file_op_result
                        .request((desktop, path), move |(desktop, path)| {
                            desktop
                                .open_path(&path)
                                .map_err(|err| format!("failed to open cache folder: {err}"))?;
                            Ok(format!("Opened {}", path.display()))
                        });
                } else {
                    self.status = "No cache directory in demo mode".to_owned();
                }
            }
            CommandId::CheckFileManagerIntegration => {
                let state = |enabled: bool| if enabled { "enabled" } else { "disabled" };
                let lines = format!(
                    "XDG application directories checked: {}\n\nDolphin service menu: ~/.local/share/kio/servicemenus/leapsearch.desktop\nDolphin folder context menu: ~/.local/share/kio/servicemenus/leapsearch-folder.desktop\nNautilus scripts: ~/.local/share/nautilus/scripts/Search in LeapSearch and Search Folder in LeapSearch\n\nFile manager integration: {}\nSearch folder context menu entry: {}\n\nEnable in Options → UI → Linux Desktop Integration.",
                    self.desktop
                        .desktop_dirs
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    state(self.config.ui.file_manager_integration),
                    state(self.config.ui.show_search_folder_context_menu)
                );
                self.open_info("File Manager Integration", lines);
            }
            CommandId::ConnectEtp | CommandId::StartHttp => {
                self.status = "Not available in this build (deferred server support)".to_owned();
            }
            CommandId::KeyboardShortcuts => self.open_info(
                "Keyboard shortcuts",
                "Ctrl+N New search window   Ctrl+O Open file list   Ctrl+W Close file list / window\nCtrl+S Export   Ctrl+Q Exit   Ctrl+, Options\nCtrl+I Match case   Ctrl+B Whole word   Ctrl+U Match path\nCtrl+M Match diacritics   Ctrl+R Regex\nCtrl+D Bookmark   Ctrl+Shift+B Organize bookmarks   Ctrl+Shift+F Organize filters\nCtrl+1..9 Sort column   Ctrl+Shift+1..3/6 View mode   Alt+1..4 Window size   Alt+P Preview\nF5 Refresh   Arrow keys navigate   Shift+F10 / Menu key context menu\nDouble-click Open   Enter Open selected\n\nQuery syntax: ext:, kind:, size:, mtime:, ctime:, uid:, gid:, path:, name:, re:, fuzzy:, uppercase AND/OR/NOT and -term."
                    .to_owned(),
            ),
            CommandId::Documentation => self.open_info(
                "Documentation",
                "LeapSearch documentation lives in README.md and docs/ inside the project directory. This Linux build adapts Everything's menus and Options to XDG, inotify + reconciliation and the freedesktop Trash/FileManager1 APIs.".to_owned(),
            ),
            CommandId::ReportIssue => self.open_info(
                "Report an Issue",
                "Please include LeapSearch version, Rune build information, steps to reproduce and whether the issue involves a virtual file list. User paths are never included in About information.".to_owned(),
            ),
            CommandId::About => self.open_info(
                "About LeapSearch",
                format!(
                    "LeapSearch — fast local filename and path search.\n\nVersion: {}\nRune: {}\nConfig schema: v{}\nFold version: {}\n\nRaw filename bytes are authoritative; invalid UTF-8 names are preserved and escaped for display. File scanning, monitoring, persistence and queries run off the UI thread.",
                    env!("CARGO_PKG_VERSION"),
                    env!("CARGO_PKG_VERSION"),
                    leapsearch_app::config::CONFIG_VERSION,
                    leapsearch_types::fold::FOLD_VERSION
                ),
            ),
            CommandId::OpenSelected => self.open_selected_items(),
            CommandId::OpenSelectedPath => {
                let rows = self.selected_rows_clone();
                if let Some(row) = rows.first() {
                    self.set_search_text(format!("path:{}", quote_query_term(&row.path)));
                    self.active_filter = None;
                    self.active_filter_query.clear();
                    self.status = format!("Searching under {}", row.path);
                }
            }
            CommandId::OpenContainingFolder => self.reveal_selected_items(),
            CommandId::OpenTerminal => self.open_terminal_selected(),
            CommandId::OpenWithDefault => self.open_selected_items(),
            CommandId::SetWallpaper => self.set_wallpaper_selected(),
            CommandId::PrintSelected => self.print_selected(),
            CommandId::TrashSelected => self.open_trash_confirm(),
            CommandId::RenameSelected => self.open_rename_dialog(),
            CommandId::Properties => self.open_properties(),
            CommandId::CreateLink => self.create_link_selected(),
            CommandId::AddBookmarkCurrent => {
                let rows = self.selected_rows_clone();
                if let Some(row) = rows.first() {
                    let name = row.name.clone();
                    let query = format!("path:{}", quote_query_term(&row.path));
                    self.config.bookmarks.push(leapsearch_app::config::BookmarkConfig {
                        name,
                        query: query.clone(),
                        filter: String::new(),
                        sort: SortField::Name,
                        sort_descending: false,
                        view: self.view_mode,
                    });
                    self.bookmarks.push(query);
                    self.config_save_requested = true;
                    self.status = "Added to bookmarks".to_owned();
                }
            }
            CommandId::SetRunCount => self.open_run_count_dialog(),
            CommandId::DialogOk
            | CommandId::DialogCancel
            | CommandId::DialogApply
            | CommandId::DialogRestoreDefaults
            | CommandId::DialogCopy => {}
            CommandId::ExportAll | CommandId::ExportSelected => self.open_export_dialog(),
        }
    }

    fn close_file_list_if_any(&mut self) {
        self.active_file_list = None;
    }

    fn set_view_mode(&mut self, mode: ViewMode) {
        self.view_mode = mode;
        self.config.home.default_view = mode;
        self.config_save_requested = true;
    }

    fn set_window_size(&mut self, size: WindowSizePreset) {
        self.config.view.window_size = size;
        self.config_save_requested = true;
        self.status = format!("Window size: {}", self.window_size_label());
    }

    fn set_zoom(&mut self, zoom: u32) {
        self.config.view.zoom_percent = zoom;
        self.config_save_requested = true;
        self.status = format!("Zoom: {zoom}%");
    }

    fn set_sort(&mut self, key: SortKey) {
        if !self.sort_available(key) {
            self.status = self.sort_unavailable_reason(key).to_owned();
            return;
        }
        if self.sort_key == key {
            self.sort_descending = !self.sort_descending;
        } else {
            self.sort_key = key;
            self.sort_descending = match key {
                SortKey::Modified | SortKey::Created => {
                    self.config.results.sort_date_descending_first
                }
                SortKey::Size => self.config.results.sort_size_descending_first,
                _ => false,
            };
        }
    }

    fn dispatch_menu_action(&mut self, action: &EntryAction) {
        match action {
            EntryAction::Command(command) => self.invoke_command(*command),
            EntryAction::HistorySearch(value) => self.on_history_entry(value),
            EntryAction::OpenRunPath(value) => {
                let path = PathBuf::from(value);
                let desktop = self.desktop.clone();
                self.file_op_result
                    .request((desktop, path), move |(desktop, path)| {
                        desktop
                            .open_path(&path)
                            .map_err(|err| format!("open failed: {err}"))?;
                        Ok(format!("Opened {}", path.display()))
                    });
                self.close_menus();
            }
            EntryAction::ApplyBookmark(index) => {
                if let Some(bookmark) = self.config.bookmarks.get(*index).cloned() {
                    self.set_search_text(bookmark.query);
                    self.active_filter = None;
                    self.active_filter_query.clear();
                    if let Some(key) = commands::sort_field_to_key(bookmark.sort) {
                        self.sort_key = key;
                        self.sort_descending = bookmark.sort_descending;
                    }
                    self.view_mode = bookmark.view;
                    self.close_menus();
                }
            }
            EntryAction::ApplyFilter { name, query } => {
                let name = name.clone();
                let query = query.clone();
                self.apply_filter(&name, &query);
                self.close_menus();
            }
            EntryAction::OpenWith(index) => self.launch_open_with(*index),
            EntryAction::CustomContext(index) => {
                let rows = self.selected_rows_clone();
                if let Some(custom) = self.config.context_menu.custom.get(*index).cloned()
                    && let Some(row) = rows.first()
                {
                    let argv = platform::split_exec(&custom.command);
                    let program = argv.first().cloned().unwrap_or_default();
                    if program.is_empty() {
                        self.error = Some("Custom command has an empty executable".to_owned());
                    } else {
                        let args: Vec<String> = argv[1..]
                            .iter()
                            .map(|arg| arg.replace("%p", &row.path).replace("%n", &row.name))
                            .collect();
                        self.file_op_result
                            .request((program, args), move |(program, args)| {
                                std::process::Command::new(&program)
                                    .args(&args)
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn()
                                    .map_err(|err| format!("custom command failed: {err}"))?;
                                Ok("Launched custom command".to_owned())
                            });
                    }
                }
                self.close_menus();
            }
            EntryAction::None => {}
        }
    }

    fn close_menus(&mut self) {
        self.open_menu = None;
        self.menu_path.clear();
        self.context_menu = None;
    }

    fn menu_entries_at_depth(&self, depth: usize) -> Vec<MenuEntry> {
        if let Some(context) = &self.context_menu {
            let mut entries = context.entries.clone();
            for step in 0..depth {
                let Some(index) = context.focus.get(step).copied() else {
                    return Vec::new();
                };
                let Some(MenuEntry::Item(item)) = entries.get(index) else {
                    return Vec::new();
                };
                entries = item.submenu.clone();
            }
            return entries;
        }
        let Some(kind) = self.open_menu else {
            return Vec::new();
        };
        let mut entries = commands::build_menu(self, kind);
        for step in 0..depth {
            let Some(index) = self.menu_path.get(step).copied() else {
                return Vec::new();
            };
            let Some(MenuEntry::Item(item)) = entries.get(index) else {
                return Vec::new();
            };
            entries = item.submenu.clone();
        }
        entries
    }

    fn focus_depth(&self) -> usize {
        if let Some(context) = &self.context_menu {
            context.focus.len()
        } else {
            self.menu_path.len()
        }
    }

    /// Focuses a main-menu entry path on hover/keyboard.
    pub fn focus_main_menu_item(&mut self, path: Vec<usize>, help: String) {
        self.menu_path = path;
        self.menu_help = help;
    }

    /// Focuses a context-menu entry path on hover/keyboard.
    pub fn focus_context_menu_item(&mut self, path: Vec<usize>, help: String) {
        if let Some(context) = &mut self.context_menu {
            context.focus = path;
            context.help = help;
        }
    }

    /// Activates a main-menu entry (click).
    pub fn activate_main_menu_item(&mut self, path: Vec<usize>, entry: &MenuEntry) {
        let MenuEntry::Item(item) = entry else {
            return;
        };
        if !item.enabled {
            self.menu_path = path;
            self.menu_help = item
                .disabled_reason
                .clone()
                .unwrap_or_else(|| "This command is unavailable".to_owned());
            return;
        }
        if !item.submenu.is_empty() {
            self.menu_path = path;
            self.menu_help = item.help.clone();
            return;
        }
        self.dispatch_menu_action(&item.action);
    }

    /// Activates a context-menu entry (click).
    pub fn activate_context_menu_item(&mut self, path: Vec<usize>, entry: &MenuEntry) {
        let MenuEntry::Item(item) = entry else {
            return;
        };
        if !item.enabled {
            if let Some(context) = &mut self.context_menu {
                context.focus = path;
                context.help = item
                    .disabled_reason
                    .clone()
                    .unwrap_or_else(|| "This command is unavailable".to_owned());
            }
            return;
        }
        if !item.submenu.is_empty() {
            if let Some(context) = &mut self.context_menu {
                context.focus = path;
                context.help = item.help.clone();
            }
            return;
        }
        self.dispatch_menu_action(&item.action);
    }

    fn scroll_focused_menu_item(&self, tx: &mut Tx, is_context: bool) {
        let depth = self.focus_depth();
        if depth == 0 {
            return;
        }
        let entries = self.menu_entries_at_depth(depth - 1);
        let index = if is_context {
            self.context_menu
                .as_ref()
                .and_then(|c| c.focus.get(depth - 1).copied())
        } else {
            self.menu_path.get(depth - 1).copied()
        };
        if let Some(MenuEntry::Item(item)) = index.and_then(|i| entries.get(i)) {
            tx.scroll_into_view(item.key.clone());
        }
    }

    fn keyboard_menu_navigate(&mut self, key: &Key, tx: &mut Tx) -> bool {
        let is_context = self.context_menu.is_some();
        if !is_context && self.open_menu.is_none() {
            return false;
        }
        match key {
            Key::Down | Key::Up => {
                let depth = self.focus_depth().saturating_sub(1);
                let entries = self.menu_entries_at_depth(depth);
                let selectable = commands::selectable_indices(&entries);
                if selectable.is_empty() {
                    return true;
                }
                let current = if is_context {
                    self.context_menu
                        .as_ref()
                        .and_then(|c| c.focus.get(depth).copied())
                } else {
                    self.menu_path.get(depth).copied()
                };
                let position =
                    current.and_then(|index| selectable.iter().position(|i| *i == index));
                let next_pos = match (key, position) {
                    (Key::Down, Some(pos)) => (pos + 1) % selectable.len(),
                    (Key::Down, None) => 0,
                    (Key::Up, Some(pos)) => (pos + selectable.len() - 1) % selectable.len(),
                    (Key::Up, None) => selectable.len() - 1,
                    _ => 0,
                };
                let next_index = selectable[next_pos];
                let mut path = if is_context {
                    self.context_menu
                        .as_ref()
                        .map(|c| c.focus.clone())
                        .unwrap_or_default()
                } else {
                    self.menu_path.clone()
                };
                path.truncate(depth);
                path.push(next_index);
                let help = match entries.get(next_index) {
                    Some(MenuEntry::Item(item)) => item
                        .disabled_reason
                        .clone()
                        .unwrap_or_else(|| item.help.clone()),
                    _ => String::new(),
                };
                if is_context {
                    self.focus_context_menu_item(path, help);
                } else {
                    self.focus_main_menu_item(path, help);
                }
                self.scroll_focused_menu_item(tx, is_context);
                true
            }
            Key::Right => {
                let depth = self.focus_depth();
                if depth == 0 {
                    return true;
                }
                let entries = self.menu_entries_at_depth(depth - 1);
                let index = if is_context {
                    self.context_menu
                        .as_ref()
                        .and_then(|c| c.focus.get(depth - 1).copied())
                } else {
                    self.menu_path.get(depth - 1).copied()
                };
                let Some(MenuEntry::Item(item)) = index.and_then(|i| entries.get(i)) else {
                    return true;
                };
                let child_selectable = commands::selectable_indices(&item.submenu);
                if child_selectable.is_empty() {
                    return true;
                }
                let mut path = if is_context {
                    self.context_menu
                        .as_ref()
                        .map(|c| c.focus.clone())
                        .unwrap_or_default()
                } else {
                    self.menu_path.clone()
                };
                path.truncate(depth);
                let first = child_selectable[0];
                path.push(first);
                let help = match item.submenu.get(first) {
                    Some(MenuEntry::Item(child)) => child.help.clone(),
                    _ => String::new(),
                };
                if is_context {
                    self.focus_context_menu_item(path, help);
                } else {
                    self.focus_main_menu_item(path, help);
                }
                self.scroll_focused_menu_item(tx, is_context);
                true
            }
            Key::Left => {
                let depth = self.focus_depth();
                if depth <= 1 {
                    if is_context {
                        self.context_menu = None;
                    } else {
                        self.open_menu = None;
                        self.menu_path.clear();
                    }
                    return true;
                }
                let mut path = if is_context {
                    self.context_menu
                        .as_ref()
                        .map(|c| c.focus.clone())
                        .unwrap_or_default()
                } else {
                    self.menu_path.clone()
                };
                path.truncate(depth - 1);
                if is_context {
                    self.focus_context_menu_item(path, String::new());
                } else {
                    self.focus_main_menu_item(path, String::new());
                }
                self.scroll_focused_menu_item(tx, is_context);
                true
            }
            Key::Enter => {
                let depth = self.focus_depth();
                if depth == 0 {
                    return true;
                }
                let entries = self.menu_entries_at_depth(depth - 1);
                let index = if is_context {
                    self.context_menu
                        .as_ref()
                        .and_then(|c| c.focus.get(depth - 1).copied())
                } else {
                    self.menu_path.get(depth - 1).copied()
                };
                let Some(entry) = index.and_then(|i| entries.get(i)).cloned() else {
                    return true;
                };
                let path = if is_context {
                    self.context_menu
                        .as_ref()
                        .map(|c| c.focus.clone())
                        .unwrap_or_default()
                } else {
                    self.menu_path.clone()
                };
                if let MenuEntry::Item(item) = &entry
                    && !item.submenu.is_empty()
                {
                    let child_selectable = commands::selectable_indices(&item.submenu);
                    if let Some(first) = child_selectable.first().copied() {
                        let mut next = path;
                        next.push(first);
                        let help = match item.submenu.get(first) {
                            Some(MenuEntry::Item(child)) => child.help.clone(),
                            _ => String::new(),
                        };
                        if is_context {
                            self.focus_context_menu_item(next, help);
                        } else {
                            self.focus_main_menu_item(next, help);
                        }
                        self.scroll_focused_menu_item(tx, is_context);
                    }
                    return true;
                }
                if is_context {
                    self.activate_context_menu_item(path, &entry);
                } else {
                    self.activate_main_menu_item(path, &entry);
                }
                true
            }
            Key::Escape => {
                let depth = self.focus_depth();
                if depth > 1 {
                    if is_context {
                        if let Some(context) = &mut self.context_menu {
                            context.focus.truncate(depth - 1);
                        }
                    } else {
                        self.menu_path.truncate(depth - 1);
                    }
                } else if is_context {
                    self.context_menu = None;
                } else {
                    self.open_menu = None;
                    self.menu_path.clear();
                }
                true
            }
            _ => false,
        }
    }

    fn build_config_from_settings(&self) -> Result<AppConfig, String> {
        if self.settings.roots.is_empty() {
            return Err("at least one root is required".to_owned());
        }
        let mut roots = Vec::with_capacity(self.settings.roots.len());
        let mut used_ids = std::collections::HashSet::new();
        for root in &self.settings.roots {
            let path = root.path.text.trim();
            if path.is_empty() {
                return Err("root path must not be empty".to_owned());
            }
            if !used_ids.insert(root.id) {
                return Err(format!("duplicate root id {}", root.id));
            }
            let exclusions: Vec<String> = root
                .exclusions
                .text
                .split(';')
                .map(str::trim)
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_owned)
                .collect();
            let raw_path = if root.path.text == root.original_display {
                root.raw_path.as_slice()
            } else {
                path.as_bytes()
            };
            let buffer_size_kb: u32 = root
                .buffer_size_kb
                .text
                .trim()
                .parse()
                .map_err(|_| "buffer size must be a positive whole number of KiB".to_owned())?;
            let rescan_every_hours: u32 = root
                .rescan_every_hours
                .text
                .trim()
                .parse()
                .map_err(|_| "rescan hours must be a whole number".to_owned())?;
            let include_only_files: Vec<String> = root
                .include_only_files
                .text
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let exclude_files: Vec<String> = root
                .exclude_files
                .text
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let mut cfg = RootConfig::from_raw_path(root.id, raw_path, &exclusions);
            cfg.cross_mounts = root.cross_mounts;
            cfg.include_hidden = root.include_hidden;
            cfg.follow_symlinks = root.follow_symlinks;
            cfg.monitor_changes = root.monitor_changes;
            cfg.buffer_size_kb = buffer_size_kb;
            cfg.rescan_on_full_buffer = root.rescan_on_full_buffer;
            cfg.rescan_schedule = root.rescan_schedule;
            cfg.rescan_daily_at = root.rescan_daily_at.text.trim().to_owned();
            cfg.rescan_every_hours = rescan_every_hours;
            cfg.include_only_files = include_only_files;
            cfg.exclude_files = exclude_files;
            roots.push(cfg);
        }
        let mut config = if self.settings_open {
            let mut options = OptionsState::new(&self.options.draft);
            options.edits = self
                .options
                .edits
                .iter()
                .map(|(key, edit)| (key.clone(), TextEdit::new(edit.text.clone())))
                .collect();
            options.sync_edits()?;
            options.draft
        } else {
            self.config.clone()
        };
        config.roots = roots;
        config.validate().map_err(|err| err.to_string())?;
        config.normalized().map_err(|err| err.to_string())
    }

    #[cfg(test)]
    fn apply_menu_action(&mut self, action: MenuAction) {
        self.open_menu = None;
        match action {
            MenuAction::OpenSettings => self.open_settings(),
            MenuAction::RescanAll => self.start_rescan_all(),
            MenuAction::RebuildCache => self.start_rebuild(),
            MenuAction::Quit => {
                self.pending_quit = true;
            }
            MenuAction::ClearSearch => {
                self.clear_search_text();
                self.selected_row = None;
                self.selected_rows.clear();
            }
            MenuAction::CopySelectedPath => self.copy_selected_text(CopyKind::Path),
            MenuAction::CopySelectedName => self.copy_selected_text(CopyKind::Name),
            MenuAction::ToggleCase => self.case_sensitive = !self.case_sensitive,
            MenuAction::ToggleRegex => self.regex_mode = !self.regex_mode,
            MenuAction::ToggleFuzzy => self.fuzzy_mode = !self.fuzzy_mode,
            MenuAction::TogglePath => self.path_scope = !self.path_scope,
            MenuAction::ClearHistory => self.clear_search_history(),
            MenuAction::BookmarkCurrent => {
                let query = self.search_input().trim().to_owned();
                if !query.is_empty() && !self.bookmarks.contains(&query) {
                    self.bookmarks.push(query.clone());
                    self.config
                        .bookmarks
                        .push(leapsearch_app::config::BookmarkConfig {
                            name: query.clone(),
                            query,
                            filter: String::new(),
                            sort: SortField::Name,
                            sort_descending: false,
                            view: self.view_mode,
                        });
                    self.config_save_requested = true;
                }
            }
            MenuAction::ClearBookmarks => self.clear_bookmarks(),
            MenuAction::OpenConfig => self.invoke_command(CommandId::OpenConfigFolder),
            MenuAction::RevealSelected => self.invoke_command(CommandId::OpenContainingFolder),
            MenuAction::RevealCache => self.invoke_command(CommandId::OpenCacheFolder),
            MenuAction::Shortcuts => self.invoke_command(CommandId::KeyboardShortcuts),
            MenuAction::About => self.invoke_command(CommandId::About),
        }
    }

    /// History entries in the order configured on Options → History.
    #[must_use]
    pub fn ordered_history(&self) -> Vec<String> {
        if !self.config.history.enable_search_history {
            return Vec::new();
        }
        let mut seen = BTreeSet::new();
        let mut entries: Vec<(String, i64, u64)> = Vec::new();
        for query in self.history.iter().rev() {
            let query = query.trim();
            if query.is_empty() || !seen.insert(query.to_owned()) {
                continue;
            }
            let meta = self
                .history_store
                .recent_searches()
                .into_iter()
                .find(|entry| entry.query == query);
            entries.push((
                query.to_owned(),
                meta.map_or(0, |entry| entry.searched_unix),
                meta.map_or(1, |entry| entry.count),
            ));
        }
        let order = if self.config.history.sort_history_by_date {
            "date_searched"
        } else {
            self.config.history.search_history_result_sort.as_str()
        };
        match order {
            "name" => entries.sort_by_key(|a| a.0.to_ascii_lowercase()),
            "most_used" => entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1))),
            _ => entries.sort_by_key(|a| std::cmp::Reverse(a.1)),
        }
        entries.into_iter().map(|(query, _, _)| query).collect()
    }

    /// Inline history suggestions for the current search text, minus a
    /// dismissed popover for the current query.
    #[must_use]
    pub fn visible_suggestions(&self) -> Vec<String> {
        if self.suggestions_dismissed_for.as_deref() == Some(self.input.text.trim()) {
            return Vec::new();
        }
        self.history_suggestions()
    }

    /// Clears suggestion highlight/dismissal after the query changes.
    pub fn reset_suggestions(&mut self) {
        self.suggestions_dismissed_for = None;
        self.suggestion_highlighted = None;
        self.suggestion_text = self.input.text.clone();
    }

    /// Dismisses the current suggestions until the query changes.
    pub fn dismiss_suggestions(&mut self) {
        self.suggestions_dismissed_for = Some(self.input.text.trim().to_owned());
        self.suggestion_highlighted = None;
        self.suggestion_text = self.input.text.clone();
    }

    /// Inline history suggestions for the current search text.
    #[must_use]
    pub fn history_suggestions(&self) -> Vec<String> {
        if !self.config.history.enable_search_history
            || !self.config.history.always_show_suggestions
        {
            return Vec::new();
        }
        let query = self.input.text.trim().to_ascii_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for entry in self.ordered_history() {
            let lowered = entry.to_ascii_lowercase();
            if lowered == query || !lowered.contains(&query) || out.contains(&entry) {
                continue;
            }
            out.push(entry);
            if out.len() >= 8 {
                break;
            }
        }
        out
    }

    /// Applies an inline suggestion click.
    pub fn apply_suggestion(&mut self, value: &str) {
        self.on_history_entry(value);
    }

    /// Plain literal terms used to paint matched-substring highlights in rows.
    #[must_use]
    pub fn highlight_terms(&self) -> Vec<String> {
        if !self.config.view.highlight_search_terms {
            return Vec::new();
        }
        let mut terms = Vec::new();
        for raw in self.search_input().split_whitespace() {
            if raw.is_empty()
                || matches!(raw, "AND" | "OR" | "NOT")
                || raw.starts_with('-')
                || raw.ends_with('*')
            {
                continue;
            }
            let term = raw
                .strip_prefix("path:")
                .or_else(|| raw.strip_prefix("name:"))
                .unwrap_or(raw)
                .trim_matches('"');
            if term.is_empty() || term.contains(':') || term.len() > 64 {
                continue;
            }
            terms.push(term.to_ascii_lowercase());
        }
        terms.sort();
        terms.dedup();
        terms.truncate(4);
        terms
    }

    /// Current search box text.
    #[must_use]
    pub fn input_text(&self) -> &str {
        &self.input.text
    }

    /// Whether a result column's metadata is collected under Options → Indexes.
    #[must_use]
    pub fn column_available(&self, column: &str) -> bool {
        let idx = &self.config.indexes;
        match column {
            "Size" => idx.index_file_size || idx.index_folder_size || idx.compute_folder_sizes,
            "Date Modified" => idx.index_date_modified,
            "Date Created" => idx.index_date_created,
            "Date Accessed" => idx.index_date_accessed,
            _ => true,
        }
    }

    /// Whether a sort key is backed by currently indexed metadata.
    #[must_use]
    pub fn sort_available(&self, sort: SortKey) -> bool {
        match sort {
            SortKey::Name | SortKey::Path | SortKey::Extension | SortKey::Type => true,
            SortKey::Size => {
                self.config.indexes.index_file_size
                    || self.config.indexes.index_folder_size
                    || self.config.indexes.compute_folder_sizes
            }
            SortKey::Modified => self.config.indexes.index_date_modified,
            SortKey::Created => self.config.indexes.index_date_created,
            SortKey::Accessed => self.config.indexes.index_date_accessed,
            SortKey::Attributes => self.config.indexes.index_attributes,
            SortKey::RunCount | SortKey::DateRun => self.config.history.enable_run_history,
        }
    }

    fn sort_unavailable_reason(&self, sort: SortKey) -> &'static str {
        match sort {
            SortKey::RunCount | SortKey::DateRun => {
                "Enable run history in Options → History to sort by run metadata."
            }
            _ => "Enable this metadata field in Options → Indexes first.",
        }
    }

    /// Decoded thumbnail for `row`, if the worker has prepared it.
    #[must_use]
    pub fn thumbnail_for(&self, row: &Row) -> Option<&rune::Image> {
        self.thumbnail_images.get(&thumbnail_key(row))
    }

    /// Bounded text preview for `row`, if the worker has prepared it.
    #[must_use]
    pub fn preview_text_for(&self, row: &Row) -> Option<&str> {
        self.preview_text_cache
            .get(&thumbnail_key(row))
            .map(String::as_str)
    }

    /// Number of currently selected result rows.
    #[must_use]
    pub fn selected_count(&self) -> usize {
        if self.selected_rows.is_empty() {
            usize::from(self.selected_row.is_some())
        } else {
            self.selected_rows.len()
        }
    }

    fn selected_indices(&self) -> Vec<usize> {
        if !self.selected_rows.is_empty() {
            self.selected_rows
                .iter()
                .copied()
                .filter(|index| *index < self.rows.len())
                .collect()
        } else {
            self.selected_row
                .filter(|index| *index < self.rows.len())
                .into_iter()
                .collect()
        }
    }

    fn selected_rows_clone(&self) -> Vec<Row> {
        self.selected_indices()
            .into_iter()
            .filter_map(|index| self.rows.get(index).cloned())
            .collect()
    }

    fn selected_rows_clone_len(&self) -> usize {
        self.selected_indices().len()
    }

    /// Single-click selection update (replaces the selection).
    pub fn select_single(&mut self, index: usize) {
        if index >= self.rows.len() {
            return;
        }
        self.selected_row = Some(index);
        self.selected_rows.clear();
        self.selected_rows.insert(index);
        self.selection_anchor = Some(index);
        self.context_menu = None;
    }

    /// Selection update honoring Ctrl (toggle) and Shift (range) modifiers.
    pub fn select_row(&mut self, index: usize, ctrl: bool, shift: bool) {
        if index >= self.rows.len() {
            return;
        }
        self.open_menu = None;
        self.menu_path.clear();
        if shift && let Some(anchor) = self.selection_anchor {
            let (lo, hi) = if anchor <= index {
                (anchor, index)
            } else {
                (index, anchor)
            };
            if !ctrl {
                self.selected_rows.clear();
            }
            for i in lo..=hi.min(self.rows.len().saturating_sub(1)) {
                self.selected_rows.insert(i);
            }
            self.selected_row = Some(index);
            return;
        }
        if ctrl {
            if self.selected_rows.contains(&index) {
                self.selected_rows.remove(&index);
                if self.selected_row == Some(index) {
                    self.selected_row = self.selected_rows.iter().next().copied();
                }
            } else {
                self.selected_rows.insert(index);
                self.selected_row = Some(index);
            }
            self.selection_anchor = Some(index);
            return;
        }
        self.select_single(index);
    }

    /// Selects all currently known result rows.
    pub fn select_all_rows(&mut self) {
        self.selected_rows = (0..self.rows.len()).collect();
        self.selected_row = (!self.rows.is_empty()).then_some(0);
        self.selection_anchor = self.selected_row;
    }

    /// Inverts the selection over the loaded result rows.
    pub fn invert_selection(&mut self) {
        let next: BTreeSet<usize> = (0..self.rows.len())
            .filter(|index| !self.selected_rows.contains(index))
            .collect();
        self.selected_row = next.iter().next().copied();
        self.selected_rows = next;
        self.selection_anchor = self.selected_row;
    }

    /// Marks the Options draft as modified.
    pub fn mark_options_dirty(&mut self) {
        self.options.dirty = true;
        self.options.error = None;
    }

    /// Cancels the Options dialog discarding draft changes.
    pub fn cancel_options(&mut self) {
        self.settings_open = false;
        self.settings_saving = false;
        self.settings_save_requested = false;
        self.options.error = None;
        self.options.dirty = false;
        self.settings.error = None;
    }

    /// Requests apply (close=false) or OK (close=true) of the Options draft.
    pub fn apply_options(&mut self, close: bool) {
        if self.settings_saving {
            return;
        }
        self.settings_close_after_save = close;
        self.settings_save_requested = true;
    }

    /// Restores defaults for the current Options page without touching unsaved
    /// edits on other pages or discarding configured roots.
    pub fn restore_options_page_defaults(&mut self) {
        let home = self.home.clone();
        if matches!(
            self.options.page,
            OptionsPage::Folders | OptionsPage::Mounts | OptionsPage::Filesystems
        ) {
            for root in &mut self.settings.roots {
                root.cross_mounts = false;
                root.include_hidden = true;
                root.follow_symlinks = false;
                root.exclusions = TextEdit::new("~/.cache/**; **/lost+found");
                root.monitor_changes = true;
                root.buffer_size_kb = TextEdit::new("1024");
                root.rescan_on_full_buffer = true;
                root.rescan_schedule = leapsearch_app::config::RescanSchedule::Periodic;
                root.rescan_daily_at = TextEdit::new("03:00");
                root.rescan_every_hours = TextEdit::new("0");
                root.include_only_files = TextEdit::new("");
                root.exclude_files = TextEdit::new("");
            }
            let defaults = AppConfig::default_with_home(&home).ok();
            if let Some(defaults) = defaults {
                for (key, value) in [
                    (
                        "reconcile_interval",
                        defaults.reconcile_interval_secs.to_string(),
                    ),
                    (
                        "checkpoint_period",
                        defaults.checkpoint_period_secs.to_string(),
                    ),
                    ("journal_fsync", defaults.journal_fsync_secs.to_string()),
                ] {
                    if let Some(edit) = self.options.edits.get_mut(key) {
                        edit.text = value;
                    }
                }
            }
            self.options.error = None;
            self.options.message = Some("Restored defaults for this page.".to_owned());
            self.options.dirty = true;
        } else {
            self.options.restore_page_defaults(&home);
            self.mark_options_dirty();
        }
    }

    /// Queues loading `/proc/self/mountinfo` on a worker task.
    pub fn request_mounts(&mut self) {
        if !self.mounts_requested && !self.options.mounts_loaded {
            self.mounts_requested = true;
        }
    }

    /// Adds a blank root row in the Options Folders page.
    pub fn add_root(&mut self) {
        let next_id = self
            .settings
            .roots
            .iter()
            .map(|root| root.id)
            .max()
            .map_or(0, |id| id.saturating_add(1));
        self.settings.roots.push(SettingsRoot {
            id: next_id,
            path: TextEdit::new(""),
            original_display: String::new(),
            raw_path: Vec::new(),
            exclusions: TextEdit::new("~/.cache/**; **/lost+found"),
            cross_mounts: false,
            include_hidden: true,
            follow_symlinks: false,
            monitor_changes: true,
            buffer_size_kb: TextEdit::new("1024"),
            rescan_on_full_buffer: true,
            rescan_schedule: leapsearch_app::config::RescanSchedule::Periodic,
            rescan_daily_at: TextEdit::new("03:00"),
            rescan_every_hours: TextEdit::new("0"),
            include_only_files: TextEdit::new(""),
            exclude_files: TextEdit::new(""),
        });
        self.options.selected_root = self.settings.roots.len().saturating_sub(1);
        self.mark_options_dirty();
    }

    /// Adds a mount path as an indexed root in the Options draft.
    pub(crate) fn add_mount_as_root(&mut self, raw_path: &[u8]) {
        if raw_path.is_empty()
            || self
                .settings
                .roots
                .iter()
                .any(|root| root.raw_path == raw_path)
        {
            self.options.message = Some("Mount is already configured as a root.".to_owned());
            return;
        }
        let next_id = self
            .settings
            .roots
            .iter()
            .map(|root| root.id)
            .max()
            .map_or(0, |id| id.saturating_add(1));
        let display = escape_bytes(raw_path);
        self.settings.roots.push(SettingsRoot {
            id: next_id,
            path: TextEdit::new(display.clone()),
            original_display: display.clone(),
            raw_path: raw_path.to_vec(),
            exclusions: TextEdit::new("~/.cache/**; **/lost+found"),
            cross_mounts: false,
            include_hidden: true,
            follow_symlinks: false,
            monitor_changes: true,
            buffer_size_kb: TextEdit::new("1024"),
            rescan_on_full_buffer: true,
            rescan_schedule: leapsearch_app::config::RescanSchedule::Periodic,
            rescan_daily_at: TextEdit::new("03:00"),
            rescan_every_hours: TextEdit::new("0"),
            include_only_files: TextEdit::new(""),
            exclude_files: TextEdit::new(""),
        });
        self.mark_options_dirty();
        self.options.message = Some(format!("Added root {display} (apply to save)"));
    }

    /// Removes a configured root matching a mount path.
    pub(crate) fn remove_mount_root(&mut self, raw_path: &[u8]) {
        if self.settings.roots.len() <= 1 {
            self.options.error = Some("At least one root must remain configured.".to_owned());
            return;
        }
        let before = self.settings.roots.len();
        self.settings
            .roots
            .retain(|root| root.raw_path.as_slice() != raw_path);
        if self.settings.roots.len() != before {
            self.mark_options_dirty();
            self.options.message = Some("Removed root (apply to save)".to_owned());
        }
    }

    /// Requests a background rescan covering a mount path.
    pub(crate) fn rescan_mount_path(&mut self, raw_path: &[u8]) {
        self.backend.request_rescan();
        let display = escape_bytes(raw_path);
        self.status = format!("Rescanning {display} in background…");
        self.options.message = Some(format!("Rescan requested for {display}"));
    }

    /// Removes a root row, keeping at least one root.
    pub fn remove_root(&mut self, index: usize) {
        if index < self.settings.roots.len() && self.settings.roots.len() > 1 {
            self.settings.roots.remove(index);
            self.mark_options_dirty();
        }
    }

    /// Starts a background rescan of all roots.
    pub fn start_rescan_all(&mut self) {
        self.onboarding = false;
        self.settings_open = false;
        self.info = None;
        self.context_menu = None;
        self.backend.request_rescan();
        self.status = "Rescanning all roots…".to_owned();
    }

    /// Asks for confirmation before rebuilding the cache from Options pages.
    pub fn confirm_rebuild_cache(&mut self) {
        self.open_menu = None;
        self.menu_path.clear();
        self.context_menu = None;
        self.settings_open = false;
        self.dialog = Some(OverlayDialog::Confirm {
            title: "Rebuild Cache".to_owned(),
            message: "Discard the cache and rebuild the index from disk?\n\nUser configuration is never deleted by a cache rebuild.".to_owned(),
            action: ConfirmAction::RebuildCache,
        });
    }

    /// Starts a cache rebuild (confirmation is handled by the caller when needed).
    pub fn start_rebuild(&mut self) {
        self.onboarding = false;
        self.settings_open = false;
        self.info = None;
        self.settings_open = false;
        if !self.rebuild_pending {
            self.rebuild_requested = true;
            self.rebuild_pending = true;
            self.status = "Rebuilding index cache…".to_owned();
        }
    }

    fn rebuild_run_meta(&mut self) {
        self.run_meta = build_run_meta(&self.config);
    }

    /// Requests a journal checkpoint from the background worker.
    pub fn request_checkpoint(&mut self) {
        self.backend.request_checkpoint();
        self.status = "Checkpoint requested".to_owned();
    }

    /// Clears persistent search history.
    pub fn clear_search_history(&mut self) {
        self.history.clear();
        self.history_store.clear_search();
        self.sidecar_dirty = true;
        self.status = "Search history cleared".to_owned();
    }

    /// Clears persistent run history and run counts.
    pub fn clear_run_history(&mut self) {
        self.run_history.clear();
        self.history_store.clear_run();
        self.config.run_counts.clear();
        self.rebuild_run_meta();
        self.sidecar_dirty = true;
        self.config_save_requested = true;
        self.status = "Run history cleared".to_owned();
    }

    #[cfg(test)]
    fn clear_bookmarks(&mut self) {
        self.bookmarks.clear();
        self.config.bookmarks.clear();
        self.config_save_requested = true;
    }

    /// Applies a named filter (built-in or custom).
    pub fn apply_filter(&mut self, name: &str, query: &str) {
        if name == "Everything" || query.trim().is_empty() {
            self.active_filter = None;
            self.active_filter_query.clear();
        } else {
            self.active_filter = Some(name.to_owned());
            self.active_filter_query = query.to_owned();
        }
    }

    fn on_history_entry(&mut self, entry: &str) {
        self.reset_suggestions();
        let mut parts = entry.splitn(3, '\u{1f}');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("bookmark"), Some(query), Some(filter)) => {
                self.set_search_text(query.to_owned());
                if let Some(filter_query) = filter.strip_prefix("q:") {
                    self.active_filter = None;
                    self.active_filter_query = filter_query.to_owned();
                } else {
                    self.active_filter = None;
                    self.active_filter_query.clear();
                }
            }
            _ => {
                self.set_search_text(entry.to_owned());
                self.active_filter = None;
                self.active_filter_query.clear();
            }
        }
        self.open_menu = None;
        self.menu_path.clear();
        self.context_menu = None;
        self.selected_row = None;
        self.selected_rows.clear();
    }

    fn open_add_bookmark_dialog(&mut self) {
        let query = self.search_input().trim().to_owned();
        let name = if query.is_empty() {
            "All files".to_owned()
        } else {
            query.clone()
        };
        self.dialog = Some(OverlayDialog::AddBookmark {
            name: TextEdit::new(name),
            query: TextEdit::new(query),
        });
        self.open_menu = None;
    }

    /// Appends the currently selected result paths to a configured file list.
    pub(crate) fn append_selected_to_file_list(&mut self, index: usize) {
        let Some(list) = self.options.draft.file_lists.get(index).cloned() else {
            return;
        };
        if !list.enabled {
            self.options.error =
                Some("Enable this file list before adding paths to it.".to_owned());
            return;
        }
        let rows = self.selected_rows_clone();
        if rows.is_empty() {
            self.options.error = Some(
                "Select one or more result rows before adding paths to a file list.".to_owned(),
            );
            return;
        }
        let path = PathBuf::from(&list.path);
        let lines: Vec<String> = rows.iter().map(|row| row.path.clone()).collect();
        let count = lines.len();
        self.file_list_append_result
            .request((path.clone(), lines), move |(path, lines)| {
                use std::io::Write as _;
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)
                        .map_err(|err| format!("cannot create file list directory: {err}"))?;
                }
                let needs_newline = match std::fs::read(&path) {
                    Ok(existing) => !existing.is_empty() && !existing.ends_with(b"\n"),
                    Err(_) => false,
                };
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
                if needs_newline {
                    file.write_all(b"\n").map_err(|err| err.to_string())?;
                }
                for line in &lines {
                    file.write_all(line.as_bytes())
                        .map_err(|err| err.to_string())?;
                    file.write_all(b"\n").map_err(|err| err.to_string())?;
                }
                Ok((path, count))
            });
        self.options.error = None;
        self.options.message = Some(format!("Adding {count} selected path(s) to {}…", list.path));
    }

    pub(crate) fn open_file_list_index(&mut self, index: usize) {
        let Some(list) = self.options.draft.file_lists.get(index).cloned() else {
            return;
        };
        if !list.enabled {
            self.options.error = Some("Enable this file list before opening it.".to_owned());
            return;
        }
        self.request_virtual_list(PathBuf::from(list.path));
    }

    /// Opens a path list file as the active virtual file list.
    pub fn request_virtual_list(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "File list".to_owned());
        if path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("efu"))
        {
            let error = "Unsupported file format: .efu lists are not implemented in this build. Use a plain newline-delimited .txt or .list path list.".to_owned();
            self.error = Some(error.clone());
            self.status = "File list not opened".to_owned();
            if let Some(dialog) = &mut self.dialog
                && let OverlayDialog::OpenFileList { error: slot, .. } = dialog
            {
                *slot = Some(error);
            }
            return;
        }
        self.virtual_list_request = Some(path.clone());
        self.active_file_list = Some(VirtualFileList {
            name,
            path,
            entries: Vec::new(),
            error: None,
        });
        self.status = "Loading file list…".to_owned();
        self.open_menu = None;
        self.dialog = None;
    }

    /// Opens the editor dialog for the active virtual file list (raw content loaded off-thread).
    pub fn open_file_list_editor(&mut self) {
        let Some(list) = &self.active_file_list else {
            self.status = "No file list is open".to_owned();
            return;
        };
        self.dialog = Some(OverlayDialog::FileListEditor {
            path: TextEdit::new(list.path.to_string_lossy().into_owned()),
            content: TextEdit::new(""),
            error: None,
        });
        self.virtual_list_request = Some(list.path.clone());
    }

    fn close_file_list(&mut self) {
        if self.active_file_list.take().is_some() {
            self.status = "Closed file list; showing indexed roots".to_owned();
            self.selected_row = None;
            self.selected_rows.clear();
            self.last_request_key = "\u{0}force-refresh".to_owned();
        } else {
            self.status = "No file list is open".to_owned();
        }
    }

    /// Populates the first page for headless scene snapshots.
    fn load_first_page(&mut self) {
        self.set_search_text("report".to_owned());
        self.generation += 1;
        let key = self.request_key();
        let query = self.effective_query();
        let options = self.options();
        let page = self.backend.search_page(&query, &options);
        self.last_request_key = key;
        self.last_requested_version = self.backend.snapshot_version();
        self.last_request_instant = Instant::now();
        self.apply_page(page);
        self.refresh_engine_summary();
    }
}

/// Composes the executed query text from UI toggles.
#[must_use]
pub fn compose_query(
    input: &str,
    _case_sensitive: bool,
    regex_mode: bool,
    fuzzy_mode: bool,
    path_scope: bool,
) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if regex_mode {
        return format!("{}{}", if path_scope { "path:re:" } else { "re:" }, trimmed);
    }
    if fuzzy_mode {
        return format!(
            "{}{}",
            if path_scope { "path:fuzzy:" } else { "fuzzy:" },
            trimmed
        );
    }
    if !path_scope {
        return trimmed.to_owned();
    }
    let tokens = split_terms(trimmed);
    let mut out = String::new();
    for token in tokens {
        if !out.is_empty() {
            out.push(' ');
        }
        let is_operator = matches!(token.as_str(), "AND" | "OR" | "NOT");
        let has_scope = token.contains(':');
        let starts_group = token.starts_with('(') || token.starts_with('-');
        if is_operator || has_scope || starts_group {
            out.push_str(&token);
        } else {
            out.push_str("path:");
            out.push_str(&token);
        }
    }
    out
}

fn split_terms(input: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                current.push(ch);
                escaped = true;
            }
            '"' => {
                current.push(ch);
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    terms
}

fn poll(s: &mut SearchState, _now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if s.settings_open && s.options.scroll_top_pending {
        s.options.scroll_top_pending = false;
        tx.scroll_to_y("body", 0.0);
        tx.instant();
        changed = true;
    }
    refresh_engine_summary_maybe(s, &mut changed);

    if s.pending_quit {
        s.pending_quit = false;
        tx.quit();
    }
    if s.pending_window_close {
        s.pending_window_close = false;
        tx.close_window();
    }
    if let Some(content) = s.pending_copy.take() {
        tx.copy_rich(content);
    }

    // GitHub release checks and automatic updates (network and filesystem work stay
    // in Rune background tasks).
    if s.update_startup_armed {
        s.update_startup_armed = false;
        if !s.update_checked_this_session
            && (s.config.updates.check_on_startup || s.config.updates.auto_update)
        {
            s.request_update_check();
        }
    }
    if s.update_check_requested {
        s.update_check_requested = false;
        let tools = s.update_tools.clone();
        let channel_override = s.update_channel_override.clone();
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        s.update_check_result.request("update-check", move |_| {
            updates::check_for_update_with(&current_version, &tools, channel_override.as_ref())
        });
        changed = true;
        tx.instant();
    }
    if let Some(result) = s.update_check_result.take() {
        s.update_checking = false;
        s.update_checked_this_session = true;
        match result {
            Ok(check) => s.apply_update_check(check),
            Err(err) => {
                s.update_status = UpdateStatus::Failed {
                    reason: err.clone(),
                };
                s.update_detail = Some(format!("Update check failed · {err}"));
                s.status = "Update check failed".to_owned();
            }
        }
        changed = true;
        tx.instant();
    }
    if let Some(result) = s.update_apply_result.take() {
        s.update_installing = false;
        match result {
            Ok(message) => {
                s.update_status = UpdateStatus::UpToDate;
                s.update_detail = Some(message.clone());
                s.status = "Update installed — relaunching…".to_owned();
                s.dialog = None;
                s.pending_relaunch = true;
            }
            Err(err) => {
                s.status = "Update failed".to_owned();
                s.update_detail = Some(format!("Update failed · {err}"));
                if let Some(check) = &s.update_info
                    && check.available
                {
                    s.update_status = UpdateStatus::Available {
                        version: check.latest_version().to_owned(),
                    };
                } else {
                    s.update_status = UpdateStatus::Failed {
                        reason: err.clone(),
                    };
                }
                if let Some(OverlayDialog::UpdateAvailable {
                    installing, error, ..
                }) = &mut s.dialog
                {
                    *installing = false;
                    *error = Some(err.clone());
                } else if let Some(check) = s.update_info.clone()
                    && check.available
                {
                    s.dialog = Some(OverlayDialog::UpdateAvailable {
                        version: check.latest_version().to_owned(),
                        can_install: check.can_install,
                        installing: false,
                        error: Some(err),
                    });
                }
            }
        }
        changed = true;
        tx.instant();
    }
    if s.pending_relaunch {
        s.pending_relaunch = false;
        tx.relaunch();
    }

    if s.settings_save_requested {
        s.settings_save_requested = false;
        match s.build_config_from_settings() {
            Ok(config) => {
                s.settings.error = None;
                s.options.error = None;
                s.settings_saving = true;
                s.pending_config = Some(config.clone());
                let backend = s.backend.clone();
                let path = s.config_path.clone();
                s.settings_result.request("save-settings", move |_| {
                    backend.apply_config(path.as_deref(), &config)?;
                    apply_desktop_integration(&config, path.as_deref());
                    Ok(())
                });
                s.status = "Applying settings…".to_owned();
                changed = true;
            }
            Err(err) => {
                s.settings.error = Some(err.clone());
                s.options.error = Some(err);
                changed = true;
            }
        }
    }
    if let Some(result) = s.settings_result.take() {
        s.settings_saving = false;
        match result {
            Ok(()) => {
                let saved = s.pending_config.take().unwrap_or_else(|| s.config.clone());
                let database_location_changed = saved.indexes.database_location.trim()
                    != s.config.indexes.database_location.trim();
                s.config = saved.clone();
                s.committed_input = s.input.text.clone();
                s.last_single_open = None;
                s.rebuild_run_meta();
                s.show_preview = s.config.view.show_preview;
                s.view_mode = s.config.home.default_view;
                s.settings = SettingsState::from_config(&s.config);
                let page = s.options.page;
                s.options = OptionsState::new(&s.config);
                s.options.page = page;
                if s.settings_close_after_save {
                    s.settings_open = false;
                    s.onboarding = false;
                    s.status = "Settings saved".to_owned();
                } else {
                    s.options.message = Some(if database_location_changed {
                        "Changes applied; database location takes effect after restart.".to_owned()
                    } else {
                        "Changes applied".to_owned()
                    });
                    s.options.error = None;
                    if matches!(page, OptionsPage::Mounts | OptionsPage::Filesystems) {
                        s.request_mounts();
                    }
                    s.status = if database_location_changed {
                        "Settings applied (restart required for database location)".to_owned()
                    } else {
                        "Settings applied".to_owned()
                    };
                }
                s.options.dirty = false;
                s.settings.error = None;
                s.error = None;
            }
            Err(err) => {
                s.pending_config = None;
                s.settings.error = Some(err.clone());
                s.options.error = Some(err);
            }
        }
        tx.instant();
        changed = true;
    }

    if s.rebuild_requested {
        s.rebuild_requested = false;
        let backend = s.backend.clone();
        s.rebuild_result
            .request("rebuild", move |_| backend.rebuild_cache());
        changed = true;
    }
    if let Some(result) = s.rebuild_result.take() {
        s.rebuild_pending = false;
        match result {
            Ok(()) => {
                s.status = "Cache rebuilt; rescanning…".to_owned();
                s.error = None;
            }
            Err(err) => {
                s.status = "Rebuild failed".to_owned();
                s.error = Some(format!("rebuild failed: {err}"));
            }
        }
        tx.instant();
        changed = true;
    }

    // Background config-only saves (bookmarks, view options, run counts).
    if s.config_save_requested && !s.settings_saving {
        s.config_save_requested = false;
        if let Some(path) = s.config_path.clone() {
            let config = s.config.clone();
            s.config_save_result.request("save-config", move |_| {
                leapsearch_app::config::save_config_file(&path, &config)
                    .map_err(|err| err.to_string())?;
                apply_desktop_integration(&config, Some(&path));
                Ok(())
            });
        }
    }
    if let Some(result) = s.config_save_result.take() {
        if let Err(err) = result {
            s.error = Some(format!("config save failed: {err}"));
        }
        changed = true;
    }

    // Persistent history sidecar (off the UI thread).
    if s.sidecar_dirty && !s.sidecar_saving {
        if let Some(dir) = s.history_dir.clone() {
            s.sidecar_dirty = false;
            s.sidecar_saving = true;
            let store = s.history_store.clone();
            let path = history_path(&dir);
            s.sidecar_result.request("save-history", move |_| {
                store.save(&path).map_err(|err| err.to_string())
            });
        } else {
            s.sidecar_dirty = false;
        }
    }
    if let Some(result) = s.sidecar_result.take() {
        s.sidecar_saving = false;
        match result {
            Ok(()) => {}
            Err(err) => {
                s.error = Some(format!("history save failed: {err}"));
            }
        }
        changed = true;
    }

    // Mounts for Options → Mounts/Filesystems.
    if s.mounts_requested {
        s.mounts_requested = false;
        let config = s.config.clone();
        s.mounts_result.request("mounts", move |_| {
            leapsearch_app::system::current_mounts(&config).map_err(|err| err.to_string())
        });
    }
    if let Some(result) = s.mounts_result.take() {
        match result {
            Ok(mounts) => {
                s.mounts = mounts;
                s.options.mounts_error = None;
            }
            Err(err) => {
                s.options.mounts_error = Some(format!("Cannot read mount information: {err}"));
                s.mounts.clear();
            }
        }
        s.options.mounts_loaded = true;
        changed = true;
        tx.instant();
    }

    // Open With application list for the context menu.
    if let Some(apps) = s.open_with_result.take() {
        s.open_with_apps = apps;
        s.open_with_requested = false;
        s.refresh_context_entries();
        changed = true;
    }

    // File operation / properties / export results.
    if let Some(result) = s.file_op_result.take() {
        match result {
            Ok(message) => {
                s.status = message;
                s.error = None;
            }
            Err(err) => {
                s.error = Some(err);
                s.status = "Action failed".to_owned();
            }
        }
        changed = true;
        tx.instant();
    }
    if let Some(result) = s.properties_result.take() {
        if let Some(OverlayDialog::Properties {
            lines,
            loading,
            title,
        }) = &mut s.dialog
        {
            *loading = false;
            match result {
                Ok(details) => *lines = details,
                Err(err) => {
                    *title = "Properties unavailable".to_owned();
                    *lines = vec![err];
                }
            }
        }
        changed = true;
        tx.instant();
    }
    if let Some(result) = s.export_result.take() {
        match result {
            Ok(message) => {
                s.status = message.clone();
                s.error = None;
                if let Some(OverlayDialog::Export { result, error, .. }) = &mut s.dialog {
                    *result = Some(message);
                    *error = None;
                }
            }
            Err(err) => {
                s.status = "Export failed".to_owned();
                s.error = Some(err.clone());
                if let Some(OverlayDialog::Export { error, .. }) = &mut s.dialog {
                    *error = Some(err);
                }
            }
        }
        changed = true;
        tx.instant();
    }

    // Virtual file list loading and filtering.
    if let Some(path) = s.virtual_list_request.take() {
        s.virtual_result.request(path, |path| {
            let bytes = std::fs::read(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            let entries = parse_file_list(&bytes);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "File list".to_owned());
            Ok(VirtualFileList {
                name,
                path,
                entries,
                error: None,
            })
        });
        changed = true;
    }
    if let Some(result) = s.virtual_result.take() {
        match result {
            Ok(list) => {
                let entries = list.entries.clone();
                let count = entries.len();
                if let Some(OverlayDialog::FileListEditor { content, .. }) = &mut s.dialog {
                    let text: Vec<String> = entries.iter().map(|row| row.path.clone()).collect();
                    content.text = text.join("\n");
                }
                s.active_file_list = Some(list);
                s.last_request_key = "\u{0}virtual".to_owned();
                s.rows = entries;
                s.total_matches = s.rows.len();
                s.total_size = None;
                s.error = None;
                s.status = format!("{count} entries in file list");
                s.selected_row = None;
                s.selected_rows.clear();
            }
            Err(err) => {
                s.error = Some(err.clone());
                s.status = "File list not opened".to_owned();
                if let Some(list) = &mut s.active_file_list {
                    list.error = Some(err);
                }
            }
        }
        changed = true;
        tx.instant();
    }

    // Monitor configured file lists with `monitor_changes` enabled: poll file
    // metadata off the UI thread and reload the active virtual list when the
    // file changes.
    let watched_list = s.active_file_list.as_ref().and_then(|list| {
        s.config
            .file_lists
            .iter()
            .find(|cfg| cfg.enabled && cfg.monitor_changes && Path::new(&cfg.path) == list.path)
            .map(|_| list.path.clone())
    });
    if let Some(path) = watched_list {
        if s.file_list_watch_fingerprint
            .as_ref()
            .is_some_and(|(watched, _, _)| watched != &path)
        {
            s.file_list_watch_fingerprint = None;
            s.file_list_watch_due = None;
        }
        let now = Instant::now();
        let due = s.file_list_watch_due.is_none_or(|due| now >= due);
        if due && !s.file_list_watch_inflight {
            s.file_list_watch_inflight = true;
            s.file_list_watch_result.request(path.clone(), |path| {
                let meta = std::fs::metadata(&path).map_err(|err| err.to_string())?;
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_nanos() as u64)
                    .unwrap_or(0);
                Ok((path, meta.len(), modified))
            });
        }
    } else {
        s.file_list_watch_fingerprint = None;
        s.file_list_watch_due = None;
    }
    if let Some(result) = s.file_list_watch_result.take() {
        s.file_list_watch_inflight = false;
        s.file_list_watch_due = Some(Instant::now() + Duration::from_millis(600));
        match result {
            Ok((path, len, modified)) => {
                let changed = s.file_list_watch_fingerprint.as_ref().is_some_and(
                    |(old_path, old_len, old_modified)| {
                        old_path != &path || *old_len != len || *old_modified != modified
                    },
                );
                s.file_list_watch_fingerprint = Some((path.clone(), len, modified));
                if changed
                    && s.active_file_list
                        .as_ref()
                        .is_some_and(|list| list.path == path)
                {
                    s.virtual_list_request = Some(path);
                    s.status = "Reloading file list (file changed)…".to_owned();
                }
            }
            Err(err) => {
                s.file_list_watch_fingerprint = None;
                if let Some(list) = &mut s.active_file_list
                    && list.error.is_none()
                {
                    list.error = Some(format!("File list watch failed: {err}"));
                }
            }
        }
        changed = true;
        tx.instant();
    }

    if s.active_file_list.is_some() {
        let active_input = s.search_input().to_owned();
        let virtual_key = format!("virtual|{}|{}", active_input, s.path_scope);
        if s.last_request_key != virtual_key {
            let entries = s
                .active_file_list
                .as_ref()
                .map(|list| list.entries.clone())
                .unwrap_or_default();
            let query = active_input.trim().to_owned();
            let path_scope = s.path_scope;
            s.generation += 1;
            let generation = s.generation;
            s.last_request_key = virtual_key;
            if query.is_empty() {
                s.rows = entries;
                s.total_matches = s.rows.len();
                s.total_size = None;
                s.selected_row = None;
                s.selected_rows.clear();
                s.status = format!("{} entries in file list", s.rows.len());
            } else {
                s.status = "Searching file list…".to_owned();
                s.virtual_query_result.request(
                    (entries, query, path_scope),
                    move |(entries, query, path_scope)| {
                        let rows = filter_virtual_rows(&entries, &query, path_scope);
                        (generation, rows)
                    },
                );
            }
            changed = true;
        }
        if let Some((generation, rows)) = s.virtual_query_result.take()
            && generation == s.generation
        {
            {
                s.total_matches = rows.len();
                s.total_size = None;
                s.rows = rows;
                if s.selected_row.is_some_and(|index| index >= s.rows.len()) {
                    s.selected_row = None;
                }
                s.selected_rows.retain(|index| *index < s.rows.len());
                s.status = format!("{} matches in file list", s.total_matches);
                changed = true;
                tx.instant();
            }
        }
    } else {
        let base_key = s.request_key();
        let version = s.backend.snapshot_version();
        let base_changed = base_key != s.last_request_key;
        let version_changed = version != s.last_requested_version;
        let refresh_interval = if s.search_input().trim().is_empty() {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(2500)
        };
        let periodic = version_changed
            && s.scan_progress.is_empty()
            && s.last_request_instant.elapsed() >= refresh_interval;
        if base_changed || (version_changed && (s.force_refresh || periodic)) {
            s.last_request_key = base_key.clone();
            s.last_requested_version = version;
            s.last_request_instant = Instant::now();
            s.force_refresh = false;
            s.generation += 1;
            let effective = s.effective_query();
            let request_key = format!("{base_key}|v{version}");
            {
                let generation = s.generation;
                let backend = s.backend.clone();
                let snapshot = backend.pin_snapshot();
                let options = s.options();
                if s.search_input().trim().is_empty() && s.active_filter_query.is_empty() {
                    s.status = "Listing indexed files…".to_owned();
                } else {
                    s.status = format!("Searching… (generation {generation})");
                }
                s.latest.request(request_key, move |_| {
                    let page = backend.search_page_on(snapshot, &effective, &options);
                    SearchPayload { generation, page }
                });
            }
            changed = true;
        }
        if let Some(payload) = s.latest.take()
            && payload.generation == s.generation
        {
            s.apply_page(payload.page);
            tx.instant();
            changed = true;
        }
    }
    // Bookmark organizer import/export worker.
    if let Some(result) = s.bookmark_io_result.take() {
        match result {
            Ok(BookmarkIoResult::Imported(imported)) => {
                let mut added = 0usize;
                for bookmark in imported {
                    if let Some(existing) = s
                        .config
                        .bookmarks
                        .iter_mut()
                        .find(|existing| existing.query == bookmark.query)
                    {
                        existing.name = bookmark.name;
                        existing.filter = bookmark.filter;
                        existing.sort = bookmark.sort;
                        existing.sort_descending = bookmark.sort_descending;
                        existing.view = bookmark.view;
                    } else {
                        s.config.bookmarks.push(bookmark);
                        added += 1;
                    }
                }
                s.bookmarks = s
                    .config
                    .bookmarks
                    .iter()
                    .map(|bookmark| bookmark.query.clone())
                    .collect();
                s.config_save_requested = true;
                let message = format!("Imported bookmarks ({added} new, {} updated/kept)", 0);
                if let Some(OverlayDialog::Bookmarks {
                    message: slot,
                    error,
                    ..
                }) = &mut s.dialog
                {
                    *slot = Some(format!("Imported {added} new bookmark(s)"));
                    *error = None;
                } else {
                    s.status = message;
                }
            }
            Ok(BookmarkIoResult::Exported(count)) => {
                let message = format!("Exported {count} bookmark(s)");
                if let Some(OverlayDialog::Bookmarks {
                    message: slot,
                    error,
                    ..
                }) = &mut s.dialog
                {
                    *slot = Some(message);
                    *error = None;
                } else {
                    s.status = message;
                }
            }
            Err(err) => {
                if let Some(OverlayDialog::Bookmarks { error, .. }) = &mut s.dialog {
                    *error = Some(err);
                } else {
                    s.error = Some(err);
                }
            }
        }
        changed = true;
        tx.instant();
    }
    // File list "Add selected paths" worker.
    if let Some(result) = s.file_list_append_result.take() {
        match result {
            Ok((path, count)) => {
                let message = format!("Added {count} selected path(s) to {}", path.display());
                s.status = message.clone();
                s.options.message = Some(message);
                s.options.error = None;
                if s.active_file_list
                    .as_ref()
                    .is_some_and(|list| list.path == path)
                {
                    s.virtual_list_request = Some(path);
                }
            }
            Err(err) => {
                s.options.error = Some(err.clone());
                s.error = Some(err);
            }
        }
        changed = true;
        tx.instant();
    }

    // Thumbnail worker: read image bytes off the UI thread (cache keyed by
    // path + mtime + size + mode) and hand them to Rune's decoder cache.
    if let Some((key, result)) = s.thumbnail_result.take() {
        s.thumbnail_inflight = None;
        if let Ok(bytes) = result {
            let image = s.image_cache.load_scaled(bytes, 128.0, 1.0);
            if s.thumbnail_images.len() > 512 {
                s.thumbnail_images.clear();
            }
            s.thumbnail_images.insert(key, image);
        }
        changed = true;
        tx.instant();
    }
    let wants_thumbnails = s.view_mode != ViewMode::Details || s.show_preview;
    if wants_thumbnails && s.thumbnail_inflight.is_none() && s.active_file_list.is_none() {
        let prefetch_limit = match s.config.results.load_thumbnail_priority {
            leapsearch_app::config::LoadPriority::High => 120,
            leapsearch_app::config::LoadPriority::Normal => 48,
            leapsearch_app::config::LoadPriority::Low => 16,
        };
        let mut candidate = None;
        for row in s.rows.iter().take(prefetch_limit) {
            if row.kind != FileKind::File || !is_image_name(&row.name) {
                continue;
            }
            let key = thumbnail_key(row);
            if s.thumbnail_images.contains_key(&key) || s.thumbnail_requested.contains(&key) {
                continue;
            }
            candidate = Some((key, row.raw_path.clone()));
            break;
        }
        if candidate.is_none()
            && let Some(index) = s.selected_row
            && let Some(row) = s.rows.get(index)
            && row.kind == FileKind::File
            && is_image_name(&row.name)
        {
            let key = thumbnail_key(row);
            if !s.thumbnail_images.contains_key(&key) && !s.thumbnail_requested.contains(&key) {
                candidate = Some((key, row.raw_path.clone()));
            }
        }
        if let Some((key, raw_path)) = candidate {
            s.thumbnail_requested.insert(key.clone());
            s.thumbnail_inflight = Some(key.clone());
            let cache_file = thumbnail_cache_file(s.cache_dir.as_deref(), &key);
            s.thumbnail_result.request(
                (key, raw_path, cache_file),
                |(key, raw_path, cache_file)| {
                    (key, read_thumbnail_bytes(&raw_path, cache_file.as_deref()))
                },
            );
            changed = true;
        }
    }
    // Preview text worker for the selected text file.
    if let Some((key, result)) = s.preview_text_result.take() {
        s.preview_text_inflight = None;
        if let Ok(text) = result {
            if s.preview_text_cache.len() > 64 {
                s.preview_text_cache.clear();
            }
            s.preview_text_cache.insert(key, text);
        }
        changed = true;
        tx.instant();
    }
    if s.show_preview
        && s.preview_text_inflight.is_none()
        && let Some(index) = s.selected_row
        && let Some(row) = s.rows.get(index)
        && row.kind == FileKind::File
        && is_text_name(&row.name)
    {
        {
            let key = thumbnail_key(row);
            if !s.preview_text_cache.contains_key(&key) && !s.preview_text_requested.contains(&key)
            {
                s.preview_text_requested.insert(key.clone());
                s.preview_text_inflight = Some(key.clone());
                let raw_path = row.raw_path.clone();
                s.preview_text_result
                    .request((key, raw_path), |(key, raw_path)| {
                        (key, read_text_preview(&raw_path))
                    });
            }
        }
    }

    // Reconcile user-configured global shortcut bindings: register new or
    // changed bindings, unregister removed ones, and surface failures without
    // retrying the same failing registration every frame.
    if let Ok(guard) = s.handle_slot.lock()
        && let Some(handle) = guard.clone()
    {
        let mut desired: Vec<(String, String, CommandId)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for binding in s.config.shortcuts.iter().filter(|binding| binding.global) {
            let shortcut = match normalize_shortcut_chord(&binding.shortcut) {
                Ok(shortcut) => shortcut,
                Err(err) => {
                    errors.push(format!("global shortcut {:?}: {err}", binding.shortcut));
                    continue;
                }
            };
            match commands::command_from_id(&binding.command) {
                Some(command) => desired.push((shortcut, binding.command.clone(), command)),
                None => errors.push(format!(
                    "unknown command id {:?} for global shortcut {}",
                    binding.command, binding.shortcut
                )),
            }
        }
        let desired_keys: HashSet<&str> = desired.iter().map(|(key, _, _)| key.as_str()).collect();
        let stale: Vec<String> = s
            .registered_globals
            .keys()
            .filter(|key| !desired_keys.contains(key.as_str()))
            .cloned()
            .collect();
        for key in stale {
            if let Some((_, Some(id))) = s.registered_globals.remove(&key)
                && let Err(err) = handle.unregister_shortcut(id)
            {
                errors.push(format!("global shortcut {key} unregister: {err}"));
            }
        }
        for (shortcut, command_id, command) in desired {
            let needs_update = s
                .registered_globals
                .get(&shortcut)
                .is_some_and(|(old_command, _)| old_command != &command_id);
            if needs_update
                && let Some((_, Some(id))) = s.registered_globals.remove(&shortcut)
                && let Err(err) = handle.unregister_shortcut(id)
            {
                errors.push(format!("global shortcut {shortcut} update: {err}"));
            }
            if s.registered_globals.contains_key(&shortcut) {
                continue;
            }
            match crate::portal::register_global_command(handle.clone(), &shortcut, command) {
                Ok(id) => {
                    s.registered_globals
                        .insert(shortcut, (command_id, Some(id)));
                }
                Err(err) => {
                    errors.push(format!("global shortcut {shortcut}: {err}"));
                    s.registered_globals.insert(shortcut, (command_id, None));
                }
            }
        }
        if !errors.is_empty() {
            let message = errors.join("; ");
            if s.settings_open {
                s.options.error = Some(message.clone());
            }
            s.error = Some(message);
        }
    }

    // Apply window size / always-on-top / font family requests off the render
    // pass via Rune's window and appearance APIs.
    if let Ok(guard) = s.window_slot.lock()
        && let Some(handle) = guard.clone()
    {
        {
            if s.applied_window_size != Some(s.config.view.window_size) {
                let size = match s.config.view.window_size {
                    WindowSizePreset::Small => (760.0, 520.0),
                    WindowSizePreset::Medium => WINDOW_SIZE,
                    WindowSizePreset::Large => (1440.0, 900.0),
                    WindowSizePreset::AutoFit => (1280.0, 800.0),
                };
                handle.resize_instant(size);
                if s.config.view.window_size == WindowSizePreset::AutoFit {
                    handle.center();
                }
                s.applied_window_size = Some(s.config.view.window_size);
            }
            let desired_top = match s.on_top.as_str() {
                "Always" => true,
                "While Searching" => {
                    s.active_filter.is_some() || !s.search_input().trim().is_empty()
                }
                _ => false,
            };
            if s.applied_on_top != Some(desired_top) {
                handle.set_always_on_top(desired_top);
                s.applied_on_top = Some(desired_top);
            }
        }
    }
    if s.applied_font_family != s.config.fonts_colors.font_family {
        let configured = s.config.fonts_colors.font_family.trim();
        let sans = if configured.is_empty() || configured.eq_ignore_ascii_case("system default") {
            "Inter"
        } else {
            configured
        };
        tx.set_font_families(sans, "ui-monospace");
        s.applied_font_family = s.config.fonts_colors.font_family.clone();
        changed = true;
    }
    let tray_policy = s.tray_policy();
    if s.applied_tray_policy != Some(tray_policy) {
        if let Some(handle) = s
            .handle_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            crate::tray::update(handle, tray_policy);
        }
        s.applied_tray_policy = Some(tray_policy);
        changed = true;
    }

    // Wake periodically so background scan progress and monitoring status stay
    // live even when the user is not generating input events.
    let wake_ms = if s.scan_progress.is_empty() { 500 } else { 120 };
    tx.wake_after_key(WakeKey::new(1), Duration::from_millis(wake_ms));
    changed
}

/// Applies optional XDG desktop integration files for the saved config.
fn apply_desktop_integration(config: &AppConfig, config_path: Option<&Path>) {
    let Some(config_path) = config_path else {
        return;
    };
    let Some(config_home) = config_path.parent() else {
        return;
    };
    let exec = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "leapsearch-ui".to_owned());
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| config_home.join("share"));
    let desktop_dir = std::env::var_os("XDG_DESKTOP_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Desktop")));
    apply_desktop_integration_files(
        config,
        config_home,
        &data_home,
        desktop_dir.as_deref(),
        &exec,
    );
}

fn apply_desktop_integration_files(
    config: &AppConfig,
    config_home: &Path,
    data_home: &Path,
    desktop_dir: Option<&Path>,
    exec: &str,
) {
    if let Err(err) = platform::set_autostart(config_home, exec, config.ui.start_on_system_startup)
    {
        eprintln!("leapsearch: autostart integration: {err}");
    }
    install_desktop_icon(data_home);
    if config.ui.start_menu_shortcut || config.ui.desktop_shortcut {
        if let Err(err) = platform::install_launchers(
            data_home,
            desktop_dir,
            exec,
            config.ui.start_menu_shortcut,
            config.ui.desktop_shortcut,
        ) {
            eprintln!("leapsearch: launcher integration: {err}");
        }
    } else {
        let menu = data_home.join("applications/leapsearch.desktop");
        if menu.exists() {
            let _ = std::fs::remove_file(menu);
        }
        if let Some(dir) = desktop_dir {
            let desktop = dir.join("leapsearch.desktop");
            if desktop.exists() {
                let _ = std::fs::remove_file(desktop);
            }
        }
    }
    if config.ui.file_manager_integration {
        if let Err(err) = platform::install_file_manager_integration(data_home, exec) {
            eprintln!("leapsearch: file manager integration: {err}");
        }
    } else {
        let dolphin = data_home.join("kio/servicemenus/leapsearch.desktop");
        if dolphin.exists() {
            let _ = std::fs::remove_file(dolphin);
        }
        let nautilus = data_home.join("nautilus/scripts/Search in LeapSearch");
        if nautilus.exists() {
            let _ = std::fs::remove_file(nautilus);
        }
    }
    if config.ui.show_search_folder_context_menu {
        if let Err(err) = platform::install_search_folder_context_menu(data_home, exec) {
            eprintln!("leapsearch: search folder context menu integration: {err}");
        }
    } else if let Err(err) = platform::uninstall_search_folder_context_menu(data_home) {
        eprintln!("leapsearch: search folder context menu removal: {err}");
    }
}

fn install_desktop_icon(data_home: &Path) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = data_home.join("icons/hicolor/256x256/apps");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("leapsearch: icon directory integration: {err}");
        return;
    }
    let path = dir.join("dev.leapsearch.png");
    match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(err) = file.write_all(crate::branding::LOGO_256_PNG) {
                eprintln!("leapsearch: icon integration: {err}");
            }
        }
        Err(err) => eprintln!("leapsearch: icon integration: {err}"),
    }
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Quotes a query field value when it contains whitespace or syntax chars.
#[must_use]
pub fn quote_query_term(value: &str) -> String {
    let needs_quotes = value
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '(' | ')' | '\\'));
    if needs_quotes {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

/// Builds a query string from Advanced Search form fields.
pub fn build_advanced_query(fields: &AdvancedFields) -> String {
    let mut parts: Vec<String> = Vec::new();
    let text = fields.text.text.trim();
    if !text.is_empty() {
        let term = quote_query_term(text);
        if fields.regex {
            parts.push(format!("re:{term}"));
        } else if fields.match_path {
            parts.push(format!("path:{term}"));
        } else {
            parts.push(term);
        }
    }
    for (prefix, edit) in [
        ("path:", &fields.path),
        ("ext:", &fields.ext),
        ("size:", &fields.size),
        ("mtime:", &fields.mtime),
        ("ctime:", &fields.ctime),
        ("uid:", &fields.uid),
        ("gid:", &fields.gid),
        ("kind:", &fields.kind),
    ] {
        let value = edit.text.trim();
        if !value.is_empty() {
            parts.push(format!("{prefix}{}", quote_query_term(value)));
        }
    }
    parts.join(" ")
}

fn rename_text_edit(name: &str, select_without_extension: bool) -> TextEdit {
    let mut edit = TextEdit::new(name);
    if select_without_extension {
        if let Some(dot) = name.rfind('.')
            && dot > 0
            && dot < name.len() - 1
        {
            edit.set_selection(0, dot);
        } else {
            edit.set_selection(0, name.len());
        }
    }
    edit
}

fn type_label_for_export(kind: FileKind, name: &str) -> String {
    crate::file_icons::type_label(kind, name)
}

/// Serializes result rows for export (Text, CSV, TSV, JSONL).
#[must_use]
pub fn export_rows_to_string(
    rows: &[Row],
    format_index: usize,
    include_header: bool,
    escape_paths: bool,
) -> String {
    let display_path = |row: &Row| -> String {
        if escape_paths {
            row.path.clone()
        } else {
            String::from_utf8_lossy(&row.raw_path).into_owned()
        }
    };
    let mut out = String::new();
    match format_index {
        1 | 2 => {
            let sep = if format_index == 1 { ',' } else { '\t' };
            let quote = |value: &str| -> String {
                if format_index == 1 {
                    if value.contains([',', '"', '\n', '\r']) {
                        format!("\"{}\"", value.replace('"', "\"\""))
                    } else {
                        value.to_owned()
                    }
                } else {
                    value.replace(['\t', '\n', '\r'], " ")
                }
            };
            if include_header {
                let headers = [
                    "Name",
                    "Path",
                    "Size",
                    "Date Modified",
                    "Date Created",
                    "Type",
                ];
                out.push_str(&headers.join(&sep.to_string()));
                out.push('\n');
            }
            for row in rows {
                let fields = [
                    row.name.clone(),
                    display_path(row),
                    row.size.to_string(),
                    format_timestamp(row.mtime),
                    format_timestamp(row.btime),
                    type_label_for_export(row.kind, &row.name),
                ];
                let line: Vec<String> = fields.iter().map(|f| quote(f)).collect();
                out.push_str(&line.join(&sep.to_string()));
                out.push('\n');
            }
        }
        3 => {
            for row in rows {
                out.push_str(&format!(
                    "{{\"name\":\"{}\",\"path\":\"{}\",\"size\":{},\"kind\":\"{:?}\",\"modified\":{},\"created\":{},\"type\":\"{}\"}}\n",
                    json_escape(&row.name),
                    json_escape(&display_path(row)),
                    row.size,
                    row.kind,
                    row.mtime.map_or_else(|| "null".to_owned(), |ts| ts.sec.to_string()),
                    row.btime.map_or_else(|| "null".to_owned(), |ts| ts.sec.to_string()),
                    json_escape(&type_label_for_export(row.kind, &row.name))
                ));
            }
        }
        _ => {
            for row in rows {
                out.push_str(&display_path(row));
                out.push('\n');
            }
        }
    }
    out
}

/// Writes an export atomically (temp file + rename) from a worker thread.
pub fn write_export(
    path: &Path,
    rows: &[Row],
    format_index: usize,
    include_header: bool,
    escape_paths: bool,
) -> Result<String, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let meta = std::fs::metadata(parent)
        .map_err(|err| format!("cannot access {}: {err}", parent.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", parent.display()));
    }
    if meta.permissions().readonly() {
        return Err(format!("{} is not writable", parent.display()));
    }
    let text = export_rows_to_string(rows, format_index, include_header, escape_paths);
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|err| format!("cannot create {}: {err}", tmp.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|err| format!("cannot write {}: {err}", tmp.display()))?;
        file.sync_all().ok();
    }
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot rename export to {}: {err}", path.display())
    })?;
    Ok(format!(
        "Exported {} rows to {}",
        rows.len(),
        path.display()
    ))
}

fn refresh_engine_summary_maybe(s: &mut SearchState, changed: &mut bool) {
    let coverage = s.backend.status_text();
    let indexed_text = format!("{} indexed", format_count(s.backend.indexed_count() as u64));
    if coverage != s.coverage || indexed_text != s.indexed_text {
        s.coverage = coverage;
        s.indexed_text = indexed_text;
        *changed = true;
    }
    if s.backend.is_live() {
        let progress = s.backend.progress();
        if progress != s.scan_progress {
            if !progress.is_empty() {
                s.had_active_scan = true;
            } else if s.had_active_scan {
                s.had_active_scan = false;
                s.force_refresh = true;
            }
            s.scan_progress = progress;
            *changed = true;
        }
    }
}

/// Formats live scan progress for the status bar.
#[must_use]
pub fn format_scan_progress(progress: &[RootProgress]) -> String {
    progress
        .iter()
        .map(|entry| {
            let path = String::from_utf8_lossy(&entry.root_path);
            let mut line = format!(
                "{} {}: {} entries, {} dirs",
                entry.stage,
                path,
                format_count(entry.stats.entries_seen),
                format_count(entry.stats.dirs_visited)
            );
            if entry.stats.errors > 0 {
                line.push_str(&format!(", {} errors", format_count(entry.stats.errors)));
            }
            if entry.stats.skipped_mounts > 0 {
                line.push_str(&format!(
                    ", {} mount(s) skipped",
                    format_count(entry.stats.skipped_mounts)
                ));
            }
            if entry.stage == ScanStage::Scanning && entry.stats.entries_seen == 0 {
                line.push_str(" (starting…)");
            }
            line
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn activate_selected(s: &mut SearchState) {
    if s.selected_row.is_some() {
        s.open_selected_items();
    }
}

/// Formats a key event as a Rune shortcut chord (ctrl+shift+k).
fn format_key_chord(ev: &KeyEvent) -> Option<String> {
    let mut parts = Vec::new();
    if ev.mods.cmd || ev.mods.ctrl {
        parts.push("ctrl".to_owned());
    }
    if ev.mods.alt {
        parts.push("alt".to_owned());
    }
    if ev.mods.shift {
        parts.push("shift".to_owned());
    }
    if ev.mods.logo && !ev.mods.cmd {
        parts.push("super".to_owned());
    }
    let key = match &ev.key {
        Key::Command(ch) => ch.to_ascii_lowercase().to_string(),
        Key::Text(text)
            if text.chars().count() == 1
                && !text.chars().next().is_some_and(char::is_whitespace) =>
        {
            text.to_ascii_lowercase()
        }
        Key::Function(n) => format!("f{n}"),
        Key::Escape
        | Key::Enter
        | Key::Tab
        | Key::Backspace
        | Key::Delete
        | Key::Left
        | Key::Right
        | Key::Up
        | Key::Down
        | Key::Home
        | Key::End => {
            return None;
        }
        _ => return None,
    };
    parts.push(key);
    Some(parts.join("+"))
}

/// Parses and canonicalises a shortcut chord for config/display, requiring a
/// modifier or function key so custom in-app bindings never hijack plain text.
pub(crate) fn normalize_shortcut_chord(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Shortcut chord must not be empty.".to_owned());
    }
    let shortcut: rune::Shortcut = trimmed
        .parse()
        .map_err(|err| format!("Invalid shortcut chord {trimmed:?}: {err}"))?;
    let canonical = shortcut.to_string();
    let mut parts = canonical.split('+');
    let key = parts.next_back().unwrap_or_default();
    let has_modifier = parts.clone().next().is_some();
    let function_key = key
        .strip_prefix('f')
        .and_then(|digits| digits.parse::<u8>().ok())
        .is_some_and(|n| (1..=24).contains(&n));
    if !has_modifier && !function_key {
        return Err(
            "Shortcut must include Ctrl, Alt, Shift or Super, or use a function key.".to_owned(),
        );
    }
    Ok(canonical)
}

fn on_key(s: &mut SearchState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    s.shift_held = ev.mods.shift;
    if s.settings_open && s.options.recording_shortcut {
        if matches!(ev.key, Key::Escape) {
            s.options.recording_shortcut = false;
            s.options.message = Some("Shortcut capture cancelled".to_owned());
            return true;
        }
        if let Some(chord) = format_key_chord(ev) {
            s.options.shortcut_keys.text = chord;
            s.options.recording_shortcut = false;
            s.options.message = Some("Shortcut captured; press Add binding to save.".to_owned());
            return true;
        }
        return true;
    }
    if s.open_menu.is_some() || s.context_menu.is_some() {
        match ev.key {
            Key::Up | Key::Down | Key::Left | Key::Right | Key::Enter | Key::Escape => {
                return s.keyboard_menu_navigate(&ev.key, tx);
            }
            _ => {}
        }
    }
    if s.dialog.is_some() {
        if matches!(ev.key, Key::Escape) {
            s.dialog = None;
            return true;
        }
        return false;
    }
    if s.settings_open {
        if matches!(ev.key, Key::Escape) {
            if s.options.open_select.is_some() {
                s.options.open_select = None;
            } else {
                s.cancel_options();
            }
            return true;
        }
        return false;
    }
    if matches!(ev.key, Key::Escape) {
        if s.open_menu.is_some() {
            s.open_menu = None;
            s.menu_path.clear();
        } else if s.info.is_some() {
            s.info = None;
        } else if s.onboarding {
            s.onboarding = false;
        } else if s.input.text.is_empty() {
            tx.close_window();
        } else {
            s.clear_search_text();
            s.selected_row = None;
            s.selected_rows.clear();
        }
        return true;
    }
    if matches!(ev.key, Key::Function(10)) {
        if s.open_menu.is_some() {
            s.open_menu = None;
            s.menu_path.clear();
        } else {
            s.open_menu = Some(MenuKind::File);
            s.menu_path.clear();
            s.menu_help = menu_description(MenuKind::File).to_owned();
            s.context_menu = None;
        }
        return true;
    }
    if matches!(ev.key, Key::Function(5)) {
        s.invoke_command(CommandId::Refresh);
        return true;
    }
    if matches!(ev.key, Key::ContextMenu) {
        if let Some(index) = s.selected_row {
            s.open_context_menu(Some(index), 320.0, 180.0);
        }
        return true;
    }
    if ev.key == Key::Enter && s.selected_row.is_some() {
        activate_selected(s);
        return true;
    }
    if matches!(ev.key, Key::Delete) && s.selected_rows_clone_len() > 0 {
        s.invoke_command(CommandId::TrashSelected);
        return true;
    }
    if matches!(ev.key, Key::Function(2)) && s.selected_rows_clone_len() == 1 {
        let Some(index) = s.selected_row else {
            return false;
        };
        let name = s
            .rows
            .get(index)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        let edit = rename_text_edit(&name, s.config.results.do_not_select_extension_rename);
        s.dialog = Some(OverlayDialog::Rename {
            index,
            edit,
            error: None,
        });
        return true;
    }
    if let Some(chord) = format_key_chord(ev)
        && let Some(binding) = s
            .config
            .shortcuts
            .iter()
            .find(|binding| !binding.global && binding.shortcut.eq_ignore_ascii_case(&chord))
    {
        match commands::command_from_id(&binding.command) {
            Some(command) => s.invoke_command(command),
            None => {
                s.error = Some(format!(
                    "unknown command id {:?} for shortcut {}",
                    binding.command, binding.shortcut
                ));
            }
        }
        return true;
    }
    let command = match (&ev.key, ev.mods) {
        (Key::Command(ch), mods) => {
            let c = ch.to_ascii_lowercase();
            let shift = mods.shift || ch.is_ascii_uppercase();
            match (c, shift, mods.alt) {
                (',', _, _) => Some(CommandId::OpenOptions),
                ('q', _, _) => Some(CommandId::Quit),
                ('n', _, _) => Some(CommandId::NewWindow),
                ('o', _, _) => Some(CommandId::OpenFileList),
                ('w', _, _) => Some(CommandId::CloseFileList),
                ('s', _, _) => Some(CommandId::Export),
                ('a', _, _) => Some(CommandId::SelectAll),
                ('p', _, true) => Some(CommandId::TogglePreview),
                ('1', _, true) => Some(CommandId::WindowSmall),
                ('2', _, true) => Some(CommandId::WindowMedium),
                ('3', _, true) => Some(CommandId::WindowLarge),
                ('4', _, true) => Some(CommandId::WindowAutoFit),
                ('f', true, _) => Some(CommandId::OrganizeFilters),
                ('b', true, _) => Some(CommandId::OrganizeBookmarks),
                ('f', false, _) => None,
                ('i', _, _) => Some(CommandId::ToggleCase),
                ('b', false, _) => Some(CommandId::ToggleWholeWord),
                ('u', _, _) => Some(CommandId::TogglePath),
                ('m', _, _) => Some(CommandId::ToggleDiacritics),
                ('r', true, _) => Some(CommandId::ToggleRegex),
                ('r', false, _) => Some(CommandId::ToggleRegex),
                ('d', _, _) => Some(CommandId::BookmarkCurrent),
                ('c', false, _) => Some(CommandId::Copy),
                ('x', false, _) => Some(CommandId::Cut),
                ('v', false, _) => Some(CommandId::Paste),
                ('1', true, _) | ('!', _, _) => Some(CommandId::ViewExtraLargeThumbnails),
                ('2', true, _) | ('@', _, _) => Some(CommandId::ViewLargeThumbnails),
                ('3', true, _) | ('#', _, _) => Some(CommandId::ViewMediumThumbnails),
                ('6', true, _) | ('^', _, _) => Some(CommandId::ViewDetails),
                ('1', false, _) => Some(CommandId::SortName),
                ('2', false, _) => Some(CommandId::SortPath),
                ('3', false, _) => Some(CommandId::SortSize),
                ('4', false, _) => Some(CommandId::SortExtension),
                ('5', false, _) => Some(CommandId::SortType),
                ('6', false, _) => Some(CommandId::SortModified),
                ('7', false, _) => Some(CommandId::SortCreated),
                ('8', false, _) => Some(CommandId::SortAccessed),
                ('9', false, _) => Some(CommandId::SortAttributes),
                _ => None,
            }
        }
        (Key::Text(text), mods) if mods.alt => match text.as_str() {
            "p" | "P" => Some(CommandId::TogglePreview),
            "1" => Some(CommandId::WindowSmall),
            "2" => Some(CommandId::WindowMedium),
            "3" => Some(CommandId::WindowLarge),
            "4" => Some(CommandId::WindowAutoFit),
            _ => None,
        },
        _ => None,
    };
    if let Some(command) = command {
        s.invoke_command(command);
        return true;
    }
    false
}

const MENU_ITEM_HEIGHT: f32 = 24.0;
const MENU_WIDTH: f32 = 250.0;
const MENU_PADDING: f32 = 4.0;
const MENU_GAP: f32 = 1.0;

fn menu_description(kind: MenuKind) -> &'static str {
    match kind {
        MenuKind::File => {
            "Contains commands for working with search windows, file lists and export."
        }
        MenuKind::Edit => "Contains commands for copying, selecting and moving result items.",
        MenuKind::View => "Contains commands for changing the result view, sorting and navigation.",
        MenuKind::Search => "Contains search toggles, filters and advanced search.",
        MenuKind::Index => "Contains commands for roots, cache rebuilds and filesystem coverage.",
        MenuKind::History => "Contains recent searches and run history commands.",
        MenuKind::Bookmarks => "Contains saved searches and bookmark management.",
        MenuKind::Tools => "Contains Options, config/cache folders and integration checks.",
        MenuKind::Help => "Contains documentation, shortcut reference and About information.",
    }
}

fn menu_row(
    item: &commands::MenuItem,
    depth: usize,
    prefix: &[usize],
    index: usize,
    focused: bool,
    context: bool,
    t: tok::Theme,
) -> El {
    let mut path = prefix.to_vec();
    path.push(index);
    let marker = if item.radio {
        if item.checked { "●" } else { "○" }
    } else if item.checked {
        "✓"
    } else {
        " "
    };
    let label_color = if item.enabled {
        t.text
    } else {
        t.text_secondary
    };
    let help = item
        .disabled_reason
        .clone()
        .unwrap_or_else(|| item.help.clone());
    let hover_path = path.clone();
    let hover_help = help.clone();
    let press_path = path;
    let press_entry = MenuEntry::Item(item.clone());
    let submenu = !item.submenu.is_empty();
    let mut row_el = row()
        .key(item.key.clone())
        .role("menuitem")
        .label(item.label.clone())
        .w_full()
        .h(MENU_ITEM_HEIGHT)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .fill(if focused { t.press } else { t.card })
        .on_hover_change(move |s: &mut SearchState, hovered, _tx| {
            if hovered {
                if context {
                    s.focus_context_menu_item(hover_path.clone(), hover_help.clone());
                } else {
                    s.focus_main_menu_item(hover_path.clone(), hover_help.clone());
                }
            }
        })
        .on_press(move |s: &mut SearchState| {
            if context {
                s.activate_context_menu_item(press_path.clone(), &press_entry);
            } else {
                s.activate_main_menu_item(press_path.clone(), &press_entry);
            }
        })
        .child(
            text(marker)
                .font(type_::LABEL)
                .color(if item.enabled {
                    label_color
                } else {
                    t.text_secondary
                })
                .w(14.0),
        )
        .child(
            text(item.label.as_str())
                .font(type_::LABEL)
                .color(label_color)
                .grow(1.0)
                .truncate(),
        );
    if let Some(shortcut) = &item.shortcut {
        row_el = row_el.child(
            text(shortcut.as_str())
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    if submenu {
        row_el = row_el.child(text("▸").font(type_::LABEL).color(t.text_secondary).w(10.0));
    }
    let _ = depth;
    row_el
}

#[derive(Clone, Debug)]
enum MenuPlacement {
    At(f32, f32),
    Anchored {
        key: String,
        side: Side,
        align: Align,
        gap: f32,
    },
}

#[allow(clippy::too_many_arguments)]
fn menu_panel(
    entries: &[MenuEntry],
    focus_path: &[usize],
    depth: usize,
    placement: MenuPlacement,
    key: &str,
    context: bool,
    t: tok::Theme,
    p: Paint,
) -> El {
    let prefix: Vec<usize> = focus_path.iter().take(depth).copied().collect();
    let mut list = col()
        .key(format!("{key}-list"))
        .w_full()
        .shrink()
        .min_h(0.0)
        .gap(MENU_GAP)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(14.0);
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            MenuEntry::Separator => {
                list = list.child(
                    row()
                        .key(format!("{key}-sep-{index}"))
                        .w_full()
                        .h(1.0)
                        .fill(t.separator),
                );
            }
            MenuEntry::Item(item) => {
                let focused = focus_path.len() > depth && focus_path[depth] == index;
                list = list.child(menu_row(item, depth, &prefix, index, focused, context, t));
            }
        }
    }
    let panel = col()
        .key(key)
        .w(MENU_WIDTH)
        .padding(MENU_PADDING)
        // Make the whole menu surface a hit target so pointer moves across
        // padding/separators never fall through to the outside-close backdrop.
        .hit()
        .child(list);
    let panel = surface::apply_fill(panel, p, SurfaceLevel::Floating, p.m.radii.md, t.card);
    match placement {
        MenuPlacement::At(x, y) => panel
            .anchored_rect_fit([x, y, 0.0, 0.0], Side::Bottom, Align::Start, 0.0)
            .anchored_margin(8.0),
        MenuPlacement::Anchored {
            key,
            side,
            align,
            gap,
        } => panel
            .anchored_fit(key, side, align, gap)
            // Menus hug their menu-bar trigger instead of inheriting the
            // default 8pt window-clamp margin (which offset the first item).
            .anchored_margin(0.0),
    }
}

fn menu_overlays(s: &SearchState, t: tok::Theme, p: Paint) -> Vec<El> {
    let mut overlays = Vec::new();
    if let Some(kind) = s.open_menu {
        let mut entries = commands::build_menu(s, kind);
        overlays.push(menu_panel(
            &entries,
            &s.menu_path,
            0,
            MenuPlacement::Anchored {
                key: format!("menu-{}", kind.id()),
                side: Side::Bottom,
                align: Align::Start,
                gap: MENU_DROPDOWN_GAP,
            },
            "menu-dropdown",
            false,
            t,
            p,
        ));
        for depth in 0..s.menu_path.len() {
            let Some(index) = s.menu_path.get(depth).copied() else {
                break;
            };
            let Some(MenuEntry::Item(item)) = entries.get(index) else {
                break;
            };
            if item.submenu.is_empty() {
                break;
            }
            let child_entries = item.submenu.clone();
            let child_key = format!("menu-submenu-{depth}");
            overlays.push(menu_panel(
                &child_entries,
                &s.menu_path,
                depth + 1,
                MenuPlacement::Anchored {
                    key: item.key.clone(),
                    side: Side::Right,
                    align: Align::Start,
                    gap: MENU_PADDING,
                },
                &child_key,
                false,
                t,
                p,
            ));
            entries = child_entries;
        }
    }
    if let Some(context) = &s.context_menu {
        let entries = context.entries.clone();
        overlays.push(menu_panel(
            &entries,
            &context.focus,
            0,
            MenuPlacement::At(context.x, context.y),
            "context-menu-panel",
            true,
            t,
            p,
        ));
        let mut entries = context.entries.clone();
        for depth in 0..context.focus.len() {
            let Some(index) = context.focus.get(depth).copied() else {
                break;
            };
            let Some(MenuEntry::Item(item)) = entries.get(index) else {
                break;
            };
            if item.submenu.is_empty() {
                break;
            }
            let child_entries = item.submenu.clone();
            let child_key = format!("context-submenu-{depth}");
            overlays.push(menu_panel(
                &child_entries,
                &context.focus,
                depth + 1,
                MenuPlacement::Anchored {
                    key: item.key.clone(),
                    side: Side::Right,
                    align: Align::Start,
                    gap: MENU_PADDING,
                },
                &child_key,
                true,
                t,
                p,
            ));
            entries = child_entries;
        }
    }
    overlays
}
fn menu_help_text(s: &SearchState) -> Option<String> {
    if let Some(context) = &s.context_menu {
        return Some(if context.help.is_empty() {
            "Context commands for the selected items.".to_owned()
        } else {
            context.help.clone()
        });
    }
    let kind = s.open_menu?;
    if s.menu_path.is_empty() {
        return Some(menu_description(kind).to_owned());
    }
    let mut entries = commands::build_menu(s, kind);
    let mut item: Option<commands::MenuItem> = None;
    for index in &s.menu_path {
        let Some(MenuEntry::Item(found)) = entries.get(*index).cloned() else {
            break;
        };
        entries = found.submenu.clone();
        item = Some(found);
    }
    item.map(|item| item.disabled_reason.unwrap_or(item.help))
        .or_else(|| Some(menu_description(kind).to_owned()))
}

fn menu_bar(s: &SearchState, t: tok::Theme) -> El {
    let mut bar = row()
        .key("menu-bar")
        .w_full()
        .h(MENU_BAR_TOTAL_HEIGHT)
        .px(MENU_BAR_PAD_X)
        .pt(MENU_BAR_PAD_TOP)
        .pb(MENU_BAR_PAD_BOTTOM)
        .gap(2.0)
        .items_center()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
        .role("menubar")
        .label("Menu bar");
    for (label, kind) in MENUS {
        let active = s.open_menu == Some(kind);
        let help = menu_description(kind).to_owned();
        bar = bar.child(
            row()
                .key(format!("menu-{}", kind.id()))
                .role("menuitem")
                .label(label)
                .h(MENU_BAR_HEIGHT)
                .px(10.0)
                .center_y()
                .radius(6.0)
                .fill(if active { t.press } else { t.bg })
                .hover(t.hover)
                .on_hover_change(move |s: &mut SearchState, hovered, _tx| {
                    if hovered && s.open_menu.is_some() && s.open_menu != Some(kind) {
                        s.open_menu = Some(kind);
                        s.menu_path.clear();
                        s.menu_help = help.clone();
                        s.menu_hover_switch = true;
                    }
                })
                .on_press(move |s: &mut SearchState| {
                    let switched = s.menu_hover_switch;
                    s.menu_hover_switch = false;
                    if s.open_menu == Some(kind) && !switched {
                        s.open_menu = None;
                        s.menu_path.clear();
                    } else {
                        s.open_menu = Some(kind);
                        s.menu_path.clear();
                        s.menu_help = menu_description(kind).to_owned();
                        s.context_menu = None;
                    }
                })
                .child(text(label).font(type_::BODY).color(t.text)),
        );
    }
    bar
}

fn suggestions_overlay(s: &SearchState, t: tok::Theme, p: Paint) -> Option<El> {
    let suggestions = s.visible_suggestions();
    if suggestions.is_empty() {
        return None;
    }
    let highlighted = s
        .suggestion_highlighted
        .filter(|index| *index < suggestions.len());
    let mut list = col()
        .key("search-suggestions-list")
        .role("listbox")
        .label("Search history suggestions")
        .w_full()
        .shrink()
        .min_h(0.0)
        .gap(2.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(12.0);
    for (index, suggestion) in suggestions.into_iter().enumerate() {
        let value = suggestion.clone();
        let is_highlighted = highlighted == Some(index);
        list = list.child(
            row()
                .key(format!("suggestion-{index}"))
                .role("option")
                .label(suggestion.as_str())
                .a11y_selected(is_highlighted)
                .w_full()
                .h(28.0)
                .px(10.0)
                .gap(8.0)
                .center_y()
                .radius(p.m.radii.sm)
                .fill(if is_highlighted { t.hover } else { t.bg })
                .hover(t.hover)
                .on_press(move |s: &mut SearchState| s.apply_suggestion(&value))
                .child(
                    icon(&icons::OUTLINE_ROTATE_CLOCKWISE, 12.0)
                        .color(t.text_secondary)
                        .a11y_hidden(),
                )
                .child(
                    text(suggestion.as_str())
                        .font(type_::LABEL)
                        .color(t.text)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    let panel = col()
        .key("search-suggestions")
        .w(SUGGESTIONS_WIDTH)
        .padding(4.0)
        .child(list);
    let panel = surface::apply_fill(panel, p, SurfaceLevel::Floating, p.m.radii.md, t.card);
    Some(
        panel
            .anchored_fit("search-field", Side::Bottom, Align::Start, 6.0)
            .anchored_margin(8.0),
    )
}

fn search_bar(s: &SearchState, t: tok::Theme, p: Paint) -> El {
    row()
        .key("search-bar-column")
        .w_full()
        .child(search_bar_row(s, t, p))
}

fn search_bar_row(s: &SearchState, t: tok::Theme, p: Paint) -> El {
    let clear = (!s.input.text.is_empty()).then(|| {
        el().key("search-clear")
            .role("button")
            .label("Clear search")
            .size(24.0, 24.0)
            .center()
            .radius(p.m.radii.sm)
            .fill(Color::TRANSPARENT)
            .hover(t.hover)
            .on_press(|s: &mut SearchState| {
                s.clear_search_text();
                s.selected_row = None;
            })
            .child(
                icon(&icons::CLOSE, 12.0)
                    .color(t.text_secondary)
                    .a11y_hidden(),
            )
    });
    let suggestions_open =
        !s.visible_suggestions().is_empty() && s.open_menu.is_none() && s.context_menu.is_none();
    let mut field = row()
        .key("search-field")
        .role("combobox")
        .label("Search and history suggestions")
        .expanded(suggestions_open)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(32.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .child(
            icon(&icons::MAGNIFYING_GLASS, 14.0)
                .color(t.text_secondary)
                .a11y_hidden(),
        )
        .child(
            text_input(&s.input, type_::BODY)
                .key("search-input")
                .label("Search")
                .on_input_press(|s: &mut SearchState, press, tx| {
                    if s.config.ui.select_search_on_click
                        && press.clicks() == 1
                        && !press.mods().cmd
                        && !press.mods().alt
                        && !press.mods().shift
                    {
                        let len = s.input.text.len();
                        s.input.set_selection(0, len);
                        tx.focus("search-input", false);
                        return true;
                    }
                    false
                })
                .placeholder("Search everything…", t.text_secondary)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .h(24.0)
                .padding(2.0)
                .on_edit(|s: &mut SearchState| {
                    if s.input.text != s.suggestion_text {
                        s.reset_suggestions();
                    }
                    &mut s.input
                })
                .on_input_key(|s: &mut SearchState, ev: &KeyEvent, tx: &mut Tx| {
                    if s.open_menu.is_some() || s.context_menu.is_some() {
                        if matches!(
                            ev.key,
                            Key::Up | Key::Down | Key::Left | Key::Right | Key::Enter | Key::Escape
                        ) {
                            return s.keyboard_menu_navigate(&ev.key, tx);
                        }
                    } else {
                        let suggestions = s.visible_suggestions();
                        if !suggestions.is_empty() {
                            match ev.key {
                                Key::Down => {
                                    let len = suggestions.len();
                                    let next = s
                                        .suggestion_highlighted
                                        .map_or(0, |i| (i + 1).min(len.saturating_sub(1)));
                                    s.suggestion_highlighted = Some(next);
                                    return true;
                                }
                                Key::Up => {
                                    let len = suggestions.len();
                                    let prev = match s.suggestion_highlighted {
                                        Some(0) | None => len.saturating_sub(1),
                                        Some(i) => i - 1,
                                    };
                                    s.suggestion_highlighted = Some(prev);
                                    return true;
                                }
                                Key::Enter => {
                                    if let Some(index) = s.suggestion_highlighted
                                        && let Some(value) = suggestions.get(index).cloned()
                                    {
                                        s.apply_suggestion(&value);
                                        return true;
                                    }
                                }
                                Key::Escape => {
                                    s.dismiss_suggestions();
                                    return true;
                                }
                                _ => {}
                            }
                        }
                    }
                    match ev.key {
                        Key::Escape => {
                            if s.input.text.is_empty() {
                                tx.close_window();
                            } else {
                                s.clear_search_text();
                                s.selected_row = None;
                            }
                            true
                        }
                        Key::Enter => {
                            let manual = !s.config.ui.search_as_you_type;
                            let submitted = manual && s.committed_input != s.input.text;
                            if manual {
                                s.submit_search_input();
                            }
                            let trimmed = s.input.text.trim();
                            if (!manual || submitted)
                                && s.config.history.enable_search_history
                                && !trimmed.is_empty()
                                && s.history.last().is_none_or(|last| last != trimmed)
                            {
                                s.history.push(trimmed.to_owned());
                                if s.history_store.record_search(
                                    trimmed,
                                    now_unix(),
                                    &s.config.history,
                                ) {
                                    s.sidecar_dirty = true;
                                }
                            }
                            if s.selected_row.is_some() && (!manual || !submitted) {
                                activate_selected(s);
                            }
                            true
                        }
                        Key::Down => {
                            if !s.rows.is_empty() {
                                let next =
                                    s.selected_row.map_or(0, |i| (i + 1).min(s.rows.len() - 1));
                                s.select_row(next, false, false);
                            }
                            true
                        }
                        Key::Up => {
                            if !s.rows.is_empty() {
                                let prev = s
                                    .selected_row
                                    .map_or(s.rows.len() - 1, |i| i.saturating_sub(1));
                                s.select_row(prev, false, false);
                            }
                            true
                        }
                        _ => false,
                    }
                }),
        );
    if let Some(clear) = clear {
        field = field.child(clear);
    }
    field = surface::control_field(field, p, p.m.radii.md, false);
    let chip = if let Some(list) = &s.active_file_list {
        let label = format!("File list: {}", list.name);
        StatusPill::new(label.clone())
            .key("file-list-chip")
            .tone(Tone::Accent)
            .compact(true)
            .build(p)
            .role("status")
            .label(label)
            .shrink()
            .min_w(0.0)
    } else {
        el().key("file-list-chip-empty").w(0.0).h(0.0)
    };
    row()
        .key("search-bar")
        .w_full()
        .h(SEARCH_BAR_HEIGHT)
        .px(8.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .fill(t.bg)
        .child(field)
        .child(chip)
}

fn toggle_sort_header(s: &mut SearchState, sort: SortKey) {
    if !s.sort_available(sort) {
        s.status = s.sort_unavailable_reason(sort).to_owned();
        s.open_menu = None;
        return;
    }
    if s.sort_key == sort {
        s.sort_descending = !s.sort_descending;
    } else {
        s.sort_key = sort;
        s.sort_descending = false;
    }
    s.open_menu = None;
}

fn sort_header(
    column: &str,
    key_name: &str,
    sort: SortKey,
    s: &SearchState,
    t: tok::Theme,
    width: f32,
    column_index: usize,
) -> El {
    let active = s.sort_key == sort;
    let marker = if active {
        if s.sort_descending { " ▾" } else { " ▴" }
    } else {
        ""
    };
    let text_label = format!("{column}{marker}");
    let active_style = active.then_some(&s.config.fonts_colors.current_sort);
    let weight = if active_style.is_some_and(|style| style.bold) {
        700.0
    } else if active {
        600.0
    } else {
        500.0
    };
    let font = tok::TextStyle {
        weight,
        ..type_::LABEL
    };
    let fg = active_style
        .and_then(|style| style.foreground.as_deref())
        .and_then(views::parse_hex_color)
        .unwrap_or(if active { t.text } else { t.text_secondary });
    let fill = active_style
        .and_then(|style| style.background.as_deref())
        .and_then(views::parse_hex_color)
        .unwrap_or(t.card);
    row()
        .key(format!("header-{key_name}"))
        .role("columnheader")
        .label(column)
        .column_index(column_index)
        .focusable(true)
        .focus_ring(2.0, -2.0, t.indicator)
        .w(width)
        .h(HEADER_HEIGHT)
        .px(6.0)
        .center_y()
        .fill(fill)
        .hover(t.hover)
        .on_press(move |s: &mut SearchState| toggle_sort_header(s, sort))
        .on_key(move |s: &mut SearchState, ev: &KeyEvent, _tx: &mut Tx| {
            let activate =
                matches!(ev.key, Key::Enter) || matches!(&ev.key, Key::Text(text) if text == " ");
            if activate {
                toggle_sort_header(s, sort);
                return true;
            }
            false
        })
        .child(
            text(text_label)
                .font(font)
                .color(fg)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}

fn header_key_name(column: &str) -> &'static str {
    match column {
        "Name" => "name",
        "Path" => "path",
        "Size" => "size",
        "Date Modified" => "modified",
        "Date Created" => "created",
        "Date Accessed" => "accessed",
        "Type" => "type",
        _ => "column",
    }
}

fn reset_column_width(s: &mut SearchState, column: &str) {
    s.config.view.column_widths.remove(column);
    s.config_save_requested = true;
    s.status = format!("{column} column reset to default width");
}

fn adjust_column_width(s: &mut SearchState, column: &str, base_width: f32, delta: i32) {
    let min = column_min_width(column) as i32;
    let max = COLUMN_MAX_WIDTH as i32;
    let configured = s
        .config
        .view
        .column_widths
        .get(column)
        .copied()
        .unwrap_or_else(|| {
            if base_width.is_finite() && base_width > 0.0 {
                base_width.round() as u32
            } else {
                min as u32
            }
        });
    let current = if configured == 0 {
        base_width.round() as i32
    } else {
        configured as i32
    };
    let next = (current + delta).clamp(min, max);
    s.config
        .view
        .column_widths
        .insert(column.to_owned(), next as u32);
    s.config_save_requested = true;
    s.status = format!("{column} column width: {next} pt");
}

fn column_resize_handle(
    column: &str,
    next: Option<&str>,
    current_width: f32,
    visible: Rc<Vec<(String, &'static str)>>,
    t: tok::Theme,
) -> El {
    let left = column.to_owned();
    let right = next.unwrap_or("").to_owned();
    let left_key = header_key_name(column);
    let press_key = format!("col-resize-{left_key}");
    let press_column = left.clone();
    let min_width = column_min_width(column);
    let key_column = left.clone();
    let key_width = current_width;
    row()
        .key(press_key.clone())
        .role("separator")
        .label(format!("Resize {column} column"))
        .role_description(
            "Use Left and Right arrows to resize; Shift for larger steps; double-click to reset.",
        )
        .range_value(
            current_width as f64,
            min_width as f64,
            COLUMN_MAX_WIDTH as f64,
        )
        .range_step(8.0)
        .focusable(true)
        .focus_ring(2.0, -2.0, t.indicator)
        .pin(None, Some(0.0), Some(0.0), Some(0.0))
        .w(7.0)
        .justify_end()
        .radius(2.0)
        .hit()
        .cursor(Cursor::ResizeColumn)
        .fill(Color::TRANSPARENT)
        .hover(t.hover)
        .on_press(move |s: &mut SearchState| {
            let now = Instant::now();
            let double = s.last_resize_click.as_ref().is_some_and(|(key, at)| {
                key == &press_key && now.saturating_duration_since(*at) < Duration::from_millis(450)
            });
            if double {
                s.last_resize_click = None;
                reset_column_width(s, &press_column);
            } else {
                s.last_resize_click = Some((press_key.clone(), now));
            }
        })
        .on_key(move |s: &mut SearchState, ev: &KeyEvent, _tx: &mut Tx| {
            let direction = match ev.key {
                Key::Left => -1,
                Key::Right => 1,
                _ => return false,
            };
            let step = if ev.mods.shift { 32 } else { 8 };
            adjust_column_width(s, &key_column, key_width, direction * step);
            true
        })
        .on_drag(move |s: &mut SearchState, d: &mut Drag, tx: &mut Tx| {
            column_resize_drag(s, d, tx, &left, &right, left_key, "", &visible);
        })
        .child(el().key("resize-rule").w(1.0).h_full().fill(t.separator))
}

#[allow(clippy::too_many_arguments)]
fn column_resize_drag(
    s: &mut SearchState,
    d: &mut Drag,
    tx: &mut Tx,
    left: &str,
    right: &str,
    left_key: &str,
    right_key: &str,
    visible: &[(String, &'static str)],
) {
    let _ = (left_key, right_key);
    match d.phase {
        Phase::Down => {
            let orig_widths = s.config.view.column_widths.clone();
            let path_auto = s
                .config
                .view
                .column_widths
                .get("Path")
                .copied()
                .unwrap_or(0)
                == 0;
            s.column_resize = Some(ColumnResizeState {
                left: left.to_owned(),
                right: right.to_owned(),
                actual: visible
                    .iter()
                    .map(|(name, _)| (name.clone(), f32::NAN))
                    .collect(),
                pending: visible.len(),
                normalized: false,
                path_auto,
                start_left: 0.0,
                start_right: 0.0,
                orig_widths,
                changed: false,
            });
            for (name, key) in visible {
                let name = name.clone();
                tx.read_layout(
                    format!("header-{key}"),
                    move |s: &mut SearchState, rect, _tx| {
                        if let Some(rect) = rect
                            && let Some(st) = s.column_resize.as_mut()
                            && let Some((_, width)) =
                                st.actual.iter_mut().find(|(column, _)| *column == name)
                            && width.is_nan()
                        {
                            *width = rect[2];
                            st.pending = st.pending.saturating_sub(1);
                        }
                    },
                );
            }
        }
        Phase::Move => {
            let Some(mut st) = s.column_resize.take() else {
                return;
            };
            if st.left != left || st.right != right {
                s.column_resize = Some(st);
                return;
            }
            if st.pending > 0 || d.dx.abs() < 0.001 {
                s.column_resize = Some(st);
                return;
            }
            if !st.normalized {
                let actual = st.actual.clone();
                for (name, width) in &actual {
                    if !width.is_finite() {
                        continue;
                    }
                    if st.path_auto && name == "Path" {
                        continue;
                    }
                    let min = column_min_width(name) as i32;
                    let width = (width.round() as i32).clamp(min, COLUMN_MAX_WIDTH as i32) as u32;
                    s.config.view.column_widths.insert(name.clone(), width);
                }
                let start_width = |name: &str| -> f32 {
                    let configured = s
                        .config
                        .view
                        .column_widths
                        .get(name)
                        .copied()
                        .unwrap_or_else(|| {
                            if let Some((_, width)) =
                                actual.iter().find(|(column, _)| column == name)
                                && width.is_finite()
                            {
                                width.round() as u32
                            } else {
                                column_min_width(name)
                            }
                        });
                    let width = if configured == 0 {
                        actual
                            .iter()
                            .find(|(column, _)| column == name)
                            .map(|(_, width)| width.round())
                            .unwrap_or(column_min_width(name) as f32)
                    } else {
                        configured as f32
                    };
                    width.clamp(column_min_width(name) as f32, COLUMN_MAX_WIDTH as f32)
                };
                st.start_left = start_width(left);
                st.start_right = start_width(right);
                st.normalized = true;
            }
            let min_left = column_min_width(left) as i64;
            let desired = (st.start_left + d.dx).round() as i64;
            let new_left = desired.clamp(min_left, i64::from(COLUMN_MAX_WIDTH)) as u32;
            s.config
                .view
                .column_widths
                .insert(left.to_owned(), new_left);
            st.changed = (new_left as f32 - st.start_left).abs() > 0.5;
            s.column_resize = Some(st);
        }
        Phase::Up => {
            let Some(st) = s.column_resize.take() else {
                return;
            };
            if d.cancelled() || !st.changed {
                s.config.view.column_widths = st.orig_widths;
            } else {
                s.config_save_requested = true;
            }
        }
    }
}

fn table_header(s: &SearchState, t: tok::Theme, layout: &views::ColumnLayout) -> El {
    let visible: Vec<(String, &'static str)> = s
        .config
        .view
        .columns
        .iter()
        .filter(|column| s.column_available(column))
        .map(|column| (column.clone(), header_key_name(column)))
        .collect();
    let visible_count = visible.len();
    let visible = Rc::new(visible);
    let mut header = row()
        .key("table-header")
        .role("row")
        .row_index(1)
        .label("Column headers")
        .w(layout.total_width())
        .h(HEADER_HEIGHT)
        .px(views::TABLE_PADDING_X)
        .gap(0.0)
        .center_y()
        .fill(t.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
        .child(
            row()
                .key("header-glyph-spacer")
                .w(views::GLYPH_WIDTH)
                .a11y_hidden(),
        );
    let _ = visible_count;
    for (index, (column, key_name)) in visible.iter().enumerate() {
        let Some(sort) = (match column.as_str() {
            "Name" => Some(SortKey::Name),
            "Path" => Some(SortKey::Path),
            "Size" => Some(SortKey::Size),
            "Date Modified" => Some(SortKey::Modified),
            "Date Created" => Some(SortKey::Created),
            "Date Accessed" => Some(SortKey::Accessed),
            "Type" => Some(SortKey::Type),
            _ => None,
        }) else {
            continue;
        };
        let width = layout.width(column);
        let mut cell = sort_header(column, key_name, sort, s, t, width, index + 1);
        let next = visible.get(index + 1).map(|(name, _)| name.as_str());
        cell = cell.child(column_resize_handle(
            column,
            next,
            width,
            Rc::clone(&visible),
            t,
        ));
        header = header.child(cell);
    }
    header
}

/// Combines the configured Rune theme with the shared Anomaly paint context
/// for dialogs and simple action pages.
#[derive(Clone, Copy)]
struct UiPaint {
    theme: tok::Theme,
    paint: Paint,
}

impl Deref for UiPaint {
    type Target = tok::Theme;

    fn deref(&self) -> &tok::Theme {
        &self.theme
    }
}

fn button(label: &str, key: &str, t: UiPaint) -> El {
    Button::new(label)
        .key(key)
        .size(ButtonSize::Small)
        .tone(ButtonTone::Neutral)
        .build(t.paint)
}

fn dialog_button(key: &str, label: &str, t: UiPaint) -> El {
    Button::new(label)
        .key(key)
        .size(ButtonSize::Small)
        .tone(ButtonTone::Neutral)
        .build(t.paint)
}

fn dialog_primary_button(key: &str, label: &str, t: UiPaint) -> El {
    Button::new(label)
        .key(key)
        .size(ButtonSize::Small)
        .tone(ButtonTone::Primary)
        .build(t.paint)
}

fn settings_field(
    key: &str,
    label: &str,
    t: UiPaint,
    width: f32,
    edit: &TextEdit,
    on_edit: fn(&mut SearchState) -> &mut TextEdit,
) -> El {
    let input = text_input(edit, type_::LABEL)
        .key(key)
        .label(label)
        .color(t.text)
        .w(width)
        .h(30.0)
        .px(8.0)
        .on_edit(on_edit);
    surface::control_field(input, t.paint, t.paint.m.radii.md, false)
}

fn dialog_toggle<F>(key: &str, label: &str, checked: bool, t: UiPaint, on_press: F) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    let action: Rc<dyn Fn(&mut SearchState)> = Rc::new(on_press);
    let switch_press = Rc::clone(&action);
    let row_press = action;
    SettingsRow::new(key, label)
        .switch(checked, move |s: &mut SearchState, next| {
            let _ = next;
            switch_press(s);
        })
        .build(t.paint)
        .on_press(move |s: &mut SearchState| row_press(s))
}

fn dialog_panel(title: &str, body: El, footer: El, t: UiPaint) -> El {
    let panel = ModalPanel::new("dialog-panel", title, ModalWidth::Medium)
        .body(body)
        .button(footer)
        .build(t.paint);
    col()
        .key("dialog-overlay")
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(24.0)
        .center()
        .child(panel)
}

fn dialog_error(error: &Option<String>, t: UiPaint) -> El {
    match error.as_deref().filter(|message| !message.is_empty()) {
        Some(message) => Callout::danger("dialog-error", "Please check this")
            .description(message)
            .role("alert")
            .build(t.paint),
        None => el().key("dialog-error"),
    }
}

fn dialog_view(s: &SearchState, t: UiPaint) -> Option<El> {
    let dialog = s.dialog.as_ref()?;
    Some(match dialog {
        OverlayDialog::Confirm {
            title,
            message,
            action,
        } => {
            let action = *action;
            dialog_panel(
                title,
                col()
                    .w_full()
                    .gap(8.0)
                    .child(text(message.as_str()).font(type_::BODY).color(t.text)),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-cancel", "Cancel", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_primary_button("dialog-confirm", "Confirm", t)
                            .on_press(move |s: &mut SearchState| s.submit_confirm(action)),
                    ),
                t,
            )
        }
        OverlayDialog::Properties {
            title,
            lines,
            loading,
        } => {
            let body = if *loading {
                "Reading metadata…".to_owned()
            } else {
                lines.join("\n")
            };
            dialog_panel(
                title,
                col().w_full().gap(6.0).child(
                    text(body.as_str())
                        .key("properties-lines")
                        .font(type_::BODY)
                        .color(t.text),
                ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(dialog_button("dialog-copy", "Copy", t).on_press(
                        |s: &mut SearchState| {
                            if let Some(OverlayDialog::Properties { lines, .. }) = &s.dialog {
                                s.pending_copy = Some(ClipboardContent::new(lines.join("\n")));
                            }
                        },
                    ))
                    .child(
                        dialog_button("dialog-close", "Close", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    ),
                t,
            )
        }
        OverlayDialog::Rename { index, edit, error } => {
            let index = *index;
            dialog_panel(
                "Rename",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(settings_field(
                        "rename-input",
                        "New name",
                        t,
                        420.0,
                        edit,
                        |s: &mut SearchState| match s.dialog.as_mut() {
                            Some(OverlayDialog::Rename { edit, .. }) => edit,
                            _ => panic!("rename dialog"),
                        },
                    ))
                    .child(
                        text("Raw bytes are accepted; empty names, '/', NUL, '.' and '..' are rejected.")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-cancel", "Cancel", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(dialog_primary_button(
                        "rename-submit",
                        if s.active_file_list.is_some() { "Read-only" } else { "Rename" },
                        t,
                    ).on_press(move |s: &mut SearchState| {
                        let text = match s.dialog.as_ref() {
                            Some(OverlayDialog::Rename { edit, .. }) => edit.text.clone(),
                            _ => return,
                        };
                        s.submit_rename(index, text);
                    })),
                t,
            )
        }
        OverlayDialog::GoToPath { edit, error } => dialog_panel(
            "Go To Path",
            col()
                .w_full()
                .gap(8.0)
                .child(dialog_error(error, t))
                .child(settings_field(
                    "goto-input",
                    "Folder or path",
                    t,
                    420.0,
                    edit,
                    |s: &mut SearchState| match s.dialog.as_mut() {
                        Some(OverlayDialog::GoToPath { edit, .. }) => edit,
                        _ => panic!("goto dialog"),
                    },
                )),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(dialog_primary_button("goto-submit", "Go", t).on_press(
                    |s: &mut SearchState| {
                        let text = match s.dialog.as_ref() {
                            Some(OverlayDialog::GoToPath { edit, .. }) => edit.text.clone(),
                            _ => return,
                        };
                        s.submit_goto_path(text);
                    },
                )),
            t,
        ),
        OverlayDialog::Export {
            path,
            selected_only,
            format,
            include_header,
            escape_paths,
            error,
            result,
        } => {
            let format_label = match format {
                1 => "CSV",
                2 => "TSV",
                3 => "JSON Lines",
                _ => "Plain text (paths)",
            };
            dialog_panel(
                "Export Results",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(settings_field(
                        "export-path",
                        "Export file",
                        t,
                        460.0,
                        path,
                        |s: &mut SearchState| match s.dialog.as_mut() {
                            Some(OverlayDialog::Export { path, .. }) => path,
                            _ => panic!("export dialog"),
                        },
                    ))
                    .child(
                        row()
                            .gap(8.0)
                            .child(dialog_toggle(
                                "export-all",
                                "All matched results",
                                !*selected_only,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::Export { selected_only, .. }) = &mut s.dialog {
                                        *selected_only = false;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "export-selected",
                                "Selected results only",
                                *selected_only,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::Export { selected_only, .. }) = &mut s.dialog {
                                        *selected_only = true;
                                    }
                                },
                            )),
                    )
                    .child(
                        row()
                            .gap(8.0)
                            .center_y()
                            .child({
                                let format_button = format!("Format: {format_label}");
                                button(&format_button, "export-format", t).on_press(
                                    |s: &mut SearchState| {
                                        if let Some(OverlayDialog::Export { format, .. }) = &mut s.dialog {
                                            *format = (*format + 1) % 4;
                                        }
                                    },
                                )
                            })
                            .child(dialog_toggle(
                                "export-header",
                                "Include header",
                                *include_header,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::Export { include_header, .. }) = &mut s.dialog {
                                        *include_header = !*include_header;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "export-escape",
                                "Escape non-printable path bytes",
                                *escape_paths,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::Export { escape_paths, .. }) = &mut s.dialog {
                                        *escape_paths = !*escape_paths;
                                    }
                                },
                            )),
                    )
                    .child(
                        text("Exports all matched results (not only the visible page) on a worker thread with atomic temp-file replacement.")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    )
                    .child(
                        text(result.as_deref().unwrap_or(""))
                            .key("export-result")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("export-close", "Close", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_primary_button("export-submit", "Export", t).on_press(|s: &mut SearchState| {
                            let (path, selected_only, format, include_header, escape_paths) =
                                match s.dialog.as_ref() {
                                    Some(OverlayDialog::Export {
                                        path,
                                        selected_only,
                                        format,
                                        include_header,
                                        escape_paths,
                                        ..
                                    }) => (
                                        path.text.clone(),
                                        *selected_only,
                                        *format,
                                        *include_header,
                                        *escape_paths,
                                    ),
                                    _ => return,
                                };
                            s.submit_export(path, selected_only, format, include_header, escape_paths);
                        }),
                    ),
                t,
            )
        }
        OverlayDialog::AdvancedSearch {
            fields,
            preview,
            error,
        } => {
            let computed = build_advanced_query(fields);
            let preview_text = preview
                .clone()
                .unwrap_or_else(|| format!("Query preview: {computed}"));
            dialog_panel(
                "Advanced Search",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(
                        row()
                            .gap(8.0)
                            .child(dialog_toggle(
                                "adv-case",
                                "Match case",
                                fields.match_case,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                                        fields.match_case = !fields.match_case;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "adv-whole",
                                "Match whole word",
                                fields.whole_word,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                                        fields.whole_word = !fields.whole_word;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "adv-match-path",
                                "Match path",
                                fields.match_path,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                                        fields.match_path = !fields.match_path;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "adv-diacritics",
                                "Match diacritics",
                                fields.diacritics,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                                        fields.diacritics = !fields.diacritics;
                                    }
                                },
                            ))
                            .child(dialog_toggle(
                                "adv-regex",
                                "Regex",
                                fields.regex,
                                t,
                                |s| {
                                    if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                                        fields.regex = !fields.regex;
                                    }
                                },
                            )),
                    )
                    .child(settings_field(
                        "adv-text",
                        "Search text",
                        t,
                        440.0,
                        &fields.text,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.text,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(settings_field(
                        "adv-path",
                        "Path contains",
                        t,
                        440.0,
                        &fields.path,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.path,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(settings_field(
                        "adv-ext",
                        "Extensions (comma separated)",
                        t,
                        300.0,
                        &fields.ext,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.ext,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(settings_field(
                        "adv-size",
                        "Size (e.g. >1M, 10K..2M)",
                        t,
                        200.0,
                        &fields.size,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.size,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(settings_field(
                        "adv-mtime",
                        "Modified (e.g. >2024-01-01)",
                        t,
                        220.0,
                        &fields.mtime,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.mtime,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(settings_field(
                        "adv-ctime",
                        "Created/changed (e.g. >2024-01-01)",
                        t,
                        220.0,
                        &fields.ctime,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.ctime,
                            _ => panic!("advanced dialog"),
                        },
                    ))
                    .child(
                        row()
                            .gap(8.0)
                            .child(settings_field(
                                "adv-uid",
                                "UID",
                                t,
                                100.0,
                                &fields.uid,
                                |s| match s.dialog.as_mut() {
                                    Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.uid,
                                    _ => panic!("advanced dialog"),
                                },
                            ))
                            .child(settings_field(
                                "adv-gid",
                                "GID",
                                t,
                                100.0,
                                &fields.gid,
                                |s| match s.dialog.as_mut() {
                                    Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.gid,
                                    _ => panic!("advanced dialog"),
                                },
                            ))
                            .child(settings_field(
                                "adv-kind",
                                "Kind (dir,file,symlink,other)",
                                t,
                                180.0,
                                &fields.kind,
                                |s| match s.dialog.as_mut() {
                                    Some(OverlayDialog::AdvancedSearch { fields, .. }) => &mut fields.kind,
                                    _ => panic!("advanced dialog"),
                                },
                            )),
                    )
                    .child(
                        text(preview_text.as_str())
                            .key("advanced-preview")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    )
                    .child(
                        text("Date accessed is not indexed in this build; structured fields build a standard query shown in the search box.")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-cancel", "Cancel", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_primary_button("advanced-submit", "Search", t).on_press(|s: &mut SearchState| {
                            let (query, mc, ww, mp, dm, rx) = match s.dialog.as_ref() {
                                Some(OverlayDialog::AdvancedSearch { fields, .. }) => (
                                    build_advanced_query(fields),
                                    fields.match_case,
                                    fields.whole_word,
                                    fields.match_path,
                                    fields.diacritics,
                                    fields.regex,
                                ),
                                _ => return,
                            };
                            s.submit_advanced_search(query, mc, ww, mp, dm, rx);
                        }),
                    ),
                t,
            )
        }
        OverlayDialog::Filters {
            name,
            query,
            editing,
            error,
        } => {
            let mut list = col().w_full().gap(4.0);
            for (index, filter) in s.config.filters.iter().enumerate() {
                list = list.child(
                    row()
                        .key(format!("filter-row-{index}"))
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(format!("{}: {}", filter.name, filter.query))
                                .font(type_::LABEL)
                                .color(t.text)
                                .grow(1.0),
                        )
                        .child(button("Edit", &format!("filter-edit-{index}"), t).on_press(
                            move |s: &mut SearchState| {
                                let Some(filter) = s.config.filters.get(index).cloned() else {
                                    return;
                                };
                                if let Some(OverlayDialog::Filters {
                                    name,
                                    query,
                                    editing,
                                    ..
                                }) = &mut s.dialog
                                {
                                    name.text = filter.name;
                                    query.text = filter.query;
                                    *editing = Some(index);
                                }
                            },
                        ))
                        .child(
                            button("Remove", &format!("filter-remove-{index}"), t).on_press(
                                move |s: &mut SearchState| {
                                    if index < s.config.filters.len() {
                                        s.config.filters.remove(index);
                                        s.config_save_requested = true;
                                        if let Some(OverlayDialog::Filters { editing, .. }) =
                                            &mut s.dialog
                                            && *editing == Some(index)
                                        {
                                            *editing = None;
                                        }
                                    }
                                },
                            ),
                        ),
                );
            }
            dialog_panel(
                "Organize Filters",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(text("Built-in filters: Everything, Audio, Compressed, Document, Executable, Folder, Picture, Video").font(type_::LABEL).color(t.text_secondary))
                    .child(list)
                    .child(settings_field(
                        "filter-name",
                        "Filter name",
                        t,
                        260.0,
                        name,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Filters { name, .. }) => name,
                            _ => panic!("filters dialog"),
                        },
                    ))
                    .child(settings_field(
                        "filter-query",
                        "Filter query",
                        t,
                        440.0,
                        query,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Filters { query, .. }) => query,
                            _ => panic!("filters dialog"),
                        },
                    )),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-close", "Close", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_button(
                            "filter-save",
                            if editing.is_some() { "Save Filter" } else { "Add Filter" },
                            t,
                        )
                        .on_press(|s: &mut SearchState| {
                            let (name, query, editing) = match s.dialog.as_ref() {
                                Some(OverlayDialog::Filters { name, query, editing, .. }) => {
                                    (name.text.trim().to_owned(), query.text.trim().to_owned(), *editing)
                                }
                                _ => return,
                            };
                            if name.is_empty() {
                                if let Some(OverlayDialog::Filters { error, .. }) = &mut s.dialog {
                                    *error = Some("Filter name must not be empty.".to_owned());
                                }
                                return;
                            }
                            if let Err(err) = leapsearch_app::workers::validate_query_text(&query) {
                                if let Some(OverlayDialog::Filters { error, .. }) = &mut s.dialog {
                                    *error = Some(format!("Invalid filter query: {}", err.message));
                                }
                                return;
                            }
                            if let Some(index) = editing {
                                if let Some(existing) = s.config.filters.get_mut(index) {
                                    existing.name = name;
                                    existing.query = query;
                                }
                            } else {
                                s.config.filters.push(FilterConfig {
                                    name,
                                    query,
                                    builtin: false,
                                    shortcut: String::new(),
                                });
                            }
                            s.config_save_requested = true;
                            if let Some(OverlayDialog::Filters { name, query, editing, error, .. }) = &mut s.dialog {
                                name.text.clear();
                                query.text.clear();
                                *editing = None;
                                *error = None;
                            }
                        }),
                    ),
                t,
            )
        }
        OverlayDialog::Bookmarks {
            name,
            query,
            editing,
            error,
            io_path,
            message,
        } => {
            let mut list = col().w_full().gap(4.0);
            for (index, bookmark) in s.config.bookmarks.iter().enumerate() {
                list = list.child(
                    row()
                        .key(format!("bookmark-row-{index}"))
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(format!("{}: {}", bookmark.name, bookmark.query))
                                .font(type_::LABEL)
                                .color(t.text)
                                .grow(1.0),
                        )
                        .child(button("Up", &format!("bookmark-up-{index}"), t).on_press(
                            move |s: &mut SearchState| {
                                if index > 0 && index < s.config.bookmarks.len() {
                                    s.config.bookmarks.swap(index, index - 1);
                                    s.bookmarks = s
                                        .config
                                        .bookmarks
                                        .iter()
                                        .map(|b| b.query.clone())
                                        .collect();
                                    s.config_save_requested = true;
                                    if let Some(OverlayDialog::Bookmarks {
                                        editing, message, ..
                                    }) = &mut s.dialog
                                    {
                                        if *editing == Some(index) {
                                            *editing = Some(index - 1);
                                        } else if *editing == Some(index - 1) {
                                            *editing = Some(index);
                                        }
                                        *message = Some("Bookmark reordered".to_owned());
                                    }
                                }
                            },
                        ))
                        .child(
                            button("Down", &format!("bookmark-down-{index}"), t).on_press(
                                move |s: &mut SearchState| {
                                    if index + 1 < s.config.bookmarks.len() {
                                        s.config.bookmarks.swap(index, index + 1);
                                        s.bookmarks = s
                                            .config
                                            .bookmarks
                                            .iter()
                                            .map(|b| b.query.clone())
                                            .collect();
                                        s.config_save_requested = true;
                                        if let Some(OverlayDialog::Bookmarks {
                                            editing,
                                            message,
                                            ..
                                        }) = &mut s.dialog
                                        {
                                            if *editing == Some(index) {
                                                *editing = Some(index + 1);
                                            } else if *editing == Some(index + 1) {
                                                *editing = Some(index);
                                            }
                                            *message = Some("Bookmark reordered".to_owned());
                                        }
                                    }
                                },
                            ),
                        )
                        .child(
                            button("Edit", &format!("bookmark-edit-{index}"), t).on_press(
                                move |s: &mut SearchState| {
                                    let Some(bookmark) = s.config.bookmarks.get(index).cloned()
                                    else {
                                        return;
                                    };
                                    if let Some(OverlayDialog::Bookmarks {
                                        name,
                                        query,
                                        editing,
                                        ..
                                    }) = &mut s.dialog
                                    {
                                        name.text = bookmark.name;
                                        query.text = bookmark.query;
                                        *editing = Some(index);
                                    }
                                },
                            ),
                        )
                        .child(
                            button("Remove", &format!("bookmark-remove-{index}"), t).on_press(
                                move |s: &mut SearchState| {
                                    if index < s.config.bookmarks.len() {
                                        s.config.bookmarks.remove(index);
                                        s.bookmarks.retain(|q| {
                                            s.config.bookmarks.iter().any(|b| &b.query == q)
                                        });
                                        s.config_save_requested = true;
                                        if let Some(OverlayDialog::Bookmarks { editing, .. }) =
                                            &mut s.dialog
                                            && *editing == Some(index)
                                        {
                                            *editing = None;
                                        }
                                    }
                                },
                            ),
                        ),
                );
            }
            dialog_panel(
                "Organize Bookmarks",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(list)
                    .child(settings_field(
                        "bookmark-name",
                        "Bookmark name",
                        t,
                        260.0,
                        name,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Bookmarks { name, .. }) => name,
                            _ => panic!("bookmarks dialog"),
                        },
                    ))
                    .child(settings_field(
                        "bookmark-query",
                        "Bookmark query",
                        t,
                        440.0,
                        query,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Bookmarks { query, .. }) => query,
                            _ => panic!("bookmarks dialog"),
                        },
                    ))
                    .child(
                        text(message.as_deref().unwrap_or(""))
                            .key("bookmark-message")
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    )
                    .child(
                        text("Import / Export bookmarks (TOML or name<TAB>query text)")
                            .font(type_::BODY)
                            .color(t.text),
                    )
                    .child(settings_field(
                        "bookmark-io-path",
                        "Bookmark file path",
                        t,
                        440.0,
                        io_path,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Bookmarks { io_path, .. }) => io_path,
                            _ => panic!("bookmarks dialog"),
                        },
                    ))
                    .child(
                        row()
                            .gap(8.0)
                            .child(button("Import…", "bookmark-import", t).on_press(
                                |s: &mut SearchState| {
                                    let path = match s.dialog.as_ref() {
                                        Some(OverlayDialog::Bookmarks { io_path, .. }) => {
                                            io_path.text.trim().to_owned()
                                        }
                                        _ => return,
                                    };
                                    if path.is_empty() {
                                        if let Some(OverlayDialog::Bookmarks { error, .. }) =
                                            &mut s.dialog
                                        {
                                            *error = Some(
                                                "Enter a bookmark import file path.".to_owned(),
                                            );
                                        }
                                        return;
                                    }
                                    s.bookmark_io_result.request(path, |path| {
                                        leapsearch_app::userdata::import_bookmarks(Path::new(&path))
                                            .map(BookmarkIoResult::Imported)
                                    });
                                },
                            ))
                            .child(button("Export…", "bookmark-export", t).on_press(
                                |s: &mut SearchState| {
                                    let path = match s.dialog.as_ref() {
                                        Some(OverlayDialog::Bookmarks { io_path, .. }) => {
                                            io_path.text.trim().to_owned()
                                        }
                                        _ => return,
                                    };
                                    if path.is_empty() {
                                        if let Some(OverlayDialog::Bookmarks { error, .. }) =
                                            &mut s.dialog
                                        {
                                            *error = Some(
                                                "Enter a bookmark export file path.".to_owned(),
                                            );
                                        }
                                        return;
                                    }
                                    let bookmarks = s.config.bookmarks.clone();
                                    s.bookmark_io_result.request(path, move |path| {
                                        leapsearch_app::userdata::export_bookmarks(
                                            Path::new(&path),
                                            &bookmarks,
                                        )
                                        .map(BookmarkIoResult::Exported)
                                    });
                                },
                            )),
                    ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-close", "Close", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_primary_button(
                            "bookmark-save",
                            if editing.is_some() {
                                "Save Bookmark"
                            } else {
                                "Add Bookmark"
                            },
                            t,
                        )
                        .on_press(|s: &mut SearchState| {
                            let (name, query, editing) = match s.dialog.as_ref() {
                                Some(OverlayDialog::Bookmarks {
                                    name,
                                    query,
                                    editing,
                                    ..
                                }) => (
                                    name.text.trim().to_owned(),
                                    query.text.trim().to_owned(),
                                    *editing,
                                ),
                                _ => return,
                            };
                            if name.is_empty() {
                                if let Some(OverlayDialog::Bookmarks { error, .. }) = &mut s.dialog
                                {
                                    *error = Some("Bookmark name must not be empty.".to_owned());
                                }
                                return;
                            }
                            if let Err(err) = leapsearch_app::workers::validate_query_text(&query) {
                                if let Some(OverlayDialog::Bookmarks { error, .. }) = &mut s.dialog
                                {
                                    *error =
                                        Some(format!("Invalid bookmark query: {}", err.message));
                                }
                                return;
                            }
                            if let Some(index) = editing {
                                if let Some(existing) = s.config.bookmarks.get_mut(index) {
                                    existing.name = name;
                                    existing.query = query;
                                }
                            } else {
                                s.config
                                    .bookmarks
                                    .push(leapsearch_app::config::BookmarkConfig {
                                        name,
                                        query,
                                        filter: String::new(),
                                        sort: SortField::Name,
                                        sort_descending: false,
                                        view: s.view_mode,
                                    });
                            }
                            s.bookmarks =
                                s.config.bookmarks.iter().map(|b| b.query.clone()).collect();
                            s.config_save_requested = true;
                            if let Some(OverlayDialog::Bookmarks {
                                name,
                                query,
                                editing,
                                error,
                                ..
                            }) = &mut s.dialog
                            {
                                name.text.clear();
                                query.text.clear();
                                *editing = None;
                                *error = None;
                            }
                        }),
                    ),
                t,
            )
        }
        OverlayDialog::AddBookmark { name, query } => dialog_panel(
            "Add to Bookmarks",
            col()
                .w_full()
                .gap(8.0)
                .child(settings_field(
                    "add-bookmark-name",
                    "Name",
                    t,
                    320.0,
                    name,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::AddBookmark { name, .. }) => name,
                        _ => panic!("add bookmark dialog"),
                    },
                ))
                .child(settings_field(
                    "add-bookmark-query",
                    "Query",
                    t,
                    440.0,
                    query,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::AddBookmark { query, .. }) => query,
                        _ => panic!("add bookmark dialog"),
                    },
                )),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(
                    dialog_primary_button("add-bookmark-save", "Save", t).on_press(
                        |s: &mut SearchState| {
                            let (name, query) = match s.dialog.as_ref() {
                                Some(OverlayDialog::AddBookmark { name, query }) => {
                                    (name.text.trim().to_owned(), query.text.trim().to_owned())
                                }
                                _ => return,
                            };
                            if name.is_empty() {
                                return;
                            }
                            if let Some(existing) =
                                s.config.bookmarks.iter_mut().find(|b| b.query == query)
                            {
                                existing.name = name;
                            } else {
                                s.config
                                    .bookmarks
                                    .push(leapsearch_app::config::BookmarkConfig {
                                        name,
                                        query: query.clone(),
                                        filter: s.active_filter.clone().unwrap_or_default(),
                                        sort: SortField::Name,
                                        sort_descending: s.sort_descending,
                                        view: s.view_mode,
                                    });
                            }
                            s.bookmarks =
                                s.config.bookmarks.iter().map(|b| b.query.clone()).collect();
                            s.config_save_requested = true;
                            s.dialog = None;
                            s.status = "Bookmark saved".to_owned();
                        },
                    ),
                ),
            t,
        ),
        OverlayDialog::AddFilter { name, query } => dialog_panel(
            "Add to Filters",
            col()
                .w_full()
                .gap(8.0)
                .child(settings_field(
                    "add-filter-name",
                    "Filter name",
                    t,
                    320.0,
                    name,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::AddFilter { name, .. }) => name,
                        _ => panic!("add filter dialog"),
                    },
                ))
                .child(settings_field(
                    "add-filter-query",
                    "Filter query",
                    t,
                    440.0,
                    query,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::AddFilter { query, .. }) => query,
                        _ => panic!("add filter dialog"),
                    },
                )),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(
                    dialog_primary_button("add-filter-save", "Save", t).on_press(
                        |s: &mut SearchState| {
                            let (name, query) = match s.dialog.as_ref() {
                                Some(OverlayDialog::AddFilter { name, query }) => {
                                    (name.text.trim().to_owned(), query.text.trim().to_owned())
                                }
                                _ => return,
                            };
                            if name.is_empty() {
                                return;
                            }
                            if let Err(err) = leapsearch_app::workers::validate_query_text(&query) {
                                s.error = Some(format!("Invalid filter query: {}", err.message));
                                return;
                            }
                            s.config.filters.push(FilterConfig {
                                name,
                                query,
                                builtin: false,
                                shortcut: String::new(),
                            });
                            s.config_save_requested = true;
                            s.dialog = None;
                            s.status = "Filter saved".to_owned();
                        },
                    ),
                ),
            t,
        ),
        OverlayDialog::OpenFileList { path, error } => {
            let mut configured = col().key("open-file-list-configured").w_full().gap(4.0);
            for (index, list) in s
                .config
                .file_lists
                .iter()
                .enumerate()
                .filter(|(_, list)| list.enabled)
            {
                let list_path = PathBuf::from(&list.path);
                configured = configured.child(
                    row()
                        .key(format!("open-file-list-configured-row-{index}"))
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(list.name.clone())
                                .font(type_::LABEL)
                                .color(t.text)
                                .grow(1.0)
                                .truncate(),
                        )
                        .child(
                            dialog_button(
                                &format!("open-file-list-configured-open-{index}"),
                                "Open",
                                t,
                            )
                            .on_press(move |s: &mut SearchState| {
                                s.request_virtual_list(list_path.clone());
                            }),
                        ),
                );
            }
            let configured_block = if s.config.file_lists.iter().any(|list| list.enabled) {
                configured
            } else {
                col().key("open-file-list-configured-empty")
            };
            dialog_panel(
                "Open File List",
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(settings_field(
                    "open-file-list-path",
                    "Path list file (.txt, .list; .efu unsupported)",
                    t,
                    460.0,
                    path,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::OpenFileList { path, .. }) => path,
                        _ => panic!("open file list dialog"),
                    },
                ))
                .child(
                    text("The list is opened read-only as newline-delimited raw paths; entries never mutate the filesystem.")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(configured_block),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(
                    dialog_primary_button("open-file-list-submit", "Open", t).on_press(
                        |s: &mut SearchState| {
                            let path = match s.dialog.as_ref() {
                                Some(OverlayDialog::OpenFileList { path, .. }) => {
                                    path.text.trim().to_owned()
                                }
                                _ => return,
                            };
                            if path.is_empty() {
                                if let Some(OverlayDialog::OpenFileList { error, .. }) = &mut s.dialog {
                                    *error = Some("Enter a file list path.".to_owned());
                                }
                                return;
                            }
                            s.request_virtual_list(PathBuf::from(path));
                        },
                    ),
                ),
                t,
            )
        }
        OverlayDialog::FileListEditor {
            path,
            content,
            error,
        } => dialog_panel(
            "File List Editor",
            col()
                .w_full()
                .gap(8.0)
                .child(dialog_error(error, t))
                .child(settings_field(
                    "file-list-editor-path",
                    "File",
                    t,
                    420.0,
                    path,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::FileListEditor { path, .. }) => path,
                        _ => panic!("file list editor dialog"),
                    },
                ))
                .child(
                    text_input(content, type_::LABEL)
                        .key("file-list-content")
                        .label("Path list content (one raw path per line)")
                        .color(t.text)
                        .w_full()
                        .h(260.0)
                        .padding(6.0)
                        .fill(t.card)
                        .on_edit(|s: &mut SearchState| match s.dialog.as_mut() {
                            Some(OverlayDialog::FileListEditor { content, .. }) => content,
                            _ => panic!("file list editor dialog"),
                        }),
                )
                .child(
                    text("Editing the list file does not touch the filesystem entries it names.")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(
                    dialog_primary_button("file-list-save", "Save List", t).on_press(
                        |s: &mut SearchState| {
                            let (path, content) = match s.dialog.as_ref() {
                                Some(OverlayDialog::FileListEditor { path, content, .. }) => {
                                    (PathBuf::from(path.text.trim()), content.text.clone())
                                }
                                _ => return,
                            };
                            s.dialog = None;
                            if path.as_os_str().is_empty() {
                                s.error = Some("File list path must not be empty.".to_owned());
                                return;
                            }
                            let saved_path = path.clone();
                            s.virtual_result
                                .request((path, content), |(path, content)| {
                                    std::fs::write(&path, content.as_bytes()).map_err(|err| {
                                        format!("cannot write {}: {err}", path.display())
                                    })?;
                                    let bytes = std::fs::read(&path).map_err(|err| {
                                        format!("cannot read {}: {err}", path.display())
                                    })?;
                                    let entries = parse_file_list(&bytes);
                                    let name = path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "File list".to_owned());
                                    Ok(VirtualFileList {
                                        name,
                                        path,
                                        entries,
                                        error: None,
                                    })
                                });
                            s.status = format!("Saving file list {}", saved_path.display());
                        },
                    ),
                ),
            t,
        ),
        OverlayDialog::Destination {
            move_paths,
            path,
            conflict,
            error,
        } => {
            let conflict_label = match conflict {
                ConflictPolicy::Error => "Error on conflict",
                ConflictPolicy::Replace => "Replace existing",
                ConflictPolicy::Skip => "Skip existing",
                ConflictPolicy::Rename => "Rename new copy",
            };
            dialog_panel(
                if *move_paths {
                    "Move to Folder"
                } else {
                    "Copy to Folder"
                },
                col()
                    .w_full()
                    .gap(8.0)
                    .child(dialog_error(error, t))
                    .child(settings_field(
                        "destination-path",
                        "Destination folder",
                        t,
                        440.0,
                        path,
                        |s| match s.dialog.as_mut() {
                            Some(OverlayDialog::Destination { path, .. }) => path,
                            _ => panic!("destination dialog"),
                        },
                    ))
                    .child(
                        row()
                            .gap(8.0)
                            .center_y()
                            .child(
                                text("On conflict:")
                                    .font(type_::LABEL)
                                    .color(t.text_secondary),
                            )
                            .child(button(conflict_label, "destination-conflict", t).on_press(
                                |s: &mut SearchState| {
                                    if let Some(OverlayDialog::Destination { conflict, .. }) =
                                        &mut s.dialog
                                    {
                                        *conflict = match *conflict {
                                            ConflictPolicy::Error => ConflictPolicy::Rename,
                                            ConflictPolicy::Rename => ConflictPolicy::Skip,
                                            ConflictPolicy::Skip => ConflictPolicy::Replace,
                                            ConflictPolicy::Replace => ConflictPolicy::Error,
                                        };
                                    }
                                },
                            )),
                    ),
                row()
                    .w_full()
                    .gap(8.0)
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-cancel", "Cancel", t)
                            .on_press(|s: &mut SearchState| s.dialog = None),
                    )
                    .child(
                        dialog_primary_button(
                            "destination-submit",
                            if *move_paths { "Move" } else { "Copy" },
                            t,
                        )
                        .on_press(|s: &mut SearchState| {
                            let (path, move_paths, conflict) = match s.dialog.as_ref() {
                                Some(OverlayDialog::Destination {
                                    path,
                                    move_paths,
                                    conflict,
                                    ..
                                }) => (path.text.clone(), *move_paths, *conflict),
                                _ => return,
                            };
                            s.submit_destination(path, move_paths, conflict);
                        }),
                    ),
                t,
            )
        }
        OverlayDialog::RunCount {
            display,
            edit,
            error,
            ..
        } => dialog_panel(
            "Set Run Count",
            col()
                .w_full()
                .gap(8.0)
                .child(dialog_error(error, t))
                .child(
                    text(display.as_str())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(settings_field(
                    "run-count-input",
                    "Run count",
                    t,
                    140.0,
                    edit,
                    |s| match s.dialog.as_mut() {
                        Some(OverlayDialog::RunCount { edit, .. }) => edit,
                        _ => panic!("run count dialog"),
                    },
                )),
            row()
                .w_full()
                .gap(8.0)
                .child(row().grow(1.0))
                .child(
                    dialog_button("dialog-cancel", "Cancel", t)
                        .on_press(|s: &mut SearchState| s.dialog = None),
                )
                .child(
                    dialog_primary_button("run-count-submit", "Save", t).on_press(
                        |s: &mut SearchState| {
                            let (hex, text) = match s.dialog.as_ref() {
                                Some(OverlayDialog::RunCount { path_hex, edit, .. }) => {
                                    (path_hex.clone(), edit.text.clone())
                                }
                                _ => return,
                            };
                            s.submit_run_count(hex, text);
                        },
                    ),
                ),
            t,
        ),
        OverlayDialog::UpdateAvailable {
            version,
            can_install,
            installing,
            error,
        } => {
            let can_install = *can_install;
            let installing = *installing;
            let mut body = col().w_full().gap(8.0).child(
                text(format!(
                    "LeapSearch v{version} is available. You are running v{}.",
                    env!("CARGO_PKG_VERSION")
                ))
                .font(type_::BODY)
                .color(t.text)
                .wrap(),
            );
            if let Some(detail) = &s.update_detail {
                body = body.child(
                    text(detail.as_str())
                        .key("dialog-update-detail")
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .wrap(),
                );
            }
            if installing {
                body = body.child(
                    text("Downloading, verifying and installing the update…")
                        .key("dialog-update-progress")
                        .font(type_::LABEL)
                        .color(t.text)
                        .wrap(),
                );
            }
            body = body.child(dialog_error(error, t));
            let primary_label = if installing {
                "Installing…"
            } else if can_install {
                "Install and Relaunch"
            } else {
                "Open Release Page"
            };
            let mut primary = Button::new(primary_label)
                .key("dialog-update-install")
                .size(ButtonSize::Small)
                .tone(ButtonTone::Primary)
                .disabled(installing);
            if !installing {
                if can_install {
                    primary = primary.on_press(|s: &mut SearchState| s.start_update_install());
                } else {
                    primary = primary.on_press(|s: &mut SearchState| s.open_update_release_page());
                }
            }
            dialog_panel(
                "Update Available",
                body,
                row()
                    .w_full()
                    .gap(8.0)
                    .child(
                        dialog_button("dialog-update-release", "Release Page", t)
                            .on_press(|s: &mut SearchState| s.open_update_release_page()),
                    )
                    .child(row().grow(1.0))
                    .child(
                        dialog_button("dialog-update-later", "Later", t)
                            .on_press(|s: &mut SearchState| s.dismiss_update_prompt()),
                    )
                    .child(primary.build(t.paint)),
                t,
            )
        }
    })
}

fn onboarding_view(s: &SearchState, t: UiPaint) -> El {
    let root_text = s
        .config
        .roots
        .first()
        .and_then(|root| root.raw_path().ok())
        .map_or_else(
            || "(none)".to_owned(),
            |bytes| String::from_utf8_lossy(&bytes).into_owned(),
        );
    let exclusions = s
        .config
        .roots
        .first()
        .map(|root| root.exclusions.join("\n"))
        .unwrap_or_default();
    let exclusions = if exclusions.is_empty() {
        "(none)".to_owned()
    } else {
        exclusions
    };
    let heading = tok::TextStyle {
        size: 20.0,
        weight: 600.0,
        ..type_::BODY
    };
    let card = col()
        .key("onboarding-card")
        .w(600.0)
        .padding(24.0)
        .gap(14.0)
        .fill(t.card)
        .radius(12.0)
        .border(1.0, t.card_border)
        .child(
            row()
                .key("onboarding-head")
                .w_full()
                .gap(12.0)
                .center_y()
                .child(crate::branding::mark("onboarding-logo", 44.0))
                .child(
                    col()
                        .gap(1.0)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(
                            text("Welcome to LeapSearch")
                                .key("onboarding-title")
                                .font(heading)
                                .color(t.text),
                        )
                        .child(
                            text("Fast local filename search for Linux")
                                .font(type_::BODY)
                                .color(t.text_secondary),
                        ),
                ),
        )
        .child(
            text("LeapSearch will index this folder and watch it for changes:")
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(
            col()
                .key("onboarding-root-card")
                .w_full()
                .gap(3.0)
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text("INDEX ROOT")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(
                    text(root_text.as_str())
                        .key("onboarding-root")
                        .role("text")
                        .label(root_text.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(t.text)
                        .wrap(),
                ),
        )
        .child(
            col()
                .key("onboarding-exclusions-card")
                .w_full()
                .gap(3.0)
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text("DEFAULT EXCLUSIONS (VISIBLE AND EDITABLE IN SETTINGS)")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(
                    text(exclusions.as_str())
                        .key("onboarding-exclusions")
                        .role("text")
                        .label(exclusions.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(t.text)
                        .wrap(),
                ),
        )
        .child(
            row()
                .key("onboarding-note")
                .w_full()
                .gap(8.0)
                .items_start()
                .child(
                    icon(&icons::SHIELD, 14.0)
                        .color(t.text_secondary)
                        .a11y_hidden(),
                )
                .child(
                    text("Symlinks are indexed but never followed; mounts are not crossed unless enabled per root. Everything stays local and user-private.")
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                ),
        )
        .child(
            row()
                .key("onboarding-actions")
                .w_full()
                .gap(8.0)
                .justify_end()
                .child(
                    Button::new("Open settings")
                        .key("onboarding-settings")
                        .size(ButtonSize::Small)
                        .tone(ButtonTone::GhostMuted)
                        .on_press(|s: &mut SearchState| {
                            s.onboarding = false;
                            s.open_settings();
                        })
                        .build(t.paint),
                )
                .child(
                    Button::new("Start searching")
                        .key("onboarding-continue")
                        .size(ButtonSize::Small)
                        .tone(ButtonTone::Primary)
                        .on_press(|s: &mut SearchState| {
                            s.onboarding = false;
                        })
                        .build(t.paint),
                ),
        );
    col()
        .key("onboarding")
        .w_full()
        .h_full()
        .padding(24.0)
        .center()
        .fill(t.bg)
        .role("dialog")
        .label("Welcome to LeapSearch")
        .child(card)
}

fn about_view(s: &SearchState, t: UiPaint, _cx: &mut Cx<SearchState>) -> El {
    let p = t.paint;
    let version = env!("CARGO_PKG_VERSION");
    let runtime = SettingsSection::new("about-runtime", "Runtime")
        .row(
            SettingsRow::new("about-bytes", "Raw filename bytes")
                .description(
                    "Authoritative; invalid UTF-8 names are preserved and escaped for display.",
                )
                .build(p),
        )
        .row(
            SettingsRow::new("about-offthread", "Background work")
                .description(
                    "File scanning, monitoring, persistence and queries run off the UI thread.",
                )
                .build(p),
        )
        .row(
            SettingsRow::new("about-schema", "Storage formats")
                .description(format!(
                    "Config schema v{} · Fold version v{} · rebuildable cache",
                    leapsearch_app::config::CONFIG_VERSION,
                    leapsearch_types::fold::FOLD_VERSION
                ))
                .build(p),
        )
        .build(p);
    let (status_line, _) = s.update_status_line();
    let mut pane = AboutPane::new("LeapSearch", version)
        .mark(crate::branding::mark("about-logo", 64.0))
        .tagline("Fast local filename and path search")
        .build_id(format!("Rune {} · Linux desktop adaptation", version))
        .channel(Channel::Stable)
        .update(s.update_status.clone())
        .update_detail(status_line)
        .on_update(|s: &mut SearchState, _tx| s.handle_update_action())
        .extra(runtime)
        .link(AboutLink::new(
            "shortcuts",
            &icons::KEYBOARD,
            "Keyboard shortcuts",
            "Every in-app shortcut and query syntax help.",
        ))
        .link(AboutLink::new(
            "documentation",
            &icons::FILE_DOCUMENT,
            "Documentation",
            "README.md and docs/ in the project directory.",
        ))
        .link(AboutLink::new(
            "report",
            &icons::CIRCLE_EXCLAMATION,
            "Report an issue",
            "Include version, Rune build, reproduction steps and whether a file list is open.",
        ))
        .on_link(|s: &mut SearchState, id: &str, _tx| match id {
            "shortcuts" => s.open_info(
                "Keyboard shortcuts",
                "Ctrl+N New search window   Ctrl+O Open file list   Ctrl+W Close file list / window\nCtrl+S Export   Ctrl+Q Exit   Ctrl+, Options\nCtrl+I Match case   Ctrl+B Whole word   Ctrl+U Match path\nCtrl+M Match diacritics   Ctrl+R Regex\nCtrl+D Bookmark   Ctrl+Shift+B Organize bookmarks   Ctrl+Shift+F Organize filters\nCtrl+1..9 Sort column   Ctrl+Shift+1..3/6 View mode   Alt+1..4 Window size   Alt+P Preview\nF5 Refresh   Arrow keys navigate   Shift+F10 / Menu key context menu\nDouble-click Open   Enter Open selected\n\nQuery syntax: ext:, kind:, size:, mtime:, ctime:, uid:, gid:, path:, name:, re:, fuzzy:, uppercase AND/OR/NOT and -term."
                    .to_owned(),
            ),
            "documentation" => s.open_info(
                "Documentation",
                "LeapSearch documentation lives in README.md and docs/ inside the project directory. This Linux build adapts Everything's menus and Options to XDG, inotify + reconciliation and the freedesktop Trash/FileManager1 APIs."
                    .to_owned(),
            ),
            "report" => s.open_info(
                "Report an Issue",
                "Please include LeapSearch version, Rune build information, steps to reproduce and whether the issue involves a virtual file list. User paths are never included in About information."
                    .to_owned(),
            ),
            _ => {}
        })
        .copyright("LeapSearch — Linux adaptation of Everything menus and Options");
    if matches!(s.update_status, UpdateStatus::Available { .. })
        && !s
            .update_info
            .as_ref()
            .is_some_and(|check| check.can_install)
    {
        pane = pane.update_action_label("Open Release Page");
    }
    let pane = pane.build(p);
    col()
        .key("info-panel")
        .w_full()
        .h_full()
        .padding(24.0)
        .gap(12.0)
        .fill(t.bg)
        .child(
            row().key("about-actions").w_full().child(
                Button::new("Back")
                    .key("info-close")
                    .size(ButtonSize::Small)
                    .tone(ButtonTone::GhostMuted)
                    .on_press(|s: &mut SearchState| {
                        s.info = None;
                    })
                    .build(p),
            ),
        )
        .child(
            col()
                .key("about-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_edge_fade(18.0)
                .child(pane),
        )
}

fn info_view(_s: &SearchState, title: &str, body: &str, t: UiPaint) -> El {
    let heading = tok::TextStyle {
        size: 18.0,
        weight: 600.0,
        ..type_::BODY
    };
    let card = col()
        .key("info-card")
        .w(640.0)
        .padding(22.0)
        .gap(12.0)
        .fill(t.card)
        .radius(12.0)
        .border(1.0, t.card_border)
        .child(
            row()
                .key("info-head")
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    icon(&icons::INFO, 16.0)
                        .color(t.text_secondary)
                        .a11y_hidden(),
                )
                .child(
                    text(title)
                        .key("info-title")
                        .font(heading)
                        .color(t.text)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                ),
        )
        .child(
            text(body)
                .key("info-body")
                .font(type_::BODY)
                .color(t.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(
            row().key("info-actions").w_full().justify_end().child(
                Button::new("Back")
                    .key("info-close")
                    .size(ButtonSize::Small)
                    .tone(ButtonTone::Neutral)
                    .on_press(|s: &mut SearchState| {
                        s.info = None;
                    })
                    .build(t.paint),
            ),
        );
    col()
        .key("info-panel")
        .w_full()
        .h_full()
        .padding(24.0)
        .center()
        .fill(t.bg)
        .child(card)
}

pub(crate) fn apply_theme_overrides(
    t: &mut tok::Theme,
    fonts: &leapsearch_app::config::FontsColorsSettings,
) {
    if let Some(color) = fonts
        .normal
        .background
        .as_deref()
        .and_then(views::parse_hex_color)
    {
        t.bg = color;
    }
    if let Some(color) = fonts
        .normal
        .foreground
        .as_deref()
        .and_then(views::parse_hex_color)
    {
        t.text = color;
    }
    if let Some(color) = fonts
        .selected
        .background
        .as_deref()
        .and_then(views::parse_hex_color)
    {
        t.control_track = color;
    }
    if let Some(color) = fonts
        .selected
        .foreground
        .as_deref()
        .and_then(views::parse_hex_color)
    {
        t.indicator = color;
    }
    if let Some(color) = fonts
        .highlighted
        .background
        .as_deref()
        .and_then(views::parse_hex_color)
    {
        t.card = color;
    }
}

fn view(s: &SearchState, cx: &mut Cx<SearchState>) -> El {
    let fonts = &s.config.fonts_colors;
    let dark = crate::themes::resolve_dark(fonts.color_scheme, cx.system_dark());
    let mut t = crate::themes::tok_theme(&fonts.theme, dark);
    apply_theme_overrides(&mut t, fonts);
    let font_scale = if fonts.font_size > 0 {
        (fonts.font_size as f32 / 13.0).clamp(0.5, 2.0)
    } else {
        1.0
    };
    cx.zoom(((s.config.view.zoom_percent as f32 / 100.0) * font_scale).clamp(0.5, 3.0));
    let (_, paint) = crate::themes::themed_paint(
        cx,
        &fonts.theme,
        fonts.color_scheme,
        DensityProfile::Utility,
    );
    let ui = UiPaint { theme: t, paint };
    if s.onboarding {
        return onboarding_view(s, ui);
    }
    if let Some((title, body)) = &s.info {
        if title == "About LeapSearch" {
            return about_view(s, ui, cx);
        }
        return info_view(s, title, body, ui);
    }
    if s.settings_open {
        return crate::options::view(s, t, cx);
    }
    if let Some(dialog) = dialog_view(s, ui) {
        return dialog;
    }
    let window_width = cx.window_width();
    let (table_width, preview_width) = views::table_and_preview_widths(s, window_width);
    let column_layout = views::ColumnLayout::compute(s, table_width);
    let (details, tile_cell) = match s.view_mode {
        ViewMode::Details => (true, (0.0_f32, 0.0_f32)),
        ViewMode::MediumThumbnails => (false, MEDIUM_TILE),
        ViewMode::LargeThumbnails => (false, LARGE_TILE),
        ViewMode::ExtraLargeThumbnails => (false, EXTRA_LARGE_TILE),
    };
    let results = if s.rows.is_empty() {
        let empty_query = s.search_input().trim().is_empty() && s.active_filter.is_none();
        let hidden_empty = empty_query && s.config.results.hide_results_when_search_empty;
        let (title, description) = if s.error.is_some() {
            (
                "Search error",
                "Check the query or the error shown in the status bar.",
            )
        } else if hidden_empty {
            (
                "Start typing to search",
                "Results are hidden while the search field is empty.",
            )
        } else if empty_query {
            ("No indexed files yet", "Indexed files will appear here.")
        } else {
            (
                "No matching files",
                "Try a different search term, filter or scope.",
            )
        };
        col()
            .key("results")
            .w_full()
            .growth(GrowthSpec::default())
            .center()
            .child(
                EmptyState::new("results-empty", &icons::MAGNIFYING_GLASS, title)
                    .description(description)
                    .build(ui.paint),
            )
    } else if details {
        col()
            .key("results")
            .w(column_layout.total_width())
            .growth(GrowthSpec::default())
            .virtual_rows(
                s.rows.len(),
                ROW_HEIGHT,
                |s: &SearchState, i| Cow::Borrowed(s.rows[i].path.as_str()),
                {
                    let layout = column_layout.clone();
                    move |s: &SearchState, i| views::result_row(s, i, &layout, t)
                },
            )
    } else {
        let (cell_w, cell_h) = tile_cell;
        col()
            .key("results")
            .w_full()
            .growth(GrowthSpec::default())
            .padding(12.0)
            .gap(12.0)
            .virtual_grid(
                s.rows.len(),
                tile_cell,
                |s: &SearchState, i| Cow::Borrowed(s.rows[i].path.as_str()),
                move |s: &SearchState, i| views::result_tile(s, i, cell_w, cell_h, t),
            )
    };
    let results = results
        .reveal_selected(s.config.results.auto_scroll_view)
        .virtual_selected_row(
            s.selected_row
                .and_then(|index| s.rows.get(index))
                .map(|row| row.path.as_str()),
        );
    let scroll_style = ScrollBarStyle::from_kit(ui.paint.k).always_visible();
    let visible_column_count = s
        .config
        .view
        .columns
        .iter()
        .filter(|column| s.column_available(column))
        .count();
    let results_column = col()
        .key("results-column")
        .w(table_width)
        .h_full()
        .child(if details {
            col()
                .key("results-viewport")
                .role("grid")
                .label("Search results")
                .row_count(s.rows.len() + 1)
                .column_count(visible_column_count)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll_xy()
                .child(table_header(s, t, &column_layout).sticky_top(0.0))
                .child(results)
                .scroll_bars_xy_styled(scroll_style, scroll_style.horizontal())
        } else {
            col()
                .w_full()
                .h_full()
                .child(
                    col()
                        .key("table-header")
                        .w_full()
                        .h(HEADER_HEIGHT)
                        .px(12.0)
                        .center_y()
                        .fill(t.card)
                        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
                        .child(
                            text(format!(
                                "{} · {} items",
                                s.view_mode_label(),
                                s.total_matches
                            ))
                            .key("thumbnail-header")
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .truncate(),
                        ),
                )
                .child(
                    col()
                        .key("results-viewport")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(results)
                        .scroll_bar_styled(scroll_style),
                )
        });
    let mut content_row = row()
        .key("content-row")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(0.0)
        .child(results_column);
    if let Some(preview_width) = preview_width {
        content_row = content_row.child(views::preview_pane(s, t, ui.paint, preview_width));
    }
    let menu_help = menu_help_text(s);
    let mut root = col()
        .key("main-view")
        .w_full()
        .h_full()
        .fill(t.bg)
        .gap(0.0)
        .child(menu_bar(s, t))
        .child(search_bar(s, t, ui.paint))
        .child(content_row);
    if s.config.view.show_status_bar {
        root = root.child(views::status_bar(s, t, ui.paint, menu_help.as_deref()));
    } else if let Some(help) = menu_help.as_deref() {
        // With the status bar hidden, float the menu help line over the
        // bottom of the content instead of stealing viewport height.
        root = root.child(views::menu_help_bar(help, t).pin(Some(0.0), None, Some(0.0), Some(0.0)));
    }
    if s.open_menu.is_none() && s.context_menu.is_none() && !s.visible_suggestions().is_empty() {
        root = root.child(
            row()
                .key("suggestions-backdrop")
                .absolute(0.0, MENU_BAR_TOTAL_HEIGHT + SEARCH_BAR_HEIGHT)
                .w_full()
                .h_full()
                .fill(Color::TRANSPARENT)
                .on_press(|s: &mut SearchState| s.dismiss_suggestions()),
        );
        if let Some(suggestions) = suggestions_overlay(s, t, ui.paint) {
            root = root.child(suggestions);
        }
    }
    root = root.on_window_focus(|s: &mut SearchState, focused: bool, tx: &mut Tx| {
        s.window_focused = focused;
        if !focused {
            s.dismiss_suggestions();
        }
        if focused
            && s.config.ui.focus_search_on_activate
            && !s.settings_open
            && !s.onboarding
            && s.dialog.is_none()
            && s.info.is_none()
        {
            tx.focus("search-input", false);
        }
    });
    let overlays_open = s.open_menu.is_some() || s.context_menu.is_some();
    if overlays_open {
        root = root.child(
            row()
                .key("menu-backdrop")
                .absolute(0.0, MENU_BAR_TOTAL_HEIGHT)
                .w_full()
                .h_full()
                .fill(Color::TRANSPARENT)
                // Close on actual pointer movement over the outside area rather
                // than on mount: a stationary pointer left under the backdrop
                // (for example after keyboard-opened context menus) must not
                // dismiss the menu immediately.
                .on_pointer_move_local(|s: &mut SearchState, _ev, _tx| {
                    s.close_menus();
                })
                .on_press(|s: &mut SearchState| s.close_menus()),
        );
        for overlay in menu_overlays(s, t, ui.paint) {
            root = root.child(overlay);
        }
    }
    root
}

/// Application specification shared by the desktop app and headless tests.
pub fn app_spec() -> AppSpec<SearchState> {
    AppSpec {
        scenes: &[
            ("loaded", |s: &mut SearchState| s.load_first_page()),
            ("menu-open", |s: &mut SearchState| {
                s.load_first_page();
                s.open_menu = Some(MenuKind::File);
            }),
            ("submenu-open", |s: &mut SearchState| {
                s.load_first_page();
                s.open_menu = Some(MenuKind::View);
                let entries = commands::build_menu(s, MenuKind::View);
                if let Some(position) = entries.iter().position(
                    |entry| matches!(entry, MenuEntry::Item(item) if item.key == "menu-sort-by"),
                ) {
                    s.menu_path = vec![position];
                    s.menu_help = "Sort by".to_owned();
                }
            }),
            ("view-details", |s: &mut SearchState| {
                s.load_first_page();
                s.view_mode = ViewMode::Details;
            }),
            ("view-thumbnails", |s: &mut SearchState| {
                s.load_first_page();
                s.view_mode = ViewMode::LargeThumbnails;
            }),
            ("view-preview", |s: &mut SearchState| {
                s.load_first_page();
                s.show_preview = true;
                s.select_single(0);
            }),
            ("context-menu", |s: &mut SearchState| {
                s.load_first_page();
                s.select_single(0);
                s.open_context_menu(Some(0), 220.0, 160.0);
            }),
            ("file-types", |s: &mut SearchState| {
                let sample = |name: &str, kind: FileKind, size: u64| Row {
                    name: name.to_owned(),
                    path: format!("/home/me/Documents/{name}"),
                    raw_path: format!("/home/me/Documents/{name}").into_bytes(),
                    size,
                    kind,
                    mtime: Some(Timestamp {
                        sec: 1_735_689_600 + size as i64,
                        nsec: 0,
                    }),
                    ctime: None,
                    btime: Some(Timestamp {
                        sec: 1_735_689_600,
                        nsec: 0,
                    }),
                    atime: None,
                    mode: Some(0o100_644),
                };
                s.rows = vec![
                    sample("Projects", FileKind::Dir, 0),
                    sample("Quarterly Report.docx", FileKind::File, 48_128),
                    sample("Budget 2026.xlsx", FileKind::File, 21_504),
                    sample("Kickoff Deck.pptx", FileKind::File, 1_572_864),
                    sample("User Manual.pdf", FileKind::File, 2_310_912),
                    sample("export.csv", FileKind::File, 4_096),
                    sample("Holiday Photo.jpg", FileKind::File, 3_145_728),
                    sample("Voice Notes.mp3", FileKind::File, 5_242_880),
                    sample("Demo Clip.mp4", FileKind::File, 18_874_368),
                    sample("Backup.tar.gz", FileKind::File, 104_857_600),
                    sample("Meeting Notes.txt", FileKind::File, 1_280),
                    sample("README.md", FileKind::File, 2_048),
                    sample("main.rs", FileKind::File, 8_192),
                    sample("package.json", FileKind::File, 1_024),
                    sample("Inter.woff2", FileKind::File, 286_720),
                    sample("Installer.AppImage", FileKind::File, 62_914_560),
                    sample("Latest Release", FileKind::Symlink, 12),
                    sample("sensor.sock", FileKind::Other, 0),
                    sample(".bashrc", FileKind::File, 3_200),
                ];
                s.total_matches = s.rows.len();
                s.total_size = None;
                s.error = None;
                s.selected_row = None;
                s.selected_rows.clear();
                s.last_request_key = s.request_key();
                s.last_requested_version = s.backend.snapshot_version();
                s.last_request_instant = Instant::now();
            }),
            ("suggestions", |s: &mut SearchState| {
                s.load_first_page();
                s.history = vec!["report-2024".to_owned(), "report-2025".to_owned()];
            }),
            ("onboarding", |s: &mut SearchState| {
                s.onboarding = true;
            }),
            ("about", |s: &mut SearchState| {
                s.info = Some(("About LeapSearch".to_owned(), String::new()));
            }),
            ("info-shortcuts", |s: &mut SearchState| {
                s.info = Some((
                    "Keyboard shortcuts".to_owned(),
                    "Ctrl+N New search window   Ctrl+O Open file list   Ctrl+W Close file list / window\nCtrl+S Export   Ctrl+Q Exit   Ctrl+, Options\nCtrl+I Match case   Ctrl+B Whole word   Ctrl+U Match path\nCtrl+M Match diacritics   Ctrl+R Regex   Ctrl+D Bookmark\nCtrl+1..9 Sort column   Ctrl+Shift+1..3/6 View mode   Alt+1..4 Window size\nAlt+P Preview   F5 Refresh   Arrow keys navigate   Shift+F10 Context menu\nDouble-click Open   Enter Open selected\n\nQuery syntax: ext:, kind:, size:, mtime:, ctime:, uid:, gid:, path:, name:, re:, fuzzy:, uppercase AND/OR/NOT and -term."
                        .to_owned(),
                ));
            }),
            ("dialog-confirm", |s: &mut SearchState| {
                s.dialog = Some(OverlayDialog::Confirm {
                    title: "Move to Trash".to_owned(),
                    message: "Move 2 selected items to the Trash?".to_owned(),
                    action: ConfirmAction::TrashSelected,
                });
            }),
            ("options-ui", |s: &mut SearchState| {
                s.open_options(OptionsPage::Ui);
            }),
            ("options-updates", |s: &mut SearchState| {
                s.open_options(OptionsPage::Updates);
            }),
            ("options-view", |s: &mut SearchState| {
                s.open_options(OptionsPage::View);
            }),
            ("options-indexes", |s: &mut SearchState| {
                s.open_options(OptionsPage::Indexes);
            }),
            ("options-home", |s: &mut SearchState| {
                s.open_options(OptionsPage::Home);
            }),
            ("options-context-menu", |s: &mut SearchState| {
                s.open_options(OptionsPage::ContextMenu);
            }),
            ("options-fonts-colors", |s: &mut SearchState| {
                s.open_options(OptionsPage::FontsColors);
            }),
            ("theme-catppuccin-light", |s: &mut SearchState| {
                s.load_first_page();
                s.config.fonts_colors.theme = "catppuccin".to_owned();
                s.config.fonts_colors.color_scheme = leapsearch_app::config::ColorScheme::Light;
            }),
            ("theme-amoled-dark", |s: &mut SearchState| {
                s.load_first_page();
                s.config.fonts_colors.theme = "amoled".to_owned();
                s.config.fonts_colors.color_scheme = leapsearch_app::config::ColorScheme::Dark;
            }),
            ("theme-picker-open", |s: &mut SearchState| {
                s.open_options(OptionsPage::FontsColors);
                s.options.draft.fonts_colors.theme = "catppuccin".to_owned();
                s.options.draft.fonts_colors.color_scheme =
                    leapsearch_app::config::ColorScheme::Dark;
                s.options.open_select = Some("options-theme".to_owned());
            }),
            ("options-keyboard", |s: &mut SearchState| {
                s.open_options(OptionsPage::Keyboard);
            }),
            ("options-history", |s: &mut SearchState| {
                s.open_options(OptionsPage::History);
            }),
            ("options-mounts", |s: &mut SearchState| {
                s.open_options(OptionsPage::Mounts);
            }),
            ("options-filesystems", |s: &mut SearchState| {
                s.open_options(OptionsPage::Filesystems);
            }),
            ("options-folders", |s: &mut SearchState| {
                s.open_options(OptionsPage::Folders);
            }),
            ("options-file-lists", |s: &mut SearchState| {
                s.open_options(OptionsPage::FileLists);
            }),
            ("options-exclude", |s: &mut SearchState| {
                s.open_options(OptionsPage::Exclude);
            }),
        ],
        setup: Some(|s: &mut SearchState, waker| {
            s.latest.set_waker(waker.clone());
            s.settings_result.set_waker(waker.clone());
            s.rebuild_result.set_waker(waker.clone());
            s.config_save_result.set_waker(waker.clone());
            s.sidecar_result.set_waker(waker.clone());
            s.mounts_result.set_waker(waker.clone());
            s.open_with_result.set_waker(waker.clone());
            s.file_op_result.set_waker(waker.clone());
            s.properties_result.set_waker(waker.clone());
            s.export_result.set_waker(waker.clone());
            s.virtual_result.set_waker(waker.clone());
            s.virtual_query_result.set_waker(waker.clone());
            s.thumbnail_result.set_waker(waker.clone());
            s.preview_text_result.set_waker(waker.clone());
            s.bookmark_io_result.set_waker(waker.clone());
            s.file_list_append_result.set_waker(waker.clone());
            s.file_list_watch_result.set_waker(waker.clone());
            s.update_check_result.set_waker(waker.clone());
            s.update_apply_result.set_waker(waker);
        }),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("LeapSearch", WINDOW_SIZE, SearchState::init, view)
    }
}

struct ActivationThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ActivationThread {
    fn spawn(server: ActivationServer, app: AppHandle<SearchState>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("leapsearch-activation".to_owned())
            .spawn(move || {
                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    match server.try_accept() {
                        Ok(Some((request, _creds))) => match request {
                            IpcRequest::Activate | IpcRequest::Show => app.open(),
                            IpcRequest::NewWindow => {
                                app.update(|s: &mut SearchState, _tx| {
                                    s.invoke_command(CommandId::NewWindow);
                                });
                            }
                        },
                        Ok(None) => thread::sleep(Duration::from_millis(20)),
                        Err(err) => {
                            eprintln!("leapsearch: activation socket error: {err}");
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for ActivationThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn resolve_cache_dir(configured: &str, xdg_cache: PathBuf) -> PathBuf {
    let configured = configured.trim();
    if configured.is_empty() {
        xdg_cache
    } else {
        PathBuf::from(configured)
    }
}

fn cli_search_query(args: &[String]) -> Option<String> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--search-path" {
            if let Some(path) = iter.next() {
                return Some(path.clone());
            }
        } else if let Some(path) = arg.strip_prefix("--search-path=") {
            return Some(path.to_owned());
        } else if !arg.starts_with('-') {
            return Some(arg.clone());
        }
    }
    None
}

/// Converts a CLI query into input text: filesystem paths are path-scoped and
/// quoted so context-menu launches search inside the chosen folder.
fn cli_query_text(query: &str) -> String {
    if query.contains('/') {
        format!("path:{}", quote_query_term(query))
    } else {
        query.to_owned()
    }
}

fn cli_version_text() -> String {
    format!("leapsearch-ui {}", env!("CARGO_PKG_VERSION"))
}

fn cli_help_text() -> String {
    format!(
        "{}\n\nUsage: leapsearch-ui [OPTIONS] [PATH]\n\nOptions:\n  --search-path <PATH>  Seed the initial search with a folder/file path (also accepts a positional PATH)\n  --tray                Request background/tray behaviour explicitly\n  --no-tray             Disable the tray icon for this session\n  --global-shortcut     Install the default global shortcut when the desktop permits\n  -h, --help            Show this help\n  -V, --version         Show version information\n",
        cli_version_text()
    )
}

fn tooling_run() -> bool {
    std::env::args().any(|arg| {
        matches!(
            arg.as_str(),
            "--snap" | "--tree" | "--scene" | "--script" | "--headless" | "--settle"
        )
    })
}

/// Starts the desktop application.
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("{}", cli_version_text());
        return;
    }
    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "--help" || arg == "-h")
    {
        print!("{}", cli_help_text());
        return;
    }
    let _ = rune::set_app_icon(crate::branding::LOGO_PNG.to_vec());
    rune::set_app_id("dev.leapsearch");
    if tooling_run() {
        let app = App::new(app_spec());
        app.run();
        return;
    }

    let dirs = match XdgDirs::from_env() {
        Ok(dirs) => dirs,
        Err(err) => {
            eprintln!("leapsearch: cannot resolve XDG directories: {err}");
            std::process::exit(1);
        }
    };
    let (config, created) = match load_or_create_config(&dirs, None) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("leapsearch: cannot load configuration: {err}");
            std::process::exit(1);
        }
    };
    if created {
        eprintln!(
            "leapsearch: created first-run configuration at {}",
            dirs.config_file().display()
        );
    }
    let home = match home_dir_bytes() {
        Ok(home) => home,
        Err(err) => {
            eprintln!("leapsearch: cannot determine home directory: {err}");
            std::process::exit(1);
        }
    };

    let activation_request = if config.ui.new_window_on_second_launch {
        IpcRequest::NewWindow
    } else {
        IpcRequest::Activate
    };
    let primary = match acquire_or_activate_with(&dirs.runtime_dir, activation_request) {
        Ok(InstanceAcquisition::Primary(primary)) => primary,
        Ok(InstanceAcquisition::ActivatedExisting) => return,
        Err(err) => {
            eprintln!("leapsearch: {err}");
            std::process::exit(1);
        }
    };
    let (_lock, server) = primary.into_parts();

    let state_config = config.clone();
    let state_home = home.clone();
    let cache_dir = resolve_cache_dir(&config.indexes.database_location, dirs.cache_dir.clone());
    let state_cache = cache_dir.clone();
    let state_config_path = dirs.config_file();
    let (mut coordinator, report) =
        match Coordinator::open_recovered(&cache_dir, config.clone(), home) {
            Ok(value) => value,
            Err(err) => {
                eprintln!("leapsearch: cannot open cache: {err}");
                std::process::exit(1);
            }
        };
    if report.replayed_frames > 0
        || report.reconciliation_required
        || !report.quarantined.is_empty()
    {
        eprintln!(
            "leapsearch: recovery: snapshot_loaded={} replayed_frames={} reconciled={} quarantined={}",
            report.had_snapshot,
            report.replayed_frames,
            report.reconciliation_required,
            report.quarantined.len()
        );
    }
    coordinator.set_reconcile_intervals(
        Duration::from_secs(config.reconcile_interval_secs.max(1)),
        Duration::from_secs(30),
    );
    let runtime = match EngineRuntime::start(
        coordinator,
        true,
        MONITOR_POLL,
        Some(Duration::from_secs(config.checkpoint_period_secs.max(1))),
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(err) => {
            eprintln!("leapsearch: cannot start engine worker: {err}");
            std::process::exit(1);
        }
    };
    let mut state = SearchState::with_backend(
        SearchBackend::runtime(Arc::clone(&runtime)),
        state_config,
        Some(state_config_path),
        Some(state_cache),
        state_home,
        created,
    );
    // move waker: one handle clone needed for update check and one for apply
    if config.updates.check_on_startup || config.updates.auto_update {
        state.arm_startup_update_check();
    }
    if let Some(query) = cli_search_query(&args) {
        let query = cli_query_text(&query);
        state.input = TextEdit::new(query.clone());
        state.committed_input = query;
    }
    let handle_slot = Arc::clone(&state.handle_slot);
    let window_slot = Arc::clone(&state.window_slot);
    let mut app = App::new_with(app_spec(), move || state);
    let handle = app.handle();
    *handle_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle.clone());

    let tray_allowed = !args.iter().any(|arg| arg == "--no-tray");
    let tray_policy = crate::tray::TrayPolicy::from_config(&config);
    let tray_ok = if tray_allowed {
        crate::tray::configure(handle.clone(), tray_policy, true)
    } else {
        false
    };
    if tray_allowed && tray_policy.show_icon && !tray_ok {
        eprintln!(
            "leapsearch: tray host unavailable; tray icon options will be disabled until a host is present"
        );
    }
    // Keep the event loop alive so runtime changes to run_in_background and
    // show_tray_icon can take effect; on_close explicitly quits when hiding
    // would strand the window without a tray icon.
    if tray_allowed {
        app = app.keep_running();
    }
    if args.iter().any(|arg| arg == "--global-shortcut")
        && let Err(err) = crate::portal::install_global_shortcut(
            handle.clone(),
            crate::portal::DEFAULT_GLOBAL_SHORTCUT,
        )
    {
        eprintln!("leapsearch: global shortcut unavailable: {err}");
    }
    let activation = ActivationThread::spawn(server, handle.clone());
    app = app
        .on_ready(move |window: &WindowHandle| {
            *window_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(window.clone());
        })
        .on_quit(|s: &mut SearchState, _tx| {
            s.backend.stop();
        })
        .on_close(|s: &mut SearchState, tx: &mut Tx| {
            s.open_menu = None;
            let policy = s.tray_policy();
            match crate::tray::resolve_close(policy, crate::tray::installed()) {
                crate::tray::CloseAction::Hide => {
                    s.status = "Hidden — use tray or launch again to show".to_owned();
                }
                crate::tray::CloseAction::Quit => {
                    s.status = "Closing".to_owned();
                    tx.quit();
                }
            }
        });
    app.run();
    drop(activation);
    runtime.stop().ok();
    drop(_lock);
}

/// Formatting helpers shared with the row/status views.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Formats a timestamp like Everything (`M/D/YYYY h:mm AM/PM`) in UTC.
pub fn format_timestamp(timestamp: Option<Timestamp>) -> String {
    let Some(ts) = timestamp else {
        return String::new();
    };
    let days = ts.sec.div_euclid(86_400);
    let secs = ts.sec.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour24 = secs / 3600;
    let minute = (secs % 3600) / 60;
    let suffix = if hour24 < 12 { "AM" } else { "PM" };
    let hour = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    format!("{month}/{day}/{year} {hour}:{minute:02} {suffix}")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

// Keep MonitorRuntime referenced for API visibility in docs/tests.
#[allow(dead_code)]
fn _monitor_type(_: &MonitorRuntime, _: Instant) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::find_entry;
    use rune::{Env, Mods};

    fn headless() -> rune::Runtime<SearchState> {
        App::new(app_spec()).headless_runtime(WINDOW_SIZE, Env::default())
    }

    fn type_text(rt: &mut rune::Runtime<SearchState>, text: &str) {
        for ch in text.chars() {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        }
    }

    fn focus_input(rt: &mut rune::Runtime<SearchState>) {
        let (x, y) = rt.find("search-input").expect("search input is mounted");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn click(rt: &mut rune::Runtime<SearchState>, key: &str) {
        let mut coords = rt.find(key).unwrap_or_else(|| panic!("{key} is mounted"));
        for _ in 0..8 {
            let (x, y) = coords;
            if x >= 0.0 && x <= WINDOW_SIZE.0 && y >= 0.0 && y <= WINDOW_SIZE.1 - 12.0 {
                break;
            }
            let Some((bx, by)) = rt.find("body-area") else {
                break;
            };
            rt.wheel(
                bx,
                by,
                if y > WINDOW_SIZE.1 - 12.0 {
                    -180.0
                } else {
                    180.0
                },
            );
            rt.frame(1.0 / 60.0);
            coords = rt
                .find(key)
                .unwrap_or_else(|| panic!("{key} is mounted after scrolling"));
        }
        let (x, y) = coords;
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn choose_select(rt: &mut rune::Runtime<SearchState>, trigger: &str, option: usize) {
        click(rt, &format!("{trigger}-trigger"));
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        click(rt, &format!("option{option}"));
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn pump_until(
        rt: &mut rune::Runtime<SearchState>,
        deadline: Duration,
        mut done: impl FnMut(&rune::Runtime<SearchState>) -> bool,
    ) -> bool {
        let start = Instant::now();
        while start.elapsed() < deadline {
            rt.frame(1.0 / 60.0);
            if done(rt) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    fn advance_frames(rt: &mut rune::Runtime<SearchState>, frames: usize) {
        for _ in 0..frames {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn fast_ascii_backslash_fast_sort_and_manual_search_are_wired() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.search.backslash_as_separator = true;
        config.search.match_path_with_separator = true;
        config.search.fast_ascii_search = false;
        config.indexes.fast_size_sort = false;
        config.indexes.fast_date_accessed_sort = true;
        let state =
            SearchState::with_backend(demo_backend(200), config, None, None, home.clone(), false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.rows.len() > 200 && !rt.state.status.starts_with("Searching")
        }));
        assert!(!rt.state.options().fast_ascii_search);
        assert!(rt.state.options().backslash_as_separator);
        assert!(!rt.state.options().fast_sorts.size);
        assert!(rt.state.options().fast_sorts.date_accessed);

        rt.update(|s: &mut SearchState, _tx| {
            s.input.text = "project-003\\notes-000003".to_owned();
        });
        rt.frame(1.0 / 60.0);
        let ok = pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.rows.len() == 1
        });
        assert!(
            ok,
            "status={} error={:?} rows={} first={:?}",
            rt.state.status,
            rt.state.error,
            rt.state.rows.len(),
            rt.state.rows.first().map(|row| (&row.name, &row.path))
        );
        assert_eq!(rt.state.rows[0].name, "notes-000003.jpg");

        // Disabling backslash separators makes the same query search a
        // literal backslash-escaped pattern instead of a path separator.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.backslash_as_separator = false;
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.rows.is_empty()
        }));

        // With search-as-you-type off, typing does not execute a query until
        // the input is submitted (Enter).
        let mut manual_config = AppConfig::default_with_home(&home).unwrap();
        manual_config.ui.search_as_you_type = false;
        manual_config.results.hide_results_when_search_empty = false;
        let manual_state =
            SearchState::with_backend(demo_backend(200), manual_config, None, None, home, false);
        let mut mrt = App::new(app_spec())
            .with_state(manual_state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        mrt.frame(0.0);
        assert!(pump_until(&mut mrt, Duration::from_secs(10), |rt| {
            rt.state.rows.len() > 200 && !rt.state.status.starts_with("Searching")
        }));
        let initial_matches = mrt.state.total_matches;
        focus_input(&mut mrt);
        type_text(&mut mrt, "notes-000003");
        mrt.frame(1.0 / 60.0);
        assert_eq!(mrt.state.total_matches, initial_matches);
        assert!(mrt.state.rows.len() > 200);
        assert_eq!(mrt.state.input_text(), "notes-000003");

        press(&mut mrt, Key::Enter, Mods::default());
        assert!(pump_until(&mut mrt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.rows.len() == 1
        }));
        assert_eq!(mrt.state.rows[0].name, "notes-000003.jpg");
    }

    #[test]
    fn typing_narrows_results_through_the_engine() {
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "report");
        let settled = pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && !rt.state.rows.is_empty()
        });
        assert!(settled, "engine result never landed: {}", rt.state.status);
        assert!(!rt.state.rows.is_empty());
        assert!(rt.state.total_matches > PAGE_SIZE);
        assert!(rt.state.rows.iter().all(|r| r.name.contains("report")));
        assert!(rt.state.error.is_none());
    }

    #[test]
    fn virtual_list_mounts_only_visible_rows() {
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "report");
        let loaded = pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.rows.len() == PAGE_SIZE
        });
        assert!(loaded, "a full page should be loaded: {}", rt.state.status);
        let first = rt.state.rows[0].path.clone();
        assert!(rt.find(&first).is_some(), "first row should be mounted");
        let far = rt.state.rows[PAGE_SIZE - 1].path.clone();
        assert!(
            rt.find(&far).is_none(),
            "row far below the viewport must not be mounted"
        );
    }

    #[test]
    fn escape_clears_the_search_box() {
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "abc");
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.input.text, "");
    }

    #[test]
    fn menus_toggles_and_query_errors_work() {
        assert_eq!(
            compose_query("report", false, false, false, false),
            "report"
        );
        assert_eq!(
            compose_query("report", false, false, false, true),
            "path:report"
        );
        assert_eq!(
            compose_query("report", false, true, false, true),
            "path:re:report"
        );
        assert_eq!(
            compose_query("rprt", false, false, true, false),
            "fuzzy:rprt"
        );
        assert_eq!(compose_query("   ", false, true, false, true), "");

        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "project-001");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        assert_eq!(
            rt.state.total_matches, 1,
            "default filename scope matches only the project-001 directory"
        );

        // Open the Search menu and toggle Path scope.
        click(&mut rt, "menu-search");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::Search));
        click(&mut rt, "toggle-path");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.path_scope
                && !rt.state.status.starts_with("Searching")
                && rt.state.total_matches > 0
        }));
        assert_eq!(rt.state.total_matches, 41);
        assert!(rt.state.rows.iter().all(|r| r.path.contains("project-001")));

        // Regex/fuzzy/case toggles from the menu.
        for (menu, item, check) in [
            (MenuKind::Search, "toggle-case", 0usize),
            (MenuKind::Search, "toggle-regex", 1usize),
            (MenuKind::Search, "toggle-fuzzy", 2usize),
        ] {
            if rt.state.open_menu != Some(menu) {
                click(&mut rt, "menu-search");
                rt.frame(1.0 / 60.0);
            }
            click(&mut rt, item);
            rt.frame(1.0 / 60.0);
            match check {
                0 => assert!(rt.state.case_sensitive),
                1 => assert!(rt.state.regex_mode),
                _ => assert!(rt.state.fuzzy_mode),
            }
            assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
                !rt.state.status.starts_with("Searching")
            }));
        }

        // Invalid query shows a byte-span error without crashing.
        click(&mut rt, "search-clear");
        rt.frame(1.0 / 60.0);
        focus_input(&mut rt);
        type_text(&mut rt, "(report");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.error.is_some()
        }));
        let err = rt.state.error.clone().unwrap();
        assert!(err.contains("query error"), "{err}");
        assert!(err.contains("bytes"), "{err}");
        assert!(rt.state.rows.is_empty());
        let (err_x, err_y) = rt.find("query-error").expect("query error is mounted");
        let _ = (err_x, err_y);
    }

    #[test]
    fn settings_panel_validates_and_saves_demo_config() {
        let mut rt = headless();
        rt.frame(0.0);
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "menu-settings");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.settings_open);
        assert!(rt.find("settings-panel").is_some());
        assert!(rt.find("settings-root-path-0").is_some());

        // Invalid empty path shows validation error.
        let (x, y) = rt.find("settings-root-path-0").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: Key::Command('a'),
            mods: Mods::default(),
        });
        // Clear the field via keys/backspaces.
        for _ in 0..64 {
            rt.key(KeyEvent {
                key: Key::Backspace,
                mods: Mods::default(),
            });
        }
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.settings.error.is_some());
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.settings.error.is_some()
        }));

        // Restore a valid root and save.
        click(&mut rt, "settings-root-path-0");
        rt.key(KeyEvent {
            key: Key::Text("/home/me/work".to_owned()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert_eq!(
            rt.state.config.roots[0].raw_path().unwrap(),
            b"/home/me/work"
        );
    }

    #[test]
    fn desktop_icon_integration_installs_branded_hicolor_icon() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let data_home = temp.path().join("data");
        install_desktop_icon(&data_home);
        let icon = data_home.join("icons/hicolor/256x256/apps/dev.leapsearch.png");
        assert_eq!(std::fs::read(&icon).unwrap(), crate::branding::LOGO_256_PNG);
        assert_eq!(
            std::fs::metadata(&icon).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Re-running the integration updates the icon in place.
        install_desktop_icon(&data_home);
        assert_eq!(std::fs::read(&icon).unwrap(), crate::branding::LOGO_256_PNG);
    }

    #[test]
    fn onboarding_explains_default_root_and_exclusions() {
        let home = b"/home/alice".to_vec();
        let config = AppConfig::default_with_home(&home).unwrap();
        let state = SearchState::with_backend(demo_backend(100), config, None, None, home, true);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, Env::default());
        rt.frame(0.0);
        assert!(rt.find("onboarding").is_some());
        assert!(rt.find("onboarding-logo").is_some());
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains("Welcome to LeapSearch"), "{joined}");
        assert!(joined.contains("/home/alice"), "{joined}");
        click(&mut rt, "onboarding-continue");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.onboarding);
        assert!(rt.find("search-input").is_some());
    }

    #[test]
    fn everything_layout_exposes_menu_columns_and_a11y() {
        let mut rt = headless();
        rt.frame(0.0);
        for key in [
            "menu-bar",
            "menu-file",
            "menu-edit",
            "menu-view",
            "menu-search",
            "menu-index",
            "menu-history",
            "menu-bookmarks",
            "menu-tools",
            "menu-help",
            "search-input",
            "table-header",
            "header-name",
            "header-path",
            "header-size",
            "header-modified",
            "header-created",
            "header-type",
            "status-bar",
            "status",
            "scan-progress",
            "indexed-count",
            "coverage",
            "query-error",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        for expected in [
            "File",
            "Edit",
            "View",
            "Search",
            "Index",
            "History",
            "Bookmarks",
            "Tools",
            "Help",
            "Name",
            "Path",
            "Size",
            "Date Modified",
            "Date Created",
            "Type",
            "Search",
        ] {
            assert!(
                joined.contains(expected),
                "a11y missing {expected}: {joined}"
            );
        }

        // Click Name/Path/Size headers to verify sorting and selection.
        focus_input(&mut rt);
        type_text(&mut rt, "report");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty()
        }));
        click(&mut rt, "header-size");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.sort_key, SortKey::Size);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && !rt.state.rows.is_empty()
        }));
        let first_name = rt.state.rows[0].name.clone();
        let (x, y) = rt.find(&rt.state.rows[0].path).expect("first row mounted");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_row, Some(0));
        assert_eq!(rt.state.rows[0].name, first_name);
    }

    #[test]
    fn input_to_first_results_latency_baseline() {
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        let started = Instant::now();
        type_text(&mut rt, "report");
        let settled = pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && !rt.state.rows.is_empty()
        });
        let elapsed = started.elapsed();
        assert!(settled, "results did not land in time");
        println!(
            "ui_input_to_first_results_ms={} rows={} total={}",
            elapsed.as_millis(),
            rt.state.rows.len(),
            rt.state.total_matches
        );
        assert!(elapsed < Duration::from_secs(5));
    }

    #[test]
    fn live_runtime_reports_scan_progress_and_lists_files_after_indexing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for i in 0..4000 {
            std::fs::create_dir(root.join(format!("dir-{i:04}"))).unwrap();
        }
        std::fs::write(root.join("000-hello.txt"), b"hello").unwrap();
        let home = root.as_os_str().as_encoded_bytes().to_vec();
        let config = AppConfig::default_with_home(&home).unwrap();
        let cache = temp.path().join("cache");
        let (coordinator, _report) =
            Coordinator::open_recovered(&cache, config.clone(), home.clone()).unwrap();
        let runtime = Arc::new(
            EngineRuntime::start(coordinator, false, Duration::from_millis(5), None).unwrap(),
        );
        let backend = SearchBackend::runtime(Arc::clone(&runtime));
        let state = SearchState::with_backend(backend, config, None, Some(cache), home, false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, Env::default());
        rt.frame(0.0);
        // Start scanning after the UI is running so progress and the
        // post-index refresh are observed deterministically.
        runtime.request_rescan();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_progress = false;
        let mut saw_progress_text = false;
        loop {
            rt.frame(1.0 / 60.0);
            if !rt.state.scan_progress.is_empty() {
                saw_progress = true;
                let text = rt.state.scan_progress_text();
                if text.contains("entries") && text.contains("dirs") {
                    saw_progress_text = true;
                }
            }
            if !rt.state.rows.is_empty() && rt.state.scan_progress.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "live indexing did not finish: progress={:?} status={} rows={}",
                rt.state.scan_progress_text(),
                rt.state.status,
                rt.state.rows.len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(saw_progress, "scan progress was never visible in UI state");
        assert!(
            saw_progress_text,
            "progress text did not include scan counters"
        );
        assert_eq!(rt.state.rows.len(), PAGE_SIZE);
        assert_eq!(rt.state.total_matches, 4001);
        assert!(rt.state.rows.iter().any(|r| r.name == "000-hello.txt"));
        assert!(
            rt.state.indexed_text.contains("4,002"),
            "{}",
            rt.state.indexed_text
        );
        runtime.stop().ok();
    }

    #[test]
    fn empty_query_lists_all_indexed_files() {
        let mut rt = headless();
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty()
                && !rt.state.status.starts_with("Listing")
                && !rt.state.status.starts_with("Searching")
        }));
        assert!(rt.state.input.text.is_empty());
        assert_eq!(rt.state.rows.len(), PAGE_SIZE);
        assert!(rt.state.total_matches > PAGE_SIZE);
        assert!(rt.state.error.is_none());
        assert!(
            rt.state.status.contains("indexed entries"),
            "{}",
            rt.state.status
        );
    }

    #[test]
    fn scan_progress_is_formatted_and_visible_in_status_bar() {
        let formatted = format_scan_progress(&[RootProgress {
            root_id: leapsearch_types::RootId(0),
            root_path: b"/home/alice".to_vec(),
            stage: ScanStage::Scanning,
            stats: leapsearch_types::ScanStats {
                entries_seen: 1234,
                dirs_visited: 56,
                errors: 2,
                skipped_mounts: 1,
                ..Default::default()
            },
        }]);
        assert_eq!(
            formatted,
            "scanning /home/alice: 1,234 entries, 56 dirs, 2 errors, 1 mount(s) skipped"
        );
        let empty = format_scan_progress(&[RootProgress {
            root_id: leapsearch_types::RootId(0),
            root_path: b"/home/alice".to_vec(),
            stage: ScanStage::Scanning,
            stats: leapsearch_types::ScanStats::default(),
        }]);
        assert!(empty.contains("starting"), "{empty}");

        let mut rt = headless();
        rt.state.scan_progress = vec![RootProgress {
            root_id: leapsearch_types::RootId(0),
            root_path: b"/home/alice".to_vec(),
            stage: ScanStage::Scanning,
            stats: leapsearch_types::ScanStats {
                entries_seen: 12_345,
                dirs_visited: 678,
                errors: 0,
                ..Default::default()
            },
        }];
        rt.frame(1.0 / 60.0);
        assert!(rt.find("scan-progress").is_some());
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(
            joined.contains("scanning /home/alice: 12,345 entries, 678 dirs"),
            "{joined}"
        );
    }

    #[test]
    fn menu_dropdown_overlays_without_hiding_the_rest_of_the_window() {
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "report");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty()
        }));
        let search_before = rt.find("search-input").unwrap();
        let header_before = rt.find("table-header").unwrap();
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::File));
        assert!(rt.find("menu-dropdown").is_some());
        assert!(rt.find("search-input").is_some());
        assert!(rt.find("table-header").is_some());
        assert!(rt.find("status-bar").is_some());
        assert_eq!(rt.find("search-input").unwrap(), search_before);
        assert_eq!(rt.find("table-header").unwrap(), header_before);
        // Clicking another menu-bar label switches menus while staying open.
        click(&mut rt, "menu-edit");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::Edit));
        assert!(rt.find("menu-dropdown").is_some());
        // Clicking outside the dropdown closes it via the transparent backdrop.
        click(&mut rt, "menu-backdrop");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, None);
        assert!(rt.find("menu-dropdown").is_none());
        assert!(rt.find("search-input").is_some());
    }

    #[test]
    fn every_menu_opens_and_exposes_items() {
        let mut rt = headless();
        rt.frame(0.0);
        for (label, kind) in MENUS {
            click(&mut rt, &format!("menu-{}", kind.id()));
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.open_menu, Some(kind), "opening {label}");
            assert!(rt.find("menu-dropdown").is_some(), "{label} dropdown");
            rt.key(KeyEvent {
                key: Key::Escape,
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.open_menu, None, "closing {label}");
        }
    }

    #[test]
    fn menu_dropdowns_anchor_under_each_menu_bar_item_and_hover_outside_closes() {
        let mut rt = headless();
        rt.frame(0.0);
        let mut lefts = Vec::new();
        for (label, kind) in MENUS {
            click(&mut rt, &format!("menu-{}", kind.id()));
            rt.frame(1.0 / 60.0);
            let label_rect = rt
                .presented(&format!("menu-{}", kind.id()))
                .unwrap_or_else(|| panic!("{label} label rect"))
                .0;
            let drop_rect = rt
                .presented("menu-dropdown")
                .unwrap_or_else(|| panic!("{label} dropdown rect"))
                .0;
            assert!(
                (drop_rect[0] - label_rect[0]).abs() <= 2.0,
                "{label}: dropdown x={} should align with label x={}",
                drop_rect[0],
                label_rect[0]
            );
            let bar = rt.presented("menu-bar").unwrap().0;
            let bar_bottom = bar[1] + bar[3];
            assert!(
                (drop_rect[1] - bar_bottom).abs() <= 2.0,
                "{label}: dropdown y={} should sit under the menu bar (bottom {bar_bottom})",
                drop_rect[1]
            );
            lefts.push(drop_rect[0]);
            rt.key(KeyEvent {
                key: Key::Escape,
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        }
        assert!(
            lefts.windows(2).any(|pair| pair[1] > pair[0] + 10.0),
            "dropdowns should follow their menu-bar items, got lefts {lefts:?}"
        );

        // Moving from the menu-bar label down across the dropdown padding
        // must keep the menu open (the backdrop only closes outside the menu).
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::File));
        let label = rt.presented("menu-file").unwrap().0;
        let drop = rt.presented("menu-dropdown").unwrap().0;
        let start = (label[0] + label[2] * 0.5, label[1] + label[3] * 0.5);
        let inside_padding = (drop[0] + 1.0, drop[1] + 1.0);
        for step in 1..=8 {
            let f = step as f32 / 8.0;
            rt.pointer_move(
                start.0 + (inside_padding.0 - start.0) * f,
                start.1 + (inside_padding.1 - start.1) * f,
            );
            rt.frame(1.0 / 60.0);
            assert_eq!(
                rt.state.open_menu,
                Some(MenuKind::File),
                "moving into dropdown padding must not close menu (step {step})"
            );
        }
        // Hovering outside the open dropdown/backdrop closes the menu.
        let (sx, sy) = rt.find("search-input").expect("search input");
        rt.pointer_move(sx, sy);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, None, "hover outside should close menu");
        assert!(rt.find("menu-dropdown").is_none());

        // Hovering another menu-bar label still switches menus without closing.
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        let (ex, ey) = rt.find("menu-edit").expect("edit menu");
        rt.pointer_move(ex, ey);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::Edit));
        let edit_rect = rt.presented("menu-edit").unwrap().0;
        let drop_rect = rt.presented("menu-dropdown").unwrap().0;
        assert!((drop_rect[0] - edit_rect[0]).abs() <= 2.0);
        press(&mut rt, Key::Escape, Mods::default());
    }

    #[test]
    fn menu_actions_update_state_and_filters_work_in_the_ui() {
        let mut state = SearchState::init();
        state.open_menu = Some(MenuKind::File);
        state.apply_menu_action(MenuAction::OpenSettings);
        assert!(state.settings_open);
        state.apply_menu_action(MenuAction::ToggleCase);
        assert!(state.case_sensitive);
        state.apply_menu_action(MenuAction::ToggleRegex);
        assert!(state.regex_mode);
        state.apply_menu_action(MenuAction::ToggleFuzzy);
        assert!(state.fuzzy_mode);
        state.apply_menu_action(MenuAction::TogglePath);
        assert!(state.path_scope);
        state.input.text = "report".to_owned();
        state.apply_menu_action(MenuAction::BookmarkCurrent);
        assert_eq!(state.bookmarks, vec!["report".to_owned()]);
        state.apply_menu_action(MenuAction::ClearBookmarks);
        assert!(state.bookmarks.is_empty());
        state.history.push("old".to_owned());
        state.apply_menu_action(MenuAction::ClearSearch);
        assert!(state.input.text.is_empty());
        state.apply_menu_action(MenuAction::Shortcuts);
        assert!(
            state
                .info
                .as_ref()
                .is_some_and(|(title, _)| title.contains("shortcuts"))
        );
        state.apply_menu_action(MenuAction::About);
        assert!(
            state
                .info
                .as_ref()
                .is_some_and(|(title, _)| title.contains("About"))
        );
        state.apply_menu_action(MenuAction::RescanAll);
        state.apply_menu_action(MenuAction::RebuildCache);
        assert!(state.rebuild_requested);
        state.apply_menu_action(MenuAction::ClearHistory);
        assert!(state.history.is_empty());
        state.apply_menu_action(MenuAction::OpenConfig);
        state.apply_menu_action(MenuAction::RevealCache);
        state.apply_menu_action(MenuAction::RevealSelected);
        state.apply_menu_action(MenuAction::CopySelectedPath);
        state.apply_menu_action(MenuAction::CopySelectedName);
        state.apply_menu_action(MenuAction::Quit);
        assert!(state.pending_quit);

        // Filtering through the UI search path.
        let mut rt = headless();
        rt.frame(0.0);
        focus_input(&mut rt);
        type_text(&mut rt, "ext:rs size:>1M");
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && !rt.state.rows.is_empty()
        }));
        assert!(
            rt.state
                .rows
                .iter()
                .all(|r| r.name.ends_with(".rs") && r.size > 1_000_000)
        );
        assert!(rt.state.error.is_none());
    }

    #[test]
    fn settings_supports_multiple_roots_add_remove_and_policies() {
        let mut rt = headless();
        rt.frame(0.0);
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "menu-settings");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.settings_open);
        click(&mut rt, "settings-add-root");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.roots.len(), 2);
        // Fill the second root path.
        click(&mut rt, "settings-root-path-1");
        rt.key(KeyEvent {
            key: Key::Text("/tmp/second-root".to_owned()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        // Toggle policies on the second root. Follow-symlinks is disabled
        // (reserved) and must stay unchanged when clicked.
        click(&mut rt, "settings-cross-mounts-1");
        click(&mut rt, "settings-include-hidden-1");
        click(&mut rt, "settings-follow-symlinks-1");
        rt.frame(1.0 / 60.0);
        // Edit exclusions and interval fields through the Options edit buffer
        // (the same path the Folders page UI writes) to validate parsing.
        rt.state.settings.roots[1].exclusions.text = "~/.cache/**; **/lost+found".to_owned();
        rt.state
            .options
            .edits
            .get_mut("reconcile_interval")
            .unwrap()
            .text = "120".to_owned();
        let built = rt.state.build_config_from_settings().unwrap();
        assert_eq!(built.roots.len(), 2);
        assert_eq!(built.roots[1].raw_path().unwrap(), b"/tmp/second-root");
        assert!(built.roots[1].cross_mounts);
        assert!(!built.roots[1].follow_symlinks);
        assert_eq!(built.reconcile_interval_secs, 120);
        // Save and verify state updates.
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert_eq!(rt.state.config.roots.len(), 2);
        // Removing one root from the settings panel works.
        rt.update(|s: &mut SearchState, _tx| s.open_settings());
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-remove-root-1");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.roots.len(), 1);
    }

    fn press(rt: &mut rune::Runtime<SearchState>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(1.0 / 60.0);
    }

    fn cmd_mods() -> Mods {
        Mods::CMD
    }

    fn load_demo_rows(rt: &mut rune::Runtime<SearchState>) {
        focus_input(rt);
        type_text(rt, "report");
        assert!(pump_until(rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && !rt.state.status.starts_with("Searching")
        }));
    }

    fn override_rows(rt: &mut rune::Runtime<SearchState>, rows: Vec<Row>) {
        let len = rows.len();
        rt.update(move |s: &mut SearchState, _tx| {
            // Cancel any in-flight demo query so a late response cannot replace
            // the synthetic rows mid-assertion.
            let _ = s.latest.take();
            s.last_request_key = s.request_key();
            s.last_requested_version = s.backend.snapshot_version();
            s.last_request_instant = Instant::now();
            s.rows = rows;
            s.total_matches = len;
            s.total_size = None;
            s.error = None;
            s.selected_row = None;
            s.selected_rows.clear();
        });
        rt.frame(1.0 / 60.0);
    }

    fn file_row(path: &Path) -> Row {
        use std::os::unix::ffi::OsStrExt as _;
        let raw = path.as_os_str().as_bytes().to_vec();
        let name = path
            .file_name()
            .map(|n| n.as_bytes().to_vec())
            .unwrap_or_default();
        Row {
            name: escape_bytes(&name),
            path: escape_bytes(&raw),
            raw_path: raw,
            size: 12,
            kind: if path.is_dir() {
                FileKind::Dir
            } else {
                FileKind::File
            },
            mtime: None,
            ctime: None,
            btime: None,
            atime: None,
            mode: None,
        }
    }

    #[test]
    fn menu_registry_has_full_structure_and_dynamic_state() {
        let mut state = SearchState::init();
        let file = commands::build_menu(&state, MenuKind::File);
        for key in [
            "menu-new-window",
            "menu-open-file-list",
            "menu-close-file-list",
            "menu-close",
            "menu-export",
            "menu-settings",
            "menu-quit",
        ] {
            assert!(find_entry(&file, &[key]).is_some(), "missing file {key}");
        }
        match find_entry(&file, &["menu-new-window"]).unwrap() {
            MenuEntry::Item(item) => {
                assert_eq!(item.shortcut.as_deref(), Some("Ctrl+N"));
                assert!(item.enabled);
            }
            _ => panic!("item"),
        }
        match find_entry(&file, &["menu-close-file-list"]).unwrap() {
            MenuEntry::Item(item) => {
                assert!(!item.enabled);
                assert!(item.disabled_reason.is_some());
            }
            _ => panic!("item"),
        }
        let view = commands::build_menu(&state, MenuKind::View);
        for path in [
            &["menu-view-filters", "filter-everything"][..],
            &["menu-view-filters", "filter-audio"][..],
            &["menu-view-filters", "filter-folder"][..],
            &["menu-sort-by", "menu-sort-size"][..],
            &["menu-sort-by", "menu-sort-ascending"][..],
            &["menu-zoom", "menu-zoom-150"][..],
            &["menu-window-size", "menu-window-small"][..],
            &["menu-go-to", "menu-go-to-path"][..],
            &["menu-on-top", "menu-on-top-never"][..],
        ] {
            assert!(find_entry(&view, path).is_some(), "missing view {path:?}");
        }
        let search = commands::build_menu(&state, MenuKind::Search);
        for key in [
            "toggle-case",
            "toggle-whole-word",
            "toggle-path",
            "toggle-diacritics",
            "toggle-regex",
            "toggle-fuzzy",
            "menu-advanced-search",
            "menu-add-filter",
            "menu-organize-filters",
            "filter-everything",
            "filter-folder",
        ] {
            assert!(
                find_entry(&search, &[key]).is_some(),
                "missing search {key}"
            );
        }
        match find_entry(&search, &["toggle-case"]).unwrap() {
            MenuEntry::Item(item) => {
                assert!(!item.checked);
                assert_eq!(item.shortcut.as_deref(), Some("Ctrl+I"));
            }
            _ => panic!("item"),
        }
        state.case_sensitive = true;
        let search = commands::build_menu(&state, MenuKind::Search);
        match find_entry(&search, &["toggle-case"]).unwrap() {
            MenuEntry::Item(item) => assert!(item.checked),
            _ => panic!("item"),
        }
        // Dynamic filter list includes custom filters.
        state.config.filters.push(FilterConfig {
            name: "Rust Files".to_owned(),
            query: "ext:rs".to_owned(),
            builtin: false,
            shortcut: String::new(),
        });
        let view = commands::build_menu(&state, MenuKind::View);
        assert!(find_entry(&view, &["menu-view-filters", "filter-rust-files"]).is_some());

        let index = commands::build_menu(&state, MenuKind::Index);
        for key in [
            "menu-index-add-root",
            "menu-index-rescan",
            "menu-index-rebuild",
            "menu-index-mounts",
            "menu-index-checkpoint",
            "menu-index-settings",
        ] {
            assert!(find_entry(&index, &[key]).is_some(), "missing index {key}");
        }
        let tools = commands::build_menu(&state, MenuKind::Tools);
        for key in ["menu-connect-etp", "menu-start-http"] {
            match find_entry(&tools, &[key]).unwrap() {
                MenuEntry::Item(item) => {
                    assert!(!item.enabled);
                    assert!(item.help.contains("Not available"));
                }
                _ => panic!("item"),
            }
        }
        for (kind, expected) in [
            (MenuKind::Edit, "menu-edit-advanced"),
            (MenuKind::History, "menu-history-options"),
            (MenuKind::Bookmarks, "menu-bookmarks-organize"),
            (MenuKind::Help, "menu-about"),
        ] {
            let menu = commands::build_menu(&state, kind);
            assert!(
                find_entry(&menu, &[expected]).is_some(),
                "missing {expected}"
            );
        }
        let edit = commands::build_menu(&state, MenuKind::Edit);
        for key in [
            "menu-copy-name",
            "menu-copy-path",
            "menu-copy-json",
            "menu-copy-uri-list",
        ] {
            match find_entry(&edit, &["menu-edit-advanced", key]).unwrap() {
                MenuEntry::Item(item) => assert!(!item.enabled),
                _ => panic!("item"),
            }
        }
    }

    #[test]
    fn nested_submenus_keyboard_navigation_and_help_line() {
        let mut rt = headless();
        rt.frame(0.0);
        click(&mut rt, "menu-view");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("menu-help-bar").is_some());
        assert_eq!(rt.state.menu_help, menu_description(MenuKind::View));
        click(&mut rt, "menu-sort-by");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("menu-submenu-0").is_some());
        assert!(rt.find("menu-sort-size").is_some());
        click(&mut rt, "menu-sort-size");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.sort_key, SortKey::Size);
        assert!(rt.state.open_menu.is_none());

        // Keyboard: Right opens submenu, Down moves, Enter invokes.
        click(&mut rt, "menu-view");
        rt.frame(1.0 / 60.0);
        let view = commands::build_menu(&rt.state, MenuKind::View);
        let sort_index = view
            .iter()
            .position(|entry| matches!(entry, MenuEntry::Item(item) if item.key == "menu-sort-by"))
            .unwrap();
        let sort_help = match &view[sort_index] {
            MenuEntry::Item(item) => item.help.clone(),
            _ => String::new(),
        };
        rt.update(|s: &mut SearchState, _tx| {
            s.focus_main_menu_item(vec![sort_index], sort_help.clone());
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.menu_help.contains("sort"));
        press(&mut rt, Key::Right, Mods::default());
        assert_eq!(rt.state.menu_path.len(), 2);
        assert!(rt.find("menu-submenu-0").is_some());
        press(&mut rt, Key::Down, Mods::default());
        press(&mut rt, Key::Enter, Mods::default());
        assert_eq!(rt.state.sort_key, SortKey::Path);
        assert!(rt.state.open_menu.is_none());

        // Escape closes one level at a time.
        click(&mut rt, "menu-view");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Down, Mods::default());
        assert_eq!(rt.state.menu_path.len(), 1);
        press(&mut rt, Key::Right, Mods::default());
        assert_eq!(rt.state.menu_path.len(), 2);
        assert!(rt.find("menu-submenu-0").is_some());
        press(&mut rt, Key::Escape, Mods::default());
        assert_eq!(rt.state.open_menu, Some(MenuKind::View));
        assert_eq!(rt.state.menu_path.len(), 1);
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.open_menu.is_none());

        // Hovering another menu label while open switches menus.
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        let (x, y) = rt.find("menu-edit").unwrap();
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_menu, Some(MenuKind::Edit));

        // Toggling a checked item updates the menu state and help line.
        click(&mut rt, "menu-search");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "toggle-whole-word");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.whole_word);
        click(&mut rt, "menu-search");
        rt.frame(1.0 / 60.0);
        let search = commands::build_menu(&rt.state, MenuKind::Search);
        match find_entry(&search, &["toggle-whole-word"]).unwrap() {
            MenuEntry::Item(item) => {
                assert!(item.checked);
                assert_eq!(item.shortcut.as_deref(), Some("Ctrl+B"));
            }
            _ => panic!("item"),
        }
        press(&mut rt, Key::Escape, Mods::default());
    }

    #[test]
    fn options_dialog_renders_every_page_and_applies_cancel_restores() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::OpenOptions));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.settings_open);
        assert!(rt.find("settings-panel").is_some());
        assert_eq!(rt.state.options.page, OptionsPage::Folders);
        assert!(rt.find("settings-add-root").is_some());

        let pages: &[(&str, &str)] = &[
            ("ui", "options-ui-run-background"),
            ("home", "home-match-case-trigger"),
            ("search", "options-search-fast-ascii"),
            ("results", "options-results-hide-empty"),
            ("view", "options-view-alternate-rows"),
            ("context-menu", "options-context-open-trigger"),
            ("fonts-colors", "options-edit-font_family"),
            ("keyboard", "options-shortcut-add"),
            ("history", "options-history-enable-search"),
            ("indexes", "options-indexes-date-accessed"),
            ("mounts", "options-mounts-refresh"),
            ("filesystems", "options-filesystems-refresh"),
            ("folders", "settings-add-root"),
            ("file-lists", "options-file-list-add"),
            ("exclude", "options-exclude-hidden"),
        ];
        for (id, key) in pages {
            click(&mut rt, &format!("options-nav-{id}"));
            rt.frame(1.0 / 60.0);
            assert!(rt.find("options-page-title").is_some(), "page {id}");
            assert!(rt.find(key).is_some(), "page {id} missing {key}");
        }
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.options.mounts_loaded || rt.state.options.mounts_error.is_some()
        }));
        click(&mut rt, "options-nav-mounts");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-mounts-header").is_some());
        if rt.state.options.mounts_error.is_none() {
            assert!(
                !rt.state.mounts.is_empty(),
                "mounts should be populated on Linux"
            );
        }

        // Toggle and Apply (keeps dialog open and preserves the page).
        click(&mut rt, "options-nav-ui");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.ui.run_in_background);
        click(&mut rt, "options-ui-run-background");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.options.draft.ui.run_in_background);
        assert!(rt.state.options.dirty);
        assert!(rt.find("options-dirty").is_some());
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving && !rt.state.options.dirty
        }));
        assert!(rt.state.settings_open, "Apply keeps the dialog open");
        assert_eq!(rt.state.options.page, OptionsPage::Ui);
        assert!(!rt.state.config.ui.run_in_background);
        // Toggle back and OK (closes dialog).
        click(&mut rt, "options-ui-run-background");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert!(rt.state.config.ui.run_in_background);

        // Cancel discards edits; Restore Defaults resets the current page.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::View));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-view-alternate-rows");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.view.alternate_row_color);
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.settings_open);
        assert!(!rt.state.config.view.alternate_row_color);

        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::View));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-view-alternate-rows");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.view.alternate_row_color);
        click(&mut rt, "options-restore");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.options.draft.view.alternate_row_color);
        assert!(rt.state.options.message.is_some());

        // Validation errors are shown inline and prevent save.
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("zoom").unwrap().text = "999".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.options.error.is_some()
        }));
        assert!(rt.state.options.error.as_deref().unwrap().contains("Zoom"));
        assert!(rt.state.settings_open);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("zoom").unwrap().text = "125".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert_eq!(rt.state.config.view.zoom_percent, 125);

        // Exclude page edits persist through Apply.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Exclude));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-exclude-hidden");
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("exclude_folders").unwrap().text =
                "~/.cache/**\n/tmp/skipme".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert!(rt.state.config.exclude.exclude_hidden);
        assert_eq!(
            rt.state.config.exclude.folders,
            vec!["~/.cache/**".to_owned(), "/tmp/skipme".to_owned()]
        );
    }

    #[test]
    fn copy_and_cut_publish_file_clipboard_entries_for_desktop_apps() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("alpha file.txt");
        let folder = temp.path().join("beta");
        std::fs::write(&file, b"alpha").unwrap();
        std::fs::create_dir(&folder).unwrap();

        let mut rt = headless();
        rt.frame(0.0);
        override_rows(&mut rt, vec![file_row(&file), file_row(&folder)]);
        rt.update(|s: &mut SearchState, _tx| {
            s.select_row(0, false, false);
            s.select_row(1, true, false);
            s.open_context_menu(Some(0), 120.0, 120.0);
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "context-copy");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.context_menu.is_none());
        assert!(rt.state.pending_copy.is_none(), "poll drained rich copy");
        assert_eq!(rt.state.status, "Copied 2 item(s)");
        assert_eq!(
            rt.state.clipboard_files.as_deref(),
            Some(&[file.clone(), folder.clone()][..])
        );

        let write = rt.take_copy_request().expect("file copy request");
        let content = write.content();
        assert_eq!(content.files(), &[file.clone(), folder.clone()][..]);
        let expected_text = format!("{}\n{}", rt.state.rows[0].path, rt.state.rows[1].path);
        assert_eq!(content.text(), expected_text);
        let uri_file = platform::file_uri(file.as_os_str().as_bytes());
        let uri_folder = platform::file_uri(folder.as_os_str().as_bytes());
        let gnome = String::from_utf8(
            content
                .custom_type("x-special/gnome-copied-files")
                .expect("GNOME file clipboard marker")
                .to_vec(),
        )
        .unwrap();
        assert_eq!(gnome, format!("copy\n{uri_file}\n{uri_folder}"));
        assert_eq!(content.custom_type("application/x-kde-cutselection"), None);
        let offer = rune::ClipboardOffer::from_content(content);
        let formats = offer.formats();
        assert!(formats.contains(&"x-special/gnome-copied-files"));
        assert!(formats.contains(&"text/uri-list"));
        let uri_list = offer.resolve("text/uri-list").expect("text/uri-list");
        assert_eq!(
            String::from_utf8(uri_list).unwrap(),
            format!("{uri_file}\r\n{uri_folder}\r\n")
        );

        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::Cut));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.pending_copy.is_none(), "poll drained cut");
        assert!(rt.state.clipboard_cut);
        assert_eq!(rt.state.status, "Cut 2 item(s)");
        let write = rt.take_copy_request().expect("cut request");
        let content = write.content();
        assert_eq!(content.files(), &[file.clone(), folder.clone()][..]);
        let gnome = String::from_utf8(
            content
                .custom_type("x-special/gnome-copied-files")
                .expect("GNOME cut marker")
                .to_vec(),
        )
        .unwrap();
        assert_eq!(gnome, format!("cut\n{uri_file}\n{uri_folder}"));
        assert_eq!(
            content.custom_type("application/x-kde-cutselection"),
            Some(b"1".as_slice())
        );

        // Copy Path remains a text-only command.
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::CopyPath));
        rt.frame(1.0 / 60.0);
        let write = rt.take_copy_request().expect("path copy request");
        assert!(write.content().files().is_empty());
        assert_eq!(write.content().text(), expected_text);
    }

    #[test]
    fn dragging_results_out_carries_selected_or_pressed_files_with_raw_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let temp = tempfile::tempdir().unwrap();
        let plain = temp.path().join("drag me.txt");
        std::fs::write(&plain, b"alpha").unwrap();
        let mut raw = temp.path().as_os_str().as_bytes().to_vec();
        raw.extend_from_slice(b"/non-utf8-\xff.bin");
        let weird = PathBuf::from(OsString::from_vec(raw));
        std::fs::write(&weird, b"omega").unwrap();

        let mut rt = headless();
        rt.frame(0.0);
        rt.set_os_drag(true);
        override_rows(&mut rt, vec![file_row(&plain), file_row(&weird)]);
        rt.update(|s: &mut SearchState, _tx| {
            s.select_row(0, false, false);
            s.select_row(1, true, false);
        });
        rt.frame(1.0 / 60.0);

        // Details row: dragging a selected row carries the whole selection.
        let expected_text = format!("{}\n{}", rt.state.rows[0].path, rt.state.rows[1].path);
        let (x, y) = rt.find("row-name-0").expect("first result row");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 16.0, y);
        let start = rt.take_drag_out().expect("details row drag-out");
        assert_eq!(start.item.paths(), &[plain.clone(), weird.clone()][..]);
        assert_eq!(start.item.plain_text(), Some(expected_text.as_str()));
        assert_eq!(start.item.png_data(), None);
        rt.pointer_up(x + 16.0, y);
        rt.frame(1.0 / 60.0);

        // Thumbnail tile: dragging an unselected tile carries only that item.
        rt.update(|s: &mut SearchState, _tx| {
            s.view_mode = ViewMode::LargeThumbnails;
            s.select_single(1);
        });
        rt.frame(1.0 / 60.0);
        let (tx, ty) = rt.find("tile-0").expect("first thumbnail tile");
        rt.pointer_move(tx, ty);
        rt.pointer_down(tx, ty);
        rt.pointer_move(tx + 16.0, ty);
        let start = rt.take_drag_out().expect("thumbnail tile drag-out");
        assert_eq!(start.item.paths(), &[plain.clone()][..]);
        rt.pointer_up(tx + 16.0, ty);
        rt.frame(1.0 / 60.0);

        // Preview pane visual: dragging it carries the focused file.
        rt.update(|s: &mut SearchState, _tx| {
            s.view_mode = ViewMode::Details;
            s.show_preview = true;
            s.select_single(0);
        });
        rt.frame(1.0 / 60.0);
        let (px, py) = rt.find("preview-image").expect("preview visual");
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_move(px + 16.0, py);
        let start = rt.take_drag_out().expect("preview drag-out");
        assert_eq!(start.item.paths(), &[plain.clone()][..]);
        rt.pointer_up(px + 16.0, py);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn update_settings_page_applies_update_options() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Updates));
        rt.frame(1.0 / 60.0);
        for key in [
            "options-updates-startup",
            "options-updates-auto",
            "options-updates-status",
            "options-updates-check",
            "options-updates-note",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        assert!(rt.state.options.draft.updates.check_on_startup);
        assert!(!rt.state.options.draft.updates.auto_update);
        click(&mut rt, "options-updates-auto");
        click(&mut rt, "options-updates-startup");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.updates.auto_update);
        assert!(!rt.state.options.draft.updates.check_on_startup);
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving && rt.state.config.updates.auto_update
        }));
        assert!(rt.state.config.updates.auto_update);
        assert!(!rt.state.config.updates.check_on_startup);
    }

    #[test]
    fn github_update_check_prompts_and_auto_updates_appimage() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let api_json = temp.path().join("release.json");
        std::fs::write(
            &api_json,
            r#"{
                "tag_name": "v0.2.0",
                "name": "LeapSearch v0.2.0",
                "html_url": "https://github.com/yehoshu1/leapsearch/releases/tag/v0.2.0",
                "body": "Release notes",
                "prerelease": false,
                "draft": false,
                "assets": [
                    {"name": "LeapSearch-0.2.0-x86_64.AppImage", "browser_download_url": "https://github.com/yehoshu1/leapsearch/releases/download/v0.2.0/LeapSearch-0.2.0-x86_64.AppImage", "size": 10},
                    {"name": "SHA256SUMS", "browser_download_url": "https://github.com/yehoshu1/leapsearch/releases/download/v0.2.0/SHA256SUMS", "size": 10}
                ]
            }"#,
        )
        .unwrap();
        let new_appimage = temp.path().join("new.AppImage");
        std::fs::write(&new_appimage, b"new appimage").unwrap();
        let digest = {
            let output = std::process::Command::new("sha256sum")
                .arg(&new_appimage)
                .output()
                .unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        };
        let sums = temp.path().join("SHA256SUMS");
        std::fs::write(
            &sums,
            format!("{digest}  LeapSearch-0.2.0-x86_64.AppImage\n"),
        )
        .unwrap();
        let curl = temp.path().join("fake-curl");
        std::fs::write(
            &curl,
            format!(
                "#!/bin/sh\nout=''\nlast=''\nwhile [ $# -gt 0 ]; do\n  last=\"$1\"\n  if [ \"$1\" = '-o' ]; then shift; out=\"$1\"; fi\n  shift\ndone\ncase \"$last\" in\n  https://api.github.com/repos/yehoshu1/leapsearch/releases/latest) cat '{}' ;;\n  */SHA256SUMS) cp '{}' \"$out\" ;;\n  *.AppImage) cp '{}' \"$out\" ;;\n  *) exit 22 ;;\nesac\n",
                api_json.display(),
                sums.display(),
                new_appimage.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let curl_program = curl.to_string_lossy().into_owned();

        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.update_tools.curl_program = curl_program.clone();
            s.request_update_check();
        });
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.update_checking()
                && matches!(rt.state.update_status, UpdateStatus::Available { .. })
        }));
        match &rt.state.dialog {
            Some(OverlayDialog::UpdateAvailable {
                version,
                can_install,
                installing,
                error,
            }) => {
                assert_eq!(version, "0.2.0");
                assert!(!can_install, "test binary is a manual/unowned install");
                assert!(!installing);
                assert!(error.is_none());
            }
            _ => panic!("update prompt should open"),
        }
        assert!(rt.find("dialog-update-install").is_some());
        assert!(rt.find("dialog-update-later").is_some());
        assert!(rt.find("dialog-update-release").is_some());
        click(&mut rt, "dialog-update-later");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.dialog.is_none());
        assert_eq!(rt.state.status, "Update available: v0.2.0");
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Updates));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-updates-status").is_some());
        assert!(rt.find("options-updates-install").is_some());
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.settings_open);

        // With auto-update enabled and an AppImage channel, the verified asset replaces
        // the AppImage in place without prompting.
        let target = temp.path().join("LeapSearch-0.1.1-x86_64.AppImage");
        std::fs::write(&target, b"old appimage").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        rt.update(|s: &mut SearchState, _tx| {
            s.config.updates.auto_update = true;
            s.update_channel_override = Some(InstallChannel::AppImage {
                path: target.clone(),
            });
            s.request_update_check();
        });
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.update_checking()
                && !rt.state.update_installing()
                && std::fs::read(&target).is_ok_and(|bytes| bytes == b"new appimage")
        }));
        assert_eq!(std::fs::read(&target).unwrap(), b"new appimage");
        assert!(rt.state.dialog.is_none());
        assert!(
            rt.state
                .update_detail
                .as_deref()
                .is_some_and(|d| d.contains("Updated AppImage"))
        );
    }

    #[test]
    fn context_menu_and_multi_selection_apply_visibility_and_clipboard() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        assert!(rt.state.rows.len() >= 3);
        rt.update(|s: &mut SearchState, _tx| {
            s.select_row(0, false, false);
            s.select_row(2, true, false);
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_count(), 2);
        assert!(rt.state.selected_rows.contains(&2));
        click(&mut rt, "table-header");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Command('a'), cmd_mods());
        assert_eq!(rt.state.selected_rows.len(), rt.state.rows.len());
        rt.update(|s: &mut SearchState, _tx| s.invert_selection());
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_count(), 0);

        // Right-click opens a context menu with Linux-adapted entries only.
        let (x, y) = rt.find(&rt.state.rows[0].path).unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.context_menu.is_some());
        assert!(rt.find("context-menu-panel").is_some());
        let entries = rt.state.context_menu.as_ref().unwrap().entries.clone();
        for key in [
            "context-open",
            "context-open-path",
            "context-open-containing",
            "context-open-with",
            "context-copy-name",
            "context-copy-path",
            "context-copy-to-folder",
            "context-rename",
            "context-delete",
            "context-properties",
        ] {
            assert!(find_entry(&entries, &[key]).is_some(), "missing {key}");
        }
        let all_labels: Vec<String> = entries
            .iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item(item) => Some(item.label.clone()),
                _ => None,
            })
            .collect();
        for forbidden in [
            "Pin to Start",
            "Scan with Microsoft Defender",
            "Give access to",
            "Restore previous versions",
            "Include in library",
            "Cast to Device",
        ] {
            assert!(
                !all_labels.iter().any(|label| label.contains(forbidden)),
                "Windows-only entry leaked: {forbidden}"
            );
        }

        // Copy Path writes both clipboard text and file URIs.
        rt.update(|s: &mut SearchState, _tx| {
            s.select_row(0, false, false);
            s.select_row(1, true, false);
        });
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| s.open_context_menu(Some(0), 120.0, 120.0));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "context-copy-path");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.context_menu.is_none());
        assert_eq!(rt.state.status, "Copied path");
        assert!(
            rt.state
                .clipboard_files
                .as_ref()
                .is_some_and(|f| f.len() == 2)
        );
        rt.state.select_single(0);
        rt.update(|s: &mut SearchState, _tx| s.copy_selected_text(CopyKind::UriList));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.pending_copy.is_none(), "poll drained pending copy");

        // Visibility policy: hide and Shift-only entries.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.context_menu.items = vec![
                leapsearch_app::config::ContextMenuItemConfig {
                    id: "copy_name".to_owned(),
                    visibility: ContextMenuVisibility::Hide,
                    command: String::new(),
                },
                leapsearch_app::config::ContextMenuItemConfig {
                    id: "copy_path".to_owned(),
                    visibility: ContextMenuVisibility::ShiftOnly,
                    command: String::new(),
                },
            ];
            s.shift_held = false;
            s.open_context_menu(Some(0), 120.0, 120.0);
        });
        rt.frame(1.0 / 60.0);
        let entries = rt.state.context_menu.as_ref().unwrap().entries.clone();
        assert!(find_entry(&entries, &["context-copy-name"]).is_none());
        assert!(find_entry(&entries, &["context-copy-path"]).is_none());
        rt.update(|s: &mut SearchState, _tx| {
            s.shift_held = true;
            s.open_context_menu(Some(0), 120.0, 120.0);
        });
        rt.frame(1.0 / 60.0);
        let entries = rt.state.context_menu.as_ref().unwrap().entries.clone();
        assert!(find_entry(&entries, &["context-copy-path"]).is_some());
        assert!(find_entry(&entries, &["context-copy-name"]).is_none());

        // Custom command entry is shown and argv is launched without a shell.
        rt.update(|s: &mut SearchState, _tx| {
            s.config
                .context_menu
                .custom
                .push(leapsearch_app::config::CustomContextCommand {
                    id: "custom-1".to_owned(),
                    label: "Echo".to_owned(),
                    command: "/bin/true %p".to_owned(),
                    visibility: ContextMenuVisibility::Show,
                });
            s.open_context_menu(Some(0), 120.0, 120.0);
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "context-custom-0");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Launched custom command")
        }));
        assert!(rt.state.error.is_none());
    }

    #[test]
    fn file_operations_work_with_real_fixtures_and_fake_adapters() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("hello.txt");
        std::fs::write(&original, b"hello").unwrap();
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let config =
            AppConfig::default_with_home(temp.path().as_os_str().as_encoded_bytes()).unwrap();
        let state = SearchState::with_backend(
            demo_backend(5),
            config,
            None,
            None,
            temp.path().as_os_str().as_encoded_bytes().to_vec(),
            false,
        );
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.rows.is_empty()
        }));
        override_rows(&mut rt, vec![file_row(&original), file_row(&folder)]);

        // Rename: validation rejects bad names, valid name renames on disk.
        rt.update(|s: &mut SearchState, _tx| {
            s.select_single(0);
            s.invoke_command(CommandId::RenameSelected);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("rename-input").is_some());
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Rename { edit, .. }) = &mut s.dialog {
                edit.text = "bad/name".to_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "rename-submit");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.dialog.is_some());
        match &rt.state.dialog {
            Some(OverlayDialog::Rename { error, .. }) => {
                assert!(error.as_deref().is_some_and(|e| e.contains("invalid")));
            }
            _ => panic!("rename dialog should stay open"),
        }
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Rename { edit, error, .. }) = &mut s.dialog {
                edit.text = "renamed.txt".to_owned();
                *error = None;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "rename-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Renamed")
        }));
        let renamed = folder.parent().unwrap().join("renamed.txt");
        assert!(renamed.exists());
        assert!(!original.exists());
        override_rows(&mut rt, vec![file_row(&renamed)]);

        // Properties are read off-thread.
        rt.update(|s: &mut SearchState, _tx| {
            s.select_single(0);
            s.invoke_command(CommandId::Properties);
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            matches!(
                &rt.state.dialog,
                Some(OverlayDialog::Properties { loading: false, .. })
            )
        }));
        match &rt.state.dialog {
            Some(OverlayDialog::Properties { lines, .. }) => {
                let joined = lines.join("\n");
                assert!(joined.contains("Path:"), "{joined}");
                assert!(joined.contains("Mode:"), "{joined}");
                assert!(joined.contains("Owner:"), "{joined}");
            }
            _ => panic!("properties dialog"),
        }
        click(&mut rt, "dialog-close");
        rt.frame(1.0 / 60.0);

        // Copy to Folder and Move to Folder.
        let dest_copy = temp.path().join("dest-copy");
        let dest_move = temp.path().join("dest-move");
        std::fs::create_dir(&dest_copy).unwrap();
        std::fs::create_dir(&dest_move).unwrap();
        rt.update(|s: &mut SearchState, _tx| {
            s.select_single(0);
            s.invoke_command(CommandId::CopyToFolder);
        });
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Destination { path, .. }) = &mut s.dialog {
                path.text = dest_copy.to_string_lossy().into_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "destination-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Copied")
        }));
        assert!(dest_copy.join("renamed.txt").exists());
        rt.update(|s: &mut SearchState, _tx| {
            s.select_single(0);
            s.invoke_command(CommandId::MoveToFolder);
        });
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Destination { path, .. }) = &mut s.dialog {
                path.text = dest_move.to_string_lossy().into_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "destination-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Moved")
        }));
        assert!(dest_move.join("renamed.txt").exists());
        assert!(!renamed.exists());

        // Paste into selected folder.
        rt.update(|s: &mut SearchState, _tx| {
            s.rows = vec![file_row(&folder)];
            s.total_matches = 1;
            s.selected_row = None;
            s.selected_rows.clear();
            s.clipboard_files = Some(vec![dest_move.join("renamed.txt")]);
            s.clipboard_cut = false;
            s.select_single(0);
            s.invoke_command(CommandId::Paste);
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Copied")
        }));
        assert!(folder.join("renamed.txt").exists());

        // Create Link Here.
        let link_source = dest_copy.join("renamed.txt");
        rt.update(move |s: &mut SearchState, _tx| {
            s.rows = vec![file_row(&link_source)];
            s.total_matches = 1;
            s.selected_row = None;
            s.selected_rows.clear();
            s.select_single(0);
            s.invoke_command(CommandId::CreateLink);
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Created link")
        }));
        let link_path = dest_copy.join("renamed.txt link");
        assert!(link_path.is_symlink());

        // Trash uses a fake gio program and honors argv without shell interpolation.
        let trash_target = temp.path().join("trash me.txt");
        std::fs::write(&trash_target, b"x").unwrap();
        let args_file = temp.path().join("gio-args.txt");
        let fake_gio = temp.path().join("fake-gio");
        std::fs::write(
            &fake_gio,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                args_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_gio, std::fs::Permissions::from_mode(0o755)).unwrap();
        let trash_target_for_state = trash_target.clone();
        rt.update(move |s: &mut SearchState, _tx| {
            s.desktop.gio_program = fake_gio.to_string_lossy().into_owned();
            s.rows = vec![file_row(&trash_target_for_state)];
            s.total_matches = 1;
            s.selected_row = None;
            s.selected_rows.clear();
            s.select_single(0);
            s.invoke_command(CommandId::TrashSelected);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("dialog-panel").is_some());
        click(&mut rt, "dialog-confirm");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.contains("trash")
        }));
        assert!(trash_target.exists(), "adapter must not delete directly");
        let recorded = std::fs::read_to_string(&args_file).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert!(lines.contains(&"trash"), "{recorded}");
        assert!(lines.contains(&"--"), "{recorded}");
        assert!(
            lines.contains(&trash_target.to_string_lossy().as_ref()),
            "{recorded}"
        );

        // Open With enumerates XDG desktop entries off-thread and launches argv.
        let apps = temp.path().join("applications");
        std::fs::create_dir(&apps).unwrap();
        std::fs::write(
            apps.join("viewer.desktop"),
            "[Desktop Entry]\nType=Application\nName=Test Viewer\nExec=/bin/true %f\nMimeType=image/png;\n",
        )
        .unwrap();
        let image = temp.path().join("pic.png");
        std::fs::write(&image, b"png").unwrap();
        rt.update(move |s: &mut SearchState, _tx| {
            s.desktop.desktop_dirs = vec![apps];
            s.open_with_apps.clear();
            s.open_with_requested = false;
            s.rows = vec![file_row(&image)];
            s.total_matches = 1;
            s.selected_row = None;
            s.selected_rows.clear();
            s.select_single(0);
            s.open_context_menu(Some(0), 120.0, 120.0);
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.open_with_apps.is_empty()
        }));
        rt.update(|s: &mut SearchState, _tx| s.launch_open_with(0));
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Opened with Test Viewer")
        }));
    }

    #[test]
    fn history_bookmarks_filters_advanced_filelists_and_export_persist() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let config = AppConfig::default_with_home(&home).unwrap();
        let state = SearchState::with_backend(
            demo_backend(4000),
            config.clone(),
            Some(config_path.clone()),
            None,
            home.clone(),
            false,
        );
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        // History is persisted to the private sidecar off-thread. Wait for the
        // entry itself so reading the sidecar cannot race the worker's finish.
        let history_file = leapsearch_app::userdata::history_path(temp.path());
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            let _ = rt;
            HistoryStore::load(&history_file)
                .search
                .iter()
                .any(|entry| entry.query == "report")
        }));
        let store = HistoryStore::load(&history_file);
        assert!(store.search.iter().any(|entry| entry.query == "report"));
        let reloaded = SearchState::with_backend(
            demo_backend(10),
            config.clone(),
            Some(config_path.clone()),
            None,
            home.clone(),
            false,
        );
        assert!(reloaded.history.iter().any(|q| q == "report"));

        // Clear history through the confirmation dialog.
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::ClearSearchHistory));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "dialog-confirm");
        assert!(rt.state.history.is_empty());
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            let _ = rt;
            HistoryStore::load(&leapsearch_app::userdata::history_path(temp.path()))
                .search
                .is_empty()
        }));

        // Bookmarks: add through dialog, persist in config, apply from menu.
        rt.state.input.text = "report".to_owned();
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::BookmarkCurrent));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("add-bookmark-name").is_some());
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::AddBookmark { name, .. }) = &mut s.dialog {
                name.text = "Reports".to_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "add-bookmark-save");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.bookmarks.len(), 1);
        assert_eq!(rt.state.config.bookmarks[0].name, "Reports");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            let _ = rt;
            std::fs::read_to_string(&config_path)
                .map(|text| text.contains("Reports"))
                .unwrap_or(false)
        }));
        click(&mut rt, "menu-bookmarks");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("bookmark-0").is_some());
        click(&mut rt, "bookmark-0");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.input.text, "report");
        // Organizer edits and removes bookmarks.
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::OrganizeBookmarks));
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Bookmarks { name, query, .. }) = &mut s.dialog {
                name.text = "Invoices".to_owned();
                query.text = "invoice".to_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "bookmark-save");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.bookmarks.len(), 2);
        click(&mut rt, "bookmark-remove-0");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.bookmarks.len(), 1);
        assert_eq!(rt.state.config.bookmarks[0].name, "Invoices");
        click(&mut rt, "dialog-close");
        rt.frame(1.0 / 60.0);

        // Filters: built-in Folder maps to kind:dir and can be reset.
        rt.state.input.text.clear();
        rt.update(|s: &mut SearchState, _tx| {
            s.apply_filter("Folder", "kind:dir");
            s.last_request_key = "\u{0}force".to_owned();
        });
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && rt.state.rows.iter().all(|r| r.kind == FileKind::Dir)
        }));
        assert_eq!(rt.state.active_filter.as_deref(), Some("Folder"));
        rt.update(|s: &mut SearchState, _tx| s.apply_filter("Everything", ""));
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.rows.iter().any(|r| r.kind == FileKind::File)
        }));

        // Custom filters: validation and persistence.
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::OrganizeFilters));
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Filters { name, query, .. }) = &mut s.dialog {
                name.text = "Rust".to_owned();
                query.text = "(".to_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "filter-save");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.config.filters.is_empty());
        match &rt.state.dialog {
            Some(OverlayDialog::Filters { error, .. }) => {
                assert!(error.as_deref().is_some_and(|e| e.contains("Invalid")));
            }
            _ => panic!("filters dialog"),
        }
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Filters { query, error, .. }) = &mut s.dialog {
                query.text = "ext:rs".to_owned();
                *error = None;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "filter-save");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.filters.len(), 1);
        click(&mut rt, "dialog-close");
        rt.frame(1.0 / 60.0);
        rt.state.input.text.clear();
        click(&mut rt, "menu-view");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "menu-view-filters");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("filter-rust").is_some());
        click(&mut rt, "filter-rust");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_filter.as_deref(), Some("Rust"));
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && rt.state.rows.iter().all(|r| r.name.ends_with(".rs"))
        }));
        rt.update(|s: &mut SearchState, _tx| s.apply_filter("Everything", ""));

        // Advanced search builds a standard query.
        rt.update(|s: &mut SearchState, _tx| {
            s.input.text.clear();
            s.invoke_command(CommandId::AdvancedSearch);
        });
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::AdvancedSearch { fields, .. }) = &mut s.dialog {
                fields.text.text = "report".to_owned();
                fields.ext.text = "rs".to_owned();
                fields.size.text = ">100K".to_owned();
                fields.match_path = true;
                fields.whole_word = true;
            }
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("advanced-preview").is_some());
        click(&mut rt, "advanced-submit");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.input.text.contains("ext:rs"),
            "{}",
            rt.state.input.text
        );
        assert!(
            rt.state.input.text.contains("path:report"),
            "{}",
            rt.state.input.text
        );
        assert!(rt.state.path_scope && rt.state.whole_word);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty()
                && rt
                    .state
                    .rows
                    .iter()
                    .all(|r| r.name.ends_with(".rs") && r.size > 100_000)
        }));

        // File list: open raw path list, search, close; reject .efu; editor saves.
        let list_path = temp.path().join("paths.txt");
        let mut list_bytes = Vec::new();
        list_bytes.extend_from_slice(
            b"/tmp/list-a.txt\n# comment\n\n/tmp/odd name.txt\n/tmp/b\xffad.txt\n",
        );
        std::fs::write(&list_path, &list_bytes).unwrap();
        rt.update(|s: &mut SearchState, _tx| {
            s.input.text.clear();
            s.invoke_command(CommandId::OpenFileList);
        });
        rt.frame(1.0 / 60.0);
        let list_path_for_dialog = list_path.clone();
        rt.update(move |s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::OpenFileList { path, .. }) = &mut s.dialog {
                path.text = list_path_for_dialog.to_string_lossy().into_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "open-file-list-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.active_file_list.is_some()
                && rt
                    .state
                    .active_file_list
                    .as_ref()
                    .is_some_and(|list| !list.entries.is_empty())
        }));
        assert_eq!(rt.state.rows.len(), 3);
        assert!(rt.state.rows.iter().any(|row| row.path.contains("\\xff")));
        assert!(rt.find("file-list-chip").is_some());
        rt.update(|s: &mut SearchState, _tx| {
            s.virtual_list_request = None;
            s.config.ui.select_search_on_click = false;
            s.input.text = "odd".to_owned();
            s.last_request_key = "\u{0}virtual-reload".to_owned();
        });
        focus_input(&mut rt);
        type_text(&mut rt, " ");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.input.text.trim() == "odd" && rt.state.rows.len() == 1
        }));
        assert!(rt.state.rows[0].name.contains("odd name"));
        // Editor loads current content and saves changes back off-thread.
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::EditFileList));
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            matches!(&rt.state.dialog, Some(OverlayDialog::FileListEditor { content, .. }) if content.text.contains("odd name"))
        }));
        rt.update(|s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::FileListEditor { content, .. }) = &mut s.dialog {
                if !content.text.ends_with('\n') {
                    content.text.push('\n');
                }
                content.text.push_str("/tmp/new-entry.txt\n");
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "file-list-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.active_file_list.as_ref().is_some_and(|list| {
                list.entries
                    .iter()
                    .any(|row| row.path == "/tmp/new-entry.txt")
            })
        }));
        assert!(
            std::fs::read_to_string(&list_path)
                .unwrap()
                .contains("/tmp/new-entry.txt")
        );
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::CloseFileList));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.active_file_list.is_none());

        // .efu is explicitly unsupported with a clear error.
        let efu = temp.path().join("list.efu");
        std::fs::write(&efu, b"EFU").unwrap();
        rt.update(move |s: &mut SearchState, _tx| {
            s.invoke_command(CommandId::OpenFileList);
            if let Some(OverlayDialog::OpenFileList { path, .. }) = &mut s.dialog {
                path.text = efu.to_string_lossy().into_owned();
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "open-file-list-submit");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.active_file_list.is_none());
        match &rt.state.dialog {
            Some(OverlayDialog::OpenFileList { error, .. }) => {
                assert!(error.as_deref().is_some_and(|e| e.contains(".efu")));
            }
            _ => panic!("open file list dialog should stay open with error"),
        }
        click(&mut rt, "dialog-cancel");
        rt.frame(1.0 / 60.0);

        // Export all matched results (not only the visible page) to CSV.
        rt.update(|s: &mut SearchState, _tx| {
            s.input.text = "report".to_owned();
            s.last_request_key = "\u{0}force".to_owned();
        });
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && rt.state.total_matches > rt.state.rows.len()
        }));
        let expected_total = rt.state.total_matches;
        let export_path = temp.path().join("export.csv");
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::Export));
        rt.frame(1.0 / 60.0);
        let export_path_for_dialog = export_path.clone();
        rt.update(move |s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Export { path, format, .. }) = &mut s.dialog {
                path.text = export_path_for_dialog.to_string_lossy().into_owned();
                *format = 1;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "export-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(15), |rt| {
            rt.state.status.starts_with("Exported")
        }));
        let csv = std::fs::read_to_string(&export_path).unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "Name,Path,Size,Date Modified,Date Created,Type");
        assert_eq!(lines.len(), expected_total + 1);
        assert!(lines[1].contains("report-"));
        click(&mut rt, "export-close");
        rt.frame(1.0 / 60.0);

        // Selected-only JSONL export.
        rt.update(|s: &mut SearchState, _tx| s.select_single(0));
        let selected_jsonl = temp.path().join("selected.jsonl");
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::Export));
        rt.frame(1.0 / 60.0);
        let selected_jsonl_for_dialog = selected_jsonl.clone();
        rt.update(move |s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Export {
                path,
                selected_only,
                format,
                ..
            }) = &mut s.dialog
            {
                path.text = selected_jsonl_for_dialog.to_string_lossy().into_owned();
                *selected_only = true;
                *format = 3;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "export-submit");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.status.starts_with("Exported 1 rows")
        }));
        let jsonl = std::fs::read_to_string(&selected_jsonl).unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        assert!(jsonl.starts_with("{\"name\":\"report-"), "{jsonl}");

        // Config file contains persisted filters/bookmarks in TOML v2.
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            let _ = rt;
            std::fs::read_to_string(&config_path)
                .map(|text| {
                    text.contains("[filters]")
                        || text.contains("name = \"Rust\"")
                        || text.contains("[[filters]]")
                })
                .unwrap_or(false)
        }));
        let saved: AppConfig =
            leapsearch_app::config::from_toml(&std::fs::read_to_string(&config_path).unwrap())
                .unwrap();
        assert_eq!(saved.version, leapsearch_app::config::CONFIG_VERSION);
        assert_eq!(saved.bookmarks.len(), 1);
        assert_eq!(saved.filters.len(), 1);
    }

    #[test]
    fn shortcuts_view_modes_preview_and_shortcut_conflicts() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        press(&mut rt, Key::Command('i'), cmd_mods());
        assert!(rt.state.case_sensitive);
        press(&mut rt, Key::Command('b'), cmd_mods());
        assert!(rt.state.whole_word);
        press(&mut rt, Key::Command('u'), cmd_mods());
        assert!(rt.state.path_scope);
        press(&mut rt, Key::Command('m'), cmd_mods());
        assert!(rt.state.match_diacritics);
        press(&mut rt, Key::Command('r'), cmd_mods());
        assert!(rt.state.regex_mode);
        press(&mut rt, Key::Command('d'), cmd_mods());
        assert!(matches!(
            rt.state.dialog,
            Some(OverlayDialog::AddBookmark { .. })
        ));
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.dialog.is_none());

        for (ch, expected) in [
            ('1', SortKey::Name),
            ('2', SortKey::Path),
            ('3', SortKey::Size),
            ('4', SortKey::Extension),
            ('5', SortKey::Type),
            ('6', SortKey::Modified),
            ('7', SortKey::Created),
        ] {
            press(&mut rt, Key::Command(ch), cmd_mods());
            assert_eq!(rt.state.sort_key, expected, "sort {ch}");
        }
        let shifted = Mods {
            shift: true,
            ..Mods::CMD
        };
        press(&mut rt, Key::Command('1'), shifted);
        assert_eq!(rt.state.view_mode, ViewMode::ExtraLargeThumbnails);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("thumbnail-header").is_some());
        press(&mut rt, Key::Command('2'), shifted);
        assert_eq!(rt.state.view_mode, ViewMode::LargeThumbnails);
        press(&mut rt, Key::Command('3'), shifted);
        assert_eq!(rt.state.view_mode, ViewMode::MediumThumbnails);
        press(&mut rt, Key::Command('6'), shifted);
        assert_eq!(rt.state.view_mode, ViewMode::Details);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("table-header").is_some());

        let alt = Mods {
            alt: true,
            ..Mods::CMD
        };
        press(&mut rt, Key::Command('1'), alt);
        assert_eq!(rt.state.config.view.window_size, WindowSizePreset::Small);
        press(&mut rt, Key::Command('2'), alt);
        assert_eq!(rt.state.config.view.window_size, WindowSizePreset::Medium);
        press(&mut rt, Key::Command('3'), alt);
        assert_eq!(rt.state.config.view.window_size, WindowSizePreset::Large);
        press(&mut rt, Key::Command('4'), alt);
        assert_eq!(rt.state.config.view.window_size, WindowSizePreset::AutoFit);
        press(&mut rt, Key::Command('p'), alt);
        assert!(rt.state.show_preview);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("preview-pane").is_some());
        rt.update(|s: &mut SearchState, _tx| s.select_single(0));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("preview-name").is_some());

        press(&mut rt, Key::Function(5), Mods::default());
        assert!(rt.state.status.contains("Refreshing"));
        press(&mut rt, Key::Function(10), Mods::default());
        assert_eq!(rt.state.open_menu, Some(MenuKind::File));
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.open_menu.is_none());

        // Status bar toggle hides the bar; setting is persisted.
        rt.update(|s: &mut SearchState, _tx| {
            s.select_row(0, false, false);
            s.invoke_command(CommandId::SelectAll);
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_rows.len(), rt.state.rows.len());
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::InvertSelection));
        assert!(rt.state.selected_rows.is_empty());
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::ToggleStatusBar));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.config.view.show_status_bar);
        assert!(rt.find("status-bar").is_none());
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::ToggleStatusBar));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status-bar").is_some());

        // Options → Keyboard adds bindings and reports conflicts.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Keyboard));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-keyboard-filter").is_some());
        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "file.export".to_owned();
            s.options.shortcut_keys.text = "ctrl+shift+k".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.options.draft.shortcuts.len(), 1);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "file.exit".to_owned();
            s.options.shortcut_keys.text = "ctrl+shift+k".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .unwrap()
                .contains("already assigned")
        );
        click(&mut rt, "options-shortcut-remove-0");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.shortcuts.is_empty());
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn file_list_parser_and_export_helpers_handle_raw_bytes() {
        let rows = parse_file_list(b"/tmp/a.txt\r\n# comment\n\n/tmp/dir/\n/tmp/b\xffad\n");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].kind, FileKind::Dir);
        assert!(rows[2].path.contains("\\xff"));
        let filtered = filter_virtual_rows(&rows, "DIR", false);
        assert_eq!(filtered.len(), 1);
        assert!(filter_virtual_rows(&rows, "tmp", true).len() == 3);

        let raw_row = Row {
            name: "b\\xffad".to_owned(),
            path: "/tmp/b\\xffad".to_owned(),
            raw_path: b"/tmp/b\xffad".to_vec(),
            size: 7,
            kind: FileKind::File,
            mtime: None,
            ctime: None,
            btime: None,
            atime: None,
            mode: None,
        };
        let text = export_rows_to_string(std::slice::from_ref(&raw_row), 0, false, true);
        assert_eq!(text, "/tmp/b\\xffad\n");
        let lossy = export_rows_to_string(std::slice::from_ref(&raw_row), 0, false, false);
        assert!(lossy.contains('\u{fffd}'));
        let csv = export_rows_to_string(std::slice::from_ref(&raw_row), 1, true, true);
        assert!(csv.starts_with("Name,Path,Size,Date Modified,Date Created,Type\n"));
        let tsv = export_rows_to_string(std::slice::from_ref(&raw_row), 2, false, true);
        assert_eq!(tsv.lines().count(), 1);
        assert!(tsv.contains('\t'));
        let jsonl = export_rows_to_string(&[raw_row], 3, false, true);
        assert!(jsonl.starts_with("{") && jsonl.ends_with("}\n"));
        assert_eq!(quote_query_term("my folder"), "\"my folder\"");
        assert_eq!(quote_query_term("/tmp/x"), "/tmp/x");
    }
    #[test]
    fn recursive_folder_size_option_is_optional_and_enabled_by_default() {
        let mut rt = headless();
        rt.frame(0.0);
        assert!(
            rt.state.config.indexes.compute_folder_sizes,
            "recursive folder sizes are on by default"
        );
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Indexes));
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("options-indexes-compute-folder-sizes").is_some(),
            "Options → Indexes exposes the optional recursive size toggle"
        );
        click(&mut rt, "options-indexes-compute-folder-sizes");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.options.draft.indexes.compute_folder_sizes);
        click(&mut rt, "options-indexes-compute-folder-sizes");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.indexes.compute_folder_sizes);
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.settings_open);

        rt.update(|s: &mut SearchState, _tx| {
            s.config.indexes.index_file_size = false;
            s.config.indexes.index_folder_size = false;
            s.config.indexes.compute_folder_sizes = true;
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("header-size").is_some());
        assert!(rt.state.sort_available(SortKey::Size));

        rt.update(|s: &mut SearchState, _tx| s.config.indexes.compute_folder_sizes = false);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("header-size").is_none());
        assert!(!rt.state.sort_available(SortKey::Size));
    }

    #[test]
    fn columns_config_atime_mode_and_new_sort_metadata() {
        let mut rt = headless();
        rt.frame(0.0);
        let config = rt.state.config.clone();
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::View));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-column-toggle-type").is_some());
        assert!(rt.find("options-column-toggle-accessed").is_some());
        click(&mut rt, "options-column-toggle-type");
        rt.frame(1.0 / 60.0);
        assert!(
            !rt.state
                .options
                .draft
                .view
                .columns
                .iter()
                .any(|c| c == "Type")
        );
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("col_width_Name").unwrap().text = "300".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert!(!rt.state.config.view.columns.iter().any(|c| c == "Type"));
        assert_eq!(rt.state.config.view.column_widths.get("Name"), Some(&300));
        rt.frame(1.0 / 60.0);
        // Date Accessed starts hidden because index_date_accessed defaults false.
        assert!(rt.find("header-accessed").is_none());
        let view = commands::build_menu(&rt.state, MenuKind::View);
        match find_entry(&view, &["menu-sort-by", "menu-sort-accessed"]).unwrap() {
            MenuEntry::Item(item) => assert!(!item.enabled && item.disabled_reason.is_some()),
            _ => panic!("sort accessed item"),
        }
        assert!(rt.find("header-type").is_none());

        // Enabling the Indexes flag makes the column collected/indexed and visible.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Indexes));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-indexes-date-accessed").is_some());
        click(&mut rt, "options-indexes-date-accessed");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.draft.indexes.index_date_accessed);
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.config.indexes.index_date_accessed);
        assert!(rt.find("header-accessed").is_some());
        let view = commands::build_menu(&rt.state, MenuKind::View);
        match find_entry(&view, &["menu-sort-by", "menu-sort-accessed"]).unwrap() {
            MenuEntry::Item(item) => assert!(item.enabled),
            _ => panic!("sort accessed item"),
        }

        // Invalid width is rejected inline.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::View));
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("col_width_Name").unwrap().text = "5".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.options.error.is_some()
        }));
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .unwrap()
                .contains("Column width")
        );
        click(&mut rt, "options-restore");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .options
                .draft
                .view
                .columns
                .iter()
                .any(|c| c == "Type")
        );
        assert_eq!(
            rt.state.options.draft.view.column_widths.get("Name"),
            Some(&230)
        );
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);
        rt.state.config = config;

        // Date Accessed / attributes / run metadata sort commands are live once enabled.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.indexes.index_date_accessed = true;
            s.config.indexes.index_attributes = true;
            s.config.history.enable_run_history = true;
        });
        rt.update(|s: &mut SearchState, _tx| {
            s.invoke_command(CommandId::SortAccessed);
            s.invoke_command(CommandId::SortAscending);
        });
        assert_eq!(rt.state.sort_key, SortKey::Accessed);
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::SortAttributes));
        assert_eq!(rt.state.sort_key, SortKey::Attributes);
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::SortRunCount));
        assert_eq!(rt.state.sort_key, SortKey::RunCount);
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::SortDateRun));
        assert_eq!(rt.state.sort_key, SortKey::DateRun);
        let view = commands::build_menu(&rt.state, MenuKind::View);
        for key in [
            "menu-sort-accessed",
            "menu-sort-attributes",
            "menu-sort-run-count",
            "menu-sort-date-run",
        ] {
            match find_entry(&view, &["menu-sort-by", key]).unwrap() {
                MenuEntry::Item(item) => assert!(item.enabled, "{key} should be enabled"),
                _ => panic!("{key} not item"),
            }
        }

        // Row atime/mode are displayed in the table and preview pane.
        let atime = Timestamp {
            sec: 1_735_000_000,
            nsec: 0,
        };
        let btime = Timestamp {
            sec: 1_734_000_000,
            nsec: 0,
        };
        let mut row = file_row(Path::new("/tmp/atime.txt"));
        row.atime = Some(atime);
        row.btime = Some(btime);
        row.mode = Some(0o100_640);
        rt.state.select_single(0);
        override_rows(&mut rt, vec![row]);
        rt.update(|s: &mut SearchState, _tx| {
            s.show_preview = true;
            s.select_single(0);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("preview-accessed").is_some());
        assert!(rt.find("preview-mode").is_some());
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains(&format_timestamp(Some(atime))), "{joined}");
        assert_eq!(rt.state.rows[0].mode, Some(0o100_640));
        assert_eq!(rt.state.rows[0].atime, Some(atime));
    }

    #[test]
    fn decoded_thumbnails_and_text_preview_workers_use_rebuildable_cache() {
        use std::os::unix::fs::PermissionsExt as _;
        const PNG_1X1: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15,
            0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("dot.png");
        std::fs::write(&image, PNG_1X1).unwrap();
        let text = temp.path().join("note.txt");
        std::fs::write(&text, b"preview content line one\nsecond\x01line\n").unwrap();
        let cache = temp.path().join("cache");
        let config =
            AppConfig::default_with_home(temp.path().as_os_str().as_encoded_bytes()).unwrap();
        let state = SearchState::with_backend(
            demo_backend(5),
            config,
            None,
            Some(cache.clone()),
            temp.path().as_os_str().as_encoded_bytes().to_vec(),
            false,
        );
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.rows.is_empty()
        }));
        let image_row = file_row(&image);
        let text_row = file_row(&text);
        rt.update(|s: &mut SearchState, _tx| {
            s.view_mode = ViewMode::MediumThumbnails;
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && !rt.state.status.starts_with("Searching")
        }));
        override_rows(&mut rt, vec![image_row.clone(), text_row.clone()]);
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            rt.state.thumbnail_for(&image_row).is_some()
        }));
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state
                .thumbnail_for(&image_row)
                .and_then(|image| image.size())
                .is_some_and(|size| size[0] >= 1 && size[1] >= 1)
        }));
        let filename = thumbnail_key(&image_row);
        let cache_file = thumbnail_cache_file(Some(&cache), &filename).unwrap();
        assert!(cache_file.exists(), "thumbnail disk cache should exist");
        assert_eq!(
            std::fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&cache_file).unwrap(), PNG_1X1);

        // Text preview is read off-thread and sanitized.
        rt.update(|s: &mut SearchState, _tx| {
            s.show_preview = true;
            s.select_single(1);
        });
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.preview_text_for(&text_row).is_some()
        }));
        let preview = rt.state.preview_text_for(&text_row).unwrap();
        assert!(preview.contains("preview content line one"));
        assert!(preview.contains('·'));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("preview-text").is_some());
        assert!(rt.find("preview-accessed").is_some());
    }

    #[test]
    fn inline_history_suggestions_and_shortcut_chord_capture() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.history.push("report-2024".to_owned());
            s.history.push("invoice".to_owned());
            s.input.text = "rep".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("search-suggestions").is_some());
        assert!(rt.find("suggestion-0").is_some());
        assert_eq!(
            rt.state.history_suggestions(),
            vec!["report-2024".to_owned()]
        );
        click(&mut rt, "suggestion-0");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.input.text, "report-2024");
        assert!(rt.find("search-suggestions").is_none());
        rt.update(|s: &mut SearchState, _tx| {
            s.config.history.always_show_suggestions = false;
            s.input.text = "rep".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.history_suggestions().is_empty());
        assert!(rt.find("search-suggestions").is_none());

        // Interactive chord capture and global flag in Options → Keyboard.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Keyboard));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-shortcut-capture");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.recording_shortcut);
        press(
            &mut rt,
            Key::Command('k'),
            Mods {
                shift: true,
                ..Mods::CMD
            },
        );
        assert!(!rt.state.options.recording_shortcut);
        assert_eq!(rt.state.options.shortcut_keys.text, "ctrl+shift+k");
        // Escape cancels a capture without changing the field.
        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_keys.text = "ctrl+alt+q".to_owned();
        });
        click(&mut rt, "options-shortcut-capture");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Escape, Mods::default());
        assert!(!rt.state.options.recording_shortcut);
        assert_eq!(rt.state.options.shortcut_keys.text, "ctrl+alt+q");
        // Function keys capture too.
        click(&mut rt, "options-shortcut-capture");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Function(9), Mods::default());
        assert_eq!(rt.state.options.shortcut_keys.text, "f9");
        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "file.export".to_owned();
            s.options.shortcut_keys.text = "ctrl+shift+k".to_owned();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-shortcut-global");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.options.shortcut_global);
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.options.draft.shortcuts.len(), 1);
        assert!(rt.state.options.draft.shortcuts[0].global);
        assert_eq!(rt.state.options.draft.shortcuts[0].shortcut, "ctrl+shift+k");
        click(&mut rt, "settings-cancel");
        rt.frame(1.0 / 60.0);

        // Registry id round-trip for every command (used by global bindings).
        for command in commands::ALL_COMMANDS {
            assert_eq!(commands::command_from_id(command.id()), Some(*command));
        }
        assert!(commands::command_from_id("no.such.command").is_none());
    }
    #[test]
    fn bookmark_organizer_reorders_imports_exports_and_file_list_adds_selected() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.bookmarks = vec![
            leapsearch_app::config::BookmarkConfig {
                name: "A".to_owned(),
                query: "alpha".to_owned(),
                filter: String::new(),
                sort: SortField::Name,
                sort_descending: false,
                view: ViewMode::Details,
            },
            leapsearch_app::config::BookmarkConfig {
                name: "B".to_owned(),
                query: "beta".to_owned(),
                filter: String::new(),
                sort: SortField::Name,
                sort_descending: false,
                view: ViewMode::Details,
            },
        ];
        let list_path = temp.path().join("list.txt");
        std::fs::write(&list_path, "/tmp/existing.txt").unwrap();
        config.file_lists = vec![leapsearch_app::config::FileListConfig {
            id: 1,
            name: "My List".to_owned(),
            path: list_path.to_string_lossy().into_owned(),
            monitor_changes: false,
            enabled: true,
        }];
        let state = SearchState::with_backend(
            demo_backend(50),
            config,
            Some(config_path.clone()),
            None,
            home,
            false,
        );
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_organize_bookmarks());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("bookmark-up-0").is_some());
        assert!(rt.find("bookmark-down-0").is_some());
        click(&mut rt, "bookmark-down-0");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.bookmarks[0].name, "B");
        assert_eq!(rt.state.config.bookmarks[1].name, "A");
        click(&mut rt, "bookmark-up-1");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.config.bookmarks[0].name, "A");
        assert_eq!(rt.state.config.bookmarks[1].name, "B");
        assert_eq!(
            rt.state.bookmarks,
            vec!["alpha".to_owned(), "beta".to_owned()]
        );

        // Export to TOML through the worker, then import an updated/new bookmark.
        let export_path = temp.path().join("exported-bookmarks.toml");
        let export_for_dialog = export_path.to_string_lossy().into_owned();
        rt.update(move |s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Bookmarks { io_path, .. }) = &mut s.dialog {
                io_path.text = export_for_dialog;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "bookmark-export");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            matches!(&rt.state.dialog, Some(OverlayDialog::Bookmarks { message: Some(msg), .. }) if msg.contains("Exported 2"))
        }));
        assert_eq!(
            std::fs::metadata(&export_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let exported = leapsearch_app::userdata::import_bookmarks(&export_path).unwrap();
        assert_eq!(exported.len(), 2);
        assert_eq!(exported[0].query, "alpha");

        let import_path = temp.path().join("import-bookmarks.txt");
        std::fs::write(&import_path, "A renamed\talpha\nC new\text:rs\n").unwrap();
        let import_for_dialog = import_path.to_string_lossy().into_owned();
        rt.update(move |s: &mut SearchState, _tx| {
            if let Some(OverlayDialog::Bookmarks { io_path, .. }) = &mut s.dialog {
                io_path.text = import_for_dialog;
            }
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "bookmark-import");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.config.bookmarks.len() == 3
        }));
        assert_eq!(rt.state.config.bookmarks[0].name, "A renamed");
        assert_eq!(rt.state.config.bookmarks[2].query, "ext:rs");
        click(&mut rt, "dialog-close");
        rt.frame(1.0 / 60.0);

        // File list "Add selected paths" appends selected rows with newline repair.
        rt.update(|s: &mut SearchState, _tx| {
            s.rows = vec![
                file_row(Path::new("/tmp/one.txt")),
                file_row(Path::new("/tmp/two words.txt")),
            ];
            s.total_matches = 2;
            s.selected_rows = [0usize, 1usize].into_iter().collect();
            s.selected_row = Some(0);
        });
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::FileLists));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-file-list-add-selected-0").is_some());
        click(&mut rt, "options-file-list-add-selected-0");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state
                .options
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("Added 2 selected path(s)"))
        }));
        let content = std::fs::read_to_string(&list_path).unwrap();
        assert_eq!(
            content,
            "/tmp/existing.txt\n/tmp/one.txt\n/tmp/two words.txt\n"
        );
        // No selection produces a clear inline error and leaves the file untouched.
        rt.update(|s: &mut SearchState, _tx| {
            s.selected_rows.clear();
            s.selected_row = None;
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-file-list-add-selected-0");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .is_some_and(|err| err.contains("Select one or more"))
        );
        assert_eq!(std::fs::read_to_string(&list_path).unwrap(), content);
    }

    #[test]
    fn headless_paint_snapshots_cover_view_modes_themes_and_zoom() {
        use rune::PaintCommand;
        let mut rt = headless();
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.rows.is_empty()
        }));

        let fill_rect = |commands: &[PaintCommand], key_name: &str| -> Option<[f32; 4]> {
            commands.iter().find_map(|command| match command {
                PaintCommand::Fill { key, shape, .. } if key.as_deref() == Some(key_name) => {
                    Some(shape.rect)
                }
                _ => None,
            })
        };
        let fill_color = |commands: &[PaintCommand], key_name: &str| -> Option<Color> {
            commands.iter().find_map(|command| match command {
                PaintCommand::Fill { key, color, .. } if key.as_deref() == Some(key_name) => {
                    Some(*color)
                }
                _ => None,
            })
        };

        let row_key = rt.state.rows[0].path.clone();
        // Each view mode produces its own virtual-row geometry in the paint snapshot.
        for (mode, expected_size, has_tile) in [
            (ViewMode::Details, (WINDOW_SIZE.0, 24.0_f32), false),
            (
                ViewMode::MediumThumbnails,
                (MEDIUM_TILE.0, MEDIUM_TILE.1),
                true,
            ),
            (
                ViewMode::LargeThumbnails,
                (LARGE_TILE.0, LARGE_TILE.1),
                true,
            ),
            (
                ViewMode::ExtraLargeThumbnails,
                (EXTRA_LARGE_TILE.0, EXTRA_LARGE_TILE.1),
                true,
            ),
        ] {
            rt.update(|s: &mut SearchState, _tx| s.view_mode = mode);
            rt.frame(0.0);
            let snapshot = rt.frame_snapshot(0.0).snapshot;
            assert_eq!(snapshot.viewport, [WINDOW_SIZE.0, WINDOW_SIZE.1]);
            let row_rect = fill_rect(&snapshot.commands, &row_key)
                .unwrap_or_else(|| panic!("row-0 fill missing for {mode:?}"));
            assert!(
                (row_rect[2] - expected_size.0).abs() < 0.5
                    && (row_rect[3] - expected_size.1).abs() < 0.5,
                "{mode:?} cell size {}x{} != {}x{}",
                row_rect[2],
                row_rect[3],
                expected_size.0,
                expected_size.1
            );
            let tile_rect = fill_rect(&snapshot.commands, "tile-0");
            assert_eq!(tile_rect.is_some(), has_tile, "{mode:?} tile presence");
            if let Some(tile_rect) = tile_rect {
                assert!(
                    tile_rect[2] <= expected_size.0 - 15.0 && tile_rect[3] < expected_size.1,
                    "{mode:?} thumbnail well {tile_rect:?} should sit inside its cell"
                );
            }
        }

        // Fonts and Colors: normal background drives the theme surface and the
        // selected style colors selected rows in the paint commands.
        rt.update(|s: &mut SearchState, _tx| {
            s.view_mode = ViewMode::Details;
            s.input.text.clear();
            s.config.fonts_colors.normal.background = Some("#102030".to_owned());
            s.config.fonts_colors.selected.background = Some("#aa0000".to_owned());
            s.config.results.clear_selection_on_search = false;
            s.selected_rows.clear();
            s.selected_row = None;
            s.select_single(0);
        });
        rt.frame(0.0);
        let themed = rt.frame_snapshot(0.0).snapshot;
        assert_eq!(
            fill_color(&themed.commands, "main-view"),
            Some(Color::srgb(0x10_20_30))
        );
        assert_eq!(
            fill_color(&themed.commands, &row_key),
            Some(Color::srgb(0xaa_00_00))
        );
        // Clear colours and verify the default theme is restored.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.fonts_colors = leapsearch_app::config::FontsColorsSettings::default();
            s.selected_rows.clear();
            s.selected_row = None;
        });
        rt.frame(0.0);
        let default_snapshot = rt.frame_snapshot(0.0).snapshot;
        assert_ne!(
            fill_color(&default_snapshot.commands, "main-view"),
            Some(Color::srgb(0x10_20_30))
        );

        // Zoom is wired through Cx::zoom (layout viewport shrinks at 200%).
        rt.update(|s: &mut SearchState, _tx| s.config.view.zoom_percent = 200);
        rt.frame(0.0);
        let zoomed = rt.frame_snapshot(0.0).snapshot;
        assert!(
            (zoomed.viewport[0] - WINDOW_SIZE.0 / 2.0).abs() < 1.0,
            "zoom viewport {:?}",
            zoomed.viewport
        );
        rt.update(|s: &mut SearchState, _tx| s.config.view.zoom_percent = 100);
        rt.frame(0.0);
        let restored = rt.frame_snapshot(0.0).snapshot;
        assert_eq!(restored.viewport, [WINDOW_SIZE.0, WINDOW_SIZE.1]);

        // Bold style flags and matched-substring highlighting reach the paint snapshot.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.fonts_colors.normal.bold = true;
            s.config.fonts_colors.highlighted.bold = true;
            s.config.view.highlight_search_terms = true;
            s.input.text = "report".to_owned();
        });
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching")
                && rt
                    .state
                    .rows
                    .first()
                    .is_some_and(|row| row.name.contains("report"))
        }));
        let row_name = rt.state.rows[0].name.clone();
        let styled = rt.frame_snapshot(0.0).snapshot;
        let bold_seen = styled.commands.iter().any(|command| match command {
            PaintCommand::Text(run) => run.style.weight >= 700.0 && run.display.contains(&row_name),
            _ => false,
        });
        assert!(
            bold_seen,
            "bold row text should be painted with weight >= 700"
        );
        let highlight_seen = styled.commands.iter().any(|command| match command {
            PaintCommand::Fill { role, .. } => *role == "highlight",
            _ => false,
        });
        assert!(
            highlight_seen,
            "matching substrings should emit highlight paint"
        );
        assert_eq!(rt.state.highlight_terms(), vec!["report".to_owned()]);
    }
    #[test]
    fn home_results_and_search_settings_are_enforced_in_ui() {
        use leapsearch_app::config::{LoadPriority, ResultFocus, ToggleDefault};
        let temp = tempfile::tempdir().unwrap();
        let list_path = temp.path().join("default-list.txt");
        std::fs::write(&list_path, "/tmp/default-a.txt\n/tmp/default-b.txt\n").unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.home.default_search = "report".to_owned();
        config.home.default_filter = "Picture".to_owned();
        config.home.default_sort = SortField::Size;
        config.home.sort_descending = true;
        config.home.default_view = ViewMode::MediumThumbnails;
        config.home.match_whole_word = ToggleDefault::Disabled;
        config.home.match_diacritics = ToggleDefault::Disabled;
        config.home.default_file_list = String::new();
        let state =
            SearchState::with_backend(demo_backend(300), config, None, None, home.clone(), false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.rows.is_empty() && !rt.state.status.starts_with("Searching")
        }));
        assert_eq!(rt.state.input.text, "report");
        assert_eq!(rt.state.active_filter.as_deref(), Some("Picture"));
        assert_eq!(rt.state.view_mode, ViewMode::MediumThumbnails);
        assert_eq!(rt.state.sort_key, SortKey::Size);
        assert!(rt.state.sort_descending);
        assert!(rt.state.rows.iter().all(|row| row.name.ends_with(".jpg")));
        let first_size = rt.state.rows[0].size;
        assert!(rt.state.rows.iter().all(|row| row.size <= first_size));

        // Home default file list loads as a read-only virtual list on startup.
        let mut config_list = AppConfig::default_with_home(&home).unwrap();
        config_list.home.default_file_list = list_path.to_string_lossy().into_owned();
        let list_state = SearchState::with_backend(
            demo_backend(20),
            config_list,
            None,
            None,
            home.clone(),
            false,
        );
        let mut lrt = App::new(app_spec())
            .with_state(list_state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        lrt.frame(0.0);
        assert!(pump_until(&mut lrt, Duration::from_secs(5), |lrt| {
            lrt.state.active_file_list.is_some() && lrt.state.rows.len() == 2
        }));
        assert_eq!(lrt.state.rows[0].path, "/tmp/default-a.txt");

        // Hide results when the search is empty.
        let mut config_hide = AppConfig::default_with_home(&home).unwrap();
        config_hide.results.hide_results_when_search_empty = true;
        config_hide.results.clear_selection_on_search = false;
        config_hide.results.result_list_focus = ResultFocus::Keep;
        let hide_state = SearchState::with_backend(
            demo_backend(50),
            config_hide,
            None,
            None,
            home.clone(),
            false,
        );
        let mut hrt = App::new(app_spec())
            .with_state(hide_state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        hrt.frame(0.0);
        assert!(pump_until(&mut hrt, Duration::from_secs(5), |rt| {
            rt.state.status == "Type to search" || !rt.state.status.starts_with('L')
        }));
        hrt.frame(1.0 / 60.0);
        assert!(hrt.state.rows.is_empty(), "rows={}", hrt.state.rows.len());
        assert_eq!(hrt.state.status, "Type to search");

        // Search syntax flags flow into the query engine through SearchOptions.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.allow_literal_operators = true;
            s.config.search.allow_round_bracket_grouping = false;
            s.config.search.match_whole_filename_wildcards = true;
            s.config.search.match_path_with_separator = true;
            s.input.text = "report AND".to_owned();
            s.active_filter = None;
            s.active_filter_query.clear();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        rt.update(|s: &mut SearchState, _tx| {
            s.input.text = "(report".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.allow_literal_operators = false;
            s.config.search.allow_round_bracket_grouping = true;
            s.input.text = "report AND".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.error.is_some()
        }));
        assert!(
            rt.state
                .error
                .as_deref()
                .unwrap()
                .contains("expected expression after AND")
        );

        // Wildcards: whole-filename vs substring wildcard mode.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.match_whole_filename_wildcards = true;
            s.input.text = "*report".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        assert_eq!(rt.state.total_matches, 0, "{}", rt.state.status);
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.match_whole_filename_wildcards = false;
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.total_matches > 0
        }));

        // Path separator scope for bare terms.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.match_whole_filename_wildcards = true;
            s.config.search.match_path_with_separator = true;
            s.input.text = "project-003".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        let with_separator_scope = rt.state.total_matches;
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.match_path_with_separator = false;
            s.input.text = "project-003/".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching")
        }));
        assert_eq!(rt.state.total_matches, 0);
        rt.update(|s: &mut SearchState, _tx| {
            s.config.search.match_path_with_separator = true;
            s.input.text = "project-003/".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.total_matches > 0
        }));
        let _ = with_separator_scope;

        // Environment variable expansion is visible in the effective query.
        if let Ok(home_var) = std::env::var("HOME") {
            rt.update(|s: &mut SearchState, _tx| {
                s.config.search.expand_environment_variables = true;
                s.input.text = "$HOME/${HOME}".to_owned();
            });
            rt.frame(1.0 / 60.0);
            assert!(rt.state.options().expand_environment_variables);
            assert_eq!(rt.state.input.text, "$HOME/${HOME}");
            assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
                !rt.state.status.starts_with("Searching")
            }));
            assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
            let _ = home_var;
        }

        // Result-list focus Keep preserves a still-valid selection across searches.
        let mut config_focus = AppConfig::default_with_home(&home).unwrap();
        config_focus.results.clear_selection_on_search = false;
        config_focus.results.result_list_focus = ResultFocus::Keep;
        config_focus.results.load_icon_priority = LoadPriority::High;
        config_focus.results.load_thumbnail_priority = LoadPriority::Low;
        let focus_state =
            SearchState::with_backend(demo_backend(100), config_focus, None, None, home, false);
        let mut frt = App::new(app_spec())
            .with_state(focus_state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        frt.frame(0.0);
        assert!(pump_until(&mut frt, Duration::from_secs(5), |rt| {
            rt.state.rows.len() >= 2
        }));
        frt.update(|s: &mut SearchState, _tx| s.select_single(1));
        frt.update(|s: &mut SearchState, _tx| {
            s.input.text = "report".to_owned();
        });
        frt.frame(1.0 / 60.0);
        assert!(pump_until(&mut frt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && rt.state.rows.len() >= 2
        }));
        assert_eq!(frt.state.selected_row, Some(1));
    }

    #[test]
    fn mounts_actions_add_remove_root_and_rescan() {
        use leapsearch_app::system::MountView;
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Mounts));
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.options.mounts_loaded
        }));
        let mount = MountView {
            mount_id: 99,
            mount_point: "/mnt/test-mount".to_owned(),
            mount_point_raw: b"/mnt/test-mount".to_vec(),
            fs_type: "ext4".to_owned(),
            source: "/dev/test".to_owned(),
            device: "8:99".to_owned(),
            mount_options: "rw".to_owned(),
            under_root: false,
            monitoring: "inotify + reconciliation",
            tier: "local",
        };
        rt.update(move |s: &mut SearchState, _tx| {
            s.mounts = vec![mount];
            s.options.mounts_loaded = true;
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-mount-add-root-0").is_some());
        click(&mut rt, "options-mount-add-root-0");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .settings
                .roots
                .iter()
                .any(|root| root.raw_path == b"/mnt/test-mount")
        );
        assert!(rt.find("options-mount-remove-root-0").is_some());
        click(&mut rt, "options-mount-rescan-0");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.status.contains("/mnt/test-mount"));
        assert!(
            rt.state
                .options
                .message
                .as_deref()
                .unwrap()
                .contains("Rescan requested")
        );
        click(&mut rt, "options-mount-remove-root-0");
        rt.frame(1.0 / 60.0);
        assert!(
            !rt.state
                .settings
                .roots
                .iter()
                .any(|root| root.raw_path == b"/mnt/test-mount")
        );
    }
    #[test]
    fn ui_runtime_select_and_focus_search_settings() {
        use rune::Mods;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();

        let make_rt = |config: AppConfig, input: &str| {
            let mut state = SearchState::with_backend(
                demo_backend(40),
                config,
                None,
                None,
                home.clone(),
                false,
            );
            state.input.text = input.to_owned();
            state.committed_input = input.to_owned();
            App::new(app_spec())
                .with_state(state)
                .headless_runtime(WINDOW_SIZE, rune::Env::default())
        };

        // Focus search on activate: window focus moves keyboard focus to the
        // search box, so typing edits it without clicking first.
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.ui.focus_search_on_activate = true;
        config.ui.select_search_on_click = false;
        let mut rt = make_rt(config, "abc");
        rt.frame(0.0);
        rt.window_focus(true);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: Key::Text("x".to_owned()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_ne!(rt.state.input_text(), "abc");
        assert!(rt.state.input_text().contains('x'));

        // Focus search on activate disabled: activation leaves focus alone.
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.ui.focus_search_on_activate = false;
        config.ui.select_search_on_click = false;
        let mut rt = make_rt(config, "abc");
        rt.frame(0.0);
        rt.window_focus(true);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: Key::Text("x".to_owned()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.input_text(), "abc");

        // Select search on mouse click: clicking focuses and selects all text;
        // typing replaces it.
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.ui.select_search_on_click = true;
        config.ui.focus_search_on_activate = false;
        let mut rt = make_rt(config, "abc");
        rt.frame(0.0);
        focus_input(&mut rt);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.input.selected(), "abc");
        type_text(&mut rt, "z");
        assert_eq!(rt.state.input_text(), "z");

        // With select-on-click off, clicking focuses but does not select all.
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.ui.select_search_on_click = false;
        config.ui.focus_search_on_activate = false;
        let mut rt = make_rt(config, "abc");
        rt.frame(0.0);
        focus_input(&mut rt);
        rt.frame(1.0 / 60.0);
        assert_ne!(rt.state.input.selected(), "abc");
    }

    #[test]
    fn ui_runtime_full_row_select_single_click_open_and_underline() {
        use rune::PaintCommand;
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let fake_open = temp.path().join("fake-open");
        std::fs::write(&fake_open, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_open = fake_open.to_string_lossy().into_owned();

        let config = AppConfig::default_with_home(&home).unwrap();
        let state = SearchState::with_backend(demo_backend(100), config, None, None, home, false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        rt.update(move |s: &mut SearchState, _tx| {
            s.desktop.open_program = fake_open.clone();
        });
        rt.update(|s: &mut SearchState, _tx| {
            s.input.text = "report".to_owned();
        });
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(10), |rt| {
            !rt.state.status.starts_with("Searching") && !rt.state.rows.is_empty()
        }));

        let row_key = rt.state.rows[0].path.clone();
        // Full row select on: clicking the row centre selects it.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.ui.full_row_select = true;
            s.selected_row = None;
            s.selected_rows.clear();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, &row_key);
        assert_eq!(rt.state.selected_row, Some(0));
        // Let the double-click interval expire before the next click sequence.
        advance_frames(&mut rt, 40);

        // Full row select off: clicking outside Name does not select; clicking
        // the Name cell still selects.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.ui.full_row_select = false;
            s.selected_row = None;
            s.selected_rows.clear();
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find(&row_key).is_some(),
            "rows={} status={} settings_open={} onboarding={} dialog={} mode={:?}",
            rt.state.rows.len(),
            rt.state.status,
            rt.state.settings_open,
            rt.state.onboarding,
            rt.state.dialog.is_some(),
            rt.state.view_mode
        );
        click(&mut rt, &row_key);
        assert_eq!(rt.state.selected_row, None);
        click(&mut rt, "row-name-0");
        assert_eq!(rt.state.selected_row, Some(0));

        // Single click open: Open opens on a single click.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.ui.full_row_select = true;
            s.config.ui.single_click_open = SingleClickOpen::Open;
            s.selected_row = None;
            s.selected_rows.clear();
            s.status = "idle".to_owned();
        });
        rt.frame(1.0 / 60.0);
        advance_frames(&mut rt, 40);
        click(&mut rt, &row_key);
        assert!(
            pump_until(&mut rt, Duration::from_secs(5), |rt| {
                rt.state.status.starts_with("Opened 1 item")
            }),
            "single-click open status was {:?}, error {:?}",
            rt.state.status,
            rt.state.error
        );

        // SelectOnly / System (Linux default) do not open on single click.
        for mode in [SingleClickOpen::SelectOnly, SingleClickOpen::System] {
            rt.update(|s: &mut SearchState, _tx| {
                s.config.ui.single_click_open = mode;
                s.selected_row = None;
                s.selected_rows.clear();
                s.status = "idle".to_owned();
            });
            rt.frame(1.0 / 60.0);
            advance_frames(&mut rt, 40);
            click(&mut rt, &row_key);
            rt.frame(1.0 / 30.0);
            assert_eq!(rt.state.selected_row, Some(0));
            assert!(
                !rt.state.status.starts_with("Opened"),
                "{mode:?} should not open on single click: {}",
                rt.state.status
            );
        }

        // Underline icon titles applies to thumbnail labels.
        let underline_for_tile = |snapshot: &rune::FrameSnapshot, key_name: &str| -> bool {
            snapshot.commands.iter().any(|command| match command {
                PaintCommand::Fill { key, role, .. } => {
                    key.as_deref() == Some(key_name) && *role == "underline"
                }
                _ => false,
            })
        };
        rt.update(|s: &mut SearchState, _tx| {
            s.view_mode = ViewMode::LargeThumbnails;
            s.config.ui.underline_icon_titles = leapsearch_app::config::IconTitleStyle::Always;
        });
        rt.frame(0.0);
        let underlined = rt.frame_snapshot(0.0).snapshot;
        assert!(
            underline_for_tile(&underlined, "tile-name-0"),
            "Always should underline tile title"
        );
        for mode in [
            leapsearch_app::config::IconTitleStyle::Never,
            leapsearch_app::config::IconTitleStyle::System,
        ] {
            rt.update(move |s: &mut SearchState, _tx| {
                s.config.ui.underline_icon_titles = mode;
            });
            rt.frame(0.0);
            let snapshot = rt.frame_snapshot(0.0).snapshot;
            assert!(
                !underline_for_tile(&snapshot, "tile-name-0"),
                "{mode:?} should not underline tile title"
            );
        }
    }

    #[test]
    fn desktop_integration_writes_and_removes_folder_context_menu_files() {
        let temp = tempfile::tempdir().unwrap();
        let config_home = temp.path().join("config");
        let data_home = temp.path().join("data");
        let desktop_dir = temp.path().join("desktop");
        let mut config = AppConfig::default_with_home(b"/home/me").unwrap();
        let exec = "/usr/bin/leapsearch-ui";

        // Folder-only entry is written independently of general integration.
        config.ui.show_search_folder_context_menu = true;
        apply_desktop_integration_files(
            &config,
            &config_home,
            &data_home,
            Some(&desktop_dir),
            exec,
        );
        let dolphin_folder = data_home.join("kio/servicemenus/leapsearch-folder.desktop");
        let nautilus_folder = data_home.join("nautilus/scripts/Search Folder in LeapSearch");
        assert!(dolphin_folder.is_file());
        assert!(nautilus_folder.is_file());
        assert!(
            !data_home
                .join("kio/servicemenus/leapsearch.desktop")
                .exists()
        );
        assert!(
            !data_home
                .join("nautilus/scripts/Search in LeapSearch")
                .exists()
        );
        assert!(
            std::fs::read_to_string(&dolphin_folder)
                .unwrap()
                .contains("Name=Search Folder in LeapSearch")
        );

        // General integration can coexist with the folder-only entry.
        config.ui.file_manager_integration = true;
        apply_desktop_integration_files(
            &config,
            &config_home,
            &data_home,
            Some(&desktop_dir),
            exec,
        );
        assert!(
            data_home
                .join("kio/servicemenus/leapsearch.desktop")
                .is_file()
        );
        assert!(
            data_home
                .join("nautilus/scripts/Search in LeapSearch")
                .is_file()
        );
        assert!(dolphin_folder.is_file());
        assert!(nautilus_folder.is_file());

        // Turning the folder-specific option off removes only its files.
        config.ui.show_search_folder_context_menu = false;
        apply_desktop_integration_files(
            &config,
            &config_home,
            &data_home,
            Some(&desktop_dir),
            exec,
        );
        assert!(!dolphin_folder.exists());
        assert!(!nautilus_folder.exists());
        assert!(
            data_home
                .join("kio/servicemenus/leapsearch.desktop")
                .is_file()
        );
        assert!(
            data_home
                .join("nautilus/scripts/Search in LeapSearch")
                .is_file()
        );
    }

    #[test]
    fn options_ui_settings_apply_live_runtime_policy() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.desktop.open_program = "/bin/true".to_owned();
        });
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.rows.is_empty()
        }));
        rt.update(|s: &mut SearchState, _tx| {
            s.open_options(OptionsPage::Ui);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-ui-tray-diagnostic").is_some());
        for key in [
            "options-ui-run-background",
            "options-ui-search-as-you-type",
            "options-ui-select-search-click",
            "options-ui-focus-search",
            "options-ui-full-row",
        ] {
            click(&mut rt, key);
        }
        // Pick single-click open (System -> Open) and underline (System -> Always).
        choose_select(&mut rt, "options-ui-single-click-open", 1);
        choose_select(&mut rt, "options-ui-underline", 1);
        click(&mut rt, "options-ui-search-folder");
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.options.draft.ui.single_click_open,
            SingleClickOpen::Open
        );
        assert_eq!(
            rt.state.options.draft.ui.underline_icon_titles,
            leapsearch_app::config::IconTitleStyle::Always
        );
        assert!(
            rt.state.options.draft.ui.show_search_folder_context_menu,
            "search folder context menu toggle must be interactive"
        );
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving
                && !rt.state.options.dirty
                && !rt.state.config.ui.full_row_select
        }));
        assert!(!rt.state.config.ui.run_in_background);
        assert!(!rt.state.config.ui.search_as_you_type);
        assert!(!rt.state.config.ui.select_search_on_click);
        assert!(!rt.state.config.ui.focus_search_on_activate);
        assert_eq!(rt.state.config.ui.single_click_open, SingleClickOpen::Open);
        assert_eq!(
            rt.state.config.ui.underline_icon_titles,
            leapsearch_app::config::IconTitleStyle::Always
        );
        assert!(rt.state.config.ui.show_search_folder_context_menu);
        let expected_tray = crate::tray::TrayPolicy::from_config(&rt.state.config);
        assert_eq!(rt.state.applied_tray_policy, Some(expected_tray));
        assert!(!expected_tray.run_in_background);

        // Tray-related settings are picked up live from config updates.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.ui.show_tray_icon = false;
            s.config.ui.single_click_tray = true;
            s.config.ui.new_window_from_tray = true;
        });
        rt.frame(1.0 / 60.0);
        let expected_tray = crate::tray::TrayPolicy::from_config(&rt.state.config);
        assert!(!expected_tray.show_icon);
        assert!(expected_tray.single_click_toggle);
        assert!(expected_tray.new_window);
        assert_eq!(rt.state.applied_tray_policy, Some(expected_tray));

        // Live full-row behavior follows the applied setting immediately.
        let row_key = rt.state.rows[0].path.clone();
        rt.update(|s: &mut SearchState, _tx| {
            s.settings_open = false;
            s.selected_row = None;
            s.selected_rows.clear();
        });
        rt.frame(1.0 / 60.0);
        click(&mut rt, &row_key);
        assert_eq!(rt.state.selected_row, None);
        click(&mut rt, "row-name-0");
        assert_eq!(rt.state.selected_row, Some(0));
    }

    #[test]
    fn column_dividers_drag_to_resize_name_and_path_columns() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let config = AppConfig::default_with_home(&home).unwrap();
        let state = SearchState::with_backend(
            demo_backend(20),
            config,
            Some(config_path.clone()),
            None,
            home,
            false,
        );
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, rune::Env::default());
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        for key in [
            "col-resize-name",
            "col-resize-path",
            "col-resize-size",
            "col-resize-modified",
            "col-resize-created",
        ] {
            assert!(rt.find(key).is_some(), "missing resize handle {key}");
        }

        let before_name = rt.presented("header-name").unwrap().0;
        let before_path = rt.presented("header-path").unwrap().0;
        let before_size = rt.presented("header-size").unwrap().0;

        let (hx, hy) = rt.find("col-resize-name").unwrap();
        rt.pointer_move(hx, hy);
        rt.pointer_down(hx, hy);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(hx + 40.0, hy);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(hx + 40.0, hy);
        rt.frame(1.0 / 60.0);

        let after_name = rt.presented("header-name").unwrap().0;
        let after_path = rt.presented("header-path").unwrap().0;
        let after_size = rt.presented("header-size").unwrap().0;
        assert!(
            after_name[2] > before_name[2] + 25.0,
            "Name should grow after dragging its right divider: {before_name:?} -> {after_name:?}"
        );
        assert!(
            after_path[2] < before_path[2] - 25.0,
            "Path should give up space while remaining readable: {before_path:?} -> {after_path:?}"
        );
        assert!(
            (after_size[0] - before_size[0]).abs() <= 1.0,
            "columns after Path should not shift: {before_size:?} -> {after_size:?}"
        );
        assert!(rt.state.config.view.column_widths["Name"] > 250);
        assert_eq!(rt.state.sort_key, SortKey::Name);

        // Drag the Path/Size divider right: Path grows past the viewport,
        // pushing Size and later columns right and exposing horizontal scroll.
        let before_modified = rt.presented("header-modified").unwrap().0;
        let (px, py) = rt.find("col-resize-path").unwrap();
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(px + 40.0, py);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(px + 40.0, py);
        rt.frame(1.0 / 60.0);
        let grown_path = rt.presented("header-path").unwrap().0;
        let shifted_size = rt.presented("header-size").unwrap().0;
        let after_modified = rt.presented("header-modified").unwrap().0;
        assert!(
            grown_path[2] > after_path[2] + 25.0,
            "Path should grow: {after_path:?} -> {grown_path:?}"
        );
        assert!(
            (shifted_size[2] - after_size[2]).abs() <= 1.0,
            "Size keeps its width: {after_size:?} -> {shifted_size:?}"
        );
        assert!(
            shifted_size[0] > after_size[0] + 25.0,
            "Size shifts right with Path: {after_size:?} -> {shifted_size:?}"
        );
        assert!(
            after_modified[0] > before_modified[0] + 25.0,
            "later columns shift right: {before_modified:?} -> {after_modified:?}"
        );
        assert!(
            rt.state.config.view.column_widths["Path"] > 280,
            "Path becomes an explicit width after manual resize"
        );
        assert_eq!(rt.state.config.view.column_widths.get("Size"), Some(&96));

        // The overflowing table mounts an always-visible horizontal scroll bar;
        // dragging its thumb scrolls the header and rows sideways together.
        let track = rt
            .presented("results-viewport-scroll-area/scroll-bar-x")
            .expect("horizontal scroll bar mounted")
            .0;
        assert!(
            track[2] > 10.0,
            "horizontal scroll bar should be visible: {track:?}"
        );
        let thumb = rt
            .presented("results-viewport-scroll-area/scroll-bar-x/thumb-slot/thumb")
            .expect("horizontal scroll bar thumb mounted")
            .0;
        let type_before = rt.presented("header-type").unwrap().0;
        let thumb_x = thumb[0] + thumb[2] * 0.5;
        let thumb_y = thumb[1] + thumb[3] * 0.5;
        rt.pointer_move(thumb_x, thumb_y);
        rt.pointer_down(thumb_x, thumb_y);
        rt.pointer_move(track[0] + track[2], thumb_y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(track[0] + track[2], thumb_y);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        let type_after = rt.presented("header-type").unwrap().0;
        assert!(
            type_after[0] < type_before[0] - 10.0,
            "dragging the horizontal scroll bar should scroll columns: {type_before:?} -> {type_after:?}"
        );
        assert!(
            (type_after[1] - type_before[1]).abs() <= 1.0,
            "horizontal scrolling should keep the sticky header at the top: {type_before:?} -> {type_after:?}"
        );
        assert!(pump_until(&mut rt, Duration::from_secs(5), |_| {
            std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|text| leapsearch_app::config::from_toml(&text).ok())
                .and_then(|saved| saved.view.column_widths.get("Name").copied())
                .is_some_and(|width| width > 250)
        }));
    }

    #[test]
    fn horizontal_scrolling_pans_header_rows_and_keeps_vertical_virtualization() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        assert!(
            rt.state.rows.len() > 200,
            "need many rows to virtualize: {}",
            rt.state.rows.len()
        );
        let custom = |s: &mut SearchState| {
            for (name, width) in [
                ("Name", 480),
                ("Path", 260),
                ("Size", 140),
                ("Date Modified", 200),
                ("Date Created", 200),
                ("Date Accessed", 200),
                ("Type", 160),
            ] {
                s.config.view.column_widths.insert(name.to_owned(), width);
            }
        };
        rt.update(|s: &mut SearchState, _tx| custom(s));
        rt.frame(1.0 / 60.0);

        let (viewport, _) = rt.presented("results-viewport").expect("viewport");
        let (track, track_opacity) = rt
            .presented("results-viewport-scroll-area/scroll-bar-x")
            .expect("overflowing columns mount a horizontal scroll bar");
        assert!(
            track[2] > viewport[2] * 0.5 && track[3] > 0.0,
            "horizontal track should span the viewport bottom: viewport={viewport:?} track={track:?}"
        );
        assert!(
            track_opacity > 0.9,
            "horizontal bar should stay visible at rest: opacity={track_opacity}"
        );
        assert!(
            (track[1] + track[3] - (viewport[1] + viewport[3])).abs() <= 1.0,
            "horizontal track sits on the bottom edge: viewport={viewport:?} track={track:?}"
        );
        assert!(
            track[0] >= viewport[0] - 0.5 && track[0] + track[2] <= viewport[0] + viewport[2] + 0.5
        );
        let (thumb_before, thumb_opacity) = rt
            .presented("results-viewport-scroll-area/scroll-bar-x/thumb-slot/thumb")
            .expect("horizontal thumb");
        assert!(thumb_before[2] > 0.0 && thumb_before[3] > 0.0);
        assert!(
            thumb_opacity > 0.9,
            "horizontal thumb visible: {thumb_opacity}"
        );

        let (header_name_before, _) = rt.presented("header-name").expect("name header");
        let (header_type_before, _) = rt.presented("header-type").expect("type header");
        let (row_name_before, _) = rt.presented("row-name-0").expect("first row name");
        assert!(
            (header_name_before[0] - row_name_before[0]).abs() <= 1.0,
            "header and row Name cells align: header={header_name_before:?} row={row_name_before:?}"
        );
        assert!(
            header_type_before[0] > viewport[0] + viewport[2],
            "stock-custom widths should overflow the viewport: header={header_type_before:?} viewport={viewport:?}"
        );

        // Horizontal wheel (and Shift-routed wheel) moves header and rows together.
        let (cx, cy) = rt.find("results-viewport").expect("viewport center");
        rt.wheel_xy(cx, cy, -220.0, 0.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (header_name_after, _) = rt.presented("header-name").expect("scrolled name header");
        let (header_type_after, _) = rt.presented("header-type").expect("scrolled type header");
        let (row_name_after, _) = rt.presented("row-name-0").expect("scrolled row name");
        let header_dx = header_name_after[0] - header_name_before[0];
        let row_dx = row_name_after[0] - row_name_before[0];
        let type_dx = header_type_after[0] - header_type_before[0];
        assert!(
            header_dx < -60.0,
            "horizontal wheel should pan the table: {header_name_before:?} -> {header_name_after:?}"
        );
        assert!(
            (header_dx - row_dx).abs() <= 1.0,
            "header and rows must share the horizontal offset: header_dx={header_dx} row_dx={row_dx}"
        );
        assert!(
            (header_dx - type_dx).abs() <= 1.0,
            "all header columns pan together: header_dx={header_dx} type_dx={type_dx}"
        );
        assert!(
            (header_name_after[1] - header_name_before[1]).abs() <= 1.0,
            "horizontal panning keeps the header at the same height"
        );
        let (thumb_after, _) = rt
            .presented("results-viewport-scroll-area/scroll-bar-x/thumb-slot/thumb")
            .expect("horizontal thumb after pan");
        assert!(
            thumb_after[0] > thumb_before[0] + 5.0,
            "thumb should track the horizontal offset: {thumb_before:?} -> {thumb_after:?}"
        );

        // Vertical wheel still virtualizes rows, keeps the header sticky, and
        // preserves the horizontal offset.
        rt.wheel(cx, cy, -2400.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (header_name_v, _) = rt.presented("header-name").expect("sticky header");
        assert!(
            (header_name_v[0] - header_name_after[0]).abs() <= 1.0,
            "vertical scrolling preserves horizontal offset: {header_name_after:?} -> {header_name_v:?}"
        );
        assert!(
            (header_name_v[1] - header_name_after[1]).abs() <= 1.0,
            "header stays sticky at the viewport top: {header_name_after:?} -> {header_name_v:?}"
        );
        assert!(
            rt.find("row-name-0").is_none(),
            "vertical virtualization should unmount scrolled-out rows"
        );
        let later = (10..rt.state.rows.len())
            .find(|i| rt.find(&format!("row-name-{i}")).is_some())
            .expect("later rows stay mounted");
        assert!(
            later >= 10,
            "scrolling should advance to later virtual rows: {later}"
        );
        let (later_rect, _) = rt
            .presented(&format!("row-name-{later}"))
            .expect("later row rect");
        assert!(
            (later_rect[0] - header_name_v[0]).abs() <= 1.0,
            "scrolled rows stay horizontally aligned with the header: row={later_rect:?} header={header_name_v:?}"
        );

        // Returning to stock widths removes overflow, resets the horizontal
        // pan and hides the horizontal scrollbar.
        let defaults = AppConfig::default_with_home(b"/home/test").unwrap();
        rt.update(move |s: &mut SearchState, _tx| {
            s.config.view.column_widths = defaults.view.column_widths.clone();
        });
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (fit_track, _) = rt
            .presented("results-viewport-scroll-area/scroll-bar-x")
            .expect("horizontal track node");
        assert!(
            fit_track[2] <= 0.5,
            "horizontal bar should hide when columns fit: {fit_track:?}"
        );
        let (header_name_fit, _) = rt.presented("header-name").expect("fitted header");
        assert!(
            (header_name_fit[0] - header_name_before[0]).abs() <= 2.0,
            "horizontal offset should reset when columns fit: {header_name_before:?} -> {header_name_fit:?}"
        );
        let (table_header_fit, _) = rt.presented("table-header").expect("fitted header row");
        assert!(
            (table_header_fit[2] - viewport[2]).abs() <= 1.0,
            "fitting table fills the viewport width: header={table_header_fit:?} viewport={viewport:?}"
        );
    }

    #[test]
    fn preview_pane_keeps_table_columns_readable_and_non_overlapping() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        rt.update(|s: &mut SearchState, _tx| {
            s.show_preview = true;
            s.select_single(0);
        });
        rt.frame(1.0 / 60.0);

        let results = rt.presented("results-column").unwrap().0;
        let viewport = rt.presented("results-viewport").unwrap().0;
        let pane = rt.presented("preview-pane").unwrap().0;
        let path = rt.presented("header-path").unwrap().0;
        let name = rt.presented("header-name").unwrap().0;
        let modified = rt.presented("header-modified").unwrap().0;
        let kind = rt.presented("header-type").unwrap().0;
        let status = rt.presented("status-bar").unwrap().0;

        assert!(
            path[2] >= 140.0,
            "Path should stay readable beside preview: {path:?}"
        );
        assert!(
            name[2] >= 120.0 && modified[2] >= 110.0 && kind[2] >= 70.0,
            "columns squeezed too far: name={name:?} modified={modified:?} kind={kind:?}"
        );
        let table_right = results[0] + results[2];
        for column in [name, path, modified, kind] {
            assert!(
                column[0] + column[2] <= table_right + 0.5,
                "column {column:?} overflows results column {results:?}"
            );
        }
        assert!(
            viewport[0] + viewport[2] <= pane[0] + 0.5,
            "results viewport {viewport:?} overlaps preview {pane:?}"
        );
        assert!(
            (pane[0] - table_right).abs() <= 1.0,
            "preview should dock at the table edge: pane={pane:?} table_right={table_right}"
        );
        assert!(pane[2] >= 160.0, "preview pane too narrow: {pane:?}");
        assert!(
            pane[1] + pane[3] <= status[1] + 0.5,
            "preview should end above the status bar: pane={pane:?} status={status:?}"
        );
        assert!(rt.find("preview-accessed").is_some());
        assert!(rt.find("preview-mode").is_none());

        // At the Small window preset the table keeps its readable minimum and
        // the preview pane gives up width instead of letting columns overflow.
        rt.set_viewport((760.0, 520.0), 1.0);
        rt.frame(1.0 / 60.0);
        let narrow_table = rt.presented("results-column").unwrap().0;
        let narrow_pane = rt.presented("preview-pane").unwrap().0;
        let narrow_path = rt.presented("header-path").unwrap().0;
        assert!(
            narrow_path[2] >= 135.0,
            "Path should stay readable at 760pt: {narrow_path:?}"
        );
        assert!(
            narrow_pane[2] >= 119.0,
            "preview should shrink but stay usable: {narrow_pane:?}"
        );
        assert!(
            narrow_table[0] + narrow_table[2] <= narrow_pane[0] + 0.5,
            "narrow table {narrow_table:?} overlaps preview {narrow_pane:?}"
        );
        assert!(
            narrow_pane[0] + narrow_pane[2] <= 760.5,
            "preview escapes the narrow window: {narrow_pane:?}"
        );
        rt.set_viewport(WINDOW_SIZE, 1.0);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn menus_fit_inside_window_and_help_replaces_status_without_layout_jump() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        rt.update(|s: &mut SearchState, _tx| s.select_single(0));
        rt.frame(1.0 / 60.0);
        let viewport_before = rt.presented("results-viewport").unwrap().0;
        let header_before = rt.presented("table-header").unwrap().0;

        rt.update(|s: &mut SearchState, _tx| s.open_context_menu(Some(0), 220.0, 160.0));
        rt.frame(1.0 / 60.0);
        let panel = rt.presented("context-menu-panel").unwrap().0;
        assert!(
            panel[0] >= 0.0 && panel[1] >= 0.0,
            "menu off top/left: {panel:?}"
        );
        assert!(
            panel[0] + panel[2] <= WINDOW_SIZE.0 && panel[1] + panel[3] <= WINDOW_SIZE.1,
            "context menu must stay inside the window: {panel:?}"
        );
        assert!(rt.find("context-menu-panel-list").is_some());
        let last = rt.presented("context-properties").unwrap().0;
        assert!(
            last[1] + last[3] > panel[1] + panel[3],
            "long context menu should have scrollable overflow: last={last:?} panel={panel:?}"
        );
        let (list_x, list_y) = rt.find("context-menu-panel-list").unwrap();
        rt.wheel(list_x, list_y, -300.0);
        rt.frame(1.0 / 60.0);
        let last_after = rt.presented("context-properties").unwrap().0;
        assert!(
            last_after[1] + 1.0 < last[1],
            "wheel over the menu list should scroll its items: before={last:?} after={last_after:?}"
        );
        assert!(
            last_after[1] + last_after[3] <= panel[1] + panel[3] + 0.5,
            "scrolled menu item should be inside the fitted panel: {last_after:?} in {panel:?}"
        );

        press(&mut rt, Key::Escape, Mods::default());
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        let dropdown = rt.presented("menu-dropdown").unwrap().0;
        assert!(
            dropdown[1] >= MENU_BAR_TOTAL_HEIGHT - 1.0
                && dropdown[1] + dropdown[3] <= WINDOW_SIZE.1,
            "main dropdown must stay inside the window: {dropdown:?}"
        );
        let status = rt.presented("status-bar").unwrap().0;
        let help = rt.presented("menu-help-bar").unwrap().0;
        assert!(
            (help[1] - status[1]).abs() <= 1.0
                && (help[3] - status[3]).abs() <= 1.0
                && help[0] >= status[0] - 0.5
                && help[0] + help[2] <= status[0] + status[2] + 0.5,
            "menu help should occupy the status bar, not add a row: help={help:?} status={status:?}"
        );
        assert_eq!(rt.presented("results-viewport").unwrap().0, viewport_before);
        assert_eq!(rt.presented("table-header").unwrap().0, header_before);

        press(&mut rt, Key::Escape, Mods::default());
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::ToggleStatusBar));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status-bar").is_none());
        let hidden_bar_viewport = rt.presented("results-viewport").unwrap().0;
        click(&mut rt, "menu-file");
        rt.frame(1.0 / 60.0);
        let help = rt.presented("menu-help-bar").unwrap().0;
        assert!(
            help[1] + help[3] <= WINDOW_SIZE.1 + 0.5 && help[1] >= WINDOW_SIZE.1 - 27.0,
            "hidden-status help should float at the window bottom: {help:?}"
        );
        assert_eq!(
            rt.presented("results-viewport").unwrap().0,
            hidden_bar_viewport,
            "floating help must not resize the result list"
        );
        press(&mut rt, Key::Escape, Mods::default());
        rt.update(|s: &mut SearchState, _tx| s.invoke_command(CommandId::ToggleStatusBar));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status-bar").is_some());
    }

    #[test]
    fn status_bar_items_never_overlap_with_long_scan_progress_and_errors() {
        let mut rt = headless();
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.rows.is_empty()
                && !rt.state.status.starts_with("Listing")
                && !rt.state.status.starts_with("Searching")
        }));
        rt.update(|s: &mut SearchState, _tx| {
            s.total_matches = 4000;
            s.total_size = Some(79 * 1024 * 1024);
            s.status =
                "4000 matches in 149.57 ms while reconciling cached directory metadata".to_owned();
            s.indexed_text = "120,501 indexed entries".to_owned();
            s.coverage = "Indexed and monitored: /home/me/projects · snapshot journal v1 recovered"
                .to_owned();
            s.error = Some(
                "query error at bytes 12..18: expected expression after AND, check the query"
                    .to_owned(),
            );
            s.scan_progress = vec![RootProgress {
                root_id: leapsearch_types::RootId(0),
                root_path: b"/home/me/projects/very-long-project-name/with/deep/subdirectories"
                    .to_vec(),
                stage: ScanStage::Scanning,
                stats: leapsearch_types::ScanStats {
                    entries_seen: 123_456,
                    dirs_visited: 7_890,
                    errors: 12,
                    skipped_mounts: 3,
                    ..Default::default()
                },
            }];
            s.selected_row = None;
            s.selected_rows.clear();
        });
        rt.frame(1.0 / 60.0);
        let bar = rt.presented("status-bar").unwrap().0;
        let keys = [
            "status-items",
            "status-size",
            "status-path",
            "scan-progress",
            "status",
            "indexed-count",
            "coverage",
            "query-error",
        ];
        let mut rects = Vec::new();
        for key in keys {
            if let Some((rect, _)) = rt.presented(key) {
                assert!(
                    rect[0] >= bar[0] - 0.5 && rect[0] + rect[2] <= bar[0] + bar[2] + 0.5,
                    "{key} escapes the status bar horizontally: {rect:?} in {bar:?}"
                );
                assert!(
                    rect[1] >= bar[1] - 0.5 && rect[1] + rect[3] <= bar[1] + bar[3] + 0.5,
                    "{key} escapes the status bar vertically: {rect:?} in {bar:?}"
                );
                if rect[2] > 0.0 {
                    rects.push((key, rect));
                }
            }
        }
        assert!(
            rects.iter().any(|(key, _)| *key == "scan-progress"),
            "long scan progress should be shown: {rects:?}"
        );
        assert!(
            rects.iter().any(|(key, _)| *key == "query-error"),
            "query error should be shown: {rects:?}"
        );
        for pair in rects.windows(2) {
            let (a_key, a) = pair[0];
            let (b_key, b) = pair[1];
            assert!(
                a[0] + a[2] <= b[0] + 0.5,
                "{a_key} {a:?} overlaps {b_key} {b:?}"
            );
        }
    }

    #[test]
    fn thumbnail_modes_render_responsive_virtual_grids() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        rt.update(|s: &mut SearchState, _tx| s.view_mode = ViewMode::Details);
        rt.frame(1.0 / 60.0);
        for (mode, cell, cols) in [
            (ViewMode::MediumThumbnails, MEDIUM_TILE, 7usize),
            (ViewMode::LargeThumbnails, LARGE_TILE, 4),
            (ViewMode::ExtraLargeThumbnails, EXTRA_LARGE_TILE, 2),
        ] {
            rt.update(|s: &mut SearchState, _tx| s.view_mode = mode);
            rt.frame(1.0 / 60.0);
            assert!(rt.find("tile-0").is_some(), "{mode:?} tile missing");
            assert!(rt.find("tile-name-0").is_some(), "{mode:?} name missing");
            let first = rt
                .presented(&rt.state.rows[0].path)
                .unwrap_or_else(|| panic!("{mode:?} first cell"))
                .0;
            assert!(
                (first[2] - cell.0).abs() <= 0.5 && (first[3] - cell.1).abs() <= 0.5,
                "{mode:?} cell {first:?} != {cell:?}"
            );
            let last_same_row = rt.presented(&rt.state.rows[cols - 1].path).unwrap().0;
            let next_row = rt.presented(&rt.state.rows[cols].path).unwrap().0;
            assert!(
                (last_same_row[1] - first[1]).abs() <= 0.5,
                "{mode:?} should place {cols} tiles on one row: first={first:?} last={last_same_row:?}"
            );
            assert!(
                next_row[1] > first[1] + cell.1,
                "{mode:?} should wrap to a new row after {cols} columns: first={first:?} next={next_row:?}"
            );
            assert!(
                last_same_row[0] + last_same_row[2] <= WINDOW_SIZE.0,
                "{mode:?} grid overflows window"
            );
        }
    }

    #[test]
    fn results_scrollbar_is_mounted_and_visible_with_overflow() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        assert!(rt.state.rows.len() > 20);
        let viewport = rt
            .presented("results-viewport")
            .expect("results viewport is presented")
            .0;
        assert!(viewport[2] > 0.0 && viewport[3] > 0.0);
        let track = rt
            .presented("results-viewport-scroll-area/scroll-bar")
            .expect("results scroll bar track is mounted")
            .0;
        assert!(track[2] > 0.0 && track[3] > 0.0, "track rect {track:?}");
        let thumb = rt
            .presented("results-viewport-scroll-area/scroll-bar/thumb-slot/thumb")
            .expect("results scroll bar thumb is mounted")
            .0;
        assert!(thumb[2] > 0.0 && thumb[3] > 0.0, "thumb rect {thumb:?}");
        let track_right = track[0] + track[2];
        let viewport_right = viewport[0] + viewport[2];
        assert!(
            (track_right - viewport_right).abs() <= 1.0,
            "scroll bar should sit on the viewport's end edge: viewport={viewport:?} track={track:?}"
        );
        // The wheel still scrolls the list and the bar remains available.
        let (cx, cy) = rt
            .find("results-viewport")
            .expect("results viewport center");
        rt.wheel(cx, cy, -300.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.presented("results-viewport-scroll-area/scroll-bar")
                .is_some()
        );
    }

    #[test]
    fn anomaly_rune_ui_components_replace_custom_shell_chrome() {
        let mut rt = headless();
        rt.frame(0.0);
        // Force the empty result state deterministically instead of waiting on the demo query.
        rt.update(|s: &mut SearchState, _tx| {
            let _ = s.latest.take();
            s.rows.clear();
            s.total_matches = 0;
            s.last_request_key = s.request_key();
            s.last_requested_version = s.backend.snapshot_version();
            s.last_request_instant = Instant::now();
        });
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("results-empty").is_some(),
            "EmptyState should render"
        );
        assert!(
            rt.find("status-items").is_some(),
            "StatusPill should render"
        );

        // Shared Options shell: sidebar nav, scrollable body/area and settings rows/buttons.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Ui));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("settings-panel").is_some());
        assert!(
            rt.find("sidebar").is_some(),
            "SettingsShell sidebar missing"
        );
        assert!(
            rt.find("options-back").is_some(),
            "SettingsShell back link missing"
        );
        assert!(
            rt.find("body-area").is_some(),
            "SettingsShell scroll bar area missing"
        );
        assert!(rt.find("options-ui-run-background").is_some());

        // Shared modal dialog panel and action buttons.
        rt.update(|s: &mut SearchState, _tx| {
            s.settings_open = false;
            s.dialog = Some(OverlayDialog::Confirm {
                title: "Confirm".to_owned(),
                message: "Proceed?".to_owned(),
                action: ConfirmAction::ClearSearchHistory,
            });
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("dialog-panel").is_some(), "ModalPanel missing");
        assert!(rt.find("dialog-cancel").is_some());
        assert!(rt.find("dialog-confirm").is_some());

        // Shared AboutPane with SettingsSection/SettingsRow runtime summary.
        rt.update(|s: &mut SearchState, _tx| {
            s.dialog = None;
            s.invoke_command(CommandId::About);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("info-panel").is_some());
        assert!(
            rt.find("about-runtime").is_some(),
            "AboutPane extra section missing"
        );
        assert!(rt.find("about-logo").is_some(), "AboutPane logo missing");
        assert!(rt.find("info-close").is_some());
    }
    #[test]
    fn empty_state_copy_is_truthful_and_clear_button_only_with_text() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.results.hide_results_when_search_empty = true;
        let state =
            SearchState::with_backend(demo_backend(40), config, None, None, home.clone(), false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, Env::default());
        rt.frame(0.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.rows.is_empty() && rt.state.status == "Type to search"
        }));
        rt.frame(1.0 / 60.0);
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains("Start typing to search"), "{joined}");
        assert!(!joined.contains("No indexed files yet"), "{joined}");
        assert!(
            rt.find("search-clear").is_none(),
            "empty field must not show clear"
        );

        // Typing shows the clear button and clicking it clears the field again.
        rt.update(|s: &mut SearchState, _tx| s.input.text = "report".to_owned());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("search-clear").is_some());
        click(&mut rt, "search-clear");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.input.text.is_empty());
        assert!(rt.find("search-clear").is_none());

        // A truly empty index still says so (without the hidden-results mode).
        let mut empty_rt = headless();
        empty_rt.frame(0.0);
        empty_rt.update(|s: &mut SearchState, _tx| {
            let _ = s.latest.take();
            s.rows.clear();
            s.total_matches = 0;
            s.total_size = None;
            s.error = None;
            s.active_filter = None;
            s.active_filter_query.clear();
            s.last_request_key = s.request_key();
            s.last_requested_version = s.backend.snapshot_version();
            s.last_request_instant = Instant::now();
        });
        empty_rt.frame(1.0 / 60.0);
        assert!(empty_rt.find("results-empty").is_some());
        let tree = empty_rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains("No indexed files yet"), "{joined}");
    }

    #[test]
    fn export_type_labels_match_the_result_table() {
        for (name, expected) in [
            ("report.docx", "Word Document"),
            ("report.xlsx", "Excel Spreadsheet"),
            ("report.pptx", "PowerPoint Presentation"),
            ("report.pdf", "PDF Document"),
            ("photo.jpg", "Image"),
            ("report.csv", "CSV Spreadsheet"),
            ("main.rs", "Rust Source File"),
            ("archive.zip", "Archive"),
            ("notes.txt", "Text Document"),
        ] {
            assert_eq!(
                type_label_for_export(FileKind::File, name),
                expected,
                "{name}"
            );
            assert_eq!(
                type_label_for_export(FileKind::File, name),
                crate::file_icons::type_label(FileKind::File, name)
            );
        }
        assert_eq!(
            type_label_for_export(FileKind::Dir, "folder"),
            "File folder"
        );
    }

    #[test]
    fn options_text_edits_mark_dirty_and_storage_timings_persist() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Home));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.options.dirty);
        click(&mut rt, "options-edit-home_default_search");
        type_text(&mut rt, "x");
        assert!(
            rt.state.options.dirty,
            "typing in a text field must mark Options dirty"
        );
        assert!(
            rt.state.options.edits["home_default_search"]
                .text
                .contains('x')
        );

        // Folders timing fields must survive Apply instead of being overwritten
        // by stale SettingsState buffers.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Folders));
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("reconcile_interval").unwrap().text = "120".to_owned();
            s.options.edits.get_mut("checkpoint_period").unwrap().text = "900".to_owned();
            s.options.edits.get_mut("journal_fsync").unwrap().text = "7".to_owned();
        });
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving && !rt.state.options.dirty
        }));
        assert_eq!(rt.state.config.reconcile_interval_secs, 120);
        assert_eq!(rt.state.config.checkpoint_period_secs, 900);
        assert_eq!(rt.state.config.journal_fsync_secs, 7);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Folders));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.options.edits["reconcile_interval"].text, "120",
            "reopened page must show the applied value"
        );
    }

    #[test]
    fn options_restore_preserves_other_pages_and_unsaved_roots() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Folders));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-add-root");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.roots.len(), 2);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("history_search_days").unwrap().text = "30".to_owned();
        });
        click(&mut rt, "options-nav-view");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-restore");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-nav-history");
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.options.edits["history_search_days"].text, "30",
            "Restore Defaults on View must not discard unsaved History edits"
        );
        click(&mut rt, "options-nav-folders");
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.settings.roots.len(),
            2,
            "Restore Defaults on another page must not discard unsaved roots"
        );
    }

    #[test]
    fn options_use_dropdowns_for_enumerations() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Home));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("home-match-case-trigger").is_some());
        choose_select(&mut rt, "home-match-case", 1);
        assert_eq!(
            rt.state.options.draft.home.match_case,
            leapsearch_app::config::ToggleDefault::Enabled
        );
        choose_select(&mut rt, "home-default-sort", 2);
        assert_eq!(
            rt.state.options.draft.home.default_sort,
            leapsearch_app::config::SortField::Size
        );
        choose_select(&mut rt, "home-default-view", 1);
        assert_eq!(
            rt.state.options.draft.home.default_view,
            ViewMode::MediumThumbnails
        );
        rt.update(|s: &mut SearchState, _tx| {
            s.open_options(OptionsPage::ContextMenu);
        });
        rt.frame(1.0 / 60.0);
        choose_select(&mut rt, "options-context-open", 2);
        assert!(
            rt.state
                .options
                .draft
                .context_menu
                .items
                .iter()
                .any(|item| item.id == "open" && item.visibility == ContextMenuVisibility::Hide)
        );
    }

    #[test]
    fn history_suggestions_support_keyboard_and_click_away() {
        let build = || {
            let mut state = SearchState::init();
            state.history = vec!["report-2024".to_owned(), "report-2025".to_owned()];
            state.input.text = "report".to_owned();
            state.load_first_page();
            App::new(app_spec())
                .with_state(state)
                .headless_runtime(WINDOW_SIZE, Env::default())
        };
        let mut rt = build();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.history = vec!["report-2024".to_owned(), "report-2025".to_owned()];
            s.input.text = "report".to_owned();
        });
        rt.frame(1.0 / 60.0);
        focus_input(&mut rt);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("search-suggestions").is_some());
        press(&mut rt, Key::Down, Mods::default());
        assert_eq!(rt.state.suggestion_highlighted, Some(0));
        press(&mut rt, Key::Enter, Mods::default());
        assert_eq!(rt.state.input_text(), "report-2025");

        // Escape dismisses the popover first, then a second Escape clears the query.
        let mut rt = build();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.history = vec!["report-2024".to_owned(), "report-2025".to_owned()];
            s.input.text = "report".to_owned();
            s.reset_suggestions();
        });
        rt.frame(1.0 / 60.0);
        focus_input(&mut rt);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("search-suggestions").is_some());
        press(&mut rt, Key::Escape, Mods::default());
        assert_eq!(rt.state.input_text(), "report");
        assert!(rt.state.visible_suggestions().is_empty());
        assert!(rt.find("search-suggestions").is_none());
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.input_text().is_empty());

        // Clicking away dismisses the suggestions without clearing the query.
        let mut rt = build();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.history = vec!["report-2024".to_owned(), "report-2025".to_owned()];
            s.input.text = "report".to_owned();
            s.reset_suggestions();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("suggestion-0").is_some());
        click(&mut rt, "row-name-8");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.visible_suggestions().is_empty());
        assert!(rt.find("search-suggestions").is_none());
        assert_eq!(rt.state.input_text(), "report");
    }

    #[test]
    fn history_disable_and_sort_settings_are_enforced() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::History));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-history-enable-search");
        click(&mut rt, "options-history-enable-run");
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving && !rt.state.options.dirty
        }));
        assert!(!rt.state.config.history.enable_search_history);
        assert!(!rt.state.config.history.enable_run_history);
        assert!(rt.state.ordered_history().is_empty());
        let entries = commands::build_menu(&rt.state, MenuKind::History);
        assert!(find_entry(&entries, &["history-empty"]).is_some());
        rt.update(|s: &mut SearchState, _tx| {
            let row = s.rows[0].clone();
            s.record_run_rows(&[row]);
        });
        assert!(
            rt.state.config.run_counts.is_empty(),
            "disabled run history must not persist run counts"
        );
        assert!(rt.state.run_history.is_empty());

        // Sorting settings drive the History menu ordering.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.history.enable_search_history = true;
            s.config.history.sort_history_by_date = false;
            s.config.history.search_history_result_sort = "name".to_owned();
            s.history = vec!["zeta".to_owned(), "alpha".to_owned(), "Beta".to_owned()];
        });
        assert_eq!(
            rt.state.ordered_history(),
            vec!["alpha".to_owned(), "Beta".to_owned(), "zeta".to_owned()]
        );
        rt.update(|s: &mut SearchState, _tx| {
            s.config.history.search_history_result_sort = "most_used".to_owned();
            s.history_store.search = vec![
                leapsearch_app::userdata::SearchHistoryEntry {
                    query: "zeta".to_owned(),
                    searched_unix: 1,
                    count: 5,
                },
                leapsearch_app::userdata::SearchHistoryEntry {
                    query: "alpha".to_owned(),
                    searched_unix: 2,
                    count: 1,
                },
                leapsearch_app::userdata::SearchHistoryEntry {
                    query: "Beta".to_owned(),
                    searched_unix: 3,
                    count: 3,
                },
            ];
        });
        assert_eq!(rt.state.ordered_history()[0], "zeta");
    }

    #[test]
    fn custom_keyboard_bindings_validate_and_dispatch() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Keyboard));
        rt.frame(1.0 / 60.0);

        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "file.export".to_owned();
            s.options.shortcut_keys.text = "k".to_owned();
            s.options.error = None;
        });
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .is_some_and(|err| err.contains("modifier") || err.contains("function key")),
            "{:?}",
            rt.state.options.error
        );

        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "no.such_command".to_owned();
            s.options.shortcut_keys.text = "ctrl+shift+k".to_owned();
            s.options.error = None;
        });
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .is_some_and(|err| err.contains("Unknown command")),
            "{:?}",
            rt.state.options.error
        );

        rt.update(|s: &mut SearchState, _tx| {
            s.options.shortcut_command.text = "view.thumbnails_large".to_owned();
            s.options.shortcut_keys.text = "ctrl+shift+k".to_owned();
            s.options.error = None;
        });
        click(&mut rt, "options-shortcut-add");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.options.draft.shortcuts.len(), 1);
        assert_eq!(rt.state.options.draft.shortcuts[0].shortcut, "ctrl+shift+k");
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        assert_eq!(rt.state.config.shortcuts.len(), 1);
        // A saved non-global binding now dispatches from the main window.
        rt.key(KeyEvent {
            key: Key::Command('k'),
            mods: Mods {
                shift: true,
                ..Mods::CMD
            },
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.view_mode, ViewMode::LargeThumbnails);
    }

    #[test]
    fn options_validation_rejects_invalid_values() {
        let mut rt = headless();
        rt.frame(0.0);
        let cases: &[(OptionsPage, &str, &str, &str)] = &[
            (OptionsPage::View, "col_width_Name", "50", "96"),
            (
                OptionsPage::FontsColors,
                "style_normal_fg",
                "nothex",
                "foreground",
            ),
            (
                OptionsPage::History,
                "history_search_days",
                "0",
                "at least 1",
            ),
            (OptionsPage::History, "history_run_days", "0", "at least 1"),
            (
                OptionsPage::History,
                "history_result_sort",
                "bogus",
                "result sort",
            ),
            (
                OptionsPage::Home,
                "home_default_filter",
                "NotAFilter",
                "Default filter",
            ),
            (
                OptionsPage::Indexes,
                "indexes_database_location",
                "relative/path",
                "absolute",
            ),
            (
                OptionsPage::Folders,
                "reconcile_interval",
                "0",
                "greater than zero",
            ),
            (
                OptionsPage::Folders,
                "journal_fsync",
                "0",
                "greater than zero",
            ),
        ];
        for (page, edit, value, expected) in cases {
            rt.update(|s: &mut SearchState, _tx| s.open_options(*page));
            rt.frame(1.0 / 60.0);
            rt.update(|s: &mut SearchState, _tx| {
                if let Some(buffer) = s.options.edits.get_mut(*edit) {
                    buffer.text = (*value).to_owned();
                } else {
                    panic!("missing edit {edit}");
                }
            });
            let err = rt
                .state
                .build_config_from_settings()
                .expect_err(&format!("{page:?} {edit}={value} must be rejected"));
            assert!(
                err.contains(expected),
                "edit={edit} err={err:?} expected={expected:?}"
            );
        }
        // Valid values pass validation.
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::FontsColors));
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("style_normal_fg").unwrap().text = "#aabbcc".to_owned();
        });
        assert!(rt.state.build_config_from_settings().is_ok());

        // Errors surface inline in the Options dialog (kept open, config unchanged).
        rt.update(|s: &mut SearchState, _tx| {
            s.options.edits.get_mut("style_normal_fg").unwrap().text = "nothex".to_owned();
        });
        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.options.error.is_some()
        }));
        assert!(rt.state.settings_open);
        assert!(
            rt.state
                .options
                .error
                .as_deref()
                .is_some_and(|err| err.contains("foreground"))
        );
    }

    #[test]
    fn options_rebuild_confirms_and_checkpoint_requests_checkpoint() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Filesystems));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "options-filesystems-rebuild");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.settings_open);
        assert!(matches!(
            rt.state.dialog,
            Some(OverlayDialog::Confirm {
                action: ConfirmAction::RebuildCache,
                ..
            })
        ));
        click(&mut rt, "dialog-cancel");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.dialog.is_none());
        assert!(!rt.state.rebuild_pending);

        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Folders));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "settings-checkpoint");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.status, "Checkpoint requested");
    }

    #[test]
    fn appearance_theme_picker_and_color_scheme_apply_app_wide() {
        use leapsearch_app::config::{ColorScheme, THEME_IDS};
        use rune::PaintCommand;

        // Catalog covers every persisted theme id and every theme has both schemes.
        assert_eq!(crate::themes::catalog().len(), THEME_IDS.len());
        for id in THEME_IDS {
            assert!(
                crate::themes::catalog().iter().any(|spec| spec.id == *id),
                "missing theme definition for {id}"
            );
            let dark = crate::themes::tok_theme(id, true);
            let light = crate::themes::tok_theme(id, false);
            assert_ne!(
                dark.bg, light.bg,
                "{id} must provide light and dark backgrounds"
            );
        }
        assert!(crate::themes::resolve_dark(ColorScheme::System, true));
        assert!(!crate::themes::resolve_dark(ColorScheme::System, false));
        assert!(!crate::themes::resolve_dark(ColorScheme::Light, true));
        assert!(crate::themes::resolve_dark(ColorScheme::Dark, false));

        let fill_color = |commands: &[PaintCommand], key_name: &str| -> Option<Color> {
            commands.iter().find_map(|command| match command {
                PaintCommand::Fill { key, color, .. } if key.as_deref() == Some(key_name) => {
                    Some(*color)
                }
                _ => None,
            })
        };
        let mut rt = headless();
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::FontsColors));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-color-scheme-trigger").is_some());
        assert!(rt.find("options-theme-trigger").is_some());
        assert!(rt.find("options-theme-current-swatch").is_some());

        // Color scheme is a dropdown and takes effect immediately in the draft.
        choose_select(&mut rt, "options-color-scheme", 1);
        assert_eq!(
            rt.state.options.draft.fonts_colors.color_scheme,
            ColorScheme::Light
        );
        // Theme picker opens a swatch listbox; choosing one updates the draft.
        click(&mut rt, "options-theme-trigger");
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.options.open_select.as_deref(),
            Some("options-theme")
        );
        assert!(
            rt.find("options-theme-option-catppuccin").is_some(),
            "theme listbox should list Catppuccin"
        );
        assert!(
            rt.find("options-theme-option-catppuccin-swatch").is_some(),
            "theme options carry color swatches"
        );
        click(&mut rt, "options-theme-option-catppuccin");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.options.draft.fonts_colors.theme, "catppuccin");
        assert!(rt.state.options.dirty);
        assert!(rt.state.options.open_select.is_none());

        click(&mut rt, "options-apply");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_saving && !rt.state.options.dirty
        }));
        assert_eq!(rt.state.config.fonts_colors.theme, "catppuccin");
        assert_eq!(
            rt.state.config.fonts_colors.color_scheme,
            ColorScheme::Light
        );
        click(&mut rt, "settings-save");
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            !rt.state.settings_open && !rt.state.settings_saving
        }));
        rt.frame(0.0);
        let light_snapshot = rt.frame_snapshot(0.0).snapshot;
        assert_eq!(
            fill_color(&light_snapshot.commands, "main-view"),
            Some(crate::themes::palette("catppuccin", false).bg)
        );

        // Forced dark scheme applies the theme's dark palette across main view,
        // dialogs and the shared component kit.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.fonts_colors = leapsearch_app::config::FontsColorsSettings::default();
            s.config.fonts_colors.color_scheme = ColorScheme::Dark;
            s.config.fonts_colors.theme = "amoled".to_owned();
        });
        rt.frame(0.0);
        let dark_snapshot = rt.frame_snapshot(0.0).snapshot;
        assert_eq!(
            fill_color(&dark_snapshot.commands, "main-view"),
            Some(Color::srgb(0x000000))
        );
        assert_eq!(
            crate::themes::themed_kit("amoled", true).c.bg_base,
            Color::srgb(0x000000)
        );
        assert_eq!(
            crate::themes::themed_kit("catppuccin", true).c.bg_accent,
            Color::srgb(0xcba6f7)
        );

        // Opening Options paints with the draft theme rather than the committed
        // one, giving an immediate preview before Apply.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.fonts_colors.theme = "opencode".to_owned();
            s.config.fonts_colors.color_scheme = ColorScheme::Dark;
            s.open_options(OptionsPage::FontsColors);
            s.options.draft.fonts_colors.theme = "catppuccin".to_owned();
        });
        rt.frame(0.0);
        assert_eq!(
            crate::themes::tok_theme("catppuccin", true).bg,
            crate::themes::palette("catppuccin", true).bg
        );
        let options_tree = rt.accessibility_tree();
        let labels: Vec<String> = options_tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains("Color scheme"), "{joined}");
        assert!(joined.contains("Theme"), "{joined}");
    }

    #[test]
    fn options_small_window_keeps_body_visible() {
        let mut rt = headless();
        rt.frame(0.0);
        rt.set_viewport((760.0, 520.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| s.open_options(OptionsPage::Ui));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("options-page-title").is_some());
        assert!(rt.find("options-ui-run-background").is_some());
        let body = rt.presented("body-area").expect("options body").0;
        assert!(
            body[3] > 100.0,
            "compact Options body must have height, got {body:?}"
        );
        let title = rt.presented("options-page-title").expect("title").0;
        assert!(title[1] + title[3] <= 520.0, "title clipped: {title:?}");
    }

    #[test]
    fn configured_file_list_enabled_and_monitoring_work() {
        let temp = tempfile::tempdir().unwrap();
        let list_path = temp.path().join("monitored.txt");
        std::fs::write(&list_path, "/tmp/one.txt\n/tmp/two.txt\n").unwrap();
        let home = temp.path().as_os_str().as_encoded_bytes().to_vec();
        let mut config = AppConfig::default_with_home(&home).unwrap();
        config.file_lists = vec![leapsearch_app::config::FileListConfig {
            id: 1,
            name: "Monitored".to_owned(),
            path: list_path.to_string_lossy().into_owned(),
            monitor_changes: true,
            enabled: true,
        }];
        let state =
            SearchState::with_backend(demo_backend(20), config, None, None, home.clone(), false);
        let mut rt = App::new(app_spec())
            .with_state(state)
            .headless_runtime(WINDOW_SIZE, Env::default());
        rt.frame(0.0);
        rt.update(|s: &mut SearchState, _tx| s.request_virtual_list(list_path.clone()));
        rt.frame(1.0 / 60.0);
        assert!(pump_until(&mut rt, Duration::from_secs(5), |rt| {
            rt.state.rows.len() == 2 && rt.state.active_file_list.is_some()
        }));
        // Changing the monitored list file reloads the active virtual list.
        std::fs::write(&list_path, "/tmp/one.txt\n/tmp/two.txt\n/tmp/three.txt\n").unwrap();
        assert!(
            pump_until(&mut rt, Duration::from_secs(6), |rt| {
                rt.state.rows.len() == 3
            }),
            "monitored file list did not reload; rows={} status={} due={:?}",
            rt.state.rows.len(),
            rt.state.status,
            rt.state.file_list_watch_due
        );

        // Disabled configured lists cannot be opened from Options.
        rt.update(|s: &mut SearchState, _tx| {
            s.config.file_lists[0].enabled = false;
            s.open_options(OptionsPage::FileLists);
        });
        rt.frame(1.0 / 60.0);
        rt.update(|s: &mut SearchState, _tx| s.open_file_list_index(0));
        assert!(rt.state.options.error.is_some());
        rt.update(|s: &mut SearchState, _tx| s.open_file_list_index(0));
        assert!(rt.state.options.error.is_some());
    }

    #[test]
    fn home_last_values_database_override_and_cli_args() {
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        config.home.match_case = leapsearch_app::config::ToggleDefault::UseLastValue;
        config.home.last_match_case = Some(true);
        config.home.match_whole_word = leapsearch_app::config::ToggleDefault::UseLastValue;
        config.home.last_match_whole_word = Some(true);
        let state = SearchState::with_backend(
            demo_backend(5),
            config,
            None,
            None,
            b"/home/alice".to_vec(),
            false,
        );
        assert!(state.case_sensitive);
        assert!(state.whole_word);

        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        let before = rt.state.case_sensitive;
        press(&mut rt, Key::Command('i'), cmd_mods());
        assert_eq!(
            rt.state.config.home.last_match_case,
            Some(!before),
            "interactive toggle must update last-used value"
        );

        assert_eq!(
            resolve_cache_dir("", PathBuf::from("/xdg/cache")),
            PathBuf::from("/xdg/cache")
        );
        assert_eq!(
            resolve_cache_dir("/tmp/leap-db", PathBuf::from("/xdg/cache")),
            PathBuf::from("/tmp/leap-db")
        );
        assert_eq!(
            cli_search_query(&[
                "leapsearch-ui".to_owned(),
                "--search-path".to_owned(),
                "/tmp/a b".to_owned(),
            ]),
            Some("/tmp/a b".to_owned())
        );
        assert_eq!(
            cli_search_query(&[
                "leapsearch-ui".to_owned(),
                "--search-path=/home/me/doc.txt".to_owned(),
            ]),
            Some("/home/me/doc.txt".to_owned())
        );
        assert_eq!(
            cli_query_text("/home/me/my folder"),
            "path:\"/home/me/my folder\""
        );
        assert_eq!(cli_query_text("report"), "report");
        assert_eq!(
            cli_version_text(),
            format!("leapsearch-ui {}", env!("CARGO_PKG_VERSION"))
        );
        let help = cli_help_text();
        assert!(help.contains("--search-path <PATH>"), "{help}");
        assert!(help.contains("--version"), "{help}");
    }

    #[test]
    fn table_and_resizers_expose_grid_a11y_and_keyboard_controls() {
        let mut rt = headless();
        rt.frame(0.0);
        load_demo_rows(&mut rt);
        assert!(
            rt.find("col-resize-type").is_some(),
            "last column resize handle"
        );
        let tree = rt.accessibility_tree();
        let labels: Vec<String> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        let joined = labels.join("\n");
        assert!(joined.contains("Search results"), "{joined}");
        assert!(joined.contains("Column headers"), "{joined}");
        assert!(joined.contains("Resize Type column"), "{joined}");

        // Keyboard Enter on a focused column header toggles sorting.
        click(&mut rt, "header-size");
        let descending_before = rt.state.sort_descending;
        assert_eq!(rt.state.sort_key, SortKey::Size);
        press(&mut rt, Key::Enter, Mods::default());
        assert_ne!(rt.state.sort_descending, descending_before);

        // Keyboard arrows resize a focused separator; double-click resets it.
        click(&mut rt, "col-resize-name");
        rt.state.last_resize_click = None;
        rt.frame(1.0 / 60.0);
        let before = rt.state.config.view.column_widths.get("Name").copied();
        press(&mut rt, Key::Right, Mods::default());
        let after = rt.state.config.view.column_widths.get("Name").copied();
        assert_ne!(before, after, "arrow key must resize the column");
        assert!(after.is_some_and(|width| width >= 96));
        // Two quick presses reset the column to its default width.
        click(&mut rt, "col-resize-name");
        click(&mut rt, "col-resize-name");
        assert!(
            !rt.state.config.view.column_widths.contains_key("Name"),
            "double-click should restore default width"
        );
    }
}

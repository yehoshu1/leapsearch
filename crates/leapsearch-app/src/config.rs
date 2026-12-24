//! Versioned application configuration, XDG directory resolution, and
//! user-private config persistence.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use leapsearch_types::{FileKind, ObjectMeta, ScannedRoot, Timestamp, ValidField};
use serde::{Deserialize, Serialize};

/// Current configuration schema version.
pub const CONFIG_VERSION: u32 = 2;
/// Default interval between full reconciliations.
pub const DEFAULT_RECONCILE_SECS: u64 = 3600;
/// Default journal fsync interval.
pub const DEFAULT_FSYNC_SECS: u64 = 2;
/// Default periodic checkpoint interval.
pub const DEFAULT_CHECKPOINT_PERIOD_SECS: u64 = 600;
/// Default journal size threshold that triggers a checkpoint.
pub const DEFAULT_CHECKPOINT_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
/// Default exclusions applied to a first-run configuration.
pub const DEFAULT_EXCLUSIONS: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "~/.cache/**",
    "~/.local/share/Trash/**",
    "**/lost+found",
];

/// Single-click open behavior on result rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SingleClickOpen {
    /// Follow the desktop double-click standard.
    #[default]
    System,
    /// Open on single click.
    Open,
    /// Select only on single click.
    SelectOnly,
}

/// Whether thumbnail/icon titles are underlined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IconTitleStyle {
    /// Follow the system setting.
    #[default]
    System,
    /// Always underline.
    Always,
    /// Never underline.
    Never,
}

/// Default value of a user-adjustable search toggle for new searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToggleDefault {
    /// Keep the last value used by the user.
    #[default]
    UseLastValue,
    /// Start enabled.
    Enabled,
    /// Start disabled.
    Disabled,
}

/// Result list presentation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    /// Details table (default).
    #[default]
    Details,
    /// Medium thumbnail/grid view.
    MediumThumbnails,
    /// Large thumbnail/grid view.
    LargeThumbnails,
    /// Extra large thumbnail/grid view.
    ExtraLargeThumbnails,
}

/// Sortable fields exposed in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    /// File/directory name.
    #[default]
    Name,
    /// Full path.
    Path,
    /// File size.
    Size,
    /// Extension.
    Extension,
    /// Type/category.
    Type,
    /// Date modified.
    DateModified,
    /// Date created/birth.
    DateCreated,
    /// Date accessed.
    DateAccessed,
    /// Attributes (Linux mode/type).
    Attributes,
    /// Run count.
    RunCount,
    /// Date of last run.
    DateRun,
    /// Filename inside a file list.
    FileListFilename,
}

/// Boolean operator precedence option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OperatorPrecedence {
    /// AND binds tighter than OR (leapsearch baseline).
    #[default]
    AndThenOr,
    /// OR binds tighter than AND (Everything default).
    OrThenAnd,
}

/// Result-list focus behavior after the query changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResultFocus {
    /// Clamp selection into the new result range.
    #[default]
    Clamp,
    /// Keep selection if still present.
    Keep,
    /// Reset selection.
    Reset,
}

/// Priority for background metadata/thumbnail/icon work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LoadPriority {
    /// Low priority.
    Low,
    /// Normal priority.
    #[default]
    Normal,
    /// High priority.
    High,
}

/// Size display format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SizeFormat {
    /// Automatic binary units (B, KB, MB, ...).
    #[default]
    AutoBinary,
    /// Always bytes.
    Bytes,
    /// KB with one decimal.
    Kb,
    /// MB with one decimal.
    Mb,
}

/// Selection highlight style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SelectionStyle {
    /// Use theme default.
    #[default]
    System,
    /// Solid fill.
    Solid,
    /// Outlined rectangle.
    Outlined,
    /// Blended fill.
    Blend,
}

/// Window size presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowSizePreset {
    /// Small.
    Small,
    /// Medium (default).
    #[default]
    Medium,
    /// Large.
    Large,
    /// Fit to content/work area.
    AutoFit,
}

/// Index source mode (Linux only supports the local database).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IndexMode {
    /// Local rebuildable cache database.
    #[default]
    LocalDatabase,
}

/// Global exclude policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExcludeSettings {
    /// Exclude dot-prefixed files/folders globally (root overrides remain).
    pub exclude_hidden: bool,
    /// Exclude Linux pseudo/system filesystems and system directories.
    pub exclude_system: bool,
    /// Enable the global exclude list.
    pub enable_exclude_list: bool,
    /// Folder/absolute glob patterns excluded from all roots.
    pub folders: Vec<String>,
    /// Only index files whose name matches one of these patterns (empty = all).
    pub include_only_files: Vec<String>,
    /// Skip files whose name matches one of these patterns.
    pub exclude_files: Vec<String>,
}

impl Default for ExcludeSettings {
    fn default() -> Self {
        Self {
            exclude_hidden: false,
            exclude_system: false,
            enable_exclude_list: true,
            folders: Vec::new(),
            include_only_files: Vec::new(),
            exclude_files: Vec::new(),
        }
    }
}

/// Update checking and installation settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSettings {
    /// Check the latest GitHub release when the desktop app starts.
    pub check_on_startup: bool,
    /// Automatically download and install newer releases when possible.
    pub auto_update: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            check_on_startup: true,
            auto_update: false,
        }
    }
}

/// General UI settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiSettings {
    pub run_in_background: bool,
    pub show_tray_icon: bool,
    pub single_click_tray: bool,
    pub new_window_from_tray: bool,
    pub new_window_on_second_launch: bool,
    pub search_as_you_type: bool,
    pub select_search_on_click: bool,
    pub focus_search_on_activate: bool,
    pub full_row_select: bool,
    pub single_click_open: SingleClickOpen,
    pub underline_icon_titles: IconTitleStyle,
    pub store_settings_checkbox: bool,
    /// Legacy update flag retained for configuration compatibility.
    pub check_updates_on_startup: bool,
    pub start_on_system_startup: bool,
    pub show_search_folder_context_menu: bool,
    pub start_menu_shortcut: bool,
    pub desktop_shortcut: bool,
    pub quick_launch_shortcut: bool,
    pub url_protocol: bool,
    pub efu_file_association: bool,
    pub file_manager_integration: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            run_in_background: true,
            show_tray_icon: true,
            single_click_tray: false,
            new_window_from_tray: false,
            new_window_on_second_launch: false,
            search_as_you_type: true,
            select_search_on_click: true,
            focus_search_on_activate: true,
            full_row_select: true,
            single_click_open: SingleClickOpen::System,
            underline_icon_titles: IconTitleStyle::System,
            store_settings_checkbox: true,
            check_updates_on_startup: false,
            start_on_system_startup: false,
            show_search_folder_context_menu: false,
            start_menu_shortcut: false,
            desktop_shortcut: false,
            quick_launch_shortcut: false,
            url_protocol: false,
            efu_file_association: false,
            file_manager_integration: false,
        }
    }
}

/// Home/new-search defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HomeSettings {
    pub match_case: ToggleDefault,
    pub match_whole_word: ToggleDefault,
    pub match_path: ToggleDefault,
    pub match_diacritics: ToggleDefault,
    pub match_regex: ToggleDefault,
    /// Last interactive toggle states, used when a toggle default is `Use last value`.
    pub last_match_case: Option<bool>,
    pub last_match_whole_word: Option<bool>,
    pub last_match_path: Option<bool>,
    pub last_match_diacritics: Option<bool>,
    pub last_match_regex: Option<bool>,
    pub default_search: String,
    pub default_filter: String,
    pub default_sort: SortField,
    pub sort_descending: bool,
    pub default_view: ViewMode,
    pub index_mode: IndexMode,
    pub default_file_list: String,
}

impl Default for HomeSettings {
    fn default() -> Self {
        Self {
            match_case: ToggleDefault::UseLastValue,
            match_whole_word: ToggleDefault::UseLastValue,
            match_path: ToggleDefault::UseLastValue,
            match_diacritics: ToggleDefault::UseLastValue,
            match_regex: ToggleDefault::UseLastValue,
            last_match_case: None,
            last_match_whole_word: None,
            last_match_path: None,
            last_match_diacritics: None,
            last_match_regex: None,
            default_search: String::new(),
            default_filter: "everything".to_owned(),
            default_sort: SortField::Name,
            sort_descending: false,
            default_view: ViewMode::Details,
            index_mode: IndexMode::LocalDatabase,
            default_file_list: String::new(),
        }
    }
}

/// Search syntax/behavior settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchSettings {
    pub fast_ascii_search: bool,
    pub match_path_with_separator: bool,
    pub match_whole_filename_wildcards: bool,
    pub allow_literal_operators: bool,
    pub allow_round_bracket_grouping: bool,
    pub expand_environment_variables: bool,
    pub backslash_as_separator: bool,
    pub operator_precedence: OperatorPrecedence,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            fast_ascii_search: true,
            match_path_with_separator: true,
            match_whole_filename_wildcards: true,
            allow_literal_operators: false,
            allow_round_bracket_grouping: true,
            expand_environment_variables: false,
            backslash_as_separator: false,
            operator_precedence: OperatorPrecedence::AndThenOr,
        }
    }
}

/// Results behavior settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResultsSettings {
    pub hide_results_when_search_empty: bool,
    pub clear_selection_on_search: bool,
    pub close_window_on_execute: bool,
    pub open_path_double_click: bool,
    pub auto_scroll_view: bool,
    pub double_quote_copy_path: bool,
    pub do_not_select_extension_rename: bool,
    pub sort_date_descending_first: bool,
    pub sort_size_descending_first: bool,
    pub result_list_focus: ResultFocus,
    pub load_icon_priority: LoadPriority,
    pub load_thumbnail_priority: LoadPriority,
    pub load_extended_priority: LoadPriority,
}

impl Default for ResultsSettings {
    fn default() -> Self {
        Self {
            hide_results_when_search_empty: false,
            clear_selection_on_search: true,
            close_window_on_execute: false,
            open_path_double_click: true,
            auto_scroll_view: true,
            double_quote_copy_path: false,
            do_not_select_extension_rename: true,
            sort_date_descending_first: false,
            sort_size_descending_first: true,
            result_list_focus: ResultFocus::Clamp,
            load_icon_priority: LoadPriority::Normal,
            load_thumbnail_priority: LoadPriority::Normal,
            load_extended_priority: LoadPriority::Normal,
        }
    }
}

/// View settings (columns/status/preview/colors-independent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ViewSettings {
    pub double_buffer: bool,
    pub alternate_row_color: bool,
    pub row_mouseover: bool,
    pub highlight_search_terms: bool,
    pub show_selected_in_status: bool,
    pub show_result_count_with_selection: bool,
    pub show_size_in_status: bool,
    pub show_tooltips: bool,
    pub update_immediately_after_scroll: bool,
    pub size_format: SizeFormat,
    pub selection_rectangle: SelectionStyle,
    pub zoom_percent: u32,
    pub window_size: WindowSizePreset,
    pub show_status_bar: bool,
    pub show_preview: bool,
    pub columns: Vec<String>,
    /// Column widths in points keyed by canonical column name ("Path" = grow).
    pub column_widths: std::collections::BTreeMap<String, u32>,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            double_buffer: true,
            alternate_row_color: false,
            row_mouseover: true,
            highlight_search_terms: true,
            show_selected_in_status: true,
            show_result_count_with_selection: false,
            show_size_in_status: true,
            show_tooltips: true,
            update_immediately_after_scroll: true,
            size_format: SizeFormat::AutoBinary,
            selection_rectangle: SelectionStyle::System,
            zoom_percent: 100,
            window_size: WindowSizePreset::Medium,
            show_status_bar: true,
            show_preview: false,
            columns: default_columns(),
            column_widths: default_column_widths(),
        }
    }
}

/// Canonical result-table column names.
pub const COLUMN_NAMES: [&str; 7] = [
    "Name",
    "Path",
    "Size",
    "Date Modified",
    "Date Created",
    "Date Accessed",
    "Type",
];

/// Maximum configured width for one result-table column, in points.
pub const COLUMN_MAX_WIDTH: u32 = 900;

/// Minimum readable width for one result-table column, in points.
/// Shared by Options validation, drag clamping and layout.
#[must_use]
pub fn column_min_width(column: &str) -> u32 {
    match column {
        "Name" => 96,
        "Path" => 140,
        "Size" => 52,
        "Date Modified" | "Date Created" | "Date Accessed" => 88,
        "Type" => 52,
        _ => 40,
    }
}

/// Human-readable legal range for one column width (with `0` meaning grow).
#[must_use]
pub fn column_width_message(column: &str) -> String {
    format!(
        "Column width for {column} must be 0 (grow) or between {} and {COLUMN_MAX_WIDTH}.",
        column_min_width(column)
    )
}

/// Whether `width` is a legal configured width for `column`.
#[must_use]
pub fn column_width_valid(column: &str, width: u32) -> bool {
    width == 0 || (column_min_width(column)..=COLUMN_MAX_WIDTH).contains(&width)
}

/// Allowed values for `history.search_history_result_sort`.
pub const HISTORY_RESULT_SORTS: [&str; 3] = ["date_searched", "most_used", "name"];

fn default_columns() -> Vec<String> {
    COLUMN_NAMES.iter().map(|s| (*s).to_owned()).collect()
}

fn default_column_widths() -> std::collections::BTreeMap<String, u32> {
    [
        ("Name", 230),
        ("Path", 0),
        ("Size", 96),
        ("Date Modified", 158),
        ("Date Created", 158),
        ("Date Accessed", 158),
        ("Type", 112),
    ]
    .iter()
    .map(|(name, width)| ((*name).to_owned(), *width))
    .collect()
}

/// Effective metadata collection policy derived from [`IndexesSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataPolicy {
    pub file_size: bool,
    pub folder_size: bool,
    /// Compute each directory's recursive apparent size from regular-file
    /// descendants instead of reporting the directory inode's `st_size`.
    pub compute_folder_sizes: bool,
    pub date_created: bool,
    pub date_modified: bool,
    pub date_accessed: bool,
    pub attributes: bool,
    pub recent_changes: bool,
}

impl Default for MetadataPolicy {
    fn default() -> Self {
        Self::all()
    }
}

/// Sums regular-file apparent sizes bottom-up into each directory's `size`.
/// Symlinks and special files are never followed or counted; each regular file
/// path entry contributes once (so hard-linked paths are each counted).
fn compute_recursive_folder_sizes(scanned: &mut ScannedRoot) {
    let count = scanned.entries.len();
    let root_slot = count;
    let mut totals = vec![0u64; count + 1];
    for index in (0..count).rev() {
        let parent_slot = scanned.entries[index]
            .parent
            .filter(|parent| *parent < index)
            .unwrap_or(root_slot);
        let contribution = {
            let entry = &mut scanned.entries[index];
            match entry.meta.kind {
                FileKind::File => {
                    if entry.meta.has(ValidField::SIZE) {
                        entry.meta.size
                    } else {
                        0
                    }
                }
                FileKind::Dir => {
                    let total = totals[index];
                    entry.meta.size = total;
                    entry.meta.validity =
                        ValidField::from_bits(entry.meta.validity.bits() | ValidField::SIZE.bits());
                    total
                }
                FileKind::Symlink | FileKind::Other => 0,
            }
        };
        totals[parent_slot] = totals[parent_slot].saturating_add(contribution);
    }
    scanned.root_meta.size = totals[root_slot];
    scanned.root_meta.validity =
        ValidField::from_bits(scanned.root_meta.validity.bits() | ValidField::SIZE.bits());
}

impl MetadataPolicy {
    /// Policy that collects every statx/stat field (used by legacy helpers/tests).
    #[must_use]
    pub const fn all() -> Self {
        Self {
            file_size: true,
            folder_size: true,
            compute_folder_sizes: true,
            date_created: true,
            date_modified: true,
            date_accessed: true,
            attributes: true,
            recent_changes: true,
        }
    }

    /// Derives the collection policy from persisted Indexes options.
    #[must_use]
    pub const fn from_settings(settings: &IndexesSettings) -> Self {
        Self {
            file_size: settings.index_file_size,
            folder_size: settings.index_folder_size,
            compute_folder_sizes: settings.compute_folder_sizes,
            date_created: settings.index_date_created,
            date_modified: settings.index_date_modified,
            date_accessed: settings.index_date_accessed,
            attributes: settings.index_attributes,
            recent_changes: settings.index_recent_changes,
        }
    }

    /// Applies the policy to freshly scanned/stat'ed metadata, removing fields
    /// that the user opted not to index. Timestamps are only valid when their
    /// validity bit is present; missing fields are later shown as “—”.
    pub fn apply_to_meta(&self, meta: &mut ObjectMeta) {
        let is_dir = meta.kind == FileKind::Dir;
        let keep_size = if is_dir {
            self.compute_folder_sizes || self.folder_size || self.file_size
        } else {
            self.file_size
        };
        if !keep_size {
            meta.validity = ValidField::from_bits(meta.validity.bits() & !ValidField::SIZE.bits());
            meta.size = 0;
        }
        if !self.date_modified {
            meta.validity = ValidField::from_bits(meta.validity.bits() & !ValidField::MTIME.bits());
            meta.mtime = Timestamp::default();
        }
        if !self.date_created {
            meta.validity = ValidField::from_bits(meta.validity.bits() & !ValidField::BTIME.bits());
            meta.btime = Timestamp::default();
        }
        if !self.date_accessed {
            meta.validity = ValidField::from_bits(meta.validity.bits() & !ValidField::ATIME.bits());
            meta.atime = Timestamp::default();
        }
        if !self.attributes {
            meta.validity = ValidField::from_bits(meta.validity.bits() & !ValidField::MODE.bits());
            meta.mode = 0;
        }
    }

    /// Applies the policy to a scanned root in place.
    pub fn apply_to_scanned(&self, scanned: &mut ScannedRoot) {
        if self.compute_folder_sizes {
            compute_recursive_folder_sizes(scanned);
        }
        self.apply_to_meta(&mut scanned.root_meta);
        for entry in &mut scanned.entries {
            self.apply_to_meta(&mut entry.meta);
        }
    }
}

/// Persistent search/run history settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistorySettings {
    pub enable_search_history: bool,
    pub search_history_days: u32,
    pub always_show_suggestions: bool,
    pub sort_history_by_date: bool,
    pub search_history_result_sort: String,
    pub enable_run_history: bool,
    pub run_history_days: u32,
}

impl Default for HistorySettings {
    fn default() -> Self {
        Self {
            enable_search_history: true,
            search_history_days: 90,
            always_show_suggestions: true,
            sort_history_by_date: true,
            search_history_result_sort: "date_searched".to_owned(),
            enable_run_history: true,
            run_history_days: 90,
        }
    }
}

/// Index metadata and sorting settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexesSettings {
    pub database_location: String,
    pub index_folder_size: bool,
    /// Compute recursive apparent sizes for directories (default on).
    pub compute_folder_sizes: bool,
    pub index_recent_changes: bool,
    pub index_file_size: bool,
    pub fast_size_sort: bool,
    pub index_date_created: bool,
    pub fast_date_created_sort: bool,
    pub index_date_modified: bool,
    pub fast_date_modified_sort: bool,
    pub index_date_accessed: bool,
    pub fast_date_accessed_sort: bool,
    pub index_attributes: bool,
    pub fast_attributes_sort: bool,
    pub fast_path_sort: bool,
    pub fast_extension_sort: bool,
}

impl Default for IndexesSettings {
    fn default() -> Self {
        Self {
            database_location: String::new(),
            index_folder_size: false,
            compute_folder_sizes: true,
            index_recent_changes: true,
            index_file_size: true,
            fast_size_sort: true,
            index_date_created: true,
            fast_date_created_sort: true,
            index_date_modified: true,
            fast_date_modified_sort: true,
            index_date_accessed: false,
            fast_date_accessed_sort: false,
            index_attributes: false,
            fast_attributes_sort: false,
            fast_path_sort: true,
            fast_extension_sort: true,
        }
    }
}

/// Schedule for periodic reconciliation of a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RescanSchedule {
    /// Use the global reconcile interval.
    #[default]
    Periodic,
    /// Rescan daily at a local HH:MM time.
    Daily,
    /// Rescan every N hours.
    Hours,
    /// Never rescan automatically (manual only).
    Never,
}

/// Persistent filter definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct FilterConfig {
    pub name: String,
    pub query: String,
    pub builtin: bool,
    pub shortcut: String,
}

/// Persistent bookmark definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct BookmarkConfig {
    pub name: String,
    pub query: String,
    pub filter: String,
    pub sort: SortField,
    pub sort_descending: bool,
    pub view: ViewMode,
}

/// Configured file list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct FileListConfig {
    pub id: u32,
    pub name: String,
    pub path: String,
    pub monitor_changes: bool,
    pub enabled: bool,
}

/// Keyboard binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ShortcutBinding {
    pub command: String,
    pub shortcut: String,
    pub global: bool,
}

/// Context-menu visibility policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContextMenuVisibility {
    /// Always show when applicable.
    #[default]
    Show,
    /// Show only while Shift is held.
    ShiftOnly,
    /// Hide this item.
    Hide,
}

/// Configuration for one context-menu item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextMenuItemConfig {
    pub id: String,
    pub visibility: ContextMenuVisibility,
    pub command: String,
}

impl Default for ContextMenuItemConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            visibility: ContextMenuVisibility::Show,
            command: String::new(),
        }
    }
}

/// User-defined context-menu command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct CustomContextCommand {
    pub id: String,
    pub label: String,
    pub command: String,
    pub visibility: ContextMenuVisibility,
}

/// Context-menu page settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ContextMenuSettings {
    pub items: Vec<ContextMenuItemConfig>,
    pub custom: Vec<CustomContextCommand>,
}

/// One font/color item state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ItemStyleConfig {
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub bold: bool,
}

/// System/light/dark appearance preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColorScheme {
    /// Follow the desktop's dark/light preference.
    #[default]
    System,
    /// Always use the light variant of the selected theme.
    Light,
    /// Always use the dark variant of the selected theme.
    Dark,
}

/// Built-in application theme identifiers (order matches the theme picker).
pub const THEME_IDS: &[&str] = &[
    "opencode",
    "alabaster",
    "amoled",
    "aura",
    "ayu",
    "carbonfox",
    "catppuccin",
    "catppuccin-frappe",
    "catppuccin-macchiato",
    "cobalt2",
    "cursor",
    "dracula",
    "everforest",
    "github",
    "gruvbox",
    "kanagawa",
    "material",
    "monokai",
    "nord",
    "one-dark",
    "one-light",
    "rose-pine",
    "solarized",
    "synthwave84",
    "tokyonight",
    "vesper",
    "zenburn",
];

/// Default application theme identifier.
pub const DEFAULT_THEME_ID: &str = "opencode";

/// Fonts, colors and application theme settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FontsColorsSettings {
    pub color_scheme: ColorScheme,
    pub theme: String,
    pub font_family: String,
    pub font_size: u32,
    pub normal: ItemStyleConfig,
    pub highlighted: ItemStyleConfig,
    pub current_sort: ItemStyleConfig,
    pub current_sort_highlighted: ItemStyleConfig,
    pub selected: ItemStyleConfig,
    pub selected_highlighted: ItemStyleConfig,
    pub inactive_selected: ItemStyleConfig,
    pub inactive_selected_highlighted: ItemStyleConfig,
}

impl Default for FontsColorsSettings {
    fn default() -> Self {
        Self {
            color_scheme: ColorScheme::System,
            theme: DEFAULT_THEME_ID.to_owned(),
            font_family: "System default".to_owned(),
            font_size: 0,
            normal: ItemStyleConfig::default(),
            highlighted: ItemStyleConfig::default(),
            current_sort: ItemStyleConfig::default(),
            current_sort_highlighted: ItemStyleConfig::default(),
            selected: ItemStyleConfig {
                foreground: None,
                background: None,
                bold: false,
            },
            selected_highlighted: ItemStyleConfig::default(),
            inactive_selected: ItemStyleConfig::default(),
            inactive_selected_highlighted: ItemStyleConfig::default(),
        }
    }
}

const MAX_ROOT_PATH_BYTES: usize = 64 * 1024;
const PSEUDO_FS_ROOTS: &[&[u8]] = &[b"/proc", b"/sys", b"/dev", b"/run"];

/// Errors returned by configuration parsing, validation, XDG resolution, and
/// config file operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// No usable `HOME` was available.
    NoHome,
    /// A root path was not an acceptable absolute path.
    InvalidRootPath(String),
    /// A `path_hex` value was not acceptable hexadecimal.
    InvalidRootPathHex(String),
    /// A root did not specify exactly one of `path` or `path_hex`.
    InvalidRootFields(String),
    /// The configuration did not contain any roots.
    NoRoots,
    /// Two roots shared the same ID.
    DuplicateRootId(u32),
    /// The configuration schema version is not supported.
    VersionMismatch { found: u32, expected: u32 },
    /// A required timing or size field was zero.
    ZeroInterval(&'static str),
    /// TOML or UTF-8 parsing failed.
    Parse(String),
    /// TOML serialization failed.
    Serialize(String),
    /// Filesystem or environment I/O failed.
    Io(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome => write!(f, "HOME is not set or is empty"),
            Self::InvalidRootPath(msg) => write!(f, "invalid root path: {msg}"),
            Self::InvalidRootPathHex(msg) => write!(f, "invalid path_hex: {msg}"),
            Self::InvalidRootFields(msg) => write!(f, "invalid root fields: {msg}"),
            Self::NoRoots => write!(f, "configuration must contain at least one root"),
            Self::DuplicateRootId(id) => write!(f, "duplicate root id: {id}"),
            Self::VersionMismatch { found, expected } => write!(
                f,
                "unsupported configuration version {found} (expected {expected})"
            ),
            Self::ZeroInterval(field) => write!(f, "{field} must be greater than zero"),
            Self::Parse(msg) => write!(f, "failed to parse configuration: {msg}"),
            Self::Serialize(msg) => write!(f, "failed to serialize configuration: {msg}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Top-level application configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// Configuration schema version.
    pub version: u32,
    /// Indexed root directories.
    pub roots: Vec<RootConfig>,
    /// Seconds between reconciliations.
    pub reconcile_interval_secs: u64,
    /// Seconds between journal fsyncs.
    pub journal_fsync_secs: u64,
    /// Seconds between periodic checkpoints.
    pub checkpoint_period_secs: u64,
    /// Journal byte threshold that forces a checkpoint.
    pub checkpoint_journal_bytes: u64,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub updates: UpdateSettings,
    #[serde(default)]
    pub home: HomeSettings,
    #[serde(default)]
    pub search: SearchSettings,
    #[serde(default)]
    pub results: ResultsSettings,
    #[serde(default)]
    pub view: ViewSettings,
    #[serde(default)]
    pub history: HistorySettings,
    #[serde(default)]
    pub indexes: IndexesSettings,
    #[serde(default)]
    pub exclude: ExcludeSettings,
    #[serde(default)]
    pub fonts_colors: FontsColorsSettings,
    #[serde(default)]
    pub context_menu: ContextMenuSettings,
    #[serde(default)]
    pub filters: Vec<FilterConfig>,
    #[serde(default)]
    pub bookmarks: Vec<BookmarkConfig>,
    #[serde(default)]
    pub file_lists: Vec<FileListConfig>,
    #[serde(default)]
    pub shortcuts: Vec<ShortcutBinding>,
    #[serde(default)]
    pub run_counts: std::collections::BTreeMap<String, RunCountRecord>,
}

/// Persisted run count/date metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RunCountRecord {
    pub count: u64,
    pub last_run_unix: i64,
}

/// Per-root indexing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootConfig {
    /// Unique root identifier.
    pub id: u32,
    /// UTF-8 root path, when representable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Escaped raw path bytes as lowercase hex, for non-UTF-8 paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_hex: Option<String>,
    /// Whether traversal may cross mount boundaries.
    pub cross_mounts: bool,
    /// Whether directory symlinks may be followed (scanner refuses in v1.0).
    pub follow_symlinks: bool,
    /// Whether hidden entries are included.
    pub include_hidden: bool,
    /// Per-root exclusion patterns.
    pub exclusions: Vec<String>,
    /// Whether inotify monitoring is enabled for this root.
    #[serde(default = "default_true")]
    pub monitor_changes: bool,
    /// Event buffer/coalescing bound in KiB.
    #[serde(default = "default_buffer_kb")]
    pub buffer_size_kb: u32,
    /// Rescan when the event buffer overflows (reconciliation still stays safe).
    #[serde(default = "default_true")]
    pub rescan_on_full_buffer: bool,
    /// Periodic rescan schedule for this root.
    #[serde(default)]
    pub rescan_schedule: RescanSchedule,
    /// Daily rescan time (HH:MM) when schedule is daily.
    #[serde(default = "default_daily_time")]
    pub rescan_daily_at: String,
    /// Rescan interval in hours when schedule is hours.
    #[serde(default)]
    pub rescan_every_hours: u32,
    /// Optional per-root file include patterns (empty = all).
    #[serde(default)]
    pub include_only_files: Vec<String>,
    /// Optional per-root file exclude patterns.
    #[serde(default)]
    pub exclude_files: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_buffer_kb() -> u32 {
    1024
}
fn default_daily_time() -> String {
    "03:00".to_owned()
}

impl RootConfig {
    /// Build a root from raw path bytes, using `path_hex` when the bytes are
    /// not NUL-free UTF-8.
    pub fn from_raw_path(id: u32, path: &[u8], exclusions: &[String]) -> Self {
        let utf8 = if path.contains(&0) {
            None
        } else {
            std::str::from_utf8(path).ok()
        };
        let (path, path_hex) = match utf8 {
            Some(text) => (Some(text.to_owned()), None),
            None => (None, Some(encode_hex(path))),
        };
        Self {
            id,
            path,
            path_hex,
            cross_mounts: false,
            follow_symlinks: false,
            include_hidden: true,
            exclusions: exclusions.to_vec(),
            monitor_changes: true,
            buffer_size_kb: 1024,
            rescan_on_full_buffer: true,
            rescan_schedule: RescanSchedule::Periodic,
            rescan_daily_at: "03:00".to_owned(),
            rescan_every_hours: 0,
            include_only_files: Vec::new(),
            exclude_files: Vec::new(),
        }
    }

    /// Decode the configured raw path bytes.
    pub fn raw_path(&self) -> Result<Vec<u8>, ConfigError> {
        match (&self.path, &self.path_hex) {
            (Some(path), None) => {
                if path.as_bytes().contains(&0) {
                    return Err(ConfigError::InvalidRootPath(
                        "path contains a NUL byte".to_owned(),
                    ));
                }
                Ok(path.as_bytes().to_vec())
            }
            (None, Some(hex)) => decode_hex(hex),
            (Some(_), Some(_)) => Err(ConfigError::InvalidRootFields(
                "path and path_hex cannot both be set".to_owned(),
            )),
            (None, None) => Err(ConfigError::InvalidRootFields(
                "exactly one of path or path_hex must be set".to_owned(),
            )),
        }
    }
}

impl AppConfig {
    /// Build the first-run configuration with a single `$HOME` root.
    pub fn default_with_home(home: &[u8]) -> Result<Self, ConfigError> {
        if home.is_empty() {
            return Err(ConfigError::NoHome);
        }
        validate_root_path(home)?;
        let exclusions: Vec<String> = DEFAULT_EXCLUSIONS
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect();
        Ok(Self {
            version: CONFIG_VERSION,
            roots: vec![RootConfig::from_raw_path(0, home, &exclusions)],
            reconcile_interval_secs: DEFAULT_RECONCILE_SECS,
            journal_fsync_secs: DEFAULT_FSYNC_SECS,
            checkpoint_period_secs: DEFAULT_CHECKPOINT_PERIOD_SECS,
            checkpoint_journal_bytes: DEFAULT_CHECKPOINT_JOURNAL_BYTES,
            ui: UiSettings::default(),
            updates: UpdateSettings::default(),
            home: HomeSettings::default(),
            search: SearchSettings::default(),
            results: ResultsSettings::default(),
            view: ViewSettings::default(),
            history: HistorySettings::default(),
            indexes: IndexesSettings::default(),
            exclude: ExcludeSettings::default(),
            fonts_colors: FontsColorsSettings::default(),
            context_menu: ContextMenuSettings::default(),
            filters: Vec::new(),
            bookmarks: Vec::new(),
            file_lists: Vec::new(),
            shortcuts: Vec::new(),
            run_counts: std::collections::BTreeMap::new(),
        })
    }

    /// Validate version, timers, root fields, unique IDs, and root paths.
    ///
    /// Overlapping roots are accepted here and collapsed by [`Self::normalized`].
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::VersionMismatch {
                found: self.version,
                expected: CONFIG_VERSION,
            });
        }
        if self.roots.is_empty() {
            return Err(ConfigError::NoRoots);
        }
        if self.reconcile_interval_secs == 0 {
            return Err(ConfigError::ZeroInterval("reconcile_interval_secs"));
        }
        if self.journal_fsync_secs == 0 {
            return Err(ConfigError::ZeroInterval("journal_fsync_secs"));
        }
        if self.checkpoint_period_secs == 0 {
            return Err(ConfigError::ZeroInterval("checkpoint_period_secs"));
        }
        if self.checkpoint_journal_bytes == 0 {
            return Err(ConfigError::ZeroInterval("checkpoint_journal_bytes"));
        }
        if !matches!(self.view.zoom_percent, 50..=400) {
            return Err(ConfigError::ZeroInterval("view.zoom_percent"));
        }
        for column in &self.view.columns {
            if !COLUMN_NAMES.contains(&column.as_str()) {
                return Err(ConfigError::Parse(format!(
                    "unknown view column {column:?}"
                )));
            }
        }
        for (name, width) in &self.view.column_widths {
            if !COLUMN_NAMES.contains(&name.as_str()) {
                return Err(ConfigError::Parse(format!(
                    "unknown view column width {name:?}"
                )));
            }
            if !column_width_valid(name, *width) {
                return Err(ConfigError::Parse(column_width_message(name)));
            }
        }
        if self.history.search_history_days == 0 {
            return Err(ConfigError::ZeroInterval("history.search_history_days"));
        }
        if self.history.run_history_days == 0 {
            return Err(ConfigError::ZeroInterval("history.run_history_days"));
        }
        if !HISTORY_RESULT_SORTS.contains(&self.history.search_history_result_sort.as_str()) {
            return Err(ConfigError::Parse(format!(
                "history.search_history_result_sort must be one of {}",
                HISTORY_RESULT_SORTS.join(", ")
            )));
        }
        if !THEME_IDS.contains(&self.fonts_colors.theme.as_str()) {
            return Err(ConfigError::Parse(format!(
                "fonts_colors.theme must be one of {}",
                THEME_IDS.join(", ")
            )));
        }
        if self.fonts_colors.font_size > 26 {
            return Err(ConfigError::Parse(
                "fonts_colors.font_size must be 0 (default) or 6..=26 points".to_owned(),
            ));
        }
        if !self.indexes.database_location.trim().is_empty() {
            let raw = self.indexes.database_location.trim();
            if raw.contains('\0') || !raw.starts_with('/') {
                return Err(ConfigError::Parse(
                    "indexes.database_location must be empty or an absolute path".to_owned(),
                ));
            }
        }
        for filter in &self.filters {
            if filter.name.trim().is_empty() {
                return Err(ConfigError::Parse(
                    "filter name must not be empty".to_owned(),
                ));
            }
        }
        for bookmark in &self.bookmarks {
            if bookmark.name.trim().is_empty() {
                return Err(ConfigError::Parse(
                    "bookmark name must not be empty".to_owned(),
                ));
            }
        }
        for file_list in &self.file_lists {
            if file_list.path.is_empty() {
                return Err(ConfigError::Parse(
                    "file list path must not be empty".to_owned(),
                ));
            }
        }
        for shortcut in &self.shortcuts {
            if shortcut.command.trim().is_empty() {
                return Err(ConfigError::Parse(
                    "shortcut command must not be empty".to_owned(),
                ));
            }
        }
        for item in &self.context_menu.custom {
            if item.label.trim().is_empty() || item.command.trim().is_empty() {
                return Err(ConfigError::Parse(
                    "custom context command needs a label and command".to_owned(),
                ));
            }
        }
        for root in &self.roots {
            if root.buffer_size_kb == 0 {
                return Err(ConfigError::ZeroInterval("root.buffer_size_kb"));
            }
            if root.rescan_schedule == RescanSchedule::Hours && root.rescan_every_hours == 0 {
                return Err(ConfigError::ZeroInterval("root.rescan_every_hours"));
            }
            if root.rescan_schedule == RescanSchedule::Daily {
                let bytes = root.rescan_daily_at.as_bytes();
                if bytes.len() != 5
                    || bytes[2] != b':'
                    || !bytes[..2].iter().all(u8::is_ascii_digit)
                    || !bytes[3..].iter().all(u8::is_ascii_digit)
                {
                    return Err(ConfigError::Parse(
                        "root.rescan_daily_at must be HH:MM".to_owned(),
                    ));
                }
                let hour: u32 = root.rescan_daily_at[..2].parse().unwrap_or(99);
                let minute: u32 = root.rescan_daily_at[3..].parse().unwrap_or(99);
                if hour > 23 || minute > 59 {
                    return Err(ConfigError::Parse(
                        "root.rescan_daily_at must be a valid time".to_owned(),
                    ));
                }
            }
        }
        let mut ids = HashSet::with_capacity(self.roots.len());
        for root in &self.roots {
            if !ids.insert(root.id) {
                return Err(ConfigError::DuplicateRootId(root.id));
            }
            let raw = root.raw_path()?;
            validate_root_path(&raw)?;
        }
        Ok(())
    }

    /// Validate and remove roots that are duplicates or ancestors of deeper roots.
    pub fn normalized(mut self) -> Result<Self, ConfigError> {
        self.validate()?;
        self.roots = normalize_roots(self.roots)?;
        Ok(self)
    }
}

/// Validate root paths and remove duplicates/ancestors, keeping the deepest root.
pub fn normalize_roots(roots: Vec<RootConfig>) -> Result<Vec<RootConfig>, ConfigError> {
    let mut ids = HashSet::with_capacity(roots.len());
    let mut paths = Vec::with_capacity(roots.len());
    for root in &roots {
        if !ids.insert(root.id) {
            return Err(ConfigError::DuplicateRootId(root.id));
        }
        let raw = root.raw_path()?;
        validate_root_path(&raw)?;
        paths.push(raw);
    }

    let mut keep = vec![true; roots.len()];
    for (i, path) in paths.iter().enumerate() {
        let current = comparable_root(path);
        for (j, other) in paths.iter().enumerate() {
            if i == j {
                continue;
            }
            let other = comparable_root(other);
            let duplicate_of_earlier = j < i && current == other;
            let ancestor_of_other = is_strict_ancestor(current, other);
            if duplicate_of_earlier || ancestor_of_other {
                keep[i] = false;
                break;
            }
        }
    }

    Ok(roots
        .into_iter()
        .zip(keep)
        .filter_map(|(root, keep)| keep.then_some(root))
        .collect())
}

fn comparable_root(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    &path[..end]
}

fn is_strict_ancestor(ancestor: &[u8], descendant: &[u8]) -> bool {
    ancestor.len() < descendant.len()
        && descendant.starts_with(ancestor)
        && descendant[ancestor.len()] == b'/'
}

fn validate_root_path(path: &[u8]) -> Result<(), ConfigError> {
    if path.is_empty() {
        return Err(ConfigError::InvalidRootPath(
            "path must not be empty".to_owned(),
        ));
    }
    if path.len() > MAX_ROOT_PATH_BYTES {
        return Err(ConfigError::InvalidRootPath(format!(
            "path exceeds {MAX_ROOT_PATH_BYTES} bytes"
        )));
    }
    if path.contains(&0) {
        return Err(ConfigError::InvalidRootPath(
            "path contains a NUL byte".to_owned(),
        ));
    }
    if path[0] != b'/' {
        return Err(ConfigError::InvalidRootPath(
            "path must be absolute".to_owned(),
        ));
    }
    if path.iter().all(|&byte| byte == b'/') {
        return Err(ConfigError::InvalidRootPath(
            "path must not be the filesystem root".to_owned(),
        ));
    }
    for prefix in PSEUDO_FS_ROOTS {
        if path.starts_with(prefix) && path.get(prefix.len()).is_none_or(|&byte| byte == b'/') {
            return Err(ConfigError::InvalidRootPath(format!(
                "path is inside pseudo-filesystem {}",
                String::from_utf8_lossy(prefix)
            )));
        }
    }
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, ConfigError> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(ConfigError::InvalidRootPathHex(
            "hex string must have even length".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for index in (0..bytes.len()).step_by(2) {
        let high = hex_digit(bytes[index])?;
        let low = hex_digit(bytes[index + 1])?;
        out.push((high << 4) | low);
    }
    if out.contains(&0) {
        return Err(ConfigError::InvalidRootPathHex(
            "decoded path contains a NUL byte".to_owned(),
        ));
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Result<u8, ConfigError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(ConfigError::InvalidRootPathHex(format!(
            "invalid hex digit '{}'",
            char::from(byte)
        ))),
    }
}

/// Serialize configuration to TOML.
pub fn to_toml(config: &AppConfig) -> Result<String, ConfigError> {
    toml::to_string_pretty(config).map_err(|error| ConfigError::Serialize(error.to_string()))
}

/// Parse and validate configuration from TOML.
pub fn from_toml(text: &str) -> Result<AppConfig, ConfigError> {
    let mut config: AppConfig =
        toml::from_str(text).map_err(|error| ConfigError::Parse(error.to_string()))?;
    if config.version == 1 {
        // v1 had only the root/timer fields; all new sections are serde-defaulted.
        config.version = CONFIG_VERSION;
    }
    config.validate()?;
    Ok(config)
}

/// User-scoped XDG directories for leapsearch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgDirs {
    /// Configuration directory.
    pub config_dir: PathBuf,
    /// Cache directory (snapshots, journal, fallback runtime dir).
    pub cache_dir: PathBuf,
    /// Runtime directory (lock and IPC socket).
    pub runtime_dir: PathBuf,
}

impl XdgDirs {
    /// Resolve directories from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(&|name| std::env::var_os(name))
    }

    /// Resolve directories from an injected environment lookup.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        let config_base = match lookup_xdg(lookup, "XDG_CONFIG_HOME") {
            Some(base) => base.join("leapsearch"),
            None => home_for_fallback(lookup)?
                .join(".config")
                .join("leapsearch"),
        };
        let cache_base = match lookup_xdg(lookup, "XDG_CACHE_HOME") {
            Some(base) => base.join("leapsearch"),
            None => home_for_fallback(lookup)?.join(".cache").join("leapsearch"),
        };
        let runtime_base = match lookup_xdg(lookup, "XDG_RUNTIME_DIR") {
            Some(base) => base.join("leapsearch"),
            None => cache_base.join("run"),
        };
        Ok(Self {
            config_dir: config_base,
            cache_dir: cache_base,
            runtime_dir: runtime_base,
        })
    }

    /// Path to the TOML configuration file.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Path to the single-instance lock file.
    pub fn lock_file(&self) -> PathBuf {
        self.runtime_dir.join("instance.lock")
    }

    /// Path to the IPC socket.
    pub fn socket_file(&self) -> PathBuf {
        self.runtime_dir.join("ipc.sock")
    }

    /// Path to snapshot slot A.
    pub fn snapshot_a(&self) -> PathBuf {
        self.cache_dir.join("snapshot.a")
    }

    /// Path to snapshot slot B.
    pub fn snapshot_b(&self) -> PathBuf {
        self.cache_dir.join("snapshot.b")
    }

    /// Path to the append-only journal.
    pub fn journal_file(&self) -> PathBuf {
        self.cache_dir.join("journal.log")
    }
}

fn lookup_xdg(lookup: &dyn Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    let value = lookup(name)?;
    let bytes = value.as_os_str().as_bytes();
    if bytes.first() == Some(&b'/') && !bytes.contains(&0) {
        Some(PathBuf::from(value))
    } else {
        None
    }
}

fn home_for_fallback(lookup: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, ConfigError> {
    let Some(home) = lookup("HOME") else {
        return Err(ConfigError::NoHome);
    };
    let bytes = home.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err(ConfigError::NoHome);
    }
    if bytes.first() != Some(&b'/') || bytes.contains(&0) {
        return Err(ConfigError::InvalidRootPath(
            "HOME must be an absolute path".to_owned(),
        ));
    }
    Ok(PathBuf::from(home))
}

/// Read `$HOME` as raw bytes and verify it is a non-empty absolute path.
pub fn home_dir_bytes() -> Result<Vec<u8>, ConfigError> {
    let Some(home) = std::env::var_os("HOME") else {
        return Err(ConfigError::NoHome);
    };
    let bytes = home.as_os_str().as_bytes().to_vec();
    if bytes.is_empty() {
        return Err(ConfigError::NoHome);
    }
    if bytes.first() != Some(&b'/') || bytes.contains(&0) {
        return Err(ConfigError::InvalidRootPath(
            "HOME must be an absolute path".to_owned(),
        ));
    }
    Ok(bytes)
}

/// Load and validate a configuration file.
pub fn load_config_file(path: &Path) -> Result<AppConfig, ConfigError> {
    let bytes = fs::read(path)
        .map_err(|error| ConfigError::Io(format!("failed to read {}: {error}", path.display())))?;
    let text = String::from_utf8(bytes).map_err(|error| {
        ConfigError::Parse(format!("{} is not valid UTF-8: {error}", path.display()))
    })?;
    from_toml(&text)
}

/// Validate and atomically save a configuration file with private permissions.
pub fn save_config_file(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    config.validate()?;
    let text = to_toml(config)?;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        ensure_private_dir(dir)?;
    }

    let file_name = path.file_name().ok_or_else(|| {
        ConfigError::Io(format!("config path has no file name: {}", path.display()))
    })?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = match parent {
        Some(dir) => dir.join(&tmp_name),
        None => PathBuf::from(&tmp_name),
    };

    let result = write_and_replace(&tmp_path, path, text.as_bytes(), parent);
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn write_and_replace(
    tmp_path: &Path,
    target: &Path,
    bytes: &[u8],
    parent: Option<&Path>,
) -> Result<(), ConfigError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(tmp_path)
        .map_err(|error| io_error("create temporary config file", tmp_path, error))?;
    fs::set_permissions(tmp_path, Permissions::from_mode(0o600))
        .map_err(|error| io_error("set config file permissions", tmp_path, error))?;
    file.write_all(bytes)
        .map_err(|error| io_error("write temporary config file", tmp_path, error))?;
    file.sync_all()
        .map_err(|error| io_error("fsync temporary config file", tmp_path, error))?;
    drop(file);
    fs::rename(tmp_path, target).map_err(|error| io_error("replace config file", target, error))?;
    if let Some(dir) = parent
        && let Ok(dir_file) = File::open(dir)
    {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), ConfigError> {
    let mut missing = Vec::new();
    let mut current = Some(dir);
    while let Some(path) = current {
        if path.as_os_str().is_empty() || path == Path::new(".") {
            break;
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(ConfigError::Io(format!(
                        "{} exists and is not a directory",
                        path.display()
                    )));
                }
                break;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing.push(path.to_path_buf());
                current = path.parent();
            }
            Err(error) => return Err(io_error("inspect config directory", path, error)),
        }
    }
    for path in missing.iter().rev() {
        fs::create_dir(path).map_err(|error| io_error("create config directory", path, error))?;
        fs::set_permissions(path, Permissions::from_mode(0o700))
            .map_err(|error| io_error("set config directory permissions", path, error))?;
    }
    if dir != Path::new(".") && !dir.as_os_str().is_empty() {
        fs::set_permissions(dir, Permissions::from_mode(0o700))
            .map_err(|error| io_error("set config directory permissions", dir, error))?;
    }
    Ok(())
}

fn io_error(action: &str, path: &Path, error: std::io::Error) -> ConfigError {
    ConfigError::Io(format!("{action} {}: {error}", path.display()))
}

/// Load an existing config file or create the first-run config when absent.
pub fn load_or_create_at(
    config_path: &Path,
    home: Option<&[u8]>,
) -> Result<(AppConfig, bool), ConfigError> {
    match fs::symlink_metadata(config_path) {
        Ok(_) => {
            let config = load_config_file(config_path)?;
            Ok((config, false))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let home_bytes = match home {
                Some(home) => home.to_vec(),
                None => home_dir_bytes()?,
            };
            let config = AppConfig::default_with_home(&home_bytes)?;
            config.validate()?;
            save_config_file(config_path, &config)?;
            Ok((config, true))
        }
        Err(error) => Err(io_error("inspect config file", config_path, error)),
    }
}

/// Load or create the configuration at [`XdgDirs::config_file`].
pub fn load_or_create_config(
    dirs: &XdgDirs,
    home: Option<&[u8]>,
) -> Result<(AppConfig, bool), ConfigError> {
    load_or_create_at(&dirs.config_file(), home)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;

    fn test_exclusions() -> Vec<String> {
        DEFAULT_EXCLUSIONS
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect()
    }

    fn root(id: u32, path: &str) -> RootConfig {
        RootConfig::from_raw_path(id, path.as_bytes(), &[])
    }

    #[test]
    fn defaults_have_expected_values() {
        let config = AppConfig::default_with_home(b"/home/alice").unwrap();
        assert_eq!(config.version, CONFIG_VERSION);
        assert_eq!(config.reconcile_interval_secs, DEFAULT_RECONCILE_SECS);
        assert_eq!(config.journal_fsync_secs, DEFAULT_FSYNC_SECS);
        assert_eq!(
            config.checkpoint_period_secs,
            DEFAULT_CHECKPOINT_PERIOD_SECS
        );
        assert_eq!(
            config.checkpoint_journal_bytes,
            DEFAULT_CHECKPOINT_JOURNAL_BYTES
        );
        assert_eq!(config.roots.len(), 1);
        let root = &config.roots[0];
        assert_eq!(root.id, 0);
        assert_eq!(root.path.as_deref(), Some("/home/alice"));
        assert_eq!(root.path_hex, None);
        assert!(!root.cross_mounts);
        assert!(!root.follow_symlinks);
        assert!(root.include_hidden);
        assert_eq!(root.exclusions, test_exclusions());
        assert_eq!(config.fonts_colors.color_scheme, ColorScheme::System);
        assert_eq!(config.fonts_colors.theme, DEFAULT_THEME_ID);
        assert_eq!(config.validate(), Ok(()));
    }

    #[test]
    fn theme_and_color_scheme_roundtrip_and_validation() {
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        config.fonts_colors.color_scheme = ColorScheme::Light;
        config.fonts_colors.theme = "catppuccin".to_owned();
        let text = to_toml(&config).unwrap();
        let parsed = from_toml(&text).unwrap();
        assert_eq!(parsed.fonts_colors.color_scheme, ColorScheme::Light);
        assert_eq!(parsed.fonts_colors.theme, "catppuccin");
        config.fonts_colors.theme = "not-a-theme".to_owned();
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("fonts_colors.theme")
        );
    }

    #[test]
    fn home_validation_errors() {
        assert_eq!(AppConfig::default_with_home(b""), Err(ConfigError::NoHome));
        for bad in [
            b"home/alice".as_slice(),
            b"/".as_slice(),
            b"/home/alice\0".as_slice(),
            b"/proc".as_slice(),
            b"/proc/self".as_slice(),
            b"/sys".as_slice(),
            b"/sys/fs".as_slice(),
            b"/dev".as_slice(),
            b"/dev/shm".as_slice(),
            b"/run".as_slice(),
            b"/run/user/1000".as_slice(),
        ] {
            assert!(
                matches!(
                    AppConfig::default_with_home(bad),
                    Err(ConfigError::InvalidRootPath(_))
                ),
                "expected invalid root path for {bad:?}"
            );
        }

        assert!(AppConfig::default_with_home(b"/process").is_ok());
        assert!(AppConfig::default_with_home(b"/runway/user").is_ok());

        let mut too_long = vec![b'/'];
        too_long.resize(MAX_ROOT_PATH_BYTES + 1, b'a');
        assert!(matches!(
            AppConfig::default_with_home(&too_long),
            Err(ConfigError::InvalidRootPath(_))
        ));
        let mut max_len = vec![b'/'];
        max_len.resize(MAX_ROOT_PATH_BYTES, b'a');
        assert!(AppConfig::default_with_home(&max_len).is_ok());
    }

    #[test]
    fn utf8_and_path_hex_roundtrip() {
        let utf8 = RootConfig::from_raw_path(0, b"/home/alice", &[]);
        assert_eq!(utf8.path.as_deref(), Some("/home/alice"));
        assert_eq!(utf8.path_hex, None);
        assert_eq!(utf8.raw_path().unwrap(), b"/home/alice");

        let raw = b"/home/\xffuser".to_vec();
        let non_utf8 = RootConfig::from_raw_path(1, &raw, &[]);
        assert_eq!(non_utf8.path, None);
        assert_eq!(non_utf8.path_hex.as_deref(), Some("2f686f6d652fff75736572"));
        assert_eq!(non_utf8.raw_path().unwrap(), raw);

        let nul = b"/home/a\0b".to_vec();
        let with_nul = RootConfig::from_raw_path(2, &nul, &[]);
        assert_eq!(with_nul.path, None);
        assert!(with_nul.path_hex.is_some());
        assert_eq!(
            with_nul.raw_path(),
            Err(ConfigError::InvalidRootPathHex(
                "decoded path contains a NUL byte".to_owned()
            ))
        );

        let uppercase = RootConfig {
            id: 3,
            path: None,
            path_hex: Some("2F486F6D65".to_owned()),
            cross_mounts: false,
            follow_symlinks: false,
            include_hidden: true,
            exclusions: Vec::new(),
            ..RootConfig::from_raw_path(0, b"/", &[])
        };
        assert_eq!(uppercase.raw_path().unwrap(), b"/Home");
    }

    #[test]
    fn hex_and_root_field_validation_errors() {
        let mut root = root(0, "/home/alice");
        root.path = None;
        root.path_hex = Some("abc".to_owned());
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootPathHex(_))
        ));

        root.path_hex = Some("zz".to_owned());
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootPathHex(_))
        ));

        root.path_hex = Some("00".to_owned());
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootPathHex(_))
        ));

        root.path = Some("/home/alice".to_owned());
        root.path_hex = Some("2f686f6d65".to_owned());
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootFields(_))
        ));

        root.path = None;
        root.path_hex = None;
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootFields(_))
        ));

        root.path = Some("/home/a\0b".to_owned());
        assert!(matches!(
            root.raw_path(),
            Err(ConfigError::InvalidRootPath(_))
        ));
    }

    #[test]
    fn toml_roundtrip_preserves_utf8_and_path_hex_roots() {
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        let mut hex_root = RootConfig::from_raw_path(1, b"/data/\xff", &["*.tmp".to_owned()]);
        hex_root.include_hidden = false;
        config.roots.push(hex_root);

        let text = to_toml(&config).unwrap();
        assert!(text.contains("path_hex = \"2f646174612fff\""));
        let parsed = from_toml(&text).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn toml_rejects_unknown_missing_and_wrong_version_fields() {
        let config = AppConfig::default_with_home(b"/home/alice").unwrap();
        let text = to_toml(&config).unwrap();

        let unknown_top = format!("mystery = true\n{text}");
        assert!(matches!(
            from_toml(&unknown_top),
            Err(ConfigError::Parse(_))
        ));

        let unknown_root = format!("{text}mystery = true\n");
        assert!(matches!(
            from_toml(&unknown_root),
            Err(ConfigError::Parse(_))
        ));

        let missing = text.replacen("reconcile_interval_secs =", "removed =", 1);
        assert!(matches!(from_toml(&missing), Err(ConfigError::Parse(_))));

        let wrong_version = text.replacen("version = 2", "version = 3", 1);
        assert_eq!(
            from_toml(&wrong_version),
            Err(ConfigError::VersionMismatch {
                found: 3,
                expected: CONFIG_VERSION
            })
        );
    }

    #[test]
    fn update_settings_default_on_and_roundtrip_without_section() {
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        assert!(config.updates.check_on_startup);
        assert!(!config.updates.auto_update);
        let text = to_toml(&config).unwrap();
        let start = text.find("[updates]").expect("updates section");
        let end = text[start + 1..]
            .find("\n[")
            .map(|offset| start + 1 + offset)
            .unwrap_or(text.len());
        let legacy = format!("{}{}", &text[..start], &text[end..]);
        let parsed = from_toml(&legacy).unwrap();
        assert!(parsed.updates.check_on_startup);
        assert!(!parsed.updates.auto_update);

        config.updates.check_on_startup = false;
        config.updates.auto_update = true;
        let roundtrip = from_toml(&to_toml(&config).unwrap()).unwrap();
        assert_eq!(roundtrip.updates, config.updates);
    }

    #[test]
    fn normalize_roots_keeps_deepest_and_first_duplicate() {
        let roots = vec![
            root(0, "/home/a"),
            root(1, "/home/a/b"),
            root(2, "/home/ab"),
            root(3, "/home/a/b"),
            root(4, "/home/a/c"),
            root(5, "/home/dup"),
            root(6, "/home/dup"),
            root(7, "/home/slash/"),
            root(8, "/home/slash/deep"),
        ];
        let normalized = normalize_roots(roots).unwrap();
        let ids: Vec<u32> = normalized.iter().map(|root| root.id).collect();
        assert_eq!(ids, vec![1, 2, 4, 5, 8]);

        let config = AppConfig {
            roots: vec![root(0, "/home/a"), root(1, "/home/a/b")],
            ..AppConfig::default_with_home(b"/home/alice").unwrap()
        };
        assert_eq!(config.validate(), Ok(()));
        let normalized = config.normalized().unwrap();
        assert_eq!(normalized.roots.len(), 1);
        assert_eq!(normalized.roots[0].id, 1);
    }

    #[test]
    fn pseudo_fs_roots_are_rejected() {
        for path in [
            "/proc",
            "/proc/self",
            "/sys",
            "/sys/fs",
            "/dev",
            "/dev/shm",
            "/run",
            "/run/user/1000",
        ] {
            let config = AppConfig {
                roots: vec![root(0, path)],
                ..AppConfig::default_with_home(b"/home/alice").unwrap()
            };
            assert!(
                matches!(config.validate(), Err(ConfigError::InvalidRootPath(_))),
                "expected rejection for {path}"
            );
        }
        for path in ["/process", "/system", "/device", "/runway"] {
            let config = AppConfig {
                roots: vec![root(0, path)],
                ..AppConfig::default_with_home(b"/home/alice").unwrap()
            };
            assert_eq!(config.validate(), Ok(()), "expected acceptance for {path}");
        }
    }

    #[test]
    fn validate_rejects_invalid_timers_ids_roots_and_version() {
        let base = AppConfig::default_with_home(b"/home/alice").unwrap();

        let mut config = base.clone();
        config.reconcile_interval_secs = 0;
        assert_eq!(
            config.validate(),
            Err(ConfigError::ZeroInterval("reconcile_interval_secs"))
        );

        let mut config = base.clone();
        config.journal_fsync_secs = 0;
        assert_eq!(
            config.validate(),
            Err(ConfigError::ZeroInterval("journal_fsync_secs"))
        );

        let mut config = base.clone();
        config.checkpoint_period_secs = 0;
        assert_eq!(
            config.validate(),
            Err(ConfigError::ZeroInterval("checkpoint_period_secs"))
        );

        let mut config = base.clone();
        config.checkpoint_journal_bytes = 0;
        assert_eq!(
            config.validate(),
            Err(ConfigError::ZeroInterval("checkpoint_journal_bytes"))
        );

        let mut config = base.clone();
        config.roots.clear();
        assert_eq!(config.validate(), Err(ConfigError::NoRoots));

        let mut config = base.clone();
        config.version = 99;
        assert_eq!(
            config.validate(),
            Err(ConfigError::VersionMismatch {
                found: 99,
                expected: CONFIG_VERSION
            })
        );

        let mut config = base;
        config.roots.push(root(0, "/other"));
        assert_eq!(config.validate(), Err(ConfigError::DuplicateRootId(0)));

        for bad in ["/", "relative", "//", "/home/a\0b"] {
            let config = AppConfig {
                roots: vec![root(0, bad)],
                ..AppConfig::default_with_home(b"/home/alice").unwrap()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(ConfigError::InvalidRootPath(_) | ConfigError::InvalidRootPathHex(_))
                ),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn xdg_resolution_uses_absolute_xdg_values() {
        let env = |name: &str| match name {
            "HOME" => Some(OsString::from("/home/u")),
            "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
            "XDG_CACHE_HOME" => Some(OsString::from("/cache")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/42")),
            _ => None,
        };
        let dirs = XdgDirs::from_lookup(&env).unwrap();
        assert_eq!(dirs.config_dir, PathBuf::from("/cfg/leapsearch"));
        assert_eq!(dirs.cache_dir, PathBuf::from("/cache/leapsearch"));
        assert_eq!(dirs.runtime_dir, PathBuf::from("/run/user/42/leapsearch"));
        assert_eq!(
            dirs.config_file(),
            PathBuf::from("/cfg/leapsearch/config.toml")
        );
        assert_eq!(
            dirs.lock_file(),
            PathBuf::from("/run/user/42/leapsearch/instance.lock")
        );
        assert_eq!(
            dirs.socket_file(),
            PathBuf::from("/run/user/42/leapsearch/ipc.sock")
        );
        assert_eq!(
            dirs.snapshot_a(),
            PathBuf::from("/cache/leapsearch/snapshot.a")
        );
        assert_eq!(
            dirs.snapshot_b(),
            PathBuf::from("/cache/leapsearch/snapshot.b")
        );
        assert_eq!(
            dirs.journal_file(),
            PathBuf::from("/cache/leapsearch/journal.log")
        );
    }

    #[test]
    fn xdg_ignores_relative_or_empty_values_and_falls_back_to_home() {
        let env = |name: &str| match name {
            "HOME" => Some(OsString::from("/home/u")),
            "XDG_CONFIG_HOME" => Some(OsString::from("relative/cfg")),
            "XDG_CACHE_HOME" => Some(OsString::from("")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("relative/run")),
            _ => None,
        };
        let dirs = XdgDirs::from_lookup(&env).unwrap();
        assert_eq!(dirs.config_dir, PathBuf::from("/home/u/.config/leapsearch"));
        assert_eq!(dirs.cache_dir, PathBuf::from("/home/u/.cache/leapsearch"));
        assert_eq!(
            dirs.runtime_dir,
            PathBuf::from("/home/u/.cache/leapsearch/run")
        );
    }

    #[test]
    fn xdg_runtime_falls_back_to_cache_dir_run() {
        let env = |name: &str| match name {
            "HOME" => Some(OsString::from("/home/u")),
            "XDG_CACHE_HOME" => Some(OsString::from("/cache")),
            _ => None,
        };
        let dirs = XdgDirs::from_lookup(&env).unwrap();
        assert_eq!(dirs.config_dir, PathBuf::from("/home/u/.config/leapsearch"));
        assert_eq!(dirs.cache_dir, PathBuf::from("/cache/leapsearch"));
        assert_eq!(dirs.runtime_dir, PathBuf::from("/cache/leapsearch/run"));
    }

    #[test]
    fn xdg_requires_home_only_for_fallbacks() {
        let no_home_no_xdg = |_: &str| -> Option<OsString> { None };
        assert_eq!(
            XdgDirs::from_lookup(&no_home_no_xdg).unwrap_err(),
            ConfigError::NoHome
        );

        let all_xdg = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
            "XDG_CACHE_HOME" => Some(OsString::from("/cache")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("/rt")),
            _ => None,
        };
        assert!(XdgDirs::from_lookup(&all_xdg).is_ok());

        let missing_cache_only = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("/rt")),
            _ => None,
        };
        assert_eq!(
            XdgDirs::from_lookup(&missing_cache_only).unwrap_err(),
            ConfigError::NoHome
        );

        let relative_home = |name: &str| match name {
            "HOME" => Some(OsString::from("home/u")),
            _ => None,
        };
        assert!(matches!(
            XdgDirs::from_lookup(&relative_home),
            Err(ConfigError::InvalidRootPath(_))
        ));

        let empty_home = |name: &str| match name {
            "HOME" => Some(OsString::from("")),
            _ => None,
        };
        assert_eq!(
            XdgDirs::from_lookup(&empty_home).unwrap_err(),
            ConfigError::NoHome
        );
    }

    #[test]
    fn xdg_preserves_non_utf8_raw_bytes() {
        let env = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(OsString::from_vec(b"/cfg/\xff".to_vec())),
            "XDG_CACHE_HOME" => Some(OsString::from_vec(b"/cache/\xfe".to_vec())),
            "XDG_RUNTIME_DIR" => Some(OsString::from_vec(b"/rt/\xfd".to_vec())),
            _ => None,
        };
        let dirs = XdgDirs::from_lookup(&env).unwrap();
        assert_eq!(
            dirs.config_dir.as_os_str().as_bytes(),
            b"/cfg/\xff/leapsearch"
        );
        assert_eq!(
            dirs.cache_dir.as_os_str().as_bytes(),
            b"/cache/\xfe/leapsearch"
        );
        assert_eq!(
            dirs.runtime_dir.as_os_str().as_bytes(),
            b"/rt/\xfd/leapsearch"
        );
    }

    #[test]
    fn save_and_load_config_file_roundtrip_with_private_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp
            .path()
            .join("nested")
            .join("leapsearch")
            .join("config.toml");
        let config = AppConfig::default_with_home(b"/home/alice").unwrap();

        save_config_file(&config_path, &config).unwrap();

        let dir_meta = fs::metadata(config_path.parent().unwrap()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let file_meta = fs::metadata(&config_path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        assert!(!config_path.with_file_name("config.toml.tmp").exists());
        assert_eq!(load_config_file(&config_path).unwrap(), config);

        let mut updated = config.clone();
        updated.reconcile_interval_secs = 123;
        save_config_file(&config_path, &updated).unwrap();
        assert_eq!(load_config_file(&config_path).unwrap(), updated);
        let file_meta = fs::metadata(&config_path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn save_config_file_rejects_invalid_before_touching_disk() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("not-created").join("config.toml");
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        config.version = CONFIG_VERSION + 1;

        assert!(matches!(
            save_config_file(&config_path, &config),
            Err(ConfigError::VersionMismatch { .. })
        ));
        assert!(!config_path.parent().unwrap().exists());
    }

    #[test]
    fn load_config_file_reports_io_and_parse_errors() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.toml");
        assert!(matches!(
            load_config_file(&missing),
            Err(ConfigError::Io(_))
        ));

        let invalid_utf8 = temp.path().join("invalid-utf8.toml");
        fs::write(&invalid_utf8, [0xff, 0xfe]).unwrap();
        assert!(matches!(
            load_config_file(&invalid_utf8),
            Err(ConfigError::Parse(_))
        ));

        let invalid_toml = temp.path().join("invalid.toml");
        fs::write(&invalid_toml, "version = [").unwrap();
        assert!(matches!(
            load_config_file(&invalid_toml),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn load_or_create_at_creates_then_loads_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("leapsearch").join("config.toml");

        let (config, created) = load_or_create_at(&config_path, Some(b"/home/alice")).unwrap();
        assert!(created);
        assert_eq!(
            config,
            AppConfig::default_with_home(b"/home/alice").unwrap()
        );
        let dir_meta = fs::metadata(config_path.parent().unwrap()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let file_meta = fs::metadata(&config_path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);

        let (loaded, created) = load_or_create_at(&config_path, Some(b"/home/bob")).unwrap();
        assert!(!created);
        assert_eq!(loaded, config);

        let mut modified = config.clone();
        modified.reconcile_interval_secs = 77;
        save_config_file(&config_path, &modified).unwrap();
        let before = fs::read(&config_path).unwrap();

        let (loaded, created) = load_or_create_at(&config_path, Some(b"/home/bob")).unwrap();
        assert!(!created);
        assert_eq!(loaded, modified);
        assert_eq!(fs::read(&config_path).unwrap(), before);
    }

    #[test]
    fn load_or_create_at_never_overwrites_invalid_existing_config() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        fs::write(&config_path, "not valid toml = [").unwrap();

        let result = load_or_create_at(&config_path, Some(b"/home/alice"));
        assert!(matches!(result, Err(ConfigError::Parse(_))));
        assert_eq!(
            fs::read_to_string(&config_path).unwrap(),
            "not valid toml = ["
        );

        let (config, created) =
            load_or_create_at(&temp.path().join("new.toml"), Some(b"/home/alice")).unwrap();
        assert!(created);
        assert_eq!(config.version, CONFIG_VERSION);

        assert_eq!(
            load_or_create_at(&temp.path().join("empty-home.toml"), Some(b"")),
            Err(ConfigError::NoHome)
        );
        assert!(!temp.path().join("empty-home.toml").exists());
    }

    #[test]
    fn load_or_create_config_uses_xdg_config_file() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = XdgDirs {
            config_dir: temp.path().join("cfg"),
            cache_dir: temp.path().join("cache"),
            runtime_dir: temp.path().join("run"),
        };
        let (config, created) = load_or_create_config(&dirs, Some(b"/home/alice")).unwrap();
        assert!(created);
        assert_eq!(
            config,
            AppConfig::default_with_home(b"/home/alice").unwrap()
        );
        assert!(dirs.config_file().exists());
        assert_eq!(load_config_file(&dirs.config_file()).unwrap(), config);
    }
    #[test]
    fn v1_config_migrates_to_v2_and_new_sections_roundtrip() {
        let v1 = "version = 1\nreconcile_interval_secs = 60\njournal_fsync_secs = 5\ncheckpoint_period_secs = 300\ncheckpoint_journal_bytes = 1048576\n[[roots]]\nid = 0\npath = \"/home/alice\"\ncross_mounts = false\nfollow_symlinks = false\ninclude_hidden = true\nexclusions = []\n";
        let migrated = from_toml(v1).unwrap();
        assert_eq!(migrated.version, CONFIG_VERSION);
        assert!(migrated.ui.run_in_background);
        assert_eq!(migrated.view.zoom_percent, 100);
        assert_eq!(migrated.history.search_history_days, 90);
        assert!(migrated.filters.is_empty());
        assert!(migrated.bookmarks.is_empty());

        let mut cfg = AppConfig::default_with_home(b"/home/alice").unwrap();
        cfg.ui.run_in_background = false;
        cfg.view.zoom_percent = 150;
        cfg.view.size_format = SizeFormat::Mb;
        cfg.view.alternate_row_color = true;
        cfg.search.operator_precedence = OperatorPrecedence::OrThenAnd;
        cfg.results.hide_results_when_search_empty = true;
        cfg.history.search_history_days = 30;
        cfg.indexes.index_date_accessed = true;
        cfg.exclude.folders.push("~/.cache/**".to_owned());
        cfg.exclude.exclude_hidden = true;
        cfg.fonts_colors.selected.foreground = Some("#ff0000".to_owned());
        cfg.filters.push(FilterConfig {
            name: "Rust".to_owned(),
            query: "ext:rs".to_owned(),
            builtin: false,
            shortcut: String::new(),
        });
        cfg.bookmarks.push(BookmarkConfig {
            name: "Reports".to_owned(),
            query: "report".to_owned(),
            filter: String::new(),
            sort: SortField::Name,
            sort_descending: true,
            view: ViewMode::LargeThumbnails,
        });
        cfg.file_lists.push(FileListConfig {
            id: 1,
            name: "List".to_owned(),
            path: "/tmp/list.txt".to_owned(),
            monitor_changes: false,
            enabled: true,
        });
        cfg.shortcuts.push(ShortcutBinding {
            command: "file.export".to_owned(),
            shortcut: "ctrl+shift+e".to_owned(),
            global: false,
        });
        cfg.context_menu.custom.push(CustomContextCommand {
            id: "custom-1".to_owned(),
            label: "Echo".to_owned(),
            command: "/bin/echo %p".to_owned(),
            visibility: ContextMenuVisibility::ShiftOnly,
        });
        cfg.run_counts.insert(
            "2f746d702f61".to_owned(),
            RunCountRecord {
                count: 3,
                last_run_unix: 42,
            },
        );
        cfg.roots[0].monitor_changes = false;
        cfg.roots[0].buffer_size_kb = 2048;
        cfg.roots[0].rescan_schedule = RescanSchedule::Daily;
        cfg.roots[0].rescan_daily_at = "04:30".to_owned();

        let text = to_toml(&cfg).unwrap();
        let back = from_toml(&text).unwrap();
        assert_eq!(back, cfg);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        save_config_file(&path, &cfg).unwrap();
        assert_eq!(load_config_file(&path).unwrap(), cfg);

        let mut invalid = cfg.clone();
        invalid.view.zoom_percent = 999;
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.roots[0].rescan_schedule = RescanSchedule::Hours;
        invalid.roots[0].rescan_every_hours = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.roots[0].rescan_daily_at = "25:00".to_owned();
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.roots[0].buffer_size_kb = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.filters[0].name.clear();
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.bookmarks[0].name.clear();
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.file_lists[0].path.clear();
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.shortcuts[0].command.clear();
        assert!(invalid.validate().is_err());
        let mut invalid = cfg.clone();
        invalid.context_menu.custom[0].command.clear();
        assert!(invalid.validate().is_err());
    }
    #[test]
    fn metadata_policy_controls_collected_fields() {
        use leapsearch_types::{FileKind, ObjectMeta, Timestamp, ValidField};
        let mut meta = ObjectMeta {
            kind: FileKind::File,
            size: 4096,
            mode: 0o100644,
            mtime: Timestamp { sec: 10, nsec: 1 },
            ctime: Timestamp { sec: 11, nsec: 2 },
            btime: Timestamp { sec: 12, nsec: 3 },
            atime: Timestamp { sec: 13, nsec: 4 },
            validity: ValidField::SIZE
                | ValidField::MODE
                | ValidField::MTIME
                | ValidField::CTIME
                | ValidField::BTIME
                | ValidField::ATIME,
            ..ObjectMeta::default()
        };
        let settings = IndexesSettings::default();
        let policy = MetadataPolicy::from_settings(&settings);
        assert!(policy.file_size && policy.date_modified && policy.date_created);
        assert!(!policy.date_accessed && !policy.attributes);
        policy.apply_to_meta(&mut meta);
        assert!(meta.has(ValidField::SIZE));
        assert!(meta.has(ValidField::MTIME));
        assert!(meta.has(ValidField::BTIME));
        assert!(!meta.has(ValidField::ATIME));
        assert!(!meta.has(ValidField::MODE));
        assert_eq!(meta.atime, Timestamp::default());
        assert_eq!(meta.mode, 0);

        let disabled = IndexesSettings {
            index_file_size: false,
            index_folder_size: false,
            compute_folder_sizes: false,
            index_date_created: false,
            index_date_modified: false,
            index_date_accessed: false,
            index_attributes: false,
            index_recent_changes: false,
            ..IndexesSettings::default()
        };
        let mut meta2 = ObjectMeta {
            kind: FileKind::File,
            size: 7,
            mode: 0o600,
            validity: ValidField::SIZE
                | ValidField::MODE
                | ValidField::MTIME
                | ValidField::BTIME
                | ValidField::ATIME,
            ..meta
        };
        let policy = MetadataPolicy::from_settings(&disabled);
        policy.apply_to_meta(&mut meta2);
        assert!(!meta2.has(ValidField::SIZE));
        assert_eq!(meta2.size, 0);
        assert!(!meta2.has(ValidField::MTIME));
        assert!(!meta2.has(ValidField::BTIME));
        assert!(!meta2.has(ValidField::ATIME));
        assert!(!meta2.has(ValidField::MODE));
        assert!(!policy.recent_changes);

        // Directory size follows folder-size or file-size policy.
        let mut dir = ObjectMeta {
            kind: FileKind::Dir,
            size: 4096,
            validity: ValidField::SIZE | ValidField::KIND,
            ..ObjectMeta::default()
        };
        let folder_only = MetadataPolicy {
            file_size: false,
            folder_size: true,
            ..MetadataPolicy::all()
        };
        folder_only.apply_to_meta(&mut dir);
        assert!(dir.has(ValidField::SIZE));
        assert_eq!(dir.size, 4096);
        let none = MetadataPolicy {
            file_size: false,
            folder_size: false,
            compute_folder_sizes: false,
            ..MetadataPolicy::all()
        };
        none.apply_to_meta(&mut dir);
        assert!(!dir.has(ValidField::SIZE));
    }

    #[test]
    fn recursive_folder_sizes_are_default_on_optional_and_bottom_up() {
        use leapsearch_types::{
            FileKind, ObjectMeta, ScanStats, ScannedEntry, ScannedRoot, ValidField,
        };
        assert!(IndexesSettings::default().compute_folder_sizes);
        let config = AppConfig::default_with_home(b"/home/alice").unwrap();
        assert!(config.indexes.compute_folder_sizes);
        let text = to_toml(&config).unwrap();
        assert!(text.contains("compute_folder_sizes = true"));
        let legacy_text: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("compute_folder_sizes ="))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            from_toml(&legacy_text)
                .unwrap()
                .indexes
                .compute_folder_sizes
        );

        let mut disabled = config.clone();
        disabled.indexes.compute_folder_sizes = false;
        let disabled_text = to_toml(&disabled).unwrap();
        assert!(disabled_text.contains("compute_folder_sizes = false"));
        assert!(
            !from_toml(&disabled_text)
                .unwrap()
                .indexes
                .compute_folder_sizes
        );

        let meta = |kind: FileKind, size: u64, validity: ValidField| ObjectMeta {
            kind,
            size,
            validity,
            ..ObjectMeta::default()
        };
        let base = || ScannedRoot {
            path: b"/root".to_vec(),
            root_meta: meta(FileKind::Dir, 4096, ValidField::SIZE | ValidField::KIND),
            entries: vec![
                ScannedEntry {
                    name: b"alpha.txt".to_vec(),
                    parent: None,
                    meta: meta(FileKind::File, 10, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"dir_a".to_vec(),
                    parent: None,
                    meta: meta(FileKind::Dir, 4096, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"nested".to_vec(),
                    parent: Some(1),
                    meta: meta(FileKind::Dir, 4096, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"gamma.txt".to_vec(),
                    parent: Some(2),
                    meta: meta(FileKind::File, 7, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"beta.txt".to_vec(),
                    parent: None,
                    meta: meta(FileKind::File, 5, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
                ScannedEntry {
                    name: b"link".to_vec(),
                    parent: None,
                    meta: meta(FileKind::Symlink, 3, ValidField::SIZE | ValidField::KIND),
                    incomplete: false,
                },
            ],
            stats: ScanStats::default(),
            cancelled: false,
        };

        let policy = MetadataPolicy::from_settings(&config.indexes);
        let mut scanned = base();
        policy.apply_to_scanned(&mut scanned);
        assert_eq!(scanned.root_meta.size, 22);
        assert_eq!(scanned.entries[0].meta.size, 10);
        assert_eq!(scanned.entries[1].meta.size, 7);
        assert_eq!(scanned.entries[2].meta.size, 7);
        assert_eq!(scanned.entries[3].meta.size, 7);
        assert_eq!(scanned.entries[4].meta.size, 5);
        assert_eq!(scanned.entries[5].meta.size, 3);

        let mut legacy = base();
        MetadataPolicy::from_settings(&disabled.indexes).apply_to_scanned(&mut legacy);
        assert_eq!(legacy.root_meta.size, 4096);
        assert_eq!(legacy.entries[1].meta.size, 4096);
        assert_eq!(legacy.entries[2].meta.size, 4096);
        assert_eq!(legacy.entries[3].meta.size, 7);
    }
}

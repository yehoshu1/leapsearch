//! Everything-style Options dialog: navigation tree, pages, footer actions.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::rc::Rc;

use anomaly_rune_ui::surface;
use anomaly_rune_ui::{
    Button, ButtonSize, ButtonTone, Callout, DensityProfile, NavItem, Paint, SettingsRow,
    SettingsSelect, SettingsShell, ShellStyle, StatusPill, Tone,
};
use leapsearch_app::config::{
    AppConfig, COLUMN_MAX_WIDTH, ContextMenuVisibility, FontsColorsSettings, HISTORY_RESULT_SORTS,
    ItemStyleConfig, LoadPriority, OperatorPrecedence, RescanSchedule, ResultFocus, SelectionStyle,
    SizeFormat, ToggleDefault, ViewMode, WindowSizePreset, column_min_width, column_width_message,
    column_width_valid,
};
use leapsearch_app::system::MountView;
use rune::tok::{self, type_};
use rune::{Align, Cx, El, TextEdit, col, el, row, text, text_input};
use rune_theme_opencode::icons;

use crate::app::SearchState;
use crate::commands;

/// One page in the Options navigation tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionsPage {
    Ui,
    Updates,
    Home,
    Search,
    Results,
    View,
    ContextMenu,
    FontsColors,
    Keyboard,
    History,
    Indexes,
    Mounts,
    Filesystems,
    Folders,
    FileLists,
    Exclude,
}

impl OptionsPage {
    /// Stable key suffix.
    pub fn id(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Updates => "updates",
            Self::Home => "home",
            Self::Search => "search",
            Self::Results => "results",
            Self::View => "view",
            Self::ContextMenu => "context-menu",
            Self::FontsColors => "fonts-colors",
            Self::Keyboard => "keyboard",
            Self::History => "history",
            Self::Indexes => "indexes",
            Self::Mounts => "mounts",
            Self::Filesystems => "filesystems",
            Self::Folders => "folders",
            Self::FileLists => "file-lists",
            Self::Exclude => "exclude",
        }
    }

    /// Display label in the navigation tree.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ui => "UI",
            Self::Updates => "Updates",
            Self::Home => "Home",
            Self::Search => "Search",
            Self::Results => "Results",
            Self::View => "View",
            Self::ContextMenu => "Context Menu",
            Self::FontsColors => "Fonts and Colors",
            Self::Keyboard => "Keyboard",
            Self::History => "History",
            Self::Indexes => "Indexes",
            Self::Mounts => "Mounts",
            Self::Filesystems => "Filesystems",
            Self::Folders => "Folders",
            Self::FileLists => "File Lists",
            Self::Exclude => "Exclude",
        }
    }

    /// Page title shown above the controls.
    pub fn title(self) -> &'static str {
        self.label()
    }
}

type BoolToggle = (&'static str, &'static str, bool, fn(&mut SearchState));

/// Combines the app's configured Rune theme with the shared Anomaly paint
/// context so settings pages keep user colors while shared controls draw in
/// the anomaly-rune-ui style.
#[derive(Clone, Copy)]
struct OptionsTheme {
    theme: tok::Theme,
    paint: Paint,
}

impl Deref for OptionsTheme {
    type Target = tok::Theme;

    fn deref(&self) -> &tok::Theme {
        &self.theme
    }
}

fn options_theme(theme_id: &str, dark: bool, fonts: &FontsColorsSettings) -> tok::Theme {
    let mut theme = crate::themes::tok_theme(theme_id, dark);
    crate::app::apply_theme_overrides(&mut theme, fonts);
    theme
}

fn back_link(t: OptionsTheme) -> El {
    row()
        .key("options-back")
        .w_full()
        .h(28.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .hover(t.paint.k.c.hover)
        .on_press(|s: &mut SearchState| s.cancel_options())
        .child(
            text("←")
                .font(type_::LABEL)
                .color(t.paint.muted())
                .a11y_hidden(),
        )
        .child(
            text("Back to app")
                .font(type_::LABEL)
                .color(t.paint.muted()),
        )
}

/// Editable Options dialog state.
pub struct OptionsState {
    pub page: OptionsPage,
    pub draft: AppConfig,
    pub edits: BTreeMap<String, TextEdit>,
    pub dirty: bool,
    pub error: Option<String>,
    pub message: Option<String>,
    pub selected_file_list: Option<usize>,
    pub selected_root: usize,
    pub mounts_loaded: bool,
    pub mounts_error: Option<String>,
    pub file_list_name: TextEdit,
    pub file_list_path: TextEdit,
    pub custom_label: TextEdit,
    pub custom_command: TextEdit,
    pub shortcut_command: TextEdit,
    pub shortcut_keys: TextEdit,
    pub shortcut_filter: TextEdit,
    pub recording_shortcut: bool,
    pub shortcut_global: bool,
    pub open_select: Option<String>,
    pub custom_visibility: ContextMenuVisibility,
    pub scroll_top_pending: bool,
}

/// Default configurable context-menu items (Linux adaptations only).
pub const CONTEXT_ITEMS: &[(&str, &str)] = &[
    ("open", "Open"),
    ("open_path", "Open Path"),
    ("open_containing_folder", "Open Containing Folder"),
    ("open_with", "Open With"),
    ("copy_name", "Copy Name"),
    ("copy_path", "Copy Path"),
    ("copy_full_name", "Copy Full Name"),
    ("copy_json", "Copy as JSON"),
    ("copy_uri_list", "Copy as URI List"),
    ("cut", "Cut"),
    ("copy", "Copy"),
    ("paste", "Paste"),
    ("copy_to_folder", "Copy to Folder…"),
    ("move_to_folder", "Move to Folder…"),
    ("bookmark", "Pin to Bookmarks"),
    ("run_count", "Set Run Count…"),
    ("delete", "Delete (Trash)"),
    ("rename", "Rename"),
    ("properties", "Properties"),
    ("open_terminal", "Open Terminal Here"),
    ("create_link", "Create Link Here"),
    ("set_wallpaper", "Set as Desktop Background"),
    ("print", "Print"),
];

impl OptionsState {
    /// Creates dialog state from the current config with edit buffers.
    pub fn new(config: &AppConfig) -> Self {
        let mut state = Self {
            page: OptionsPage::Folders,
            draft: config.clone(),
            edits: BTreeMap::new(),
            dirty: false,
            error: None,
            message: None,
            selected_file_list: None,
            selected_root: 0,
            mounts_loaded: false,
            mounts_error: None,
            file_list_name: TextEdit::new(""),
            file_list_path: TextEdit::new(""),
            custom_label: TextEdit::new(""),
            custom_command: TextEdit::new(""),
            shortcut_command: TextEdit::new(""),
            shortcut_keys: TextEdit::new(""),
            shortcut_filter: TextEdit::new(""),
            recording_shortcut: false,
            shortcut_global: false,
            open_select: None,
            custom_visibility: ContextMenuVisibility::Show,
            scroll_top_pending: true,
        };
        state.populate_edits();
        state
    }

    /// Refreshes edit buffers from the draft config.
    pub fn populate_edits(&mut self) {
        self.edits.clear();
        let d = &self.draft;
        let mut put = |key: &str, value: String| {
            self.edits.insert(key.to_owned(), TextEdit::new(value));
        };
        put("zoom", d.view.zoom_percent.to_string());
        put("font_family", d.fonts_colors.font_family.clone());
        put("font_size", d.fonts_colors.font_size.to_string());
        put("home_default_search", d.home.default_search.clone());
        put("home_default_filter", d.home.default_filter.clone());
        put("home_default_file_list", d.home.default_file_list.clone());
        put(
            "history_search_days",
            d.history.search_history_days.to_string(),
        );
        put("history_run_days", d.history.run_history_days.to_string());
        put(
            "history_result_sort",
            d.history.search_history_result_sort.clone(),
        );
        put(
            "indexes_database_location",
            d.indexes.database_location.clone(),
        );
        put("exclude_folders", d.exclude.folders.join("\n"));
        put(
            "exclude_include_only",
            d.exclude.include_only_files.join("\n"),
        );
        put("exclude_files", d.exclude.exclude_files.join("\n"));
        put("reconcile_interval", d.reconcile_interval_secs.to_string());
        put("checkpoint_period", d.checkpoint_period_secs.to_string());
        put("journal_fsync", d.journal_fsync_secs.to_string());
        for (name, width) in &d.view.column_widths {
            put(&format!("col_width_{name}"), width.to_string());
        }
        for (name, style) in style_fields(&d.fonts_colors) {
            put(
                &format!("style_{name}_fg"),
                style.foreground.clone().unwrap_or_default(),
            );
            put(
                &format!("style_{name}_bg"),
                style.background.clone().unwrap_or_default(),
            );
        }
    }

    /// Parses text buffers into the draft config, returning a validation error.
    pub fn sync_edits(&mut self) -> Result<(), String> {
        let text_of = |edits: &BTreeMap<String, TextEdit>, key: &str| -> String {
            edits
                .get(key)
                .map(|edit| edit.text.trim().to_owned())
                .unwrap_or_default()
        };
        let zoom: u32 = text_of(&self.edits, "zoom")
            .parse()
            .map_err(|_| "Zoom must be a whole percentage (50-400).".to_owned())?;
        if !(50..=400).contains(&zoom) {
            return Err("Zoom must be between 50% and 400%.".to_owned());
        }
        self.draft.view.zoom_percent = zoom;
        self.draft.fonts_colors.font_family = {
            let value = text_of(&self.edits, "font_family");
            if value.is_empty() {
                "System default".to_owned()
            } else {
                value
            }
        };
        let font_size: u32 = text_of(&self.edits, "font_size")
            .parse()
            .map_err(|_| "Font size must be a whole point size (0 = system default).".to_owned())?;
        if font_size != 0 && !(6..=26).contains(&font_size) {
            return Err(
                "Font size must be 0 (system default) or between 6 and 26 points.".to_owned(),
            );
        }
        self.draft.fonts_colors.font_size = font_size;
        self.draft.home.default_search = text_of(&self.edits, "home_default_search");
        let default_filter = {
            let value = text_of(&self.edits, "home_default_filter");
            if value.is_empty() {
                "everything".to_owned()
            } else {
                value
            }
        };
        let filter_exists = default_filter.eq_ignore_ascii_case("everything")
            || commands::builtin_filters()
                .iter()
                .chain(self.draft.filters.iter())
                .any(|filter| filter.name.eq_ignore_ascii_case(&default_filter));
        if !filter_exists {
            return Err(format!(
                "Default filter {default_filter:?} is not a known built-in or custom filter."
            ));
        }
        self.draft.home.default_filter = default_filter;
        self.draft.home.default_file_list = text_of(&self.edits, "home_default_file_list");
        let search_days: u32 = text_of(&self.edits, "history_search_days")
            .parse()
            .map_err(|_| "Search history retention must be a whole number of days.".to_owned())?;
        if search_days == 0 {
            return Err("Search history retention must be at least 1 day.".to_owned());
        }
        let run_days: u32 = text_of(&self.edits, "history_run_days")
            .parse()
            .map_err(|_| "Run history retention must be a whole number of days.".to_owned())?;
        if run_days == 0 {
            return Err("Run history retention must be at least 1 day.".to_owned());
        }
        self.draft.history.search_history_days = search_days;
        self.draft.history.run_history_days = run_days;
        let result_sort = text_of(&self.edits, "history_result_sort");
        let result_sort = if result_sort.is_empty() {
            "date_searched".to_owned()
        } else {
            result_sort
        };
        if !HISTORY_RESULT_SORTS.contains(&result_sort.as_str()) {
            return Err(format!(
                "Search history result sort must be one of {}.",
                HISTORY_RESULT_SORTS.join(", ")
            ));
        }
        self.draft.history.search_history_result_sort = result_sort;
        let database_location = text_of(&self.edits, "indexes_database_location");
        if !database_location.is_empty()
            && (database_location.contains('\0') || !database_location.starts_with('/'))
        {
            return Err(
                "Database location override must be empty or an absolute directory path."
                    .to_owned(),
            );
        }
        self.draft.indexes.database_location = database_location;
        self.draft.exclude.folders = split_list(&text_of(&self.edits, "exclude_folders"));
        self.draft.exclude.include_only_files =
            split_list(&text_of(&self.edits, "exclude_include_only"));
        self.draft.exclude.exclude_files = split_list(&text_of(&self.edits, "exclude_files"));
        for (label, patterns) in [
            ("Exclude folders", &self.draft.exclude.folders),
            ("Include only files", &self.draft.exclude.include_only_files),
            ("Exclude files", &self.draft.exclude.exclude_files),
        ] {
            if patterns.iter().any(|pattern| pattern.contains('\0')) {
                return Err(format!("{label} patterns must not contain NUL bytes."));
            }
        }
        let parse_seconds = |key: &str, label: &str| -> Result<u64, String> {
            let value: u64 = text_of(&self.edits, key)
                .parse()
                .map_err(|_| format!("{label} must be a positive whole number of seconds."))?;
            if value == 0 {
                return Err(format!("{label} must be greater than zero."));
            }
            Ok(value)
        };
        self.draft.reconcile_interval_secs =
            parse_seconds("reconcile_interval", "Reconcile interval")?;
        self.draft.checkpoint_period_secs =
            parse_seconds("checkpoint_period", "Checkpoint period")?;
        self.draft.journal_fsync_secs = parse_seconds("journal_fsync", "Journal fsync interval")?;
        for name in leapsearch_app::config::COLUMN_NAMES {
            let width_text = text_of(&self.edits, &format!("col_width_{name}"));
            if width_text.is_empty() {
                continue;
            }
            let width: u32 = width_text.parse().map_err(|_| {
                format!(
                    "Column width for {name} must be a whole number (0 to grow, or {}–{COLUMN_MAX_WIDTH}).",
                    column_min_width(name)
                )
            })?;
            if !column_width_valid(name, width) {
                return Err(column_width_message(name));
            }
            self.draft.view.column_widths.insert(name.to_owned(), width);
        }
        let names: Vec<&'static str> = style_fields(&self.draft.fonts_colors)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        for name in names {
            let label = style_label(name);
            let parse_style_color = |part: &str, text: String| -> Result<Option<String>, String> {
                if text.is_empty() {
                    return Ok(None);
                }
                if crate::views::parse_hex_color(&text).is_none() {
                    return Err(format!(
                        "{label} {part} color must be blank or #RRGGBB / #RRGGBBAA."
                    ));
                }
                Ok(Some(text))
            };
            let fg = parse_style_color(
                "foreground",
                text_of(&self.edits, &format!("style_{name}_fg")),
            )?;
            let bg = parse_style_color(
                "background",
                text_of(&self.edits, &format!("style_{name}_bg")),
            )?;
            let style = style_mut(&mut self.draft.fonts_colors, name).expect("style name");
            style.foreground = fg;
            style.background = bg;
        }
        let mut seen_shortcuts = std::collections::BTreeSet::new();
        for binding in &mut self.draft.shortcuts {
            let normalized = crate::app::normalize_shortcut_chord(&binding.shortcut)?;
            if !seen_shortcuts.insert(normalized.clone()) {
                return Err(format!("Shortcut {normalized} is assigned more than once."));
            }
            if commands::command_from_id(&binding.command).is_none() {
                return Err(format!("Unknown command id {:?}.", binding.command));
            }
            binding.shortcut = normalized;
        }
        self.draft.validate().map_err(|err| err.to_string())
    }

    /// Restores defaults for the active page only, preserving other pages'
    /// unsaved edit buffers.
    pub fn restore_page_defaults(&mut self, home: &[u8]) {
        let Ok(defaults) = AppConfig::default_with_home(home) else {
            return;
        };
        match self.page {
            OptionsPage::Ui => self.draft.ui = defaults.ui,
            OptionsPage::Updates => self.draft.updates = defaults.updates,
            OptionsPage::Home => self.draft.home = defaults.home,
            OptionsPage::Search => self.draft.search = defaults.search,
            OptionsPage::Results => self.draft.results = defaults.results,
            OptionsPage::View => self.draft.view = defaults.view,
            OptionsPage::ContextMenu => self.draft.context_menu = defaults.context_menu,
            OptionsPage::FontsColors => self.draft.fonts_colors = defaults.fonts_colors,
            OptionsPage::Keyboard => self.draft.shortcuts.clear(),
            OptionsPage::History => self.draft.history = defaults.history,
            OptionsPage::Indexes => self.draft.indexes = defaults.indexes,
            OptionsPage::Exclude => self.draft.exclude = defaults.exclude,
            OptionsPage::FileLists => self.draft.file_lists.clear(),
            OptionsPage::Mounts | OptionsPage::Filesystems | OptionsPage::Folders => {
                for root in &mut self.draft.roots {
                    root.monitor_changes = true;
                    root.buffer_size_kb = 1024;
                    root.rescan_on_full_buffer = true;
                    root.rescan_schedule = RescanSchedule::Periodic;
                    root.exclude_files.clear();
                    root.include_only_files.clear();
                }
            }
        }
        let fresh = OptionsState::new(&self.draft);
        for key in page_edit_keys(self.page) {
            if let Some(edit) = fresh.edits.get(&key) {
                self.edits.insert(key, edit.clone());
            }
        }
        self.dirty = true;
        self.message = Some("Restored defaults for this page.".to_owned());
        self.error = None;
        self.open_select = None;
    }
}

fn page_edit_keys(page: OptionsPage) -> Vec<String> {
    let mut keys: Vec<String> = match page {
        OptionsPage::Home => vec![
            "home_default_search".to_owned(),
            "home_default_filter".to_owned(),
            "home_default_file_list".to_owned(),
        ],
        OptionsPage::View => {
            let mut keys = vec!["zoom".to_owned()];
            keys.extend(
                leapsearch_app::config::COLUMN_NAMES
                    .iter()
                    .map(|name| format!("col_width_{name}")),
            );
            keys
        }
        OptionsPage::FontsColors => {
            let mut keys = vec!["font_family".to_owned(), "font_size".to_owned()];
            for name in [
                "normal",
                "highlighted",
                "current_sort",
                "current_sort_highlighted",
                "selected",
                "selected_highlighted",
                "inactive_selected",
                "inactive_selected_highlighted",
            ] {
                keys.push(format!("style_{name}_fg"));
                keys.push(format!("style_{name}_bg"));
            }
            keys
        }
        OptionsPage::History => vec![
            "history_search_days".to_owned(),
            "history_run_days".to_owned(),
            "history_result_sort".to_owned(),
        ],
        OptionsPage::Indexes => vec!["indexes_database_location".to_owned()],
        OptionsPage::Exclude => vec![
            "exclude_folders".to_owned(),
            "exclude_include_only".to_owned(),
            "exclude_files".to_owned(),
        ],
        OptionsPage::Folders | OptionsPage::Mounts | OptionsPage::Filesystems => vec![
            "reconcile_interval".to_owned(),
            "checkpoint_period".to_owned(),
            "journal_fsync".to_owned(),
        ],
        _ => Vec::new(),
    };
    keys.retain(|key| !matches!(page, OptionsPage::FontsColors) || !key.is_empty());
    keys
}

fn split_list(text: &str) -> Vec<String> {
    text.lines()
        .flat_map(|line| line.split(';'))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn style_fields(settings: &FontsColorsSettings) -> Vec<(&'static str, &ItemStyleConfig)> {
    vec![
        ("normal", &settings.normal),
        ("highlighted", &settings.highlighted),
        ("current_sort", &settings.current_sort),
        (
            "current_sort_highlighted",
            &settings.current_sort_highlighted,
        ),
        ("selected", &settings.selected),
        ("selected_highlighted", &settings.selected_highlighted),
        ("inactive_selected", &settings.inactive_selected),
        (
            "inactive_selected_highlighted",
            &settings.inactive_selected_highlighted,
        ),
    ]
}

fn style_mut<'a>(
    settings: &'a mut FontsColorsSettings,
    name: &str,
) -> Option<&'a mut ItemStyleConfig> {
    Some(match name {
        "normal" => &mut settings.normal,
        "highlighted" => &mut settings.highlighted,
        "current_sort" => &mut settings.current_sort,
        "current_sort_highlighted" => &mut settings.current_sort_highlighted,
        "selected" => &mut settings.selected,
        "selected_highlighted" => &mut settings.selected_highlighted,
        "inactive_selected" => &mut settings.inactive_selected,
        "inactive_selected_highlighted" => &mut settings.inactive_selected_highlighted,
        _ => return None,
    })
}

fn row_description(label: &str) -> Option<&'static str> {
    Some(match label {
        // UI
        "Run in background" => "Keep indexing and tray controls alive when the window is closed.",
        "Create new window when running LeapSearch" => {
            "A second launch opens a new search window instead of focusing this one."
        }
        "Search as you type" => {
            "Run queries while typing; turn off to search when you press Enter."
        }
        "Select search on mouse click" => {
            "Select the whole query when the search field is clicked."
        }
        "Focus search on activate" => {
            "Move keyboard focus to the search box when the window gains focus."
        }
        "Full row select" => "Click anywhere on a result row to select it.",
        "Store settings in config file (always on in this build)" => {
            "Settings are always persisted in config.toml on Linux."
        }
        "Check for updates on startup" => {
            "Query the latest GitHub release when LeapSearch starts and prompt when a newer version is available."
        }
        "Automatically download and install updates" => {
            "Install newer releases without prompting: AppImage replaces itself after SHA-256 verification; package installs use apt, dnf, zypper or pacman through pkexec. Auto update also checks on startup."
        }
        "Update status" => {
            "Latest GitHub release check and automatic installation state for this install type."
        }
        "Single click open" => "Choose whether a single click opens a result or only selects it.",
        "Underline icon titles" => "Underline filenames below result thumbnails.",
        "Show tray icon" => "Show the LeapSearch status icon in the system tray.",
        "Single click tray" => "Toggle window visibility with a single tray click.",
        "Create new window from system tray" => "Open a new search window from the tray icon.",
        "Start on system startup (XDG autostart)" => {
            "Write an XDG autostart entry when settings are applied."
        }
        "Application menu launcher (.desktop)" => {
            "Install a desktop launcher in the application menu."
        }
        "Desktop launcher (.desktop)" => "Place a launcher on the desktop.",
        "File manager context menu integration" => {
            "Install Dolphin and Nautilus search-in-LeapSearch actions."
        }
        "Show search folder context menu entry" => {
            "Add a folder-only Search Folder in LeapSearch action to Dolphin and Nautilus context menus."
        }
        // Home
        "Match case" => {
            "Default case-sensitivity for new sessions; use last value keeps the last toggle state."
        }
        "Match whole word" => "Default whole-word matching for new sessions.",
        "Match path" => "Default path-scope matching for new sessions.",
        "Match diacritics" => "Default diacritic-sensitive matching for new sessions.",
        "Match regex" => "Default regex mode for new sessions.",
        "Default search text" => "Query prefilled into new search windows.",
        "Default filter" => "Built-in or custom filter applied to new windows.",
        "Default file list" => "Read-only path list loaded when a new session starts.",
        "Default sort" => "Column used to sort results when a new session starts.",
        "Sort descending by default" => "Start new sessions with the default sort descending.",
        "Default view" => {
            "Presentation mode for new windows; applying also switches the current view."
        }
        "Index mode (Linux: local database only)" => {
            "Linux builds only support the local rebuildable database."
        }
        // Search
        "Fast ASCII search" => "Use faster ASCII folding for case-insensitive matching.",
        "Match path when a term contains a path separator" => {
            "Search full paths for terms that include / instead of only names."
        }
        "Match whole filename when using wildcards" => {
            "Wildcard patterns must consume the entire filename unless disabled."
        }
        "Allow literal operators" => "Treat AND/OR/NOT keywords as plain text.",
        "Allow round bracket grouping" => "Parse parentheses as Boolean grouping.",
        "Expand environment variables ($VAR / ${VAR})" => {
            "Expand environment variables inside query text only."
        }
        "Treat backslash as path separator" => "Treat \\ in terms like / when matching paths.",
        "Operator precedence" => "Choose whether AND or OR binds more tightly.",
        // Results
        "Hide results when the search is empty" => {
            "Show a start-typing empty state instead of listing every indexed file."
        }
        "Clear selection on search" => "Drop the current selection whenever the query changes.",
        "Close window on execute" => "Close the search window after opening a result.",
        "Open path with double click in path column" => {
            "Double-clicking the Path cell reveals the item instead of opening it."
        }
        "Automatically scroll view" => "Scroll the result list to keep the selected row visible.",
        "Double quote copy as path" => "Wrap copied paths in double quotes.",
        "Do not select extension when renaming" => {
            "Select only the base name in the Rename field, leaving the extension out."
        }
        "Sort date descending first" => "Start new date sorts newest-first.",
        "Sort size descending first" => "Start new size sorts largest-first.",
        "Result list focus" => "How selection behaves when query results refresh.",
        "Load thumbnail priority" => {
            "Background thumbnail prefetch depth: Low 16, Normal 48, High 120 rows."
        }
        // View
        "Alternate row color" => "Tint every other result row with the alternate card color.",
        "Show row mouseover" => "Highlight the result row under the pointer.",
        "Show highlighted search terms" => "Highlight matching substrings inside result rows.",
        "Show selected item in status bar" => "Show the selected path in the status bar.",
        "Show result count with selection count" => {
            "Append the selected count to the status item total."
        }
        "Show size in status bar" => "Show total result size in the status bar.",
        "Show tooltips" => "Show hover tooltips for truncated values and result rows.",
        "Update display immediately after scrolling (always on)" => {
            "Result painting stays live while scrolling."
        }
        "Show status bar" => "Show the status and help bar along the bottom edge.",
        "Size format" => "Units used for sizes in rows, status and previews.",
        "Selection rectangle" => "Visual style used for selected rows.",
        "Zoom (%)" => "Scale the whole interface from 50% to 400%.",
        "Window size" => "Preset window size applied live; Small enters the compact layout.",
        "Double buffer (handled by the compositor)" => {
            "Compositor-managed; shown for compatibility only."
        }
        // History
        "Enable search history" => "Remember executed searches and offer history suggestions.",
        "Always show search suggestions" => "Show matching history entries under the search field.",
        "Sort all search history results by date searched" => {
            "Order the History menu by newest search first."
        }
        "Enable run history" => "Remember opened paths, run counts and run dates.",
        "Keep search history for (days)" => {
            "Delete search history entries older than this; minimum 1 day."
        }
        "Keep run history for (days)" => {
            "Delete run history entries older than this; minimum 1 day."
        }
        "Search history result sort" => "Ordering for the History menu when date sorting is off.",
        // Indexes
        "Database directory override (empty = XDG cache; applies after restart)" => {
            "Optional absolute cache directory; leave empty for the XDG cache."
        }
        "Compute folder sizes recursively (apparent file bytes)" => {
            "Sum regular-file descendant sizes bottom-up for directory totals."
        }
        "Index folder st_size (fallback when recursive sizes are off)" => {
            "Collect the directory inode size when recursive sizing is disabled."
        }
        "Index recent changes (inotify + reconciliation)" => {
            "Enable live monitoring and recent-change tracking."
        }
        "Index file size" => "Collect file sizes for the Size column, filters and sorting.",
        "Fast size sort" => "Use the precomputed size ordering index.",
        "Index date created (statx btime; blank when unavailable)" => {
            "Collect birth time where the filesystem reports it."
        }
        "Fast date created sort" => "Use the precomputed creation-date ordering index.",
        "Index date modified" => "Collect modification timestamps.",
        "Fast date modified sort" => "Use the precomputed modification-date ordering index.",
        "Index date accessed (atime; relatime/noatime caveats apply)" => {
            "Collect access timestamps; relatime/noatime mounts may be coarse."
        }
        "Fast date accessed sort" => "Use the precomputed access-date ordering index.",
        "Index attributes (Linux mode/type bits)" => "Collect POSIX mode and file type bits.",
        "Fast attributes sort" => "Use the precomputed attributes ordering index.",
        "Fast path sort" => "Use the precomputed path ordering index.",
        "Fast extension sort" => "Use the precomputed extension ordering index.",
        // Folders / file lists / exclude
        "Reconcile interval (seconds)" => {
            "Seconds between full reconciliation scans of configured roots."
        }
        "Checkpoint period (seconds)" => "Seconds between automatic snapshot checkpoints.",
        "Journal fsync (seconds)" => {
            "Seconds between journal fsyncs for crash recovery durability."
        }
        "Name" => "Display name for this configured file list.",
        "Path list file" => "Newline-delimited path list file opened read-only.",
        "Exclude hidden files and folders" => "Skip dot-prefixed entries across all roots.",
        "Exclude system files and pseudo filesystems (/proc, /sys, /dev, /run)" => {
            "Skip Linux pseudo filesystems during scanning."
        }
        "Enable exclude list" => "Apply the global exclude folder patterns below.",
        // Fonts
        "Color scheme" => "Choose whether LeapSearch follows the system, light, or dark theme.",
        "Theme" => "Color theme applied across menus, results, dialogs, Options and previews.",
        "Font family" => "CSS family name or list; leave blank for System default.",
        "Font size / UI scale (pt; 0 = default)" => {
            "Scales the whole interface together with Zoom; 0 uses 13 pt."
        }
        // Keyboard
        "Show commands containing" => "Filter the available command registry below.",
        "Command id" => "Stable command id such as file.export or view.window_large.",
        "Shortcut (e.g. ctrl+shift+k)" => "Chord including a modifier or a function key.",
        // Context menu
        "Open" => "Open the selected result with the default application.",
        "Open Path" => "Open the selected result's parent folder.",
        "Open Containing Folder" => "Reveal the selected result in the file manager.",
        "Open With" => "Choose an installed application from XDG desktop entries.",
        "Copy Name" => "Copy only the filename.",
        "Copy Path" => "Copy the full path.",
        "Copy Full Name" => "Copy the full path including the filename.",
        "Copy as JSON" => "Copy result metadata as JSON.",
        "Copy as URI List" => "Copy file:// URIs.",
        "Cut" => "Move the selected results with Paste.",
        "Copy" => "Mark the selected results for copy/paste.",
        "Paste" => "Paste copied files into the target folder.",
        "Copy to Folder…" => "Ask for a destination folder and copy selected items.",
        "Move to Folder…" => "Ask for a destination folder and move selected items.",
        "Pin to Bookmarks" => "Add the selected result to bookmarks.",
        "Set Run Count…" => "Set an explicit run count for the selected result.",
        "Delete (Trash)" => "Move selected items to the Linux trash via gio.",
        "Rename" => "Rename exactly one selected item.",
        "Properties" => "Show file metadata and permissions.",
        "Open Terminal Here" => "Open a terminal in the selected folder.",
        "Create Link Here" => "Create a symlink next to the selected item.",
        "Set as Desktop Background" => "Set the selected image as the desktop background.",
        "Print" => "Send the selected file to the configured printer command.",
        "New command label" => "Label shown in the context menu.",
        "Executable + argv (%p = path, %n = name)" => {
            "Program and arguments; no shell syntax. %p expands to the path, %n to the name."
        }
        "New command visibility" => "When the new custom command appears in the context menu.",
        _ => return None,
    })
}

fn with_description(row: SettingsRow, label: &str) -> SettingsRow {
    if let Some(description) = row_description(label) {
        row.description(description)
    } else {
        row
    }
}

// Custom section card matching OpenCode's raised navy card style.
fn opencode_card(t: OptionsTheme, key: impl Into<String>, rows: Vec<El>) -> El {
    let radius = t.paint.m.radii.lg;
    let last = rows.len().saturating_sub(1);
    let fill = t.paint.k.c.layer_01;
    let mut card = surface::apply_fill(
        col().key(key.into()),
        t.paint,
        anomaly_rune_ui::SurfaceLevel::Card,
        radius,
        fill,
    )
    .w_full()
    .clip_rounded(radius);
    let divider = t.paint.k.c.border_muted;
    for (index, row_el) in rows.into_iter().enumerate() {
        if index > 0 {
            card = card.child(
                row()
                    .key(format!("sep{index}"))
                    .w_full()
                    .h(t.paint.hair)
                    .fill(divider),
            );
        }
        let top = if index == 0 { radius } else { 0.0 };
        let bottom = if index == last { radius } else { 0.0 };
        card = card.child(
            row_el
                .corners([top, top, bottom, bottom])
                .continuous_corners(),
        );
    }
    card
}

fn opencode_section_header(t: OptionsTheme, title: &str) -> El {
    text(title.to_owned())
        .key("header")
        .font(tok::TextStyle::new(12.5, 600.0).tracking(0.1))
        .color(t.paint.text())
        .grow(1.0)
        .px(t.paint.m.row_px)
}

fn opencode_switch<F>(checked: bool, label: &str, t: OptionsTheme, on_toggle: F) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    rune_kit::Switch::new(checked)
        .web()
        .flat()
        .label(label)
        .hide_label()
        .on_toggle(on_toggle)
        .build(t.paint.k)
}

fn opencode_switch_disabled(checked: bool, label: &str, t: OptionsTheme) -> El {
    rune_kit::Switch::new(checked)
        .web()
        .flat()
        .label(label)
        .hide_label()
        .state(rune_kit::State::Disabled)
        .build(t.paint.k)
}

fn toggle<F>(key: &str, label: &str, checked: bool, t: OptionsTheme, on_press: F) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    let action: Rc<dyn Fn(&mut SearchState)> = Rc::new(on_press);
    let switch_press = Rc::clone(&action);
    let row_press = action;
    let switch = opencode_switch(checked, label, t, move |s: &mut SearchState| {
        switch_press(s);
        s.mark_options_dirty();
    });
    with_description(SettingsRow::new(key, label), label)
        .control(switch)
        .build(t.paint)
        // Keep the whole row clickable while the switch itself receives the
        // press when hit directly.
        .on_press(move |s: &mut SearchState| {
            row_press(s);
            s.mark_options_dirty();
        })
}

fn toggle_inline<F>(
    key: &str,
    label: &str,
    checked: bool,
    t: OptionsTheme,
    width: f32,
    on_press: F,
) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    let action: Rc<dyn Fn(&mut SearchState)> = Rc::new(on_press);
    let switch_action = Rc::clone(&action);
    let switch = rune_kit::Switch::new(checked)
        .key(format!("{key}-switch"))
        .web()
        .flat()
        .label(label)
        .hide_label()
        .on_toggle(move |s: &mut SearchState| {
            switch_action(s);
            s.mark_options_dirty();
        })
        .build(t.paint.k);
    row()
        .key(key)
        .w(width)
        .h(t.paint.m.row_h)
        .gap(8.0)
        .center_y()
        .on_press(move |s: &mut SearchState| {
            action(s);
            s.mark_options_dirty();
        })
        .child(
            text(label)
                .font(t.paint.row_title())
                .color(t.paint.text())
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(switch)
}

fn folder_toggle_cell<F>(
    key: &str,
    label: &str,
    checked: bool,
    t: OptionsTheme,
    width: f32,
    on_press: F,
) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    let action: Rc<dyn Fn(&mut SearchState)> = Rc::new(on_press);
    let switch_action = Rc::clone(&action);
    let switch = rune_kit::Switch::new(checked)
        .key(format!("{key}-switch"))
        .web()
        .flat()
        .label(label)
        .hide_label()
        .on_toggle(move |s: &mut SearchState| {
            switch_action(s);
            s.mark_options_dirty();
        })
        .build(t.paint.k);
    row()
        .key(key)
        .w(width)
        .h(t.paint.m.row_h)
        .gap(8.0)
        .center_y()
        .on_press(move |s: &mut SearchState| {
            action(s);
            s.mark_options_dirty();
        })
        .child(switch)
        .child(
            text(label)
                .font(t.paint.row_title())
                .color(t.paint.text())
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}

fn folder_toggle_cell_disabled(
    key: &str,
    label: &str,
    checked: bool,
    t: OptionsTheme,
    width: f32,
) -> El {
    let switch = rune_kit::Switch::new(checked)
        .key(format!("{key}-switch"))
        .web()
        .flat()
        .label(label)
        .hide_label()
        .state(rune_kit::State::Disabled)
        .build(t.paint.k);
    row()
        .key(key)
        .w(width)
        .h(t.paint.m.row_h)
        .gap(8.0)
        .center_y()
        .child(switch)
        .child(
            text(label)
                .font(t.paint.row_title())
                .color(t.paint.muted())
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}

fn disabled_toggle(key: &str, label: &str, checked: bool, t: OptionsTheme) -> El {
    let switch = opencode_switch_disabled(checked, label, t);
    with_description(SettingsRow::new(key, label), label)
        .disabled(true)
        .control(switch)
        .build(t.paint)
}

fn action_button<F>(key: &str, label: &str, t: OptionsTheme, on_press: F) -> El
where
    F: Fn(&mut SearchState) + 'static,
{
    Button::new(label)
        .key(key)
        .size(ButtonSize::Small)
        .tone(ButtonTone::Neutral)
        .on_press(move |s: &mut SearchState| on_press(s))
        .build(t.paint)
}

#[allow(clippy::too_many_arguments)]
fn select_row<F>(
    s: &SearchState,
    t: OptionsTheme,
    layer: &mut Vec<El>,
    key: &str,
    label: &str,
    options: &[&str],
    selected: usize,
    min_width: f32,
    on_select: F,
) -> El
where
    F: Fn(&mut SearchState, usize) + 'static,
{
    let selected = selected.min(options.len().saturating_sub(1));
    let key_owned = key.to_owned();
    let open_key = key_owned.clone();
    let is_open = s.options.open_select.as_deref() == Some(key_owned.as_str());
    let control = SettingsSelect::new(key_owned.clone(), label, options, selected)
        .min_width(min_width)
        .open(is_open, move |state: &mut SearchState, open| {
            if open {
                state.options.open_select = Some(open_key.clone());
            } else if state.options.open_select.as_deref() == Some(open_key.as_str()) {
                state.options.open_select = None;
            }
        })
        .on_select(move |state: &mut SearchState, index| {
            on_select(state, index);
            state.mark_options_dirty();
        })
        .build(t.paint, layer);
    with_description(SettingsRow::new(format!("{key}-row"), label), label)
        .control(control)
        .build(t.paint)
}

fn settings_row(key: String, label: &str, control: El, t: OptionsTheme) -> El {
    with_description(SettingsRow::new(key, label), label)
        .control(control)
        .build(t.paint)
}

#[allow(clippy::too_many_arguments)]
fn input_field<F>(
    edit: &TextEdit,
    key: &str,
    label: &str,
    t: OptionsTheme,
    width: Option<f32>,
    height: f32,
    placeholder: Option<&str>,
    on_edit: F,
) -> El
where
    F: Fn(&mut SearchState) -> &mut TextEdit + 'static,
{
    let mut input = text_input(edit, t.paint.row_title())
        .key(key)
        .label(label)
        .color(t.paint.text())
        .single_line()
        .h(height)
        .padding(8.0)
        .on_edit(move |s: &mut SearchState| {
            s.mark_options_dirty();
            on_edit(s)
        });
    input = match width {
        Some(width) => input.w(width),
        None => input.w_full(),
    };
    if let Some(placeholder) = placeholder {
        input = input.placeholder(placeholder, t.paint.muted());
    }
    surface::control_field(input, t.paint, t.paint.m.radii.md, false)
}

fn edit_field(s: &SearchState, edit_key: &str, label: &str, t: OptionsTheme, width: f32) -> El {
    let Some(edit) = s.options.edits.get(edit_key) else {
        return settings_row(
            format!("options-missing-{edit_key}"),
            label,
            text("(missing field)")
                .font(type_::LABEL)
                .color(t.text_secondary),
            t,
        );
    };
    let key_owned = edit_key.to_owned();
    settings_row(
        format!("options-{edit_key}-row"),
        label,
        input_field(
            edit,
            &format!("options-edit-{edit_key}"),
            label,
            t,
            Some(width),
            32.0,
            None,
            move |s: &mut SearchState| {
                s.options
                    .edits
                    .get_mut(key_owned.as_str())
                    .expect("options edit buffer")
            },
        ),
        t,
    )
}

fn text_field<F>(
    edit: &TextEdit,
    key: &str,
    label: &str,
    t: OptionsTheme,
    width: f32,
    on_edit: F,
) -> El
where
    F: Fn(&mut SearchState) -> &mut TextEdit + 'static,
{
    input_field(edit, key, label, t, Some(width), 32.0, None, on_edit)
}

fn section(t: OptionsTheme, key: impl Into<String>, title: &str, rows: Vec<El>) -> El {
    col()
        .key(key.into())
        .w_full()
        .gap(t.paint.m.label_gap)
        .child(opencode_section_header(t, title))
        .child(opencode_card(t, "card", rows))
}

fn section_with_note(
    t: OptionsTheme,
    key: impl Into<String>,
    title: &str,
    rows: Vec<El>,
    note_key: Option<&str>,
    note: &str,
) -> El {
    let mut text_el = text(note)
        .font(t.paint.description())
        .color(t.paint.muted())
        .wrap()
        .w_full()
        .px(t.paint.m.row_px)
        .pt(2.0);
    if let Some(note_key) = note_key {
        text_el = text_el.key(note_key);
    }
    col()
        .key(key.into())
        .w_full()
        .gap(t.paint.m.label_gap)
        .child(opencode_section_header(t, title))
        .child(opencode_card(t, "card", rows))
        .child(text_el)
}

fn page_stack(t: OptionsTheme, sections: Vec<El>) -> El {
    col()
        .w_full()
        .gap(t.paint.m.section_gap.max(16.0))
        .children(sections)
}

fn page_description(page: OptionsPage) -> &'static str {
    match page {
        OptionsPage::Ui => "Interface behavior, tray controls and Linux desktop integration.",
        OptionsPage::Updates => "GitHub release checks, update prompts and automatic installation.",
        OptionsPage::Home => "Defaults applied when a new window or session starts.",
        OptionsPage::Search => "Query syntax, matching behavior and operator rules.",
        OptionsPage::Results => "How results are selected, sorted and prioritized.",
        OptionsPage::View => "Result columns, visual presentation and status bar details.",
        OptionsPage::ContextMenu => {
            "Choose visible context-menu actions and add custom argv commands."
        }
        OptionsPage::FontsColors => {
            "App-wide color theme, typography, scaling and colors for result states and previews."
        }
        OptionsPage::Keyboard => {
            "Customize global shortcut bindings and inspect available commands."
        }
        OptionsPage::History => "Retention and behavior for persistent search and run history.",
        OptionsPage::Indexes => "Metadata collected into the index and fast-sort policies.",
        OptionsPage::Mounts => "Detected Linux mounts and which ones are configured as roots.",
        OptionsPage::Filesystems => "Filesystem identity, monitoring state and cache summary.",
        OptionsPage::Folders => "Configured roots, exclusions, monitoring and rescan schedules.",
        OptionsPage::FileLists => "Manage read-only path lists used for virtual file lists.",
        OptionsPage::Exclude => "Global excludes for hidden, system and pattern-matched paths.",
    }
}

fn page_ui(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let ui = s.options.draft.ui.clone();
    let mut interface_rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-ui-run-background",
            "Run in background",
            ui.run_in_background,
            |s| s.options.draft.ui.run_in_background ^= true,
        ),
        (
            "options-ui-new-window-second",
            "Create new window when running LeapSearch",
            ui.new_window_on_second_launch,
            |s| s.options.draft.ui.new_window_on_second_launch ^= true,
        ),
        (
            "options-ui-search-as-you-type",
            "Search as you type",
            ui.search_as_you_type,
            |s| s.options.draft.ui.search_as_you_type ^= true,
        ),
        (
            "options-ui-select-search-click",
            "Select search on mouse click",
            ui.select_search_on_click,
            |s| s.options.draft.ui.select_search_on_click ^= true,
        ),
        (
            "options-ui-focus-search",
            "Focus search on activate",
            ui.focus_search_on_activate,
            |s| s.options.draft.ui.focus_search_on_activate ^= true,
        ),
        (
            "options-ui-full-row",
            "Full row select",
            ui.full_row_select,
            |s| s.options.draft.ui.full_row_select ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        interface_rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    interface_rows.push(disabled_toggle(
        "options-ui-store-settings",
        "Store settings in config file (always on in this build)",
        true,
        t,
    ));
    let single_options = ["Use system settings", "Open on single click", "Select only"];
    let single_index = match ui.single_click_open {
        leapsearch_app::config::SingleClickOpen::System => 0,
        leapsearch_app::config::SingleClickOpen::Open => 1,
        leapsearch_app::config::SingleClickOpen::SelectOnly => 2,
    };
    interface_rows.push(select_row(
        s,
        t,
        layer,
        "options-ui-single-click-open",
        "Single click open",
        &single_options,
        single_index,
        210.0,
        |s, index| {
            s.options.draft.ui.single_click_open = match index {
                0 => leapsearch_app::config::SingleClickOpen::System,
                1 => leapsearch_app::config::SingleClickOpen::Open,
                _ => leapsearch_app::config::SingleClickOpen::SelectOnly,
            };
        },
    ));
    let underline_options = ["Use system settings", "Always", "Never"];
    let underline_index = match ui.underline_icon_titles {
        leapsearch_app::config::IconTitleStyle::System => 0,
        leapsearch_app::config::IconTitleStyle::Always => 1,
        leapsearch_app::config::IconTitleStyle::Never => 2,
    };
    interface_rows.push(select_row(
        s,
        t,
        layer,
        "options-ui-underline",
        "Underline icon titles",
        &underline_options,
        underline_index,
        210.0,
        |s, index| {
            s.options.draft.ui.underline_icon_titles = match index {
                0 => leapsearch_app::config::IconTitleStyle::System,
                1 => leapsearch_app::config::IconTitleStyle::Always,
                _ => leapsearch_app::config::IconTitleStyle::Never,
            };
        },
    ));
    let interface = section_with_note(
        t,
        "options-ui-section-interface",
        "User Interface",
        interface_rows,
        Some("options-ui-section-note"),
        "Settings are always stored in config.toml on Linux.",
    );

    let tray_available = crate::tray::available();
    let tray_items: Vec<BoolToggle> = vec![
        (
            "options-ui-tray-icon",
            "Show tray icon",
            ui.show_tray_icon,
            |s| s.options.draft.ui.show_tray_icon ^= true,
        ),
        (
            "options-ui-single-click-tray",
            "Single click tray",
            ui.single_click_tray,
            |s| s.options.draft.ui.single_click_tray ^= true,
        ),
        (
            "options-ui-new-window-tray",
            "Create new window from system tray",
            ui.new_window_from_tray,
            |s| s.options.draft.ui.new_window_from_tray ^= true,
        ),
    ];
    let mut tray_rows = Vec::new();
    for (key, label, checked, action) in tray_items {
        tray_rows.push(if tray_available {
            toggle(key, label, checked, t, move |s| {
                action(s);
                s.mark_options_dirty();
            })
        } else {
            disabled_toggle(key, label, checked, t)
        });
    }
    let tray = section_with_note(
        t,
        "options-ui-section-tray",
        "System Tray",
        tray_rows,
        Some("options-ui-tray-diagnostic"),
        if tray_available {
            "Tray integration is available. Tray options apply live; without a tray host, closing the window quits."
        } else {
            "Tray host unavailable: tray icon options are disabled in this session; without a tray, closing the window quits."
        },
    );

    let integrations: Vec<BoolToggle> = vec![
        (
            "options-ui-autostart",
            "Start on system startup (XDG autostart)",
            ui.start_on_system_startup,
            |s| s.options.draft.ui.start_on_system_startup ^= true,
        ),
        (
            "options-ui-start-menu",
            "Application menu launcher (.desktop)",
            ui.start_menu_shortcut,
            |s| s.options.draft.ui.start_menu_shortcut ^= true,
        ),
        (
            "options-ui-desktop-shortcut",
            "Desktop launcher (.desktop)",
            ui.desktop_shortcut,
            |s| s.options.draft.ui.desktop_shortcut ^= true,
        ),
        (
            "options-ui-file-manager",
            "File manager context menu integration",
            ui.file_manager_integration,
            |s| s.options.draft.ui.file_manager_integration ^= true,
        ),
        (
            "options-ui-search-folder",
            "Show search folder context menu entry",
            ui.show_search_folder_context_menu,
            |s| s.options.draft.ui.show_search_folder_context_menu ^= true,
        ),
    ];
    let mut integration_rows = Vec::new();
    for (key, label, checked, action) in integrations {
        integration_rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    let integration = section_with_note(
        t,
        "options-ui-section-integration",
        "Linux Desktop Integration",
        integration_rows,
        None,
        "Launcher and context-menu files are written on Apply. URL protocol and EFU associations are not registered in this build.",
    );

    page_stack(t, vec![interface, tray, integration])
}

fn page_updates(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let updates = s.options.draft.updates.clone();
    let mut rows = vec![
        toggle(
            "options-updates-startup",
            "Check for updates on startup",
            updates.check_on_startup,
            t,
            |s| {
                s.options.draft.updates.check_on_startup ^= true;
            },
        ),
        toggle(
            "options-updates-auto",
            "Automatically download and install updates",
            updates.auto_update,
            t,
            |s| {
                s.options.draft.updates.auto_update ^= true;
            },
        ),
    ];
    let (status, tone) = s.update_status_line();
    let check_button = Button::new(if s.update_checking() {
        "Checking…"
    } else if s.update_installing() {
        "Installing…"
    } else {
        "Check Now"
    })
    .key("options-updates-check")
    .size(ButtonSize::Small)
    .tone(ButtonTone::Neutral)
    .disabled(s.update_checking() || s.update_installing())
    .on_press(|s: &mut SearchState| s.request_update_check())
    .build(t.paint);
    let mut buttons = row().gap(6.0).center_y().child(check_button);
    if let Some(can_install) = s.update_available_action()
        && !s.update_installing()
    {
        let install_button = Button::new(if can_install {
            "Install Update"
        } else {
            "Open Release Page"
        })
        .key("options-updates-install")
        .size(ButtonSize::Small)
        .tone(ButtonTone::Primary)
        .on_press(move |s: &mut SearchState| {
            if can_install {
                s.start_update_install();
            } else {
                s.open_update_release_page();
            }
        })
        .build(t.paint);
        buttons = buttons.child(install_button);
    }
    rows.push(
        SettingsRow::new("options-updates-status", "Update status")
            .status(status, tone)
            .control(buttons)
            .build(t.paint),
    );
    let behavior = section_with_note(
        t,
        "options-updates-section-behavior",
        "GitHub Releases",
        rows,
        Some("options-updates-note"),
        "Checks the latest stable release from GitHub. AppImages are verified with SHA-256 and replaced in place; system package installs are handed to apt, dnf, zypper or pacman through pkexec. Auto update uses the same path without prompting.",
    );
    page_stack(t, vec![behavior])
}

fn page_home(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let h = s.options.draft.home.clone();
    let mut search_rows = Vec::new();
    let tri_labels = ["Use last value", "Enable", "Disable"];
    let tri_index = |value: ToggleDefault| match value {
        ToggleDefault::UseLastValue => 0,
        ToggleDefault::Enabled => 1,
        ToggleDefault::Disabled => 2,
    };
    for (key, label, value, set) in [
        (
            "home-match-case",
            "Match case",
            h.match_case,
            (|s: &mut SearchState, next| s.options.draft.home.match_case = next)
                as fn(&mut SearchState, ToggleDefault),
        ),
        (
            "home-whole-word",
            "Match whole word",
            h.match_whole_word,
            |s: &mut SearchState, next| s.options.draft.home.match_whole_word = next,
        ),
        (
            "home-match-path",
            "Match path",
            h.match_path,
            |s: &mut SearchState, next| s.options.draft.home.match_path = next,
        ),
        (
            "home-match-diacritics",
            "Match diacritics",
            h.match_diacritics,
            |s: &mut SearchState, next| s.options.draft.home.match_diacritics = next,
        ),
        (
            "home-match-regex",
            "Match regex",
            h.match_regex,
            |s: &mut SearchState, next| s.options.draft.home.match_regex = next,
        ),
    ] {
        search_rows.push(select_row(
            s,
            t,
            layer,
            key,
            label,
            &tri_labels,
            tri_index(value),
            150.0,
            move |s, index| {
                set(
                    s,
                    match index {
                        0 => ToggleDefault::UseLastValue,
                        1 => ToggleDefault::Enabled,
                        _ => ToggleDefault::Disabled,
                    },
                );
            },
        ));
    }
    search_rows.push(edit_field(
        s,
        "home_default_search",
        "Default search text",
        t,
        330.0,
    ));
    let mut filter_names: Vec<String> = vec![
        "Everything".to_owned(),
        "Audio".to_owned(),
        "Compressed".to_owned(),
        "Document".to_owned(),
        "Executable".to_owned(),
        "Folder".to_owned(),
        "Picture".to_owned(),
        "Video".to_owned(),
    ];
    for filter in &s.options.draft.filters {
        if !filter.name.trim().is_empty()
            && !filter_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&filter.name))
        {
            filter_names.push(filter.name.clone());
        }
    }
    if !h.default_filter.trim().is_empty()
        && !filter_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&h.default_filter))
    {
        filter_names.push(h.default_filter.clone());
    }
    let filter_index = filter_names
        .iter()
        .position(|name| name.eq_ignore_ascii_case(&h.default_filter))
        .unwrap_or(0);
    let filter_refs: Vec<&str> = filter_names.iter().map(String::as_str).collect();
    let filter_names_for_cb = filter_names.clone();
    search_rows.push(select_row(
        s,
        t,
        layer,
        "home-default-filter",
        "Default filter",
        &filter_refs,
        filter_index,
        200.0,
        move |s, index| {
            if let Some(name) = filter_names_for_cb.get(index) {
                s.options.draft.home.default_filter = name.clone();
            }
        },
    ));
    search_rows.push(edit_field(
        s,
        "home_default_file_list",
        "Default file list",
        t,
        300.0,
    ));
    let search = section(
        t,
        "options-home-section-search",
        "Default Search",
        search_rows,
    );

    let sort_defs: [(&str, leapsearch_app::config::SortField); 12] = [
        ("Name", leapsearch_app::config::SortField::Name),
        ("Path", leapsearch_app::config::SortField::Path),
        ("Size", leapsearch_app::config::SortField::Size),
        ("Extension", leapsearch_app::config::SortField::Extension),
        ("Type", leapsearch_app::config::SortField::Type),
        (
            "Date Modified",
            leapsearch_app::config::SortField::DateModified,
        ),
        (
            "Date Created",
            leapsearch_app::config::SortField::DateCreated,
        ),
        (
            "Date Accessed",
            leapsearch_app::config::SortField::DateAccessed,
        ),
        ("Attributes", leapsearch_app::config::SortField::Attributes),
        ("Run Count", leapsearch_app::config::SortField::RunCount),
        ("Date Run", leapsearch_app::config::SortField::DateRun),
        (
            "File List Filename",
            leapsearch_app::config::SortField::FileListFilename,
        ),
    ];
    let sort_labels: Vec<&str> = sort_defs.iter().map(|(label, _)| *label).collect();
    let sort_index = sort_defs
        .iter()
        .position(|(_, field)| *field == h.default_sort)
        .unwrap_or(0);
    let mut window_rows = Vec::new();
    window_rows.push(select_row(
        s,
        t,
        layer,
        "home-default-sort",
        "Default sort",
        &sort_labels,
        sort_index,
        200.0,
        move |s, index| {
            if let Some((_, field)) = sort_defs.get(index) {
                s.options.draft.home.default_sort = *field;
            }
        },
    ));
    window_rows.push(toggle(
        "home-sort-descending",
        "Sort descending by default",
        h.sort_descending,
        t,
        |s| s.options.draft.home.sort_descending ^= true,
    ));
    let view_options = [
        "Details",
        "Medium Thumbnails",
        "Large Thumbnails",
        "Extra Large Thumbnails",
    ];
    let view_index = match h.default_view {
        ViewMode::Details => 0,
        ViewMode::MediumThumbnails => 1,
        ViewMode::LargeThumbnails => 2,
        ViewMode::ExtraLargeThumbnails => 3,
    };
    window_rows.push(select_row(
        s,
        t,
        layer,
        "home-default-view",
        "Default view",
        &view_options,
        view_index,
        200.0,
        |s, index| {
            s.options.draft.home.default_view = match index {
                0 => ViewMode::Details,
                1 => ViewMode::MediumThumbnails,
                2 => ViewMode::LargeThumbnails,
                _ => ViewMode::ExtraLargeThumbnails,
            };
        },
    ));
    window_rows.push(settings_row(
        "home-index-mode-row".to_owned(),
        "Index mode (Linux: local database only)",
        text("Local database")
            .font(t.paint.row_title())
            .color(t.paint.muted()),
        t,
    ));
    let window = section_with_note(
        t,
        "options-home-section-window",
        "New Window Defaults",
        window_rows,
        None,
        "Applied when a fresh search window or session starts; Default view also applies immediately on Apply. ETP server defaults are not available in this build.",
    );
    page_stack(t, vec![search, window])
}

fn page_search(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let search = &s.options.draft.search;
    let mut rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-search-fast-ascii",
            "Fast ASCII search",
            search.fast_ascii_search,
            |s| s.options.draft.search.fast_ascii_search ^= true,
        ),
        (
            "options-search-path-separator",
            "Match path when a term contains a path separator",
            search.match_path_with_separator,
            |s| s.options.draft.search.match_path_with_separator ^= true,
        ),
        (
            "options-search-whole-filename",
            "Match whole filename when using wildcards",
            search.match_whole_filename_wildcards,
            |s| s.options.draft.search.match_whole_filename_wildcards ^= true,
        ),
        (
            "options-search-literal-operators",
            "Allow literal operators",
            search.allow_literal_operators,
            |s| s.options.draft.search.allow_literal_operators ^= true,
        ),
        (
            "options-search-round-brackets",
            "Allow round bracket grouping",
            search.allow_round_bracket_grouping,
            |s| s.options.draft.search.allow_round_bracket_grouping ^= true,
        ),
        (
            "options-search-expand-env",
            "Expand environment variables ($VAR / ${VAR})",
            search.expand_environment_variables,
            |s| s.options.draft.search.expand_environment_variables ^= true,
        ),
        (
            "options-search-backslash-separator",
            "Treat backslash as path separator",
            search.backslash_as_separator,
            |s| s.options.draft.search.backslash_as_separator ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    let precedence_options = [
        "AND > OR (LeapSearch default)",
        "OR > AND (Everything default)",
    ];
    let precedence_index = match search.operator_precedence {
        OperatorPrecedence::AndThenOr => 0,
        OperatorPrecedence::OrThenAnd => 1,
    };
    rows.push(select_row(
        s,
        t,
        layer,
        "options-search-precedence",
        "Operator precedence",
        &precedence_options,
        precedence_index,
        260.0,
        |s, index| {
            s.options.draft.search.operator_precedence = if index == 0 {
                OperatorPrecedence::AndThenOr
            } else {
                OperatorPrecedence::OrThenAnd
            };
        },
    ));
    page_stack(
        t,
        vec![section_with_note(
            t,
            "options-search-section-syntax",
            "Search Syntax",
            rows,
            Some("options-search-note"),
            "Linux uses / as the native path separator. Environment expansion applies only to query text, never to command execution.",
        )],
    )
}

fn page_results(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let r = &s.options.draft.results;
    let mut rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-results-hide-empty",
            "Hide results when the search is empty",
            r.hide_results_when_search_empty,
            |s| s.options.draft.results.hide_results_when_search_empty ^= true,
        ),
        (
            "options-results-clear-selection",
            "Clear selection on search",
            r.clear_selection_on_search,
            |s| s.options.draft.results.clear_selection_on_search ^= true,
        ),
        (
            "options-results-close-execute",
            "Close window on execute",
            r.close_window_on_execute,
            |s| s.options.draft.results.close_window_on_execute ^= true,
        ),
        (
            "options-results-open-double-click",
            "Open path with double click in path column",
            r.open_path_double_click,
            |s| s.options.draft.results.open_path_double_click ^= true,
        ),
        (
            "options-results-auto-scroll",
            "Automatically scroll view",
            r.auto_scroll_view,
            |s| s.options.draft.results.auto_scroll_view ^= true,
        ),
        (
            "options-results-double-quote",
            "Double quote copy as path",
            r.double_quote_copy_path,
            |s| s.options.draft.results.double_quote_copy_path ^= true,
        ),
        (
            "options-results-do-not-select-ext",
            "Do not select extension when renaming",
            r.do_not_select_extension_rename,
            |s| s.options.draft.results.do_not_select_extension_rename ^= true,
        ),
        (
            "options-results-sort-date-desc",
            "Sort date descending first",
            r.sort_date_descending_first,
            |s| s.options.draft.results.sort_date_descending_first ^= true,
        ),
        (
            "options-results-sort-size-desc",
            "Sort size descending first",
            r.sort_size_descending_first,
            |s| s.options.draft.results.sort_size_descending_first ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    let focus_options = ["Clamp", "Keep", "Reset"];
    let focus_index = match r.result_list_focus {
        ResultFocus::Clamp => 0,
        ResultFocus::Keep => 1,
        ResultFocus::Reset => 2,
    };
    rows.push(select_row(
        s,
        t,
        layer,
        "options-results-focus",
        "Result list focus",
        &focus_options,
        focus_index,
        160.0,
        |s, index| {
            s.options.draft.results.result_list_focus = match index {
                0 => ResultFocus::Clamp,
                1 => ResultFocus::Keep,
                _ => ResultFocus::Reset,
            };
        },
    ));
    let priority_options = ["Low", "Normal", "High"];
    let priority_index = match r.load_thumbnail_priority {
        LoadPriority::Low => 0,
        LoadPriority::Normal => 1,
        LoadPriority::High => 2,
    };
    rows.push(select_row(
        s,
        t,
        layer,
        "options-results-thumb-priority",
        "Load thumbnail priority",
        &priority_options,
        priority_index,
        160.0,
        |s, index| {
            s.options.draft.results.load_thumbnail_priority = match index {
                0 => LoadPriority::Low,
                1 => LoadPriority::Normal,
                _ => LoadPriority::High,
            };
        },
    ));
    page_stack(
        t,
        vec![section_with_note(
            t,
            "options-results-section",
            "Result Behavior",
            rows,
            Some("options-results-note"),
            "Thumbnail load priority controls background prefetch depth. Icon and extended-information priorities are not used in this build.",
        )],
    )
}

fn page_view(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let mut column_rows = Vec::new();
    for name in leapsearch_app::config::COLUMN_NAMES {
        let visible = s
            .options
            .draft
            .view
            .columns
            .iter()
            .any(|column| column == name);
        let key_slug = match name {
            "Name" => "name",
            "Path" => "path",
            "Size" => "size",
            "Date Modified" => "modified",
            "Date Created" => "created",
            "Date Accessed" => "accessed",
            "Type" => "type",
            other => other,
        };
        let name_owned = name.to_owned();
        let width_key = format!("options-edit-col_width_{name}");
        let width_edit = s
            .options
            .edits
            .get(&format!("col_width_{name}"))
            .cloned()
            .unwrap_or_else(|| TextEdit::new(""));
        column_rows.push(
            row()
                .key(format!("options-column-{key_slug}-row"))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(toggle_inline(
                    &format!("options-column-toggle-{key_slug}"),
                    name,
                    visible,
                    t,
                    170.0,
                    move |s| {
                        if let Some(position) = s
                            .options
                            .draft
                            .view
                            .columns
                            .iter()
                            .position(|column| column == &name_owned)
                        {
                            s.options.draft.view.columns.remove(position);
                        } else {
                            s.options.draft.view.columns.push(name_owned.clone());
                            s.options.draft.view.columns.sort_by_key(|column| {
                                leapsearch_app::config::COLUMN_NAMES
                                    .iter()
                                    .position(|known| known == column)
                                    .unwrap_or(usize::MAX)
                            });
                        }
                        s.mark_options_dirty();
                    },
                ))
                .child(
                    text("Width")
                        .font(t.paint.description())
                        .color(t.paint.muted()),
                )
                .child(input_field(
                    &width_edit,
                    &width_key,
                    &format!("{name} width"),
                    t,
                    Some(80.0),
                    30.0,
                    None,
                    move |s: &mut SearchState| {
                        s.options
                            .edits
                            .entry(format!("col_width_{name}"))
                            .or_insert_with(|| TextEdit::new(""))
                    },
                )),
        );
    }
    let columns = section_with_note(
        t,
        "options-view-section-columns",
        "Columns",
        column_rows,
        Some("options-view-columns-note"),
        "Choose visible result columns and widths in points; 0 lets the column grow.",
    );

    let v = &s.options.draft.view;
    let mut display_rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-view-double-buffer",
            "Double buffer (handled by the compositor)",
            true,
            |_| {},
        ),
        (
            "options-view-alternate-rows",
            "Alternate row color",
            v.alternate_row_color,
            |s| s.options.draft.view.alternate_row_color ^= true,
        ),
        (
            "options-view-row-mouseover",
            "Show row mouseover",
            v.row_mouseover,
            |s| s.options.draft.view.row_mouseover ^= true,
        ),
        (
            "options-view-highlight-terms",
            "Show highlighted search terms",
            v.highlight_search_terms,
            |s| s.options.draft.view.highlight_search_terms ^= true,
        ),
        (
            "options-view-selected-status",
            "Show selected item in status bar",
            v.show_selected_in_status,
            |s| s.options.draft.view.show_selected_in_status ^= true,
        ),
        (
            "options-view-count-with-selection",
            "Show result count with selection count",
            v.show_result_count_with_selection,
            |s| s.options.draft.view.show_result_count_with_selection ^= true,
        ),
        (
            "options-view-size-status",
            "Show size in status bar",
            v.show_size_in_status,
            |s| s.options.draft.view.show_size_in_status ^= true,
        ),
        (
            "options-view-tooltips",
            "Show tooltips",
            v.show_tooltips,
            |s| s.options.draft.view.show_tooltips ^= true,
        ),
        (
            "options-view-status-bar",
            "Show status bar",
            v.show_status_bar,
            |s| s.options.draft.view.show_status_bar ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        display_rows.push(if key == "options-view-double-buffer" {
            disabled_toggle(key, label, checked, t)
        } else {
            toggle(key, label, checked, t, move |s| {
                action(s);
                s.mark_options_dirty();
            })
        });
    }
    display_rows.push(disabled_toggle(
        "options-view-immediate-scroll",
        "Update display immediately after scrolling (always on)",
        true,
        t,
    ));
    let size_options = ["Auto (binary)", "Bytes", "KB", "MB"];
    let size_index = match v.size_format {
        SizeFormat::AutoBinary => 0,
        SizeFormat::Bytes => 1,
        SizeFormat::Kb => 2,
        SizeFormat::Mb => 3,
    };
    display_rows.push(select_row(
        s,
        t,
        layer,
        "options-view-size-format",
        "Size format",
        &size_options,
        size_index,
        170.0,
        |s, index| {
            s.options.draft.view.size_format = match index {
                0 => SizeFormat::AutoBinary,
                1 => SizeFormat::Bytes,
                2 => SizeFormat::Kb,
                _ => SizeFormat::Mb,
            };
        },
    ));
    let selection_options = ["Use system default", "Solid", "Outlined", "Blend"];
    let selection_index = match v.selection_rectangle {
        SelectionStyle::System => 0,
        SelectionStyle::Solid => 1,
        SelectionStyle::Outlined => 2,
        SelectionStyle::Blend => 3,
    };
    display_rows.push(select_row(
        s,
        t,
        layer,
        "options-view-selection-style",
        "Selection rectangle",
        &selection_options,
        selection_index,
        200.0,
        |s, index| {
            s.options.draft.view.selection_rectangle = match index {
                0 => SelectionStyle::System,
                1 => SelectionStyle::Solid,
                2 => SelectionStyle::Outlined,
                _ => SelectionStyle::Blend,
            };
        },
    ));
    let current_zoom = s
        .options
        .edits
        .get("zoom")
        .map(|edit| edit.text.trim().to_owned())
        .unwrap_or_else(|| "100".to_owned());
    let mut zoom_values: Vec<String> = ["50", "75", "100", "125", "150", "200", "300", "400"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !zoom_values.iter().any(|value| value == &current_zoom) {
        zoom_values.push(current_zoom.clone());
    }
    let zoom_labels: Vec<String> = zoom_values
        .iter()
        .map(|value| format!("{value}%"))
        .collect();
    let zoom_refs: Vec<&str> = zoom_labels.iter().map(String::as_str).collect();
    let zoom_index = zoom_values
        .iter()
        .position(|value| value == &current_zoom)
        .unwrap_or(2);
    let zoom_values_cb = zoom_values.clone();
    display_rows.push(select_row(
        s,
        t,
        layer,
        "options-view-zoom",
        "Zoom",
        &zoom_refs,
        zoom_index,
        120.0,
        move |s, index| {
            if let Some(value) = zoom_values_cb.get(index)
                && let Some(edit) = s.options.edits.get_mut("zoom")
            {
                edit.text = value.clone();
            }
        },
    ));
    let window_options = ["Small", "Medium", "Large", "Auto Fit"];
    let window_index = match v.window_size {
        WindowSizePreset::Small => 0,
        WindowSizePreset::Medium => 1,
        WindowSizePreset::Large => 2,
        WindowSizePreset::AutoFit => 3,
    };
    display_rows.push(select_row(
        s,
        t,
        layer,
        "options-view-window-size",
        "Window size",
        &window_options,
        window_index,
        150.0,
        |s, index| {
            s.options.draft.view.window_size = match index {
                0 => WindowSizePreset::Small,
                1 => WindowSizePreset::Medium,
                2 => WindowSizePreset::Large,
                _ => WindowSizePreset::AutoFit,
            };
        },
    ));
    let display = section_with_note(
        t,
        "options-view-section-display",
        "Display",
        display_rows,
        Some("options-view-note"),
        "Updates are painted live while scrolling; the legacy deferred-scroll option is shown disabled. Double buffer is handled by the compositor.",
    );

    page_stack(t, vec![columns, display])
}

const CONTEXT_VISIBILITY_OPTIONS: [&str; 3] = [
    "Show this item",
    "Show when Shift key is down",
    "Do not show this item",
];

fn context_visibility_index(visibility: ContextMenuVisibility) -> usize {
    match visibility {
        ContextMenuVisibility::Show => 0,
        ContextMenuVisibility::ShiftOnly => 1,
        ContextMenuVisibility::Hide => 2,
    }
}

fn context_visibility_from_index(index: usize) -> ContextMenuVisibility {
    match index {
        0 => ContextMenuVisibility::Show,
        1 => ContextMenuVisibility::ShiftOnly,
        _ => ContextMenuVisibility::Hide,
    }
}

fn page_context_menu(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let mut context_rows = Vec::new();
    for (id, label) in CONTEXT_ITEMS {
        let current = s
            .options
            .draft
            .context_menu
            .items
            .iter()
            .find(|item| item.id == *id)
            .map(|item| item.visibility)
            .unwrap_or(ContextMenuVisibility::Show);
        let id_owned = (*id).to_owned();
        context_rows.push(select_row(
            s,
            t,
            layer,
            &format!("options-context-{id}"),
            label,
            &CONTEXT_VISIBILITY_OPTIONS,
            context_visibility_index(current),
            260.0,
            move |s, index| {
                let next = context_visibility_from_index(index);
                if let Some(item) = s
                    .options
                    .draft
                    .context_menu
                    .items
                    .iter_mut()
                    .find(|item| item.id == id_owned)
                {
                    item.visibility = next;
                } else {
                    s.options.draft.context_menu.items.push(
                        leapsearch_app::config::ContextMenuItemConfig {
                            id: id_owned.clone(),
                            visibility: next,
                            command: String::new(),
                        },
                    );
                }
            },
        ));
    }
    let context_section = section(
        t,
        "options-context-section-items",
        "Context Menu Items",
        context_rows,
    );

    let mut custom_rows = Vec::new();
    let custom_len = s.options.draft.context_menu.custom.len();
    for index in 0..custom_len {
        let custom = s.options.draft.context_menu.custom[index].clone();
        custom_rows.push(
            row()
                .key(format!("options-context-custom-{index}"))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(
                    text(format!("{}: {}", custom.label, custom.command))
                        .font(t.paint.row_title())
                        .color(t.paint.text())
                        .grow(1.0)
                        .min_w(120.0)
                        .truncate(),
                )
                .child(
                    SettingsSelect::new(
                        format!("options-context-custom-visibility-{index}"),
                        "Visibility",
                        &CONTEXT_VISIBILITY_OPTIONS,
                        context_visibility_index(custom.visibility),
                    )
                    .min_width(200.0)
                    .open(
                        s.options.open_select.as_deref()
                            == Some(&format!("options-context-custom-visibility-{index}")),
                        move |state: &mut SearchState, open| {
                            let key = format!("options-context-custom-visibility-{index}");
                            if open {
                                state.options.open_select = Some(key);
                            } else if state.options.open_select.as_deref() == Some(key.as_str()) {
                                state.options.open_select = None;
                            }
                        },
                    )
                    .on_select(move |state: &mut SearchState, choice| {
                        if let Some(item) = state.options.draft.context_menu.custom.get_mut(index) {
                            item.visibility = context_visibility_from_index(choice);
                        }
                        state.mark_options_dirty();
                    })
                    .build(t.paint, layer),
                )
                .child(action_button(
                    &format!("options-context-custom-remove-{index}"),
                    "Remove",
                    t,
                    move |s| {
                        if index < s.options.draft.context_menu.custom.len() {
                            s.options.draft.context_menu.custom.remove(index);
                            s.mark_options_dirty();
                        }
                    },
                )),
        );
    }
    custom_rows.push(settings_row(
        "options-context-custom-label-row".to_owned(),
        "New command label",
        text_field(
            &s.options.custom_label,
            "options-context-custom-label",
            "Custom command label",
            t,
            300.0,
            |s| &mut s.options.custom_label,
        ),
        t,
    ));
    custom_rows.push(settings_row(
        "options-context-custom-command-row".to_owned(),
        "Executable + argv (%p = path, %n = name)",
        text_field(
            &s.options.custom_command,
            "options-context-custom-command",
            "Custom command argv",
            t,
            300.0,
            |s| &mut s.options.custom_command,
        ),
        t,
    ));
    let visibility_choice = s.options.custom_visibility;
    custom_rows.push(select_row(
        s,
        t,
        layer,
        "options-context-custom-visibility",
        "New command visibility",
        &CONTEXT_VISIBILITY_OPTIONS,
        context_visibility_index(visibility_choice),
        300.0,
        |s, index| {
            s.options.custom_visibility = context_visibility_from_index(index);
        },
    ));
    custom_rows.push(
        row()
            .key("options-context-custom-actions")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(8.0)
            .child(action_button(
                "options-context-custom-add",
                "Add custom command",
                t,
                |s| {
                    let label = s.options.custom_label.text.trim().to_owned();
                    let command = s.options.custom_command.text.trim().to_owned();
                    if label.is_empty() || command.is_empty() {
                        s.options.error = Some(
                            "Custom command needs both a label and an executable/argv template."
                                .to_owned(),
                        );
                        return;
                    }
                    if command.contains(';')
                        || command.contains('|')
                        || command.contains('`')
                        || command.contains("$(")
                    {
                        s.options.error = Some(
                            "Custom commands are argv-only; shell syntax is not allowed."
                                .to_owned(),
                        );
                        return;
                    }
                    let next_id = s
                        .options
                        .draft
                        .context_menu
                        .custom
                        .iter()
                        .map(|item| item.id.clone())
                        .collect::<std::collections::BTreeSet<_>>();
                    let mut candidate = s.options.draft.context_menu.custom.len() + 1;
                    while next_id.contains(&format!("custom-{candidate}")) {
                        candidate += 1;
                    }
                    s.options.draft.context_menu.custom.push(
                        leapsearch_app::config::CustomContextCommand {
                            id: format!("custom-{candidate}"),
                            label,
                            command,
                            visibility: s.options.custom_visibility,
                        },
                    );
                    s.options.custom_label.text.clear();
                    s.options.custom_command.text.clear();
                    s.options.error = None;
                    s.mark_options_dirty();
                },
            )),
    );
    let custom_section = section_with_note(
        t,
        "options-context-section-custom",
        "Custom Commands",
        custom_rows,
        None,
        "Custom commands launch directly without a shell using %p for the path and %n for the name. Visibility controls when each entry appears.",
    );
    page_stack(t, vec![context_section, custom_section])
}

fn style_label(name: &str) -> &'static str {
    match name {
        "normal" => "Normal",
        "highlighted" => "Highlighted",
        "current_sort" => "Current sort",
        "current_sort_highlighted" => "Current sort highlighted",
        "selected" => "Selected",
        "selected_highlighted" => "Selected highlighted",
        "inactive_selected" => "Inactive selected",
        "inactive_selected_highlighted" => "Inactive selected highlighted",
        _ => "Style",
    }
}

fn theme_swatch(prefix: &str, theme_id: &str, dark: bool, t: OptionsTheme) -> El {
    let [bg, surface, accent, text] = crate::themes::swatch_colors(theme_id, dark);
    let mut swatch = row()
        .key(format!("{prefix}-swatch"))
        .w(56.0)
        .h(14.0)
        .clip_rounded(4.0)
        .border(1.0, t.paint.k.c.border_base);
    for (index, (color, width)) in [(bg, 20.0_f32), (surface, 16.0), (accent, 8.0), (text, 8.0)]
        .into_iter()
        .enumerate()
    {
        swatch = swatch.child(
            el().key(format!("{prefix}-swatch-{index}"))
                .w(width)
                .h(14.0)
                .fill(color),
        );
    }
    swatch
}

fn theme_picker_row(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let key = "options-theme".to_owned();
    let current = s.options.draft.fonts_colors.theme.clone();
    let dark = t.paint.dark();
    let open_now = s.options.open_select.as_deref() == Some(key.as_str());
    let options: Vec<rune_kit::SelectOption> = crate::themes::catalog()
        .iter()
        .map(|theme| rune_kit::SelectOption::new(theme.id, theme.name))
        .collect();
    let toggle_key = key.clone();
    let close_key = key.clone();
    let choose_key = key.clone();
    let option_dark = dark;
    let option_t = t;
    let select = rune_kit::Select::options(key.clone(), options)
        .appearance(rune_kit::SelectAppearance::Inline)
        .placement(rune_kit::Placement::BottomEnd)
        .menu_min_width(300.0)
        .max_height(360.0)
        .label("Theme")
        .current(Some(current.as_str()))
        .leading(theme_swatch("options-theme-current", &current, dark, t))
        .open(open_now)
        .on_toggle(move |s: &mut SearchState| {
            if open_now {
                if s.options.open_select.as_deref() == Some(toggle_key.as_str()) {
                    s.options.open_select = None;
                }
            } else {
                s.options.open_select = Some(toggle_key.clone());
            }
        })
        .on_close(move |s: &mut SearchState| {
            if s.options.open_select.as_deref() == Some(close_key.as_str()) {
                s.options.open_select = None;
            }
        })
        .on_choose(
            move |s: &mut SearchState, chosen: &str, _tx: &mut rune::Tx| {
                s.options.draft.fonts_colors.theme = chosen.to_owned();
                if s.options.open_select.as_deref() == Some(choose_key.as_str()) {
                    s.options.open_select = None;
                }
                s.mark_options_dirty();
            },
        )
        .option_leading(move |option: rune_kit::SelectOptionState<'_>| {
            Some(theme_swatch(
                &format!("options-theme-option-{}", option.id),
                option.id,
                option_dark,
                option_t,
            ))
        })
        .build(t.paint.k, layer);
    with_description(SettingsRow::new("options-theme-row", "Theme"), "Theme")
        .control(select)
        .build(t.paint)
}

fn page_fonts_colors(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let mut appearance_rows = Vec::new();
    let scheme_options = ["System", "Light", "Dark"];
    let scheme_index = match s.options.draft.fonts_colors.color_scheme {
        leapsearch_app::config::ColorScheme::System => 0,
        leapsearch_app::config::ColorScheme::Light => 1,
        leapsearch_app::config::ColorScheme::Dark => 2,
    };
    appearance_rows.push(select_row(
        s,
        t,
        layer,
        "options-color-scheme",
        "Color scheme",
        &scheme_options,
        scheme_index,
        150.0,
        |s, index| {
            s.options.draft.fonts_colors.color_scheme = match index {
                0 => leapsearch_app::config::ColorScheme::System,
                1 => leapsearch_app::config::ColorScheme::Light,
                _ => leapsearch_app::config::ColorScheme::Dark,
            };
        },
    ));
    appearance_rows.push(theme_picker_row(s, t, layer));
    let appearance = section(
        t,
        "options-fonts-section-appearance",
        "Appearance",
        appearance_rows,
    );

    let mut typography_rows = Vec::new();
    typography_rows.push(settings_row(
        "options-font-family-row".to_owned(),
        "Font family",
        {
            let edit = s.options.edits.get("font_family").expect("font edit");
            text_field(
                edit,
                "options-edit-font_family",
                "Font family",
                t,
                220.0,
                |s| s.options.edits.get_mut("font_family").expect("font edit"),
            )
        },
        t,
    ));
    typography_rows.push(settings_row(
        "options-font-size-row".to_owned(),
        "Font size / UI scale (pt; 0 = default)",
        {
            let edit = s.options.edits.get("font_size").expect("font size edit");
            text_field(edit, "options-edit-font_size", "Font size", t, 100.0, |s| {
                s.options
                    .edits
                    .get_mut("font_size")
                    .expect("font size edit")
            })
        },
        t,
    ));
    typography_rows.push(
        row()
            .key("options-fonts-sample")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .child(
                col()
                    .w_full()
                    .padding(10.0)
                    .radius(t.paint.m.radii.md)
                    .fill(t.paint.k.c.layer_02)
                    .child(
                        text("AaBbCcXxYyZz 0123456789")
                            .font(type_::TITLE)
                            .color(t.paint.text()),
                    ),
            ),
    );
    let typography = section(
        t,
        "options-fonts-section-typography",
        "Typography",
        typography_rows,
    );

    let mut style_rows = Vec::new();
    for (name, style) in style_fields(&s.options.draft.fonts_colors) {
        let label = style_label(name);
        let fg_key = format!("options-edit-style_{name}_fg");
        let bg_key = format!("options-edit-style_{name}_bg");
        let fg_edit = s
            .options
            .edits
            .get(&format!("style_{name}_fg"))
            .expect("style fg");
        let bg_edit = s
            .options
            .edits
            .get(&format!("style_{name}_bg"))
            .expect("style bg");
        style_rows.push(
            row()
                .key(format!("options-style-{name}"))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(
                    text(label)
                        .font(t.paint.row_title())
                        .color(t.paint.text())
                        .w(150.0)
                        .truncate(),
                )
                .child(text("FG").font(t.paint.meta()).color(t.paint.muted()))
                .child(text_field(
                    fg_edit,
                    &fg_key,
                    "Foreground hex",
                    t,
                    84.0,
                    move |s| {
                        s.options
                            .edits
                            .get_mut(&format!("style_{name}_fg"))
                            .expect("style fg")
                    },
                ))
                .child(text("BG").font(t.paint.meta()).color(t.paint.muted()))
                .child(text_field(
                    bg_edit,
                    &bg_key,
                    "Background hex",
                    t,
                    84.0,
                    move |s| {
                        s.options
                            .edits
                            .get_mut(&format!("style_{name}_bg"))
                            .expect("style bg")
                    },
                ))
                .child(toggle_inline(
                    &format!("options-style-{name}-bold"),
                    "Bold",
                    style.bold,
                    t,
                    96.0,
                    move |s| {
                        if let Some(style) = next_style_mut(&mut s.options.draft.fonts_colors, name)
                        {
                            style.bold = !style.bold;
                        }
                        s.mark_options_dirty();
                    },
                )),
        );
    }
    let styles = section_with_note(
        t,
        "options-fonts-section-colors",
        "Item Colors",
        style_rows,
        None,
        "Colors accept #RRGGBB or #RRGGBBAA; leave blank for the system theme default. Invalid values are rejected on Apply. Bold applies to all item states, including active sort headers and inactive selections.",
    );
    page_stack(t, vec![appearance, typography, styles])
}

fn next_style_mut<'a>(
    settings: &'a mut FontsColorsSettings,
    name: &str,
) -> Option<&'a mut ItemStyleConfig> {
    style_mut(settings, name)
}

fn page_keyboard(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let filter_row = settings_row(
        "options-keyboard-filter-row".to_owned(),
        "Show commands containing",
        text_field(
            &s.options.shortcut_filter,
            "options-keyboard-filter",
            "Filter commands",
            t,
            220.0,
            |s| &mut s.options.shortcut_filter,
        ),
        t,
    );
    let keyboard_section = section_with_note(
        t,
        "options-keyboard-section-overview",
        "Keyboard",
        vec![filter_row],
        None,
        "App bindings run while using the main window after Apply. Global hotkeys use the Rune portal/X11 integration and may be unavailable on Wayland; registration errors appear after Apply.",
    );

    let mut binding_rows = Vec::new();
    for (index, binding) in s.options.draft.shortcuts.iter().enumerate() {
        binding_rows.push(
            row()
                .key(format!("options-shortcut-{index}"))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(
                    text(format!(
                        "{} → {} ({})",
                        binding.shortcut,
                        binding.command,
                        if binding.global { "global" } else { "app" }
                    ))
                    .font(t.paint.row_title())
                    .color(t.paint.text())
                    .grow(1.0)
                    .truncate(),
                )
                .child(action_button(
                    &format!("options-shortcut-remove-{index}"),
                    "Remove",
                    t,
                    move |s| {
                        if index < s.options.draft.shortcuts.len() {
                            s.options.draft.shortcuts.remove(index);
                            s.mark_options_dirty();
                        }
                    },
                )),
        );
    }
    binding_rows.push(settings_row(
        "options-shortcut-command-row".to_owned(),
        "Command id",
        text_field(
            &s.options.shortcut_command,
            "options-shortcut-command",
            "Command id",
            t,
            220.0,
            |s| &mut s.options.shortcut_command,
        ),
        t,
    ));
    binding_rows.push(settings_row(
        "options-shortcut-keys-row".to_owned(),
        "Shortcut (e.g. ctrl+shift+k)",
        text_field(
            &s.options.shortcut_keys,
            "options-shortcut-keys",
            "Shortcut chord",
            t,
            220.0,
            |s| &mut s.options.shortcut_keys,
        ),
        t,
    ));
    binding_rows.push(
        row()
            .key("options-shortcut-capture-row")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .child(action_button(
                "options-shortcut-capture",
                if s.options.recording_shortcut {
                    "Press a key chord… (Esc cancels)"
                } else {
                    "Capture shortcut…"
                },
                t,
                |s| {
                    s.options.recording_shortcut = true;
                    s.options.message = Some(
                        "Press the key chord now; it is captured into the Shortcut field."
                            .to_owned(),
                    );
                },
            ))
            .child(toggle_inline(
                "options-shortcut-global",
                "Global shortcut (Rune portal/X11)",
                s.options.shortcut_global,
                t,
                260.0,
                |s| s.options.shortcut_global ^= true,
            )),
    );
    binding_rows.push(
        row()
            .key("options-shortcut-actions")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(8.0)
            .child(action_button(
                "options-shortcut-add",
                "Add binding",
                t,
                |s| {
                    let command = s.options.shortcut_command.text.trim().to_owned();
                    let shortcut = s.options.shortcut_keys.text.trim().to_owned();
                    if command.is_empty() || shortcut.is_empty() {
                        s.options.error =
                            Some("Enter both a command id and a shortcut chord.".to_owned());
                        return;
                    }
                    if commands::command_from_id(&command).is_none() {
                        s.options.error = Some(format!("Unknown command id {command:?}."));
                        return;
                    }
                    let shortcut = match crate::app::normalize_shortcut_chord(&shortcut) {
                        Ok(shortcut) => shortcut,
                        Err(err) => {
                            s.options.error = Some(err);
                            return;
                        }
                    };
                    if s.options
                        .draft
                        .shortcuts
                        .iter()
                        .any(|b| b.shortcut.eq_ignore_ascii_case(&shortcut))
                    {
                        s.options.error = Some(format!("Shortcut {shortcut} is already assigned."));
                        return;
                    }
                    s.options
                        .draft
                        .shortcuts
                        .push(leapsearch_app::config::ShortcutBinding {
                            command,
                            shortcut,
                            global: s.options.shortcut_global,
                        });
                    s.options.shortcut_command.text.clear();
                    s.options.shortcut_keys.text.clear();
                    s.options.error = None;
                    s.mark_options_dirty();
                },
            )),
    );
    let bindings = section(
        t,
        "options-keyboard-section-bindings",
        "Custom Global Bindings",
        binding_rows,
    );

    let filter = s.options.shortcut_filter.text.trim().to_ascii_lowercase();
    let mut command_rows = Vec::new();
    for command in commands::SHORTCUT_COMMANDS {
        let label = format!("{:?}", command);
        if !filter.is_empty() && !label.to_ascii_lowercase().contains(&filter) {
            continue;
        }
        command_rows.push(
            row()
                .key(format!("options-keyboard-command-{}", command.id()))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(
                    text(command.id())
                        .font(t.paint.mono())
                        .color(t.paint.text())
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    text(command.shortcut().unwrap_or("(unassigned)"))
                        .font(t.paint.meta())
                        .color(t.paint.muted()),
                ),
        );
    }
    let commands_section = section(
        t,
        "options-keyboard-section-commands",
        "Available Commands",
        command_rows,
    );
    page_stack(t, vec![keyboard_section, bindings, commands_section])
}

fn page_history(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let h = &s.options.draft.history;
    let mut rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-history-enable-search",
            "Enable search history",
            h.enable_search_history,
            |s| s.options.draft.history.enable_search_history ^= true,
        ),
        (
            "options-history-always-suggest",
            "Always show search suggestions",
            h.always_show_suggestions,
            |s| s.options.draft.history.always_show_suggestions ^= true,
        ),
        (
            "options-history-sort-by-date",
            "Sort all search history results by date searched",
            h.sort_history_by_date,
            |s| s.options.draft.history.sort_history_by_date ^= true,
        ),
        (
            "options-history-enable-run",
            "Enable run history",
            h.enable_run_history,
            |s| s.options.draft.history.enable_run_history ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    rows.push(edit_field(
        s,
        "history_search_days",
        "Keep search history for (days)",
        t,
        100.0,
    ));
    rows.push(edit_field(
        s,
        "history_run_days",
        "Keep run history for (days)",
        t,
        100.0,
    ));
    let sort_options = ["Date searched", "Most used", "Name"];
    let sort_index = match h.search_history_result_sort.as_str() {
        "most_used" => 1,
        "name" => 2,
        _ => 0,
    };
    rows.push(select_row(
        s,
        t,
        layer,
        "history-result-sort",
        "Search history result sort",
        &sort_options,
        sort_index,
        170.0,
        |s, index| {
            s.options.draft.history.search_history_result_sort = match index {
                0 => "date_searched".to_owned(),
                1 => "most_used".to_owned(),
                _ => "name".to_owned(),
            };
        },
    ));
    rows.push(
        row()
            .key("options-history-clear-row")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(8.0)
            .flex_wrap()
            .child(action_button(
                "options-history-clear-search",
                "Clear Search History Now",
                t,
                |s| s.clear_search_history(),
            ))
            .child(action_button(
                "options-history-clear-run",
                "Clear Run History Now",
                t,
                |s| s.clear_run_history(),
            )),
    );
    page_stack(
        t,
        vec![section_with_note(
            t,
            "options-history-section",
            "Search and Run History",
            rows,
            None,
            "History is stored privately (0600) in the config folder, outside the cache snapshot, and pruned by age. Sort-by-date overrides the result sort for the History menu; app searches keep at least 1 day of history.",
        )],
    )
}

fn page_indexes(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let database_note = format!(
        "Local database directory in use: {}. An override takes effect after restart; metadata/priority flags apply on Apply with a background reconciliation.",
        s.cache_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(demo mode)".to_owned())
    );
    let database = section_with_note(
        t,
        "options-indexes-section-database",
        "Database",
        vec![edit_field(
            s,
            "indexes_database_location",
            "Database directory override (empty = XDG cache; applies after restart)",
            t,
            380.0,
        )],
        None,
        &database_note,
    );
    let idx = &s.options.draft.indexes;
    let mut metadata_rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-indexes-compute-folder-sizes",
            "Compute folder sizes recursively (apparent file bytes)",
            idx.compute_folder_sizes,
            |s| s.options.draft.indexes.compute_folder_sizes ^= true,
        ),
        (
            "options-indexes-folder-size",
            "Index folder st_size (fallback when recursive sizes are off)",
            idx.index_folder_size,
            |s| s.options.draft.indexes.index_folder_size ^= true,
        ),
        (
            "options-indexes-recent-changes",
            "Index recent changes (inotify + reconciliation)",
            idx.index_recent_changes,
            |s| s.options.draft.indexes.index_recent_changes ^= true,
        ),
        (
            "options-indexes-file-size",
            "Index file size",
            idx.index_file_size,
            |s| s.options.draft.indexes.index_file_size ^= true,
        ),
        (
            "options-indexes-fast-size",
            "Fast size sort",
            idx.fast_size_sort,
            |s| s.options.draft.indexes.fast_size_sort ^= true,
        ),
        (
            "options-indexes-date-created",
            "Index date created (statx btime; blank when unavailable)",
            idx.index_date_created,
            |s| s.options.draft.indexes.index_date_created ^= true,
        ),
        (
            "options-indexes-fast-created",
            "Fast date created sort",
            idx.fast_date_created_sort,
            |s| s.options.draft.indexes.fast_date_created_sort ^= true,
        ),
        (
            "options-indexes-date-modified",
            "Index date modified",
            idx.index_date_modified,
            |s| s.options.draft.indexes.index_date_modified ^= true,
        ),
        (
            "options-indexes-fast-modified",
            "Fast date modified sort",
            idx.fast_date_modified_sort,
            |s| s.options.draft.indexes.fast_date_modified_sort ^= true,
        ),
        (
            "options-indexes-date-accessed",
            "Index date accessed (atime; relatime/noatime caveats apply)",
            idx.index_date_accessed,
            |s| s.options.draft.indexes.index_date_accessed ^= true,
        ),
        (
            "options-indexes-fast-accessed",
            "Fast date accessed sort",
            idx.fast_date_accessed_sort,
            |s| s.options.draft.indexes.fast_date_accessed_sort ^= true,
        ),
        (
            "options-indexes-attributes",
            "Index attributes (Linux mode/type bits)",
            idx.index_attributes,
            |s| s.options.draft.indexes.index_attributes ^= true,
        ),
        (
            "options-indexes-fast-attributes",
            "Fast attributes sort",
            idx.fast_attributes_sort,
            |s| s.options.draft.indexes.fast_attributes_sort ^= true,
        ),
        (
            "options-indexes-fast-path",
            "Fast path sort",
            idx.fast_path_sort,
            |s| s.options.draft.indexes.fast_path_sort ^= true,
        ),
        (
            "options-indexes-fast-extension",
            "Fast extension sort",
            idx.fast_extension_sort,
            |s| s.options.draft.indexes.fast_extension_sort ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        metadata_rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    let metadata = section_with_note(
        t,
        "options-indexes-section-metadata",
        "Metadata Collection and Sorting",
        metadata_rows,
        None,
        "Windows USN journal, ReFS, compressed databases and multi-user indexing are not applicable; Linux uses inotify plus reconciliation and the rebuildable snapshot cache.",
    );
    page_stack(t, vec![database, metadata])
}

fn page_mounts(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let toolbar = row()
        .key("options-mounts-toolbar")
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .child(action_button(
            "options-mounts-refresh",
            "Refresh Mounts",
            t,
            |s| {
                s.options.mounts_loaded = false;
                s.options.mounts_error = None;
                s.request_mounts();
            },
        ))
        .child(action_button(
            "options-mounts-add-root",
            "Add as Root…",
            t,
            |s| {
                s.options.page = OptionsPage::Folders;
            },
        ));
    let header = row()
        .key("options-mounts-header")
        .w_full()
        .px(t.paint.m.row_px)
        .py(t.paint.m.row_py)
        .gap(8.0)
        .center_y()
        .child(
            text("Mount point")
                .font(t.paint.meta())
                .color(t.paint.muted())
                .grow(1.0)
                .min_w(130.0),
        )
        .child(
            text("FS")
                .font(t.paint.meta())
                .color(t.paint.muted())
                .w(78.0),
        )
        .child(
            text("Device")
                .font(t.paint.meta())
                .color(t.paint.muted())
                .w(78.0),
        )
        .child(
            text("Under root")
                .font(t.paint.meta())
                .color(t.paint.muted())
                .w(68.0),
        )
        .child(
            text("Monitoring")
                .font(t.paint.meta())
                .color(t.paint.muted())
                .w(100.0),
        )
        .child(row().w(160.0));
    let mut rows = vec![header];
    if let Some(err) = &s.options.mounts_error {
        rows.push(
            text(err.as_str())
                .key("options-mounts-error")
                .font(t.paint.description())
                .color(t.paint.danger())
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .wrap(),
        );
    } else if !s.options.mounts_loaded {
        rows.push(
            text("Loading mounts…")
                .key("options-mounts-loading")
                .font(t.paint.description())
                .color(t.paint.muted())
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py),
        );
    } else if s.mounts.is_empty() {
        rows.push(
            text("No mounts detected.")
                .font(t.paint.description())
                .color(t.paint.muted())
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py),
        );
    } else {
        for (index, mount) in s.mounts.iter().enumerate() {
            let configured = s
                .settings
                .roots
                .iter()
                .any(|root| root.raw_path == mount.mount_point_raw);
            rows.push(mount_row(index, mount, configured, t));
        }
    }
    let table = section_with_note(
        t,
        "options-mounts-section",
        "Detected Mounts",
        rows,
        None,
        "Linux indexes local filesystems with inotify and periodic reconciliation (no USN journal). Network/FUSE mounts degrade to reconciliation-only.",
    );
    page_stack(t, vec![toolbar, table])
}

fn mount_row(index: usize, mount: &MountView, configured: bool, t: OptionsTheme) -> El {
    let raw_path = mount.mount_point_raw.clone();
    let raw_remove = raw_path.clone();
    let raw_rescan = raw_path.clone();
    row()
        .key(format!("options-mount-{index}"))
        .w_full()
        .px(t.paint.m.row_px)
        .py(t.paint.m.row_py)
        .gap(8.0)
        .center_y()
        .child(
            text(mount.mount_point.as_str())
                .font(t.paint.row_title())
                .color(t.paint.text())
                .grow(1.0)
                .min_w(130.0)
                .truncate(),
        )
        .child(
            text(mount.fs_type.as_str())
                .font(t.paint.description())
                .color(t.paint.text())
                .w(78.0)
                .truncate(),
        )
        .child(
            text(mount.device.as_str())
                .font(t.paint.description())
                .color(t.paint.muted())
                .w(78.0)
                .truncate(),
        )
        .child(
            text(if mount.under_root { "yes" } else { "no" })
                .font(t.paint.description())
                .color(t.paint.muted())
                .w(68.0),
        )
        .child(
            text(mount.monitoring)
                .font(t.paint.description())
                .color(t.paint.muted())
                .w(100.0)
                .truncate(),
        )
        .child(
            row()
                .w(160.0)
                .gap(4.0)
                .center_y()
                .child(action_button(
                    &format!("options-mount-rescan-{index}"),
                    "Rescan",
                    t,
                    move |s| s.rescan_mount_path(&raw_rescan),
                ))
                .child(if configured {
                    action_button(
                        &format!("options-mount-remove-root-{index}"),
                        "Remove Root",
                        t,
                        move |s| s.remove_mount_root(&raw_remove),
                    )
                } else {
                    action_button(
                        &format!("options-mount-add-root-{index}"),
                        "Add Root",
                        t,
                        move |s| s.add_mount_as_root(&raw_path),
                    )
                }),
        )
}

fn page_filesystems(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let toolbar = row()
        .key("options-filesystems-toolbar")
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .child(action_button(
            "options-filesystems-refresh",
            "Refresh Filesystem Info",
            t,
            |s| {
                s.options.mounts_loaded = false;
                s.request_mounts();
            },
        ))
        .child(action_button(
            "options-filesystems-rebuild",
            "Force Rebuild Cache…",
            t,
            |s| {
                s.confirm_rebuild_cache();
            },
        ))
        .child(action_button(
            "options-filesystems-folders",
            "Open Folders",
            t,
            |s| {
                s.options.page = OptionsPage::Folders;
            },
        ));
    let mut rows = Vec::new();
    for (index, mount) in s.mounts.iter().enumerate() {
        rows.push(
            row()
                .key(format!("options-filesystem-{index}"))
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .gap(8.0)
                .center_y()
                .child(
                    text(mount.fs_type.as_str())
                        .font(t.paint.row_title())
                        .color(t.paint.text())
                        .w(100.0)
                        .truncate(),
                )
                .child(
                    text(mount.source.as_str())
                        .font(t.paint.description())
                        .color(t.paint.muted())
                        .w(150.0)
                        .truncate(),
                )
                .child(
                    text(mount.device.as_str())
                        .font(t.paint.description())
                        .color(t.paint.muted())
                        .w(70.0)
                        .truncate(),
                )
                .child(
                    text(format!("{} · {}", mount.tier, mount.monitoring))
                        .font(t.paint.description())
                        .color(t.paint.muted())
                        .grow(1.0)
                        .truncate(),
                ),
        );
    }
    if rows.is_empty() {
        rows.push(
            text("No filesystem information loaded yet.")
                .font(t.paint.description())
                .color(t.paint.muted())
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py),
        );
    }
    let summary = format!(
        "Indexed entries reported by the engine: {}. Cache: {}",
        s.indexed_text,
        s.cache_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(demo mode)".to_owned())
    );
    rows.push(
        row()
            .key("options-filesystems-summary-row")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .child(
                text(summary)
                    .key("options-filesystems-summary")
                    .font(t.paint.description())
                    .color(t.paint.muted())
                    .w_full()
                    .wrap(),
            ),
    );
    let table = section_with_note(
        t,
        "options-filesystems-section",
        "Filesystem Identity",
        rows,
        None,
        "Removable media is never auto-added: only configured roots are indexed. Mount events are observed through reconciliation on configured roots.",
    );
    page_stack(t, vec![toolbar, table])
}

fn page_folders(s: &SearchState, t: OptionsTheme, layer: &mut Vec<El>) -> El {
    let toolbar = row()
        .key("options-folders-toolbar")
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .child(action_button("settings-add-root", "Add…", t, |s| {
            s.add_root()
        }))
        .child(action_button("settings-rescan", "Rescan All Now", t, |s| {
            s.start_rescan_all();
        }))
        .child(action_button(
            "settings-rebuild",
            "Rebuild Cache…",
            t,
            |s| {
                s.confirm_rebuild_cache();
            },
        ))
        .child(action_button(
            "settings-checkpoint",
            "Checkpoint Now",
            t,
            |s| {
                s.request_checkpoint();
            },
        ));
    let mut cards = vec![toolbar];
    for (i, root) in s.settings.roots.iter().enumerate() {
        let selected = s.options.selected_root == i;
        let header = row()
            .key(format!("settings-root-header-{i}"))
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(8.0)
            .center_y()
            .child(
                text(format!("Root {} — {}", i + 1, root.original_display))
                    .font(t.paint.row_title())
                    .color(t.paint.text())
                    .grow(1.0)
                    .truncate(),
            )
            .child(if selected {
                StatusPill::new("Selected")
                    .key(format!("settings-root-selected-{i}"))
                    .compact(true)
                    .tone(Tone::Accent)
                    .build(t.paint)
            } else {
                action_button(&format!("options-select-root-{i}"), "Select", t, move |s| {
                    s.options.selected_root = i
                })
            })
            .child(action_button(
                &format!("settings-remove-root-{i}"),
                "Remove",
                t,
                move |s| s.remove_root(i),
            ));
        let path_row = SettingsRow::new(format!("settings-root-path-row-{i}"), "Root path")
            .control(input_field(
                &root.path,
                &format!("settings-root-path-{i}"),
                "Root path",
                t,
                Some(360.0),
                32.0,
                Some("/home/user"),
                move |s: &mut SearchState| &mut s.settings.roots[i].path,
            ))
            .build(t.paint);
        let exclusions_row =
            SettingsRow::new(format!("settings-root-exclusions-row-{i}"), "Exclusions")
                .description("Semicolon-separated ~ globs or absolute paths.")
                .control(input_field(
                    &root.exclusions,
                    &format!("settings-root-exclusions-{i}"),
                    "Exclusions (semicolon separated)",
                    t,
                    Some(360.0),
                    32.0,
                    Some("~/.cache/**; **/lost+found"),
                    move |s: &mut SearchState| &mut s.settings.roots[i].exclusions,
                ))
                .build(t.paint);
        let toggle_width = 220.0;
        let toggles1 = row()
            .key(format!("settings-root-toggles-{i}"))
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(10.0)
            .flex_wrap()
            .child(folder_toggle_cell(
                &format!("settings-cross-mounts-{i}"),
                "Cross mounts",
                root.cross_mounts,
                t,
                toggle_width,
                move |s| s.settings.roots[i].cross_mounts ^= true,
            ))
            .child(folder_toggle_cell(
                &format!("settings-include-hidden-{i}"),
                "Include hidden",
                root.include_hidden,
                t,
                toggle_width,
                move |s| s.settings.roots[i].include_hidden ^= true,
            ))
            .child(folder_toggle_cell_disabled(
                &format!("settings-follow-symlinks-{i}"),
                "Follow symlinks (reserved)",
                root.follow_symlinks,
                t,
                toggle_width,
            ));
        let toggles2 = row()
            .key(format!("settings-root-toggles2-{i}"))
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .gap(10.0)
            .flex_wrap()
            .child(folder_toggle_cell(
                &format!("settings-monitor-changes-{i}"),
                "Monitor changes",
                root.monitor_changes,
                t,
                toggle_width,
                move |s| s.settings.roots[i].monitor_changes ^= true,
            ))
            .child(folder_toggle_cell(
                &format!("settings-rescan-full-buffer-{i}"),
                "Rescan on full buffer",
                root.rescan_on_full_buffer,
                t,
                toggle_width,
                move |s| s.settings.roots[i].rescan_on_full_buffer ^= true,
            ));
        let schedule_options = [
            "Periodic (global interval)",
            "Rescan every day at",
            "Rescan every N hours",
            "Never rescan",
        ];
        let schedule_selected = match root.rescan_schedule {
            RescanSchedule::Periodic => 0,
            RescanSchedule::Daily => 1,
            RescanSchedule::Hours => 2,
            RescanSchedule::Never => 3,
        };
        let advanced_rows = vec![
            settings_row(
                format!("settings-root-buffer-row-{i}"),
                "Inotify buffer (KB)",
                input_field(
                    &root.buffer_size_kb,
                    &format!("settings-root-buffer-{i}"),
                    "Inotify buffer KB",
                    t,
                    Some(100.0),
                    30.0,
                    None,
                    move |s: &mut SearchState| &mut s.settings.roots[i].buffer_size_kb,
                ),
                t,
            ),
            select_row(
                s,
                t,
                layer,
                &format!("settings-root-schedule-{i}"),
                "Rescan schedule",
                &schedule_options,
                schedule_selected,
                240.0,
                move |s, choice| {
                    if let Some(root) = s.settings.roots.get_mut(i) {
                        root.rescan_schedule = match choice {
                            0 => RescanSchedule::Periodic,
                            1 => RescanSchedule::Daily,
                            2 => RescanSchedule::Hours,
                            _ => RescanSchedule::Never,
                        };
                    }
                },
            ),
            settings_row(
                format!("settings-root-daily-row-{i}"),
                "Daily rescan time (HH:MM)",
                input_field(
                    &root.rescan_daily_at,
                    &format!("settings-root-daily-{i}"),
                    "Daily rescan time HH:MM",
                    t,
                    Some(100.0),
                    30.0,
                    None,
                    move |s: &mut SearchState| &mut s.settings.roots[i].rescan_daily_at,
                ),
                t,
            ),
            settings_row(
                format!("settings-root-hours-row-{i}"),
                "Rescan every N hours",
                input_field(
                    &root.rescan_every_hours,
                    &format!("settings-root-hours-{i}"),
                    "Rescan every N hours",
                    t,
                    Some(100.0),
                    30.0,
                    None,
                    move |s: &mut SearchState| &mut s.settings.roots[i].rescan_every_hours,
                ),
                t,
            ),
        ];
        let filter_rows = vec![
            settings_row(
                format!("settings-root-include-only-row-{i}"),
                "Include only file patterns",
                input_field(
                    &root.include_only_files,
                    &format!("settings-root-include-only-{i}"),
                    "Include only file name patterns",
                    t,
                    Some(260.0),
                    30.0,
                    Some("*.rs; *.md"),
                    move |s: &mut SearchState| &mut s.settings.roots[i].include_only_files,
                ),
                t,
            ),
            settings_row(
                format!("settings-root-exclude-files-row-{i}"),
                "Exclude file patterns",
                input_field(
                    &root.exclude_files,
                    &format!("settings-root-exclude-files-{i}"),
                    "Exclude file name patterns",
                    t,
                    Some(260.0),
                    30.0,
                    Some("*.tmp; *.bak"),
                    move |s: &mut SearchState| &mut s.settings.roots[i].exclude_files,
                ),
                t,
            ),
        ];
        let note = text(
            "Follow symlinks is reserved and disabled by the v1.0 scanner policy (symlinks are indexed, never followed).",
        )
        .key(format!("settings-root-follow-note-{i}"))
        .font(t.paint.meta())
        .color(t.paint.muted())
        .w_full()
        .px(t.paint.m.row_px)
        .pb(t.paint.m.row_py)
        .wrap();
        let mut card_rows = vec![header, path_row, exclusions_row, toggles1, toggles2];
        card_rows.extend(advanced_rows);
        card_rows.extend(filter_rows);
        card_rows.push(note);
        let card = opencode_card(t, format!("settings-root-card-{i}"), card_rows);
        cards.push(card);
    }
    let config_note = format!(
        "Config file: {}",
        s.config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(demo mode — not written to disk)".to_owned())
    );
    let schedule = section_with_note(
        t,
        "settings-schedule-section",
        "Reconciliation and Storage",
        vec![
            edit_field(
                s,
                "reconcile_interval",
                "Reconcile interval (seconds)",
                t,
                120.0,
            ),
            edit_field(
                s,
                "checkpoint_period",
                "Checkpoint period (seconds)",
                t,
                120.0,
            ),
            edit_field(s, "journal_fsync", "Journal fsync (seconds)", t, 120.0),
        ],
        Some("settings-config-path"),
        &config_note,
    );
    cards.push(schedule);
    page_stack(t, cards)
}

fn page_file_lists(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let mut list_rows = Vec::new();
    for (index, list) in s.options.draft.file_lists.iter().enumerate() {
        let selected = s.options.selected_file_list == Some(index);
        let mut row_el = row()
            .key(format!("options-file-list-{index}"))
            .w_full()
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .child(
                text(format!(
                    "{} — {} ({} configured, monitor: {})",
                    list.name,
                    list.path,
                    if list.enabled { "enabled" } else { "disabled" },
                    if list.monitor_changes { "on" } else { "off" }
                ))
                .font(t.paint.row_title())
                .color(t.paint.text())
                .grow(1.0)
                .min_w(140.0)
                .truncate(),
            )
            .child(action_button(
                &format!("options-file-list-select-{index}"),
                "Select",
                t,
                move |s| s.options.selected_file_list = Some(index),
            ))
            .child(action_button(
                &format!("options-file-list-add-selected-{index}"),
                "Add selected paths",
                t,
                move |s| s.append_selected_to_file_list(index),
            ))
            .child(action_button(
                &format!("options-file-list-open-{index}"),
                "Open",
                t,
                move |s| s.open_file_list_index(index),
            ))
            .child(action_button(
                &format!("options-file-list-remove-{index}"),
                "Remove",
                t,
                move |s| {
                    if index < s.options.draft.file_lists.len() {
                        s.options.draft.file_lists.remove(index);
                        s.options.selected_file_list = None;
                        s.mark_options_dirty();
                    }
                },
            ));
        if selected {
            row_el = row_el.fill(t.paint.k.c.bg_accent.alpha(0.08));
        }
        list_rows.push(row_el);
    }
    if list_rows.is_empty() {
        list_rows.push(
            text("No file lists configured. Add a read-only path list below.")
                .font(t.paint.description())
                .color(t.paint.muted())
                .w_full()
                .px(t.paint.m.row_px)
                .py(t.paint.m.row_py)
                .wrap(),
        );
    }
    let list_section = section_with_note(
        t,
        "options-file-lists-section-configured",
        "Configured File Lists",
        list_rows,
        None,
        "Linux adaptation: newline-delimited path lists (.txt/.list). Enabled lists also appear in File → Open File List; monitoring reloads an active list when the file changes. Full .efu compatibility is not implemented.",
    );
    let add_rows = vec![
        settings_row(
            "options-file-list-name-row".to_owned(),
            "Name",
            text_field(
                &s.options.file_list_name,
                "options-file-list-name",
                "File list name",
                t,
                300.0,
                |s| &mut s.options.file_list_name,
            ),
            t,
        ),
        settings_row(
            "options-file-list-path-row".to_owned(),
            "Path list file",
            text_field(
                &s.options.file_list_path,
                "options-file-list-path",
                "File list path",
                t,
                300.0,
                |s| &mut s.options.file_list_path,
            ),
            t,
        ),
        row()
            .key("options-file-list-add-row")
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .child(action_button(
                "options-file-list-add",
                "Add file list",
                t,
                |s| {
                    let path = s.options.file_list_path.text.trim().to_owned();
                    if path.is_empty() {
                        s.options.error = Some("File list path must not be empty.".to_owned());
                        return;
                    }
                    let name = {
                        let typed = s.options.file_list_name.text.trim();
                        if typed.is_empty() {
                            std::path::Path::new(&path)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "File list".to_owned())
                        } else {
                            typed.to_owned()
                        }
                    };
                    let id = s
                        .options
                        .draft
                        .file_lists
                        .iter()
                        .map(|l| l.id)
                        .max()
                        .map_or(1, |id| id.saturating_add(1));
                    s.options
                        .draft
                        .file_lists
                        .push(leapsearch_app::config::FileListConfig {
                            id,
                            name,
                            path,
                            monitor_changes: false,
                            enabled: true,
                        });
                    s.options.file_list_name.text.clear();
                    s.options.file_list_path.text.clear();
                    s.options.error = None;
                    s.mark_options_dirty();
                },
            )),
    ];
    let add_section = section(
        t,
        "options-file-lists-section-add",
        "Add File List",
        add_rows,
    );
    let mut sections = vec![list_section, add_section];
    if let Some(index) = s.options.selected_file_list
        && let Some(list) = s.options.draft.file_lists.get(index).cloned()
    {
        let idx_toggle = index;
        let selected_section = section(
            t,
            "options-file-list-section-selected",
            &format!("Selected: {}", list.name),
            vec![
                toggle(
                    &format!("options-file-list-monitor-{index}"),
                    "Monitor changes (reload when the list file changes)",
                    list.monitor_changes,
                    t,
                    move |s| {
                        if let Some(item) = s.options.draft.file_lists.get_mut(idx_toggle) {
                            item.monitor_changes ^= true;
                        }
                        s.mark_options_dirty();
                    },
                ),
                toggle(
                    &format!("options-file-list-enabled-{index}"),
                    "Enabled",
                    list.enabled,
                    t,
                    move |s| {
                        if let Some(item) = s.options.draft.file_lists.get_mut(idx_toggle) {
                            item.enabled ^= true;
                        }
                        s.mark_options_dirty();
                    },
                ),
            ],
        );
        sections.push(selected_section);
    }
    page_stack(t, sections)
}

fn textarea_field<F>(edit: &TextEdit, key: &str, label: &str, t: OptionsTheme, on_edit: F) -> El
where
    F: Fn(&mut SearchState) -> &mut TextEdit + 'static,
{
    let input = text_input(edit, t.paint.mono())
        .key(key)
        .label(label)
        .color(t.paint.text())
        .h(88.0)
        .padding(8.0)
        .w_full()
        .on_edit(move |s: &mut SearchState| {
            s.mark_options_dirty();
            on_edit(s)
        });
    surface::control_field(input, t.paint, t.paint.m.radii.md, false)
}

fn page_exclude(s: &SearchState, t: OptionsTheme, _layer: &mut Vec<El>) -> El {
    let ex = &s.options.draft.exclude;
    let mut general_rows = Vec::new();
    let items: Vec<BoolToggle> = vec![
        (
            "options-exclude-hidden",
            "Exclude hidden files and folders",
            ex.exclude_hidden,
            |s| s.options.draft.exclude.exclude_hidden ^= true,
        ),
        (
            "options-exclude-system",
            "Exclude system files and pseudo filesystems (/proc, /sys, /dev, /run)",
            ex.exclude_system,
            |s| s.options.draft.exclude.exclude_system ^= true,
        ),
        (
            "options-exclude-enable-list",
            "Enable exclude list",
            ex.enable_exclude_list,
            |s| s.options.draft.exclude.enable_exclude_list ^= true,
        ),
    ];
    for (key, label, checked, action) in items {
        general_rows.push(toggle(key, label, checked, t, move |s| {
            action(s);
            s.mark_options_dirty();
        }));
    }
    let general = section(
        t,
        "options-exclude-section-general",
        "General",
        general_rows,
    );

    let textarea_section = |key: &'static str,
                            title: &'static str,
                            caption: &'static str,
                            edit_key: &'static str,
                            label: &'static str| {
        let Some(edit) = s.options.edits.get(edit_key) else {
            return section(t, key, title, vec![text("(missing)").font(type_::LABEL)]);
        };
        let key_owned = edit_key.to_owned();
        let row_el = row()
            .w_full()
            .px(t.paint.m.row_px)
            .py(t.paint.m.row_py)
            .child(textarea_field(
                edit,
                &format!("options-edit-{edit_key}"),
                label,
                t,
                move |s: &mut SearchState| {
                    s.options
                        .edits
                        .get_mut(key_owned.as_str())
                        .expect("options edit buffer")
                },
            ));
        col()
            .key(key)
            .w_full()
            .gap(t.paint.m.label_gap)
            .child(opencode_section_header(t, title))
            .child(
                text(caption)
                    .font(t.paint.description())
                    .color(t.paint.muted())
                    .px(t.paint.m.row_px)
                    .wrap(),
            )
            .child(opencode_card(t, "card", vec![row_el]))
    };
    let folders = textarea_section(
        "options-exclude-section-folders",
        "Exclude Folders",
        "One absolute path or ~ glob per line",
        "exclude_folders",
        "Exclude folders",
    );
    let include_only = textarea_section(
        "options-exclude-section-include-only",
        "Include Only Files",
        "File name patterns, one per line",
        "exclude_include_only",
        "Include only files",
    );
    let exclude_files = textarea_section(
        "options-exclude-section-files",
        "Exclude Files",
        "File name patterns, one per line",
        "exclude_files",
        "Exclude files",
    );
    let note = text(
        "Patterns use / separators and raw-byte components; empty lines are ignored. Apply triggers a background rescan.",
    )
    .key("options-exclude-note")
    .font(t.paint.description())
    .color(t.paint.muted())
    .w_full()
    .px(t.paint.m.row_px)
    .wrap();
    page_stack(t, vec![general, folders, include_only, exclude_files, note])
}

fn nav_icon(page: OptionsPage) -> &'static rune::Icon {
    match page {
        OptionsPage::Ui => &icons::SETTINGS_GEAR,
        OptionsPage::Updates => &icons::REFRESH,
        OptionsPage::Home => &icons::LAYOUT_LEFT_FULL,
        OptionsPage::Search => &icons::MAGNIFYING_GLASS,
        OptionsPage::Results => &icons::CHECKLIST,
        OptionsPage::View => &icons::LAYOUT_RIGHT,
        OptionsPage::ContextMenu => &icons::MENU,
        OptionsPage::FontsColors => &icons::APPEARANCE,
        OptionsPage::Keyboard => &icons::KEYBOARD,
        OptionsPage::History => &icons::OUTLINE_ROTATE_CLOCKWISE,
        OptionsPage::Indexes => &icons::CUBE,
        OptionsPage::Mounts => &icons::SERVER,
        OptionsPage::Filesystems => &icons::ARCHIVE,
        OptionsPage::Folders => &icons::FOLDER,
        OptionsPage::FileLists => &icons::BULLET_LIST,
        OptionsPage::Exclude => &icons::CIRCLE_BAN_SIGN,
    }
}

fn nav_item(s: &SearchState, page: OptionsPage, t: OptionsTheme) -> El {
    NavItem::new(
        format!("options-nav-{}", page.id()),
        nav_icon(page),
        page.label(),
    )
    .selected(s.options.page == page)
    .on_press_tx(move |s: &mut SearchState, tx: &mut rune::Tx| {
        s.options.page = page;
        s.options.open_select = None;
        s.options.error = None;
        s.options.message = None;
        if matches!(page, OptionsPage::Mounts | OptionsPage::Filesystems) {
            s.request_mounts();
        }
        tx.scroll_to_y("body", 0.0);
        tx.instant();
    })
    .build(t.paint)
}

/// Renders the complete Options dialog using the shared anomaly-rune-ui
/// settings shell: branded responsive sidebar navigation, grouped cards,
/// consistent rows/fields, scrolling body, overlay scrollbar and header actions.
pub fn view(s: &SearchState, _theme: tok::Theme, cx: &mut Cx<SearchState>) -> El {
    let fonts = &s.options.draft.fonts_colors;
    let (dark, mut paint) = crate::themes::themed_paint(
        cx,
        &fonts.theme,
        fonts.color_scheme,
        DensityProfile::Utility,
    );
    // OpenCode-style settings rails: 12pt row inset, roomy described rows,
    // 20pt section gaps and a compact 248pt navigation sidebar.
    paint.m.sidebar_w = 248.0;
    paint.m.row_h = 40.0;
    paint.m.row_h_described = 50.0;
    paint.m.row_py = 6.0;
    paint.m.row_px = 12.0;
    paint.m.row_gap = 12.0;
    paint.m.section_gap = 22.0;
    paint.m.label_gap = 8.0;
    paint.m.row_h_compact = 28.0;
    paint.m.nav_gap = 2.0;
    let t = OptionsTheme {
        theme: options_theme(&fonts.theme, dark, fonts),
        paint,
    };

    let mut layer: Vec<El> = Vec::new();
    let page_content = match s.options.page {
        OptionsPage::Ui => page_ui(s, t, &mut layer),
        OptionsPage::Updates => page_updates(s, t, &mut layer),
        OptionsPage::Home => page_home(s, t, &mut layer),
        OptionsPage::Search => page_search(s, t, &mut layer),
        OptionsPage::Results => page_results(s, t, &mut layer),
        OptionsPage::View => page_view(s, t, &mut layer),
        OptionsPage::ContextMenu => page_context_menu(s, t, &mut layer),
        OptionsPage::FontsColors => page_fonts_colors(s, t, &mut layer),
        OptionsPage::Keyboard => page_keyboard(s, t, &mut layer),
        OptionsPage::History => page_history(s, t, &mut layer),
        OptionsPage::Indexes => page_indexes(s, t, &mut layer),
        OptionsPage::Mounts => page_mounts(s, t, &mut layer),
        OptionsPage::Filesystems => page_filesystems(s, t, &mut layer),
        OptionsPage::Folders => page_folders(s, t, &mut layer),
        OptionsPage::FileLists => page_file_lists(s, t, &mut layer),
        OptionsPage::Exclude => page_exclude(s, t, &mut layer),
    };

    let mut page_body = col().key("options-page").w_full().gap(16.0).child(
        col()
            .key("options-page-header")
            .w_full()
            .gap(4.0)
            .child(
                text(s.options.page.title())
                    .key("options-page-title")
                    .font(tok::TextStyle::new(18.0, 600.0))
                    .color(t.paint.text()),
            )
            .child(
                text(page_description(s.options.page))
                    .key("options-page-description")
                    .font(tok::TextStyle::new(12.5, 400.0))
                    .color(t.paint.muted())
                    .wrap(),
            ),
    );
    if let Some(error) = &s.options.error {
        page_body = page_body.child(
            Callout::danger("settings-error", "Settings error")
                .description(error.as_str())
                .role("alert")
                .build(t.paint),
        );
    } else if let Some(message) = &s.options.message {
        page_body =
            page_body.child(Callout::info("options-message", message.as_str()).build(t.paint));
    }
    page_body = page_body.child(
        col()
            .key(format!("options-page-content-{}", s.options.page.id()))
            .w_full()
            .child(page_content),
    );

    let nav: Vec<El> = [
        OptionsPage::Ui,
        OptionsPage::Updates,
        OptionsPage::Home,
        OptionsPage::Search,
        OptionsPage::Results,
        OptionsPage::View,
        OptionsPage::ContextMenu,
        OptionsPage::FontsColors,
        OptionsPage::Keyboard,
        OptionsPage::History,
        OptionsPage::Indexes,
        OptionsPage::Mounts,
        OptionsPage::Filesystems,
        OptionsPage::Folders,
        OptionsPage::FileLists,
        OptionsPage::Exclude,
    ]
    .into_iter()
    .map(|page| nav_item(s, page, t))
    .collect();

    let dirty_pill = StatusPill::new(if s.options.dirty {
        "Unsaved changes"
    } else {
        "Saved"
    })
    .key("options-dirty")
    .tone(if s.options.dirty {
        Tone::Warning
    } else {
        Tone::Muted
    })
    .compact(true)
    .build(t.paint)
    .role("status")
    .label(if s.options.dirty {
        "Unsaved changes"
    } else {
        "Saved"
    });
    let actions = vec![
        dirty_pill,
        Button::new("Cancel")
            .key("settings-cancel")
            .size(ButtonSize::Small)
            .tone(ButtonTone::GhostMuted)
            .on_press(|s: &mut SearchState| {
                s.cancel_options();
            })
            .build(t.paint),
        Button::new(if s.settings_saving {
            "Applying…"
        } else {
            "Apply"
        })
        .key("options-apply")
        .size(ButtonSize::Small)
        .tone(ButtonTone::Neutral)
        .disabled(s.settings_saving)
        .on_press(|s: &mut SearchState| s.apply_options(false))
        .build(t.paint),
        Button::new(if s.settings_saving { "Saving…" } else { "OK" })
            .key("settings-save")
            .size(ButtonSize::Small)
            .tone(ButtonTone::Primary)
            .disabled(s.settings_saving)
            .on_press(|s: &mut SearchState| s.apply_options(true))
            .build(t.paint),
    ];
    let foot = col()
        .key("options-sidebar-foot")
        .w_full()
        .gap(8.0)
        .pb(4.0)
        .child(
            el().key("options-sidebar-foot-divider")
                .w_full()
                .h(t.paint.hair)
                .fill(t.paint.k.c.border_muted),
        )
        .child(
            col()
                .key("options-sidebar-foot-content")
                .w_full()
                .gap(5.0)
                .px(t.paint.m.sidebar_px)
                .child(
                    Button::new("Restore Defaults")
                        .key("options-restore")
                        .size(ButtonSize::Small)
                        .tone(ButtonTone::Neutral)
                        .on_press(|s: &mut SearchState| s.restore_options_page_defaults())
                        .build(t.paint)
                        .w_full()
                        .justify_center(),
                )
                .child(
                    text("Resets the current page")
                        .key("options-sidebar-foot-note")
                        .w_full()
                        .align(Align::Center)
                        .font(t.paint.meta())
                        .color(t.paint.faint()),
                ),
        );

    let mut shell = SettingsShell::new("", page_body)
        .style(ShellStyle::FloatingPanel)
        .head(back_link(t))
        .compact_head(back_link(t))
        .nav(nav)
        .foot(foot);
    for action in actions {
        shell = shell.action(action);
    }
    let shell = shell.build(t.paint).w_full().h_full();
    let panel = col()
        .key("settings-panel")
        .w_full()
        .h_full()
        .role("dialog")
        .label("LeapSearch Options")
        .child(shell);
    rune_kit::root(panel, layer)
}

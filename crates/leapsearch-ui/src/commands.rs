//! Shared command registry and menu tree for the main window.
//!
//! Every menu/context item points at one [`CommandId`] (or a dynamic action
//! payload) so labels, shortcuts, enabled/checked state and invocation live in
//! one place. The UI only renders the returned [`MenuEntry`] tree.

use leapsearch_app::config::{FilterConfig, SortField, ViewMode};
use leapsearch_app::workers::SortKey;

use crate::app::{MenuKind, SearchState};

/// All user-invokable commands.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    EditFileList,
    NewWindow,
    OpenFileList,
    CloseFileList,
    CloseWindow,
    Export,
    Quit,
    // Edit
    Cut,
    Copy,
    Paste,
    CopyToFolder,
    MoveToFolder,
    SelectAll,
    InvertSelection,
    CopyName,
    CopyPath,
    CopyFullName,
    CopyJson,
    CopyUriList,
    // View
    TogglePreview,
    ToggleStatusBar,
    ViewDetails,
    ViewMediumThumbnails,
    ViewLargeThumbnails,
    ViewExtraLargeThumbnails,
    WindowSmall,
    WindowMedium,
    WindowLarge,
    WindowAutoFit,
    Zoom100,
    Zoom125,
    Zoom150,
    Zoom200,
    SortName,
    SortPath,
    SortSize,
    SortExtension,
    SortType,
    SortModified,
    SortCreated,
    SortAccessed,
    SortAttributes,
    SortRunCount,
    SortDateRun,
    SortFileListFilename,
    SortAscending,
    SortDescending,
    GoToPath,
    GoToParentFolder,
    GoToHomeFolder,
    GoToRootList,
    Refresh,
    OnTopAlways,
    OnTopNever,
    OnTopWhileSearching,
    // Search
    ToggleCase,
    ToggleWholeWord,
    TogglePath,
    ToggleDiacritics,
    ToggleRegex,
    ToggleFuzzy,
    AdvancedSearch,
    AddFilter,
    OrganizeFilters,
    FilterNone,
    // Index
    AddRoot,
    RescanCurrentRoot,
    RescanAll,
    RebuildCache,
    MountsFilesystems,
    CheckpointNow,
    IndexSettings,
    // History
    ClearSearchHistory,
    ClearRunHistory,
    HistoryOptions,
    // Bookmarks
    BookmarkCurrent,
    OrganizeBookmarks,
    // Tools
    OpenOptions,
    OpenConfigFolder,
    OpenCacheFolder,
    CheckFileManagerIntegration,
    ConnectEtp,
    StartHttp,
    // Help
    KeyboardShortcuts,
    Documentation,
    ReportIssue,
    About,
    // Selection/context actions
    OpenSelected,
    OpenSelectedPath,
    OpenContainingFolder,
    OpenTerminal,
    OpenWithDefault,
    SetWallpaper,
    PrintSelected,
    TrashSelected,
    RenameSelected,
    Properties,
    CreateLink,
    AddBookmarkCurrent,
    SetRunCount,
    // Dialog
    DialogOk,
    DialogCancel,
    DialogApply,
    DialogRestoreDefaults,
    DialogCopy,
    // File list / export
    ExportAll,
    ExportSelected,
}

/// Every registered command (used for id lookup/global shortcut binding).
pub const ALL_COMMANDS: &[CommandId] = &[
    CommandId::EditFileList,
    CommandId::NewWindow,
    CommandId::OpenFileList,
    CommandId::CloseFileList,
    CommandId::CloseWindow,
    CommandId::Export,
    CommandId::Quit,
    CommandId::Cut,
    CommandId::Copy,
    CommandId::Paste,
    CommandId::CopyToFolder,
    CommandId::MoveToFolder,
    CommandId::SelectAll,
    CommandId::InvertSelection,
    CommandId::CopyName,
    CommandId::CopyPath,
    CommandId::CopyFullName,
    CommandId::CopyJson,
    CommandId::CopyUriList,
    CommandId::TogglePreview,
    CommandId::ToggleStatusBar,
    CommandId::ViewDetails,
    CommandId::ViewMediumThumbnails,
    CommandId::ViewLargeThumbnails,
    CommandId::ViewExtraLargeThumbnails,
    CommandId::WindowSmall,
    CommandId::WindowMedium,
    CommandId::WindowLarge,
    CommandId::WindowAutoFit,
    CommandId::Zoom100,
    CommandId::Zoom125,
    CommandId::Zoom150,
    CommandId::Zoom200,
    CommandId::SortName,
    CommandId::SortPath,
    CommandId::SortSize,
    CommandId::SortExtension,
    CommandId::SortType,
    CommandId::SortModified,
    CommandId::SortCreated,
    CommandId::SortAccessed,
    CommandId::SortAttributes,
    CommandId::SortRunCount,
    CommandId::SortDateRun,
    CommandId::SortFileListFilename,
    CommandId::SortAscending,
    CommandId::SortDescending,
    CommandId::GoToPath,
    CommandId::GoToParentFolder,
    CommandId::GoToHomeFolder,
    CommandId::GoToRootList,
    CommandId::Refresh,
    CommandId::OnTopAlways,
    CommandId::OnTopNever,
    CommandId::OnTopWhileSearching,
    CommandId::ToggleCase,
    CommandId::ToggleWholeWord,
    CommandId::TogglePath,
    CommandId::ToggleDiacritics,
    CommandId::ToggleRegex,
    CommandId::ToggleFuzzy,
    CommandId::AdvancedSearch,
    CommandId::AddFilter,
    CommandId::OrganizeFilters,
    CommandId::FilterNone,
    CommandId::AddRoot,
    CommandId::RescanCurrentRoot,
    CommandId::RescanAll,
    CommandId::RebuildCache,
    CommandId::MountsFilesystems,
    CommandId::CheckpointNow,
    CommandId::IndexSettings,
    CommandId::ClearSearchHistory,
    CommandId::ClearRunHistory,
    CommandId::HistoryOptions,
    CommandId::BookmarkCurrent,
    CommandId::OrganizeBookmarks,
    CommandId::OpenOptions,
    CommandId::OpenConfigFolder,
    CommandId::OpenCacheFolder,
    CommandId::CheckFileManagerIntegration,
    CommandId::ConnectEtp,
    CommandId::StartHttp,
    CommandId::KeyboardShortcuts,
    CommandId::Documentation,
    CommandId::ReportIssue,
    CommandId::About,
    CommandId::OpenSelected,
    CommandId::OpenSelectedPath,
    CommandId::OpenContainingFolder,
    CommandId::OpenTerminal,
    CommandId::OpenWithDefault,
    CommandId::SetWallpaper,
    CommandId::PrintSelected,
    CommandId::TrashSelected,
    CommandId::RenameSelected,
    CommandId::Properties,
    CommandId::CreateLink,
    CommandId::AddBookmarkCurrent,
    CommandId::SetRunCount,
    CommandId::DialogOk,
    CommandId::DialogCancel,
    CommandId::DialogApply,
    CommandId::DialogRestoreDefaults,
    CommandId::DialogCopy,
    CommandId::ExportAll,
    CommandId::ExportSelected,
];

/// Resolves a stable command id back to its [`CommandId`].
#[must_use]
pub fn command_from_id(id: &str) -> Option<CommandId> {
    ALL_COMMANDS
        .iter()
        .copied()
        .find(|command| command.id() == id)
}

impl CommandId {
    /// Stable id string used in config/shortcut bindings and DOM keys.
    pub fn id(self) -> &'static str {
        match self {
            Self::EditFileList => "file.edit_file_list",
            Self::NewWindow => "file.new_window",
            Self::OpenFileList => "file.open_file_list",
            Self::CloseFileList => "file.close_file_list",
            Self::CloseWindow => "file.close",
            Self::Export => "file.export",
            Self::Quit => "file.exit",
            Self::Cut => "edit.cut",
            Self::Copy => "edit.copy",
            Self::Paste => "edit.paste",
            Self::CopyToFolder => "edit.copy_to_folder",
            Self::MoveToFolder => "edit.move_to_folder",
            Self::SelectAll => "edit.select_all",
            Self::InvertSelection => "edit.invert_selection",
            Self::CopyName => "edit.copy_name",
            Self::CopyPath => "edit.copy_path",
            Self::CopyFullName => "edit.copy_full_name",
            Self::CopyJson => "edit.copy_json",
            Self::CopyUriList => "edit.copy_uri_list",
            Self::TogglePreview => "view.preview",
            Self::ToggleStatusBar => "view.status_bar",
            Self::ViewDetails => "view.details",
            Self::ViewMediumThumbnails => "view.thumbnails_medium",
            Self::ViewLargeThumbnails => "view.thumbnails_large",
            Self::ViewExtraLargeThumbnails => "view.thumbnails_extra_large",
            Self::WindowSmall => "view.window_small",
            Self::WindowMedium => "view.window_medium",
            Self::WindowLarge => "view.window_large",
            Self::WindowAutoFit => "view.window_auto_fit",
            Self::Zoom100 => "view.zoom_100",
            Self::Zoom125 => "view.zoom_125",
            Self::Zoom150 => "view.zoom_150",
            Self::Zoom200 => "view.zoom_200",
            Self::SortName => "sort.name",
            Self::SortPath => "sort.path",
            Self::SortSize => "sort.size",
            Self::SortExtension => "sort.extension",
            Self::SortType => "sort.type",
            Self::SortModified => "sort.modified",
            Self::SortCreated => "sort.created",
            Self::SortAccessed => "sort.accessed",
            Self::SortAttributes => "sort.attributes",
            Self::SortRunCount => "sort.run_count",
            Self::SortDateRun => "sort.date_run",
            Self::SortFileListFilename => "sort.file_list_filename",
            Self::SortAscending => "sort.ascending",
            Self::SortDescending => "sort.descending",
            Self::GoToPath => "go.to_path",
            Self::GoToParentFolder => "go.parent_folder",
            Self::GoToHomeFolder => "go.home_folder",
            Self::GoToRootList => "go.root_list",
            Self::Refresh => "view.refresh",
            Self::OnTopAlways => "view.on_top_always",
            Self::OnTopNever => "view.on_top_never",
            Self::OnTopWhileSearching => "view.on_top_while_searching",
            Self::ToggleCase => "search.match_case",
            Self::ToggleWholeWord => "search.match_whole_word",
            Self::TogglePath => "search.match_path",
            Self::ToggleDiacritics => "search.match_diacritics",
            Self::ToggleRegex => "search.enable_regex",
            Self::ToggleFuzzy => "search.fuzzy",
            Self::AdvancedSearch => "search.advanced",
            Self::AddFilter => "search.add_filter",
            Self::OrganizeFilters => "search.organize_filters",
            Self::FilterNone => "filter.everything",
            Self::AddRoot => "index.add_root",
            Self::RescanCurrentRoot => "index.rescan_current",
            Self::RescanAll => "index.rescan_all",
            Self::RebuildCache => "index.rebuild_cache",
            Self::MountsFilesystems => "index.mounts_filesystems",
            Self::CheckpointNow => "index.checkpoint_now",
            Self::IndexSettings => "index.settings",
            Self::ClearSearchHistory => "history.clear_search",
            Self::ClearRunHistory => "history.clear_run",
            Self::HistoryOptions => "history.options",
            Self::BookmarkCurrent => "bookmarks.add",
            Self::OrganizeBookmarks => "bookmarks.organize",
            Self::OpenOptions => "tools.options",
            Self::OpenConfigFolder => "tools.open_config_folder",
            Self::OpenCacheFolder => "tools.open_cache_folder",
            Self::CheckFileManagerIntegration => "tools.file_manager_integration",
            Self::ConnectEtp => "tools.connect_etp",
            Self::StartHttp => "tools.start_http",
            Self::KeyboardShortcuts => "help.shortcuts",
            Self::Documentation => "help.documentation",
            Self::ReportIssue => "help.report_issue",
            Self::About => "help.about",
            Self::OpenSelected => "context.open",
            Self::OpenSelectedPath => "context.open_path",
            Self::OpenContainingFolder => "context.open_containing_folder",
            Self::OpenTerminal => "context.open_terminal",
            Self::OpenWithDefault => "context.open_with",
            Self::SetWallpaper => "context.set_wallpaper",
            Self::PrintSelected => "context.print",
            Self::TrashSelected => "context.delete",
            Self::RenameSelected => "context.rename",
            Self::Properties => "context.properties",
            Self::CreateLink => "context.create_link",
            Self::AddBookmarkCurrent => "context.bookmark",
            Self::SetRunCount => "context.set_run_count",
            Self::DialogOk => "dialog.ok",
            Self::DialogCancel => "dialog.cancel",
            Self::DialogApply => "dialog.apply",
            Self::DialogRestoreDefaults => "dialog.restore_defaults",
            Self::DialogCopy => "dialog.copy",
            Self::ExportAll => "export.all",
            Self::ExportSelected => "export.selected",
        }
    }

    /// Linux shortcut display text.
    pub fn shortcut(self) -> Option<&'static str> {
        Some(match self {
            Self::NewWindow => "Ctrl+N",
            Self::OpenFileList => "Ctrl+O",
            Self::CloseFileList | Self::CloseWindow => "Ctrl+W",
            Self::Export => "Ctrl+S",
            Self::Quit => "Ctrl+Q",
            Self::Cut => "Ctrl+X",
            Self::Copy => "Ctrl+C",
            Self::Paste => "Ctrl+V",
            Self::SelectAll => "Ctrl+A",
            Self::TogglePreview => "Alt+P",
            Self::ViewDetails => "Ctrl+Shift+6",
            Self::ViewExtraLargeThumbnails => "Ctrl+Shift+1",
            Self::ViewLargeThumbnails => "Ctrl+Shift+2",
            Self::ViewMediumThumbnails => "Ctrl+Shift+3",
            Self::WindowSmall => "Alt+1",
            Self::WindowMedium => "Alt+2",
            Self::WindowLarge => "Alt+3",
            Self::WindowAutoFit => "Alt+4",
            Self::SortName => "Ctrl+1",
            Self::SortPath => "Ctrl+2",
            Self::SortSize => "Ctrl+3",
            Self::SortExtension => "Ctrl+4",
            Self::SortType => "Ctrl+5",
            Self::SortModified => "Ctrl+6",
            Self::SortCreated => "Ctrl+7",
            Self::SortAccessed => "Ctrl+8",
            Self::SortAttributes => "Ctrl+9",
            Self::Refresh => "F5",
            Self::ToggleCase => "Ctrl+I",
            Self::ToggleWholeWord => "Ctrl+B",
            Self::TogglePath => "Ctrl+U",
            Self::ToggleDiacritics => "Ctrl+M",
            Self::ToggleRegex => "Ctrl+R",
            Self::OrganizeFilters => "Ctrl+Shift+F",
            Self::BookmarkCurrent => "Ctrl+D",
            Self::OrganizeBookmarks => "Ctrl+Shift+B",
            Self::OpenOptions => "Ctrl+,",
            Self::OpenSelected => "Enter",
            _ => return None,
        })
    }

    /// One-line help line text.
    pub fn help(self) -> &'static str {
        match self {
            Self::NewWindow => "Open a new search window.",
            Self::OpenFileList => "Open a path list file as a read-only virtual file list.",
            Self::EditFileList => "Edit the active path list file in the file list editor.",
            Self::CloseFileList => "Close the active file list and return to indexed roots.",
            Self::CloseWindow => "Close the search window.",
            Self::Export => "Export the current result set to a text, CSV, TSV or JSONL file.",
            Self::Quit => "Exit LeapSearch.",
            Self::Cut => "Cut the selected files to the clipboard.",
            Self::Copy => "Copy the selected files to the clipboard.",
            Self::Paste => "Copy or move clipboard files into the selected folder.",
            Self::CopyToFolder => "Copy selected items to a destination folder.",
            Self::MoveToFolder => "Move selected items to a destination folder.",
            Self::SelectAll => "Select every item in the result set.",
            Self::InvertSelection => "Invert the current selection.",
            Self::CopyName => "Copy the selected file names to the clipboard.",
            Self::CopyPath => "Copy the full paths of the selected items.",
            Self::CopyFullName => "Copy the selected paths including names.",
            Self::CopyJson => "Copy the selected items as JSON lines.",
            Self::CopyUriList => "Copy the selected items as a file:// URI list.",
            Self::TogglePreview => "Show or hide the preview pane.",
            Self::ToggleStatusBar => "Show or hide the status bar.",
            Self::ViewDetails => "Show results as a details table.",
            Self::ViewMediumThumbnails => "Show results as medium thumbnails.",
            Self::ViewLargeThumbnails => "Show results as large thumbnails.",
            Self::ViewExtraLargeThumbnails => "Show results as extra large thumbnails.",
            Self::WindowSmall => "Resize the window to the small preset.",
            Self::WindowMedium => "Resize the window to the medium preset.",
            Self::WindowLarge => "Resize the window to the large preset.",
            Self::WindowAutoFit => "Fit the window to the work area.",
            Self::Zoom100 => "Set UI zoom to 100%.",
            Self::Zoom125 => "Set UI zoom to 125%.",
            Self::Zoom150 => "Set UI zoom to 150%.",
            Self::Zoom200 => "Set UI zoom to 200%.",
            Self::SortName => "Sort results by name.",
            Self::SortPath => "Sort results by full path.",
            Self::SortSize => "Sort results by size.",
            Self::SortExtension => "Sort results by file extension.",
            Self::SortType => "Sort results by type category.",
            Self::SortModified => "Sort results by date modified.",
            Self::SortCreated => "Sort results by date created (birth time).",
            Self::SortAccessed => "Sort results by date accessed (not indexed in this build).",
            Self::SortAttributes => "Sort results by attributes/mode (not indexed in this build).",
            Self::SortRunCount => "Sort results by run count (requires run history).",
            Self::SortDateRun => "Sort results by date last run (requires run history).",
            Self::SortFileListFilename => "Sort virtual file list rows by original filename.",
            Self::SortAscending => "Sort ascending.",
            Self::SortDescending => "Sort descending.",
            Self::GoToPath => "Search results under a specific path.",
            Self::GoToParentFolder => "Browse the parent folder of the selected item.",
            Self::GoToHomeFolder => "Browse the home folder.",
            Self::GoToRootList => "Return to the indexed root list.",
            Self::Refresh => "Rescan and reconcile the active root or file list in the background.",
            Self::OnTopAlways => "Keep the window above other windows.",
            Self::OnTopNever => "Never keep the window above other windows.",
            Self::OnTopWhileSearching => "Keep the window above only while a search is active.",
            Self::ToggleCase => "Match letter case.",
            Self::ToggleWholeWord => "Match whole words only.",
            Self::TogglePath => "Match the full path as well as the file name.",
            Self::ToggleDiacritics => "Distinguish accents and diacritics when matching.",
            Self::ToggleRegex => "Interpret the search text as a regular expression.",
            Self::ToggleFuzzy => "Fuzzy-match search characters.",
            Self::AdvancedSearch => "Build a search with structured fields.",
            Self::AddFilter => "Save the current search as a named filter.",
            Self::OrganizeFilters => "Add, edit, remove or reset search filters.",
            Self::FilterNone => "Show all result types.",
            Self::AddRoot => "Add an indexed root folder.",
            Self::RescanCurrentRoot => "Rescan the active root in the background.",
            Self::RescanAll => "Rescan all configured roots in the background.",
            Self::RebuildCache => "Discard the cache and rebuild the index from disk.",
            Self::MountsFilesystems => "Inspect mounted filesystems and monitoring coverage.",
            Self::CheckpointNow => "Ask the worker to checkpoint the index journal.",
            Self::IndexSettings => "Configure indexing and monitored metadata.",
            Self::ClearSearchHistory => "Remove every remembered search.",
            Self::ClearRunHistory => "Remove every remembered opened path.",
            Self::HistoryOptions => "Configure search and run history retention.",
            Self::BookmarkCurrent => "Save the current search as a bookmark.",
            Self::OrganizeBookmarks => "Rename, edit, remove, import or export bookmarks.",
            Self::OpenOptions => "Open the LeapSearch Options dialog.",
            Self::OpenConfigFolder => "Open the configuration folder in the file manager.",
            Self::OpenCacheFolder => "Open the cache folder in the file manager.",
            Self::CheckFileManagerIntegration => {
                "Check optional file-manager context menu integration."
            }
            Self::ConnectEtp => "ETP server support is not available in this build.",
            Self::StartHttp => "HTTP server support is deferred in this build.",
            Self::KeyboardShortcuts => "Show the keyboard shortcut reference.",
            Self::Documentation => "Open the LeapSearch documentation.",
            Self::ReportIssue => "Open the issue tracker.",
            Self::About => "Show version and build information.",
            Self::OpenSelected => "Open the selected item(s) with the default application.",
            Self::OpenSelectedPath => "Search inside the selected folder path.",
            Self::OpenContainingFolder => "Reveal the selected item in the file manager.",
            Self::OpenTerminal => "Open a terminal in the selected folder.",
            Self::OpenWithDefault => "Choose an application to open the selected item.",
            Self::SetWallpaper => "Set the selected image as the desktop background.",
            Self::PrintSelected => "Print the selected file.",
            Self::TrashSelected => "Move selected items to the trash.",
            Self::RenameSelected => "Rename the selected item.",
            Self::Properties => "Show metadata and permissions for the selected item.",
            Self::CreateLink => "Create a symbolic link next to the selected item.",
            Self::AddBookmarkCurrent => "Bookmark the selected item path.",
            Self::SetRunCount => "Set the run count for the selected item.",
            Self::DialogOk => "Accept and close the dialog.",
            Self::DialogCancel => "Discard changes and close the dialog.",
            Self::DialogApply => "Apply changes without closing the dialog.",
            Self::DialogRestoreDefaults => "Restore default values on this page.",
            Self::DialogCopy => "Copy this value to the clipboard.",
            Self::ExportAll => "Export every matched result.",
            Self::ExportSelected => "Export only selected results.",
        }
    }
}

/// What a menu row does when invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryAction {
    Command(CommandId),
    HistorySearch(String),
    OpenRunPath(String),
    ApplyBookmark(usize),
    ApplyFilter { name: String, query: String },
    OpenWith(usize),
    CustomContext(usize),
    None,
}

/// One menu entry.
#[derive(Debug, Clone)]
pub struct MenuItem {
    pub key: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub checked: bool,
    pub radio: bool,
    pub submenu: Vec<MenuEntry>,
    pub action: EntryAction,
    pub help: String,
}

/// Menu row or separator.
#[derive(Debug, Clone)]
pub enum MenuEntry {
    Item(MenuItem),
    Separator,
}

fn item(
    key: impl Into<String>,
    label: impl Into<String>,
    command: CommandId,
    enabled: bool,
) -> MenuEntry {
    let label = label.into();
    MenuEntry::Item(MenuItem {
        key: key.into(),
        shortcut: command.shortcut().map(str::to_owned),
        label,
        enabled,
        disabled_reason: (!enabled).then(|| format!("{} is unavailable", command.help())),
        checked: false,
        radio: false,
        submenu: Vec::new(),
        action: EntryAction::Command(command),
        help: command.help().to_owned(),
    })
}

fn item_enabled(
    key: impl Into<String>,
    label: impl Into<String>,
    command: CommandId,
    enabled: bool,
    reason: &str,
) -> MenuEntry {
    let mut entry = item(key, label, command, enabled);
    if let MenuEntry::Item(row) = &mut entry
        && !enabled
    {
        row.disabled_reason = Some(reason.to_owned());
        row.help = reason.to_owned();
    }
    entry
}

fn check(mut entry: MenuEntry, checked: bool) -> MenuEntry {
    if let MenuEntry::Item(row) = &mut entry {
        row.checked = checked;
    }
    entry
}

fn radio(mut entry: MenuEntry, checked: bool) -> MenuEntry {
    if let MenuEntry::Item(row) = &mut entry {
        row.checked = checked;
        row.radio = true;
    }
    entry
}

fn submenu(
    key: impl Into<String>,
    label: impl Into<String>,
    help: &str,
    children: Vec<MenuEntry>,
) -> MenuEntry {
    MenuEntry::Item(MenuItem {
        key: key.into(),
        label: label.into(),
        shortcut: None,
        enabled: true,
        disabled_reason: None,
        checked: false,
        radio: false,
        submenu: children,
        action: EntryAction::None,
        help: help.to_owned(),
    })
}

fn sep() -> MenuEntry {
    MenuEntry::Separator
}

/// Built-in search filter definitions (Everything-compatible categories).
#[must_use]
pub fn builtin_filters() -> Vec<FilterConfig> {
    [
        ("Everything", ""),
        ("Audio", "ext:mp3,flac,ogg,wav,m4a,opus,aac"),
        ("Compressed", "ext:zip,tar,gz,xz,bz2,7z,rar,zst"),
        (
            "Document",
            "ext:pdf,txt,md,doc,docx,odt,rtf,xls,xlsx,ppt,pptx,csv,log",
        ),
        ("Executable", "ext:sh,bin,run,exe,appimage,so,out,deb,rpm"),
        ("Folder", "kind:dir"),
        (
            "Picture",
            "ext:jpg,jpeg,png,gif,webp,bmp,svg,tiff,avif,heic",
        ),
        ("Video", "ext:mp4,mkv,webm,avi,mov,m4v,wmv,flv"),
    ]
    .iter()
    .map(|(name, query)| FilterConfig {
        name: (*name).to_owned(),
        query: (*query).to_owned(),
        builtin: true,
        shortcut: String::new(),
    })
    .collect()
}

/// All filters: built-ins plus persisted custom filters.
#[must_use]
pub fn all_filters(s: &SearchState) -> Vec<FilterConfig> {
    let mut filters = builtin_filters();
    filters.extend(s.config.filters.iter().cloned());
    filters
}

/// Maps a config sort field to a query sort key where indexed.
#[must_use]
pub fn sort_field_to_key(field: SortField) -> Option<SortKey> {
    Some(match field {
        SortField::Name => SortKey::Name,
        SortField::Path => SortKey::Path,
        SortField::Size => SortKey::Size,
        SortField::Extension => SortKey::Extension,
        SortField::Type => SortKey::Type,
        SortField::DateModified => SortKey::Modified,
        SortField::DateCreated => SortKey::Created,
        SortField::DateAccessed => SortKey::Accessed,
        SortField::Attributes => SortKey::Attributes,
        SortField::RunCount => SortKey::RunCount,
        SortField::DateRun => SortKey::DateRun,
        SortField::FileListFilename => return None,
    })
}

/// Whether the state's active selection has at least one row.
#[must_use]
pub fn has_selection(s: &SearchState) -> bool {
    s.selected_count() > 0
}

/// Builds the top-level menu tree for `kind` from current state.
#[must_use]
pub fn build_menu(s: &SearchState, kind: MenuKind) -> Vec<MenuEntry> {
    let selection = has_selection(s);
    let no_selection_reason = "Select one or more results first.";
    match kind {
        MenuKind::File => {
            let mut entries = vec![
                item(
                    "menu-new-window",
                    "New Search Window",
                    CommandId::NewWindow,
                    true,
                ),
                item(
                    "menu-open-file-list",
                    "Open File List…",
                    CommandId::OpenFileList,
                    true,
                ),
                item_enabled(
                    "menu-edit-file-list",
                    "Edit File List…",
                    CommandId::EditFileList,
                    s.active_file_list.is_some(),
                    "No file list is open.",
                ),
                item_enabled(
                    "menu-close-file-list",
                    "Close File List",
                    CommandId::CloseFileList,
                    s.active_file_list.is_some(),
                    "No file list is open.",
                ),
                item("menu-close", "Close", CommandId::CloseWindow, true),
                sep(),
                item("menu-export", "Export…", CommandId::Export, true),
                sep(),
                item("menu-settings", "Options…", CommandId::OpenOptions, true),
                item("menu-quit", "Exit", CommandId::Quit, true),
            ];
            if s.rebuild_pending {
                entries.push(sep());
                entries.push(item(
                    "menu-file-rebuild",
                    "Rebuild Cache…",
                    CommandId::RebuildCache,
                    false,
                ));
            }
            entries
        }
        MenuKind::Edit => {
            let advanced = vec![
                item_enabled(
                    "menu-copy-name",
                    "Copy Name",
                    CommandId::CopyName,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-copy-path",
                    "Copy Path",
                    CommandId::CopyPath,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-copy-full-name",
                    "Copy Full Name",
                    CommandId::CopyFullName,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-copy-json",
                    "Copy as JSON",
                    CommandId::CopyJson,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-copy-uri-list",
                    "Copy to Clipboard as URI List",
                    CommandId::CopyUriList,
                    selection,
                    no_selection_reason,
                ),
            ];
            vec![
                item_enabled(
                    "menu-cut",
                    "Cut",
                    CommandId::Cut,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-copy",
                    "Copy",
                    CommandId::Copy,
                    selection,
                    no_selection_reason,
                ),
                item(
                    "menu-paste",
                    "Paste",
                    CommandId::Paste,
                    s.clipboard_files.is_some(),
                ),
                sep(),
                item_enabled(
                    "menu-copy-to-folder",
                    "Copy to Folder…",
                    CommandId::CopyToFolder,
                    selection,
                    no_selection_reason,
                ),
                item_enabled(
                    "menu-move-to-folder",
                    "Move to Folder…",
                    CommandId::MoveToFolder,
                    selection,
                    no_selection_reason,
                ),
                sep(),
                item(
                    "menu-select-all",
                    "Select All",
                    CommandId::SelectAll,
                    !s.rows.is_empty(),
                ),
                item(
                    "menu-invert-selection",
                    "Invert Selection",
                    CommandId::InvertSelection,
                    !s.rows.is_empty(),
                ),
                sep(),
                submenu(
                    "menu-edit-advanced",
                    "Advanced",
                    "Advanced copy and clipboard commands.",
                    advanced,
                ),
            ]
        }
        MenuKind::View => {
            let filters = filter_submenu(s);
            let sort_entries = sort_submenu(s);
            let go_to = vec![
                item("menu-go-to-path", "Go To Path…", CommandId::GoToPath, true),
                item_enabled(
                    "menu-go-to-parent",
                    "Go To Parent Folder",
                    CommandId::GoToParentFolder,
                    selection,
                    no_selection_reason,
                ),
                item(
                    "menu-go-to-home",
                    "Go To Home Folder",
                    CommandId::GoToHomeFolder,
                    true,
                ),
                item(
                    "menu-go-to-roots",
                    "Go To Root List",
                    CommandId::GoToRootList,
                    true,
                ),
            ];
            let window_size = vec![
                radio(
                    item("menu-window-small", "Small", CommandId::WindowSmall, true),
                    s.window_size_label() == "Small",
                ),
                radio(
                    item(
                        "menu-window-medium",
                        "Medium",
                        CommandId::WindowMedium,
                        true,
                    ),
                    s.window_size_label() == "Medium",
                ),
                radio(
                    item("menu-window-large", "Large", CommandId::WindowLarge, true),
                    s.window_size_label() == "Large",
                ),
                radio(
                    item(
                        "menu-window-auto-fit",
                        "Auto Fit",
                        CommandId::WindowAutoFit,
                        true,
                    ),
                    s.window_size_label() == "Auto Fit",
                ),
            ];
            let zoom = vec![
                radio(
                    item("menu-zoom-100", "100%", CommandId::Zoom100, true),
                    s.config.view.zoom_percent == 100,
                ),
                radio(
                    item("menu-zoom-125", "125%", CommandId::Zoom125, true),
                    s.config.view.zoom_percent == 125,
                ),
                radio(
                    item("menu-zoom-150", "150%", CommandId::Zoom150, true),
                    s.config.view.zoom_percent == 150,
                ),
                radio(
                    item("menu-zoom-200", "200%", CommandId::Zoom200, true),
                    s.config.view.zoom_percent == 200,
                ),
            ];
            let on_top = vec![
                radio(
                    item("menu-on-top-always", "Always", CommandId::OnTopAlways, true),
                    s.on_top_label() == "Always",
                ),
                radio(
                    item("menu-on-top-never", "Never", CommandId::OnTopNever, true),
                    s.on_top_label() == "Never",
                ),
                radio(
                    item(
                        "menu-on-top-searching",
                        "While Searching",
                        CommandId::OnTopWhileSearching,
                        true,
                    ),
                    s.on_top_label() == "While Searching",
                ),
            ];
            vec![
                submenu(
                    "menu-view-filters",
                    "Filters",
                    "Filter results by file category.",
                    filters,
                ),
                check(
                    item("menu-preview", "Preview", CommandId::TogglePreview, true),
                    s.show_preview,
                ),
                check(
                    item(
                        "menu-status-bar",
                        "Status Bar",
                        CommandId::ToggleStatusBar,
                        true,
                    ),
                    s.config.view.show_status_bar,
                ),
                sep(),
                radio(
                    item(
                        "menu-view-xl-thumbs",
                        "Extra Large Thumbnails",
                        CommandId::ViewExtraLargeThumbnails,
                        true,
                    ),
                    s.view_mode == ViewMode::ExtraLargeThumbnails,
                ),
                radio(
                    item(
                        "menu-view-lg-thumbs",
                        "Large Thumbnails",
                        CommandId::ViewLargeThumbnails,
                        true,
                    ),
                    s.view_mode == ViewMode::LargeThumbnails,
                ),
                radio(
                    item(
                        "menu-view-md-thumbs",
                        "Medium Thumbnails",
                        CommandId::ViewMediumThumbnails,
                        true,
                    ),
                    s.view_mode == ViewMode::MediumThumbnails,
                ),
                radio(
                    item("menu-view-details", "Details", CommandId::ViewDetails, true),
                    s.view_mode == ViewMode::Details,
                ),
                sep(),
                submenu(
                    "menu-window-size",
                    "Window Size",
                    "Choose the window size preset.",
                    window_size,
                ),
                submenu("menu-zoom", "Zoom", "Scale the user interface.", zoom),
                submenu(
                    "menu-sort-by",
                    "Sort by",
                    "Choose the result sort column and direction.",
                    sort_entries,
                ),
                submenu(
                    "menu-go-to",
                    "Go To",
                    "Navigate to a path or folder.",
                    go_to,
                ),
                item("menu-view-refresh", "Refresh", CommandId::Refresh, true),
                submenu(
                    "menu-on-top",
                    "On Top",
                    "Keep the window above other windows.",
                    on_top,
                ),
            ]
        }
        MenuKind::Search => {
            let mut entries = vec![
                check(
                    item("toggle-case", "Match Case", CommandId::ToggleCase, true),
                    s.case_sensitive,
                ),
                check(
                    item(
                        "toggle-whole-word",
                        "Match Whole Word",
                        CommandId::ToggleWholeWord,
                        true,
                    ),
                    s.whole_word,
                ),
                check(
                    item("toggle-path", "Match Path", CommandId::TogglePath, true),
                    s.path_scope,
                ),
                check(
                    item(
                        "toggle-diacritics",
                        "Match Diacritics",
                        CommandId::ToggleDiacritics,
                        true,
                    ),
                    s.match_diacritics,
                ),
                check(
                    item("toggle-regex", "Enable Regex", CommandId::ToggleRegex, true),
                    s.regex_mode,
                ),
                check(
                    item(
                        "toggle-fuzzy",
                        "Fuzzy Matching",
                        CommandId::ToggleFuzzy,
                        true,
                    ),
                    s.fuzzy_mode,
                ),
                sep(),
                item(
                    "menu-advanced-search",
                    "Advanced Search…",
                    CommandId::AdvancedSearch,
                    true,
                ),
                item(
                    "menu-add-filter",
                    "Add to Filters…",
                    CommandId::AddFilter,
                    true,
                ),
                item(
                    "menu-organize-filters",
                    "Organize Filters…",
                    CommandId::OrganizeFilters,
                    true,
                ),
                sep(),
            ];
            entries.extend(filter_submenu(s));
            entries
        }
        MenuKind::Index => vec![
            item("menu-index-add-root", "Add Root…", CommandId::AddRoot, true),
            item(
                "menu-index-rescan-current",
                "Rescan Current Root",
                CommandId::RescanCurrentRoot,
                true,
            ),
            item(
                "menu-index-rescan",
                "Rescan All",
                CommandId::RescanAll,
                true,
            ),
            item(
                "menu-index-rebuild",
                "Rebuild Cache…",
                CommandId::RebuildCache,
                true,
            ),
            sep(),
            item(
                "menu-index-mounts",
                "Mounts / Filesystems…",
                CommandId::MountsFilesystems,
                true,
            ),
            item(
                "menu-index-checkpoint",
                "Checkpoint Now",
                CommandId::CheckpointNow,
                true,
            ),
            item(
                "menu-index-settings",
                "Index Settings…",
                CommandId::IndexSettings,
                true,
            ),
        ],
        MenuKind::History => {
            let mut entries = Vec::new();
            let recent: Vec<String> = s.ordered_history().into_iter().take(12).collect();
            if recent.is_empty() {
                entries.push(item_enabled(
                    "history-empty",
                    "No searches yet",
                    CommandId::OpenOptions,
                    false,
                    "Search history is empty or disabled.",
                ));
            } else {
                for (index, query) in recent.into_iter().enumerate() {
                    entries.push(MenuEntry::Item(MenuItem {
                        key: format!("history-{index}"),
                        label: escape_label(&query),
                        shortcut: None,
                        enabled: true,
                        disabled_reason: None,
                        checked: false,
                        radio: false,
                        submenu: Vec::new(),
                        action: EntryAction::HistorySearch(query),
                        help: "Run this search again.".to_owned(),
                    }));
                }
            }
            let run_entries: Vec<MenuEntry> = if s.config.history.enable_run_history {
                s.run_history
                    .iter()
                    .rev()
                    .take(12)
                    .enumerate()
                    .map(|(index, path)| {
                        MenuEntry::Item(MenuItem {
                            key: format!("run-history-{index}"),
                            label: escape_label(path),
                            shortcut: None,
                            enabled: true,
                            disabled_reason: None,
                            checked: false,
                            radio: false,
                            submenu: Vec::new(),
                            action: EntryAction::OpenRunPath(path.clone()),
                            help: "Open this recently run path.".to_owned(),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let run_menu = if run_entries.is_empty() {
                vec![item_enabled(
                    "run-history-empty",
                    "No recently opened paths",
                    CommandId::OpenOptions,
                    false,
                    "Run history is empty.",
                )]
            } else {
                run_entries
            };
            entries.push(sep());
            entries.push(submenu(
                "menu-run-history",
                "Run History",
                "Recently opened files and folders.",
                run_menu,
            ));
            entries.push(sep());
            entries.push(item(
                "menu-history-clear",
                "Clear Search History",
                CommandId::ClearSearchHistory,
                !s.history.is_empty(),
            ));
            entries.push(item(
                "menu-run-history-clear",
                "Clear Run History",
                CommandId::ClearRunHistory,
                !s.run_history.is_empty(),
            ));
            entries.push(item(
                "menu-history-options",
                "History Options…",
                CommandId::HistoryOptions,
                true,
            ));
            entries
        }
        MenuKind::Bookmarks => {
            let mut entries = vec![
                item(
                    "menu-bookmark-add",
                    "Add to Bookmarks…",
                    CommandId::BookmarkCurrent,
                    true,
                ),
                item(
                    "menu-bookmarks-organize",
                    "Organize Bookmarks…",
                    CommandId::OrganizeBookmarks,
                    true,
                ),
                sep(),
            ];
            if s.config.bookmarks.is_empty() && s.bookmarks.is_empty() {
                entries.push(item_enabled(
                    "bookmarks-empty",
                    "No bookmarks",
                    CommandId::OrganizeBookmarks,
                    false,
                    "No bookmarks saved yet.",
                ));
            } else if !s.config.bookmarks.is_empty() {
                for (index, bookmark) in s.config.bookmarks.iter().enumerate() {
                    entries.push(MenuEntry::Item(MenuItem {
                        key: format!("bookmark-{index}"),
                        label: escape_label(&bookmark.name),
                        shortcut: None,
                        enabled: true,
                        disabled_reason: None,
                        checked: false,
                        radio: false,
                        submenu: Vec::new(),
                        action: EntryAction::ApplyBookmark(index),
                        help: format!("Apply bookmark: {}", escape_label(&bookmark.query)),
                    }));
                }
            } else {
                for (index, query) in s.bookmarks.iter().enumerate() {
                    entries.push(MenuEntry::Item(MenuItem {
                        key: format!("bookmark-{index}"),
                        label: escape_label(query),
                        shortcut: None,
                        enabled: true,
                        disabled_reason: None,
                        checked: false,
                        radio: false,
                        submenu: Vec::new(),
                        action: EntryAction::HistorySearch(query.clone()),
                        help: "Apply this bookmarked search.".to_owned(),
                    }));
                }
            }
            entries.push(sep());
            entries.push(item_enabled(
                "menu-bookmarks-clear",
                "Clear Bookmarks",
                CommandId::OrganizeBookmarks,
                !(s.config.bookmarks.is_empty() && s.bookmarks.is_empty()),
                "No bookmarks saved yet.",
            ));
            entries
        }
        MenuKind::Tools => vec![
            item(
                "menu-tools-settings",
                "Options…",
                CommandId::OpenOptions,
                true,
            ),
            item(
                "menu-open-config",
                "Open Config Folder",
                CommandId::OpenConfigFolder,
                s.config_path.is_some(),
            ),
            item(
                "menu-reveal-cache",
                "Open Cache Folder",
                CommandId::OpenCacheFolder,
                s.cache_dir.is_some(),
            ),
            item(
                "menu-file-manager-integration",
                "Check File Manager Integration…",
                CommandId::CheckFileManagerIntegration,
                true,
            ),
            sep(),
            item_enabled(
                "menu-connect-etp",
                "Connect to ETP Server…",
                CommandId::ConnectEtp,
                false,
                "Not available in this build (deferred; no ETP client).",
            ),
            item_enabled(
                "menu-start-http",
                "Start HTTP Server",
                CommandId::StartHttp,
                false,
                "Not available in this build (HTTP server is a future separate service).",
            ),
            item_enabled(
                "menu-reveal-selected",
                "Reveal Selected in File Manager",
                CommandId::OpenContainingFolder,
                selection,
                no_selection_reason,
            ),
        ],
        MenuKind::Help => vec![
            item(
                "menu-shortcuts",
                "Keyboard Shortcuts",
                CommandId::KeyboardShortcuts,
                true,
            ),
            item(
                "menu-documentation",
                "Documentation",
                CommandId::Documentation,
                true,
            ),
            item(
                "menu-report-issue",
                "Report an Issue",
                CommandId::ReportIssue,
                true,
            ),
            sep(),
            item("menu-about", "About LeapSearch", CommandId::About, true),
        ],
    }
}

fn filter_submenu(s: &SearchState) -> Vec<MenuEntry> {
    all_filters(s)
        .into_iter()
        .map(|filter| {
            let active = s.active_filter.as_deref() == Some(filter.name.as_str());
            let key = format!(
                "filter-{}",
                filter.name.to_ascii_lowercase().replace(' ', "-")
            );
            MenuEntry::Item(MenuItem {
                key,
                label: escape_label(&filter.name),
                shortcut: (!filter.shortcut.is_empty()).then(|| filter.shortcut.clone()),
                enabled: true,
                disabled_reason: None,
                checked: active,
                radio: true,
                submenu: Vec::new(),
                action: EntryAction::ApplyFilter {
                    name: filter.name.clone(),
                    query: filter.query.clone(),
                },
                help: format!(
                    "Filter results by {}.",
                    if filter.query.is_empty() {
                        "all types".to_owned()
                    } else {
                        escape_label(&filter.query)
                    }
                ),
            })
        })
        .collect()
}

fn sort_submenu(s: &SearchState) -> Vec<MenuEntry> {
    let sort_radio = |key: &str, label: &str, cmd: CommandId, sort: SortKey| {
        let enabled = s.sort_available(sort);
        let reason = match sort {
            SortKey::RunCount | SortKey::DateRun => {
                "Enable run history in Options → History to sort by run metadata."
            }
            _ => "Enable this metadata field in Options → Indexes first.",
        };
        radio(
            item_enabled(key, label, cmd, enabled, reason),
            s.sort_key == sort,
        )
    };
    vec![
        sort_radio("menu-sort-name", "Name", CommandId::SortName, SortKey::Name),
        sort_radio("menu-sort-path", "Path", CommandId::SortPath, SortKey::Path),
        sort_radio("menu-sort-size", "Size", CommandId::SortSize, SortKey::Size),
        sort_radio(
            "menu-sort-extension",
            "Extension",
            CommandId::SortExtension,
            SortKey::Extension,
        ),
        sort_radio("menu-sort-type", "Type", CommandId::SortType, SortKey::Type),
        sort_radio(
            "menu-sort-modified",
            "Date Modified",
            CommandId::SortModified,
            SortKey::Modified,
        ),
        sort_radio(
            "menu-sort-created",
            "Date Created",
            CommandId::SortCreated,
            SortKey::Created,
        ),
        sort_radio(
            "menu-sort-accessed",
            "Date Accessed",
            CommandId::SortAccessed,
            SortKey::Accessed,
        ),
        sort_radio(
            "menu-sort-attributes",
            "Attributes",
            CommandId::SortAttributes,
            SortKey::Attributes,
        ),
        sort_radio(
            "menu-sort-run-count",
            "Run Count",
            CommandId::SortRunCount,
            SortKey::RunCount,
        ),
        sort_radio(
            "menu-sort-date-run",
            "Date Run",
            CommandId::SortDateRun,
            SortKey::DateRun,
        ),
        radio(
            item_enabled(
                "menu-sort-filelist-filename",
                "File List Filename",
                CommandId::SortFileListFilename,
                s.active_file_list.is_some(),
                "Only available for virtual file lists.",
            ),
            s.active_file_list.is_some() && s.sort_key == SortKey::Name,
        ),
        sep(),
        radio(
            item(
                "menu-sort-ascending",
                "Ascending",
                CommandId::SortAscending,
                true,
            ),
            !s.sort_descending,
        ),
        radio(
            item(
                "menu-sort-descending",
                "Descending",
                CommandId::SortDescending,
                true,
            ),
            s.sort_descending,
        ),
    ]
}

/// Builds one context-menu item row.
#[must_use]
pub fn context_item(
    key: &str,
    label: &str,
    command: CommandId,
    enabled: bool,
    reason: &str,
) -> MenuEntry {
    item_enabled(key, label, command, enabled, reason)
}

/// Escapes control characters for menu-visible labels.
#[must_use]
pub fn escape_label(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// Flattens selectable item indices for keyboard navigation.
#[must_use]
pub fn selectable_indices(entries: &[MenuEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            MenuEntry::Item(item) if item.enabled => Some(index),
            _ => None,
        })
        .collect()
}

/// Looks up an entry by key path in a built menu (test helper).
#[cfg(test)]
#[must_use]
pub fn find_entry<'a>(entries: &'a [MenuEntry], keys: &[&str]) -> Option<&'a MenuEntry> {
    let (first, rest) = keys.split_first()?;
    let found = entries.iter().find(|entry| match entry {
        MenuEntry::Item(item) => item.key == *first,
        MenuEntry::Separator => false,
    })?;
    if rest.is_empty() {
        Some(found)
    } else if let MenuEntry::Item(item) = found {
        find_entry(&item.submenu, rest)
    } else {
        None
    }
}

/// Default shortcut command list shown in Options → Keyboard.
pub const SHORTCUT_COMMANDS: &[CommandId] = &[
    CommandId::NewWindow,
    CommandId::OpenFileList,
    CommandId::CloseFileList,
    CommandId::Export,
    CommandId::Quit,
    CommandId::Cut,
    CommandId::Copy,
    CommandId::Paste,
    CommandId::SelectAll,
    CommandId::OpenOptions,
    CommandId::TogglePreview,
    CommandId::ViewDetails,
    CommandId::ViewLargeThumbnails,
    CommandId::ViewMediumThumbnails,
    CommandId::ViewExtraLargeThumbnails,
    CommandId::ToggleCase,
    CommandId::ToggleWholeWord,
    CommandId::TogglePath,
    CommandId::ToggleDiacritics,
    CommandId::ToggleRegex,
    CommandId::BookmarkCurrent,
    CommandId::OrganizeBookmarks,
    CommandId::OrganizeFilters,
    CommandId::SortName,
    CommandId::SortPath,
    CommandId::SortSize,
    CommandId::SortExtension,
    CommandId::SortType,
    CommandId::SortModified,
    CommandId::SortCreated,
    CommandId::Refresh,
    CommandId::WindowSmall,
    CommandId::WindowMedium,
    CommandId::WindowLarge,
    CommandId::WindowAutoFit,
];

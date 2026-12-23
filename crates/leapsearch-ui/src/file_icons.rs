//! Full-colour file-type icons used by the main result table, thumbnail grid
//! and preview pane.
//!
//! The shared `anomaly-rune-ui` / `rune-theme-opencode` icon set deliberately
//! stays monochrome UI glyphs; file entries need quick visual separation of
//! folders, images, media, office documents and archives. Each icon here paints
//! its own colours (Rune's `IconKind::Color` path) so the same symbol stays
//! legible at 15 px in a row and 40–56 px in a fallback thumbnail.

use leapsearch_types::FileKind;
use rune::Icon;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileCategory {
    Folder,
    Symlink,
    Special,
    Image,
    Video,
    Audio,
    Word,
    Spreadsheet,
    Presentation,
    Pdf,
    Text,
    Code,
    Data,
    Archive,
    Font,
    Executable,
    Generic,
}

fn extension(name: &str) -> Option<String> {
    name.rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase())
}

/// Classifies an entry by kind and (case-insensitive) extension.
pub(crate) fn classify(kind: FileKind, name: &str) -> FileCategory {
    match kind {
        FileKind::Dir => return FileCategory::Folder,
        FileKind::Symlink => return FileCategory::Symlink,
        FileKind::Other => return FileCategory::Special,
        FileKind::File => {}
    }
    let Some(ext) = extension(name) else {
        return FileCategory::Generic;
    };
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "avif" | "tif" | "tiff"
        | "ico" | "heic" | "heif" | "raw" | "psd" => FileCategory::Image,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "wmv" | "flv" | "mpg" | "mpeg" | "3gp"
        | "ogv" => FileCategory::Video,
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" | "aac" | "wma" | "alac" | "aiff"
        | "mid" | "midi" => FileCategory::Audio,
        "doc" | "docx" | "docm" | "dot" | "dotx" | "odt" | "rtf" | "pages" | "wps" => {
            FileCategory::Word
        }
        "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" | "numbers" | "csv" | "tsv" => {
            FileCategory::Spreadsheet
        }
        "ppt" | "pptx" | "pptm" | "pps" | "ppsx" | "odp" | "key" => FileCategory::Presentation,
        "pdf" => FileCategory::Pdf,
        "txt" | "text" | "md" | "markdown" | "rst" | "adoc" | "log" | "nfo" | "srt" | "vtt"
        | "tex" | "bib" => FileCategory::Text,
        "rs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "py" | "pyw" | "js" | "jsx"
        | "mjs" | "cjs" | "ts" | "tsx" | "java" | "kt" | "kts" | "go" | "rb" | "php" | "cs"
        | "swift" | "m" | "mm" | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "lua"
        | "pl" | "pm" | "r" | "scala" | "dart" | "vue" | "svelte" | "html" | "htm" | "css"
        | "scss" | "sass" | "less" | "sql" | "asm" | "s" | "gradle" => FileCategory::Code,
        "json" | "jsonc" | "json5" | "xml" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf"
        | "env" | "properties" | "plist" => FileCategory::Data,
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "bz2" | "zst" | "tgz" | "tbz2" | "lz"
        | "lzma" | "iso" | "deb" | "rpm" | "apk" => FileCategory::Archive,
        "ttf" | "otf" | "woff" | "woff2" | "eot" | "fon" => FileCategory::Font,
        "exe" | "msi" | "bin" | "appimage" | "run" | "dmg" => FileCategory::Executable,
        _ => FileCategory::Generic,
    }
}

/// Human-readable type label shown in the Type column, preview pane and
/// metadata tooltips.
pub(crate) fn type_label(kind: FileKind, name: &str) -> String {
    match kind {
        FileKind::Dir => "File folder".to_owned(),
        FileKind::Symlink => "Symlink".to_owned(),
        FileKind::Other => "Special file".to_owned(),
        FileKind::File => {
            let ext = extension(name).unwrap_or_default();
            match classify(kind, name) {
                FileCategory::Word => "Word Document".to_owned(),
                FileCategory::Spreadsheet if matches!(ext.as_str(), "csv" | "tsv") => {
                    "CSV Spreadsheet".to_owned()
                }
                FileCategory::Spreadsheet => "Excel Spreadsheet".to_owned(),
                FileCategory::Presentation => "PowerPoint Presentation".to_owned(),
                FileCategory::Pdf => "PDF Document".to_owned(),
                FileCategory::Text if ext == "rs" => "Rust Source File".to_owned(),
                FileCategory::Text if ext == "log" => "Log File".to_owned(),
                FileCategory::Text => "Text Document".to_owned(),
                FileCategory::Code if ext == "rs" => "Rust Source File".to_owned(),
                FileCategory::Code if matches!(ext.as_str(), "html" | "htm") => {
                    "HTML Document".to_owned()
                }
                FileCategory::Code if matches!(ext.as_str(), "css" | "scss" | "sass" | "less") => {
                    "Stylesheet".to_owned()
                }
                FileCategory::Code => "Source File".to_owned(),
                FileCategory::Data if ext == "json" => "JSON File".to_owned(),
                FileCategory::Data => "Data / Config File".to_owned(),
                FileCategory::Image => "Image".to_owned(),
                FileCategory::Audio => "Audio".to_owned(),
                FileCategory::Video => "Video".to_owned(),
                FileCategory::Archive => "Archive".to_owned(),
                FileCategory::Font => "Font".to_owned(),
                FileCategory::Executable => "Executable".to_owned(),
                _ => "File".to_owned(),
            }
        }
    }
}

/// Returns the full-colour icon for a filesystem entry.
pub(crate) fn icon(kind: FileKind, name: &str) -> &'static Icon {
    match classify(kind, name) {
        FileCategory::Folder => &FOLDER,
        FileCategory::Symlink => &SYMLINK,
        FileCategory::Special => &SPECIAL,
        FileCategory::Image => &IMAGE,
        FileCategory::Video => &VIDEO,
        FileCategory::Audio => &AUDIO,
        FileCategory::Word => &WORD,
        FileCategory::Spreadsheet => &SPREADSHEET,
        FileCategory::Presentation => &PRESENTATION,
        FileCategory::Pdf => &PDF,
        FileCategory::Text => &TEXT,
        FileCategory::Code => &CODE,
        FileCategory::Data => &DATA,
        FileCategory::Archive => &ARCHIVE,
        FileCategory::Font => &FONT,
        FileCategory::Executable => &EXECUTABLE,
        FileCategory::Generic => &GENERIC,
    }
}

/// Amber folder with a lighter front panel and specular top strip.
pub(crate) static FOLDER: Icon = Icon::svg(
    "leapsearch-folder",
    r##"<svg viewBox="0 0 16 16"><path d="M1.5 4.25C1.5 3.42 2.17 2.75 3 2.75h2.62c.4 0 .78.16 1.06.44l1.14 1.14c.19.19.44.29.71.29H13c.83 0 1.5.67 1.5 1.5v5.63c0 .83-.67 1.5-1.5 1.5H3c-.83 0-1.5-.67-1.5-1.5V4.25Z" fill="#D98B27"/><path d="M1.5 5.75h13v5.75c0 .83-.67 1.5-1.5 1.5H3c-.83 0-1.5-.67-1.5-1.5V5.75Z" fill="#F3B94D"/><path d="M3 2.75h2.62c.4 0 .78.16 1.06.44l1.14 1.14c.19.19.44.29.71.29H13c.5 0 .95.25 1.24.63-.3-.15-.63-.24-.99-.24H8.53c-.27 0-.52-.1-.71-.29L6.68 3.58a.7.7 0 0 0-.5-.2H3c-.49 0-.93.23-1.21.59C1.94 3.34 2.43 2.75 3 2.75Z" fill="#FFE7A8" fill-opacity="0.65"/></svg>"##,
);

/// Teal shortcut badge with a diagonal arrow.
pub(crate) static SYMLINK: Icon = Icon::svg(
    "leapsearch-symlink",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#0D9488"/><path d="M5.1 10.9 10.9 5.1M6.7 5.1h4.2v4.2" fill="none" stroke="#FFFFFF" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Neutral slate badge with a diamond for sockets, FIFOs and devices.
pub(crate) static SPECIAL: Icon = Icon::svg(
    "leapsearch-special",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#475569"/><path d="M8 3.9 12.1 8 8 12.1 3.9 8Z" fill="#F8FAFC"/></svg>"##,
);

/// Sky-blue photo tile with sun and mountains.
pub(crate) static IMAGE: Icon = Icon::svg(
    "leapsearch-image",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="2.25" width="12.5" height="11.5" rx="2.4" fill="#0EA5E9"/><circle cx="10.7" cy="5.65" r="1.35" fill="#FEF3C7"/><path d="M2.75 12.2 6.15 8.15l2.05 2.35 1.55-1.85 3.6 3.55Z" fill="#E0F2FE"/><path d="M4.45 12.2 7.15 8.9l2.6 3.3Z" fill="#FFFFFF"/></svg>"##,
);

/// Purple media tile with a white play triangle.
pub(crate) static VIDEO: Icon = Icon::svg(
    "leapsearch-video",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="2.75" width="12.5" height="10.5" rx="2.4" fill="#8B5CF6"/><path d="M6.55 5.55v4.9L10.9 8Z" fill="#FFFFFF"/><path d="M2.6 5.2h1.1M2.6 7.45h1.1M2.6 9.7h1.1M12.3 5.2h1.1M12.3 7.45h1.1M12.3 9.7h1.1" fill="none" stroke="#DDD6FE" stroke-width="0.9" stroke-linecap="round"/></svg>"##,
);

/// Pink rounded tile with a white eighth note.
pub(crate) static AUDIO: Icon = Icon::svg(
    "leapsearch-audio",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#EC4899"/><path d="M9.7 4.45v5.55" fill="none" stroke="#FFFFFF" stroke-width="1.3" stroke-linecap="round"/><path d="M9.7 4.45 11.75 4v1.45L9.7 5.9Z" fill="#FFFFFF"/><circle cx="7.85" cy="10.15" r="1.55" fill="#FFFFFF"/></svg>"##,
);

/// Blue document page with a white W for Word documents.
pub(crate) static WORD: Icon = Icon::svg(
    "leapsearch-word",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#2563EB"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#93C5FD"/><path d="M4.45 7.35 5.75 11.1 7.65 8.15 9.55 11.1 10.85 7.35" fill="none" stroke="#FFFFFF" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Green document page with a white X for Excel spreadsheets.
pub(crate) static SPREADSHEET: Icon = Icon::svg(
    "leapsearch-spreadsheet",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#16A34A"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#86EFAC"/><path d="M5.1 7.25 10.85 11.7M10.85 7.25 5.1 11.7" fill="none" stroke="#FFFFFF" stroke-width="1.45" stroke-linecap="round"/></svg>"##,
);

/// Orange document page with a white P for PowerPoint presentations.
pub(crate) static PRESENTATION: Icon = Icon::svg(
    "leapsearch-presentation",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#EA580C"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#FDBA74"/><path d="M5.65 11.35V7.15h2.6c.95 0 1.7.65 1.7 1.55s-.75 1.55-1.7 1.55H5.65" fill="none" stroke="#FFFFFF" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Red document page with a white Acrobat-style sweep for PDFs.
pub(crate) static PDF: Icon = Icon::svg(
    "leapsearch-pdf",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#DC2626"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#FCA5A5"/><path d="M4.85 11.05c2-.22 3.72-1.4 4.72-3.12.45-.78.26-1.5-.32-1.44-.98.08-1.12 2.52-.32 3.98.4.73 1.15 1.03 1.95.73" fill="none" stroke="#FFFFFF" stroke-width="1.15" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Slate document page with white text lines.
pub(crate) static TEXT: Icon = Icon::svg(
    "leapsearch-text",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#64748B"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#CBD5E1"/><path d="M4.7 7.65h6.55M4.7 9.75h6.55M4.7 11.85h4.05" fill="none" stroke="#F8FAFC" stroke-width="1.15" stroke-linecap="round"/></svg>"##,
);

/// Teal tile with white angle brackets and slash for source code.
pub(crate) static CODE: Icon = Icon::svg(
    "leapsearch-code",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#0891B2"/><path d="M6.35 5.4 3.75 8l2.6 2.6M9.65 5.4 12.25 8l-2.6 2.6M8.75 4.9 7.25 11.1" fill="none" stroke="#FFFFFF" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Gold tile with white curly braces for JSON, XML and config data.
pub(crate) static DATA: Icon = Icon::svg(
    "leapsearch-data",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#CA8A04"/><path d="M6.15 4.7c-.85 0-1.25.4-1.25 1.15v1c0 .55-.3.85-.85.95.55.1.85.4.85.95v1c0 .75.4 1.15 1.25 1.15M9.85 4.7c.85 0 1.25.4 1.25 1.15v1c0 .55.3.85.85.95-.55.1-.85.4-.85.95v1c0 .75-.4 1.15-1.25 1.15" fill="none" stroke="#FFFFFF" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Brown archive box with amber lid and zipper label.
pub(crate) static ARCHIVE: Icon = Icon::svg(
    "leapsearch-archive",
    r##"<svg viewBox="0 0 16 16"><rect x="2" y="2.5" width="12" height="3" rx="1" fill="#F59E0B"/><path d="M2.75 5.5h10.5v7.05c0 .8-.65 1.45-1.45 1.45H4.2c-.8 0-1.45-.65-1.45-1.45V5.5Z" fill="#B45309"/><rect x="7.1" y="2.9" width="1.8" height="3.2" rx="0.5" fill="#FEF3C7"/><path d="M7.45 7.3h1.1M7.45 8.8h1.1M7.45 10.3h1.1" fill="none" stroke="#FDE68A" stroke-width="1" stroke-linecap="round"/></svg>"##,
);

/// Fuchsia tile with a white A for fonts.
pub(crate) static FONT: Icon = Icon::svg(
    "leapsearch-font",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#A21CAF"/><path d="M4.9 11.9 8 4.55l3.1 7.35M5.95 9.5h4.1" fill="none" stroke="#FFFFFF" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Charcoal tile with a terminal prompt for executable files.
pub(crate) static EXECUTABLE: Icon = Icon::svg(
    "leapsearch-executable",
    r##"<svg viewBox="0 0 16 16"><rect x="1.75" y="1.75" width="12.5" height="12.5" rx="2.6" fill="#334155"/><path d="M4.15 6.1 6.5 8.3 4.15 10.5M8.05 10.85h3.65" fill="none" stroke="#FFFFFF" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
);

/// Light slate document page fallback for unknown extensions.
pub(crate) static GENERIC: Icon = Icon::svg(
    "leapsearch-generic-file",
    r##"<svg viewBox="0 0 16 16"><path d="M2 3.25C2 2.56 2.56 2 3.25 2h5.1L13.5 6.15v6.6c0 .69-.56 1.25-1.25 1.25h-9C2.56 14 2 13.44 2 12.75V3.25Z" fill="#94A3B8"/><path d="M8.35 2 13.5 6.15H9.6c-.69 0-1.25-.56-1.25-1.25V2Z" fill="#D7DEE8"/></svg>"##,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_type_categories_cover_common_documents_media_and_archives() {
        let cases = [
            (FileKind::Dir, "Projects", FileCategory::Folder),
            (FileKind::Symlink, "latest", FileCategory::Symlink),
            (FileKind::Other, "sensor", FileCategory::Special),
            (FileKind::File, "photo.JPG", FileCategory::Image),
            (FileKind::File, "diagram.png", FileCategory::Image),
            (FileKind::File, "vector.svg", FileCategory::Image),
            (FileKind::File, "report.docx", FileCategory::Word),
            (FileKind::File, "letter.DOC", FileCategory::Word),
            (FileKind::File, "budget.xlsx", FileCategory::Spreadsheet),
            (FileKind::File, "export.csv", FileCategory::Spreadsheet),
            (FileKind::File, "slides.pptx", FileCategory::Presentation),
            (FileKind::File, "manual.pdf", FileCategory::Pdf),
            (FileKind::File, "notes.txt", FileCategory::Text),
            (FileKind::File, "readme.md", FileCategory::Text),
            (FileKind::File, "main.rs", FileCategory::Code),
            (FileKind::File, "styles.css", FileCategory::Code),
            (FileKind::File, "settings.json", FileCategory::Data),
            (FileKind::File, "config.toml", FileCategory::Data),
            (FileKind::File, "backup.tar.gz", FileCategory::Archive),
            (FileKind::File, "clip.ogg", FileCategory::Audio),
            (FileKind::File, "movie.mkv", FileCategory::Video),
            (FileKind::File, "Inter.woff2", FileCategory::Font),
            (
                FileKind::File,
                "installer.AppImage",
                FileCategory::Executable,
            ),
            (FileKind::File, ".bashrc", FileCategory::Generic),
            (FileKind::File, "unknown.xyz", FileCategory::Generic),
        ];
        for (kind, name, expected) in cases {
            assert_eq!(classify(kind, name), expected, "{name}");
        }
    }

    #[test]
    fn labels_distinguish_office_media_and_archive_files() {
        assert_eq!(type_label(FileKind::Dir, "folder"), "File folder");
        assert_eq!(type_label(FileKind::File, "report.docx"), "Word Document");
        assert_eq!(
            type_label(FileKind::File, "budget.xlsx"),
            "Excel Spreadsheet"
        );
        assert_eq!(type_label(FileKind::File, "export.csv"), "CSV Spreadsheet");
        assert_eq!(
            type_label(FileKind::File, "slides.pptx"),
            "PowerPoint Presentation"
        );
        assert_eq!(type_label(FileKind::File, "manual.pdf"), "PDF Document");
        assert_eq!(type_label(FileKind::File, "photo.jpg"), "Image");
        assert_eq!(type_label(FileKind::File, "clip.ogg"), "Audio");
        assert_eq!(type_label(FileKind::File, "movie.mkv"), "Video");
        assert_eq!(
            type_label(FileKind::File, "installer.AppImage"),
            "Executable"
        );
        assert_eq!(type_label(FileKind::File, "main.rs"), "Rust Source File");
        assert_eq!(type_label(FileKind::File, "notes.txt"), "Text Document");
        assert_eq!(type_label(FileKind::File, ".bashrc"), "File");
    }
}

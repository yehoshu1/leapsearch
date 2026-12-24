//! Linux desktop integration adapters.
//!
//! All process execution is argv-based (never a shell command string) and
//! paths are passed as raw `OsStr` bytes. Functions degrade with clear
//! capability errors when a desktop portal/tool is unavailable.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use leapsearch_fs::bytes::escape_display;
use leapsearch_types::CancelToken;

/// Conflict resolution when a transfer target already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Fail on conflict.
    #[default]
    Error,
    /// Replace the existing target.
    Replace,
    /// Keep existing target and skip source.
    Skip,
    /// Generate `name (2).ext` style target.
    Rename,
}

/// Outcome of one copy/move operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferOutcome {
    pub copied: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    pub bytes_copied: u64,
}

/// Desktop entry application for Open With.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWithApp {
    pub id: String,
    pub name: String,
    pub exec: Vec<String>,
    pub desktop_file: PathBuf,
}

/// Supported platform capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub reveal: bool,
    pub trash: bool,
    pub open_with: bool,
    pub wallpaper: bool,
    pub print: bool,
    pub share: bool,
    pub terminal: bool,
}

/// Linux desktop adapter with overridable program names/dirs for tests.
#[derive(Debug, Clone)]
pub struct LinuxDesktop {
    pub open_program: String,
    pub gio_program: String,
    pub gdbus_program: String,
    pub gdbus_program_alt: String,
    pub lp_program: String,
    pub desktop_dirs: Vec<PathBuf>,
}

impl Default for LinuxDesktop {
    fn default() -> Self {
        Self {
            open_program: "xdg-open".to_owned(),
            gio_program: "gio".to_owned(),
            gdbus_program: "gdbus".to_owned(),
            gdbus_program_alt: "dbus-send".to_owned(),
            lp_program: "lp".to_owned(),
            desktop_dirs: default_desktop_dirs(),
        }
    }
}

/// Default application directory search list from XDG variables.
#[must_use]
pub fn default_desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS") {
        for part in std::env::split_paths(&data_dirs) {
            dirs.push(part.join("applications"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    dirs
}

fn find_program(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// Returns which Linux integration capabilities are currently available.
#[must_use]
pub fn capabilities(desktop: &LinuxDesktop) -> PlatformCapabilities {
    PlatformCapabilities {
        reveal: find_program(&desktop.gdbus_program) || find_program(&desktop.open_program),
        trash: find_program(&desktop.gio_program),
        open_with: desktop.desktop_dirs.iter().any(|dir| dir.is_dir()),
        wallpaper: find_program(&desktop.gdbus_program)
            || find_program("gsettings")
            || find_program("plasma-apply-wallpaperimage"),
        print: find_program(&desktop.lp_program),
        share: false,
        terminal: find_program("x-terminal-emulator")
            || find_program("konsole")
            || find_program("gnome-terminal"),
    }
}

impl LinuxDesktop {
    /// Opens `path` or a URL with the desktop default application.
    pub fn open_path(&self, path: &Path) -> io::Result<()> {
        Command::new(&self.open_program)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }

    /// Opens an external URL with the desktop default handler.
    pub fn open_url(&self, url: &str) -> io::Result<()> {
        Command::new(&self.open_program)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }

    /// Reveals `paths` in the file manager, falling back to opening parent.
    pub fn reveal_paths(&self, paths: &[&Path]) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let uris: Vec<String> = paths
            .iter()
            .map(|path| file_uri(path.as_os_str().as_bytes()))
            .collect();
        let list_literal = format!(
            "[{}]",
            uris.iter()
                .map(|uri| format!("'{}'", uri.replace('\\', "\\\\").replace('\'', "\\'")))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let status = Command::new(&self.gdbus_program)
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
            ])
            .arg(&list_literal)
            .arg("")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        let target = paths[0]
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(paths[0]);
        self.open_path(target)
    }

    /// Moves `paths` to the freedesktop trash using `gio trash` (never `rm`).
    pub fn trash_paths(&self, paths: &[&Path]) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let status = Command::new(&self.gio_program)
            .arg("trash")
            .arg("--")
            .args(paths)
            .stdin(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("gio trash exited with {status}")))
        }
    }

    /// Copies/moves `sources` into directory `destination`.
    pub fn transfer_paths(
        &self,
        sources: &[&Path],
        destination: &Path,
        move_paths: bool,
        policy: ConflictPolicy,
        cancel: &CancelToken,
        mut progress: impl FnMut(&Path, u64),
    ) -> io::Result<TransferOutcome> {
        let dest_meta = fs::metadata(destination)?;
        if !dest_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination is not a directory",
            ));
        }
        let mut outcome = TransferOutcome::default();
        for source in sources {
            if cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let Some(name) = source.file_name() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "source has no file name",
                ));
            };
            let mut target = destination.join(name);
            if target == **source {
                outcome.skipped.push((*source).to_path_buf());
                continue;
            }
            if target.starts_with(*source) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot copy/move a directory into itself",
                ));
            }
            if fs::symlink_metadata(&target).is_ok() {
                match policy {
                    ConflictPolicy::Error => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!(
                                "target exists: {}",
                                escape_display(target.as_os_str().as_bytes())
                            ),
                        ));
                    }
                    ConflictPolicy::Skip => {
                        outcome.skipped.push((*source).to_path_buf());
                        continue;
                    }
                    ConflictPolicy::Replace => {
                        remove_any(&target)?;
                    }
                    ConflictPolicy::Rename => {
                        target = unique_target(destination, name);
                    }
                }
            }
            if move_paths {
                match fs::rename(source, &target) {
                    Ok(()) => {}
                    Err(err) if is_cross_device(&err) => {
                        let bytes = copy_entry(source, &target, cancel, &mut progress)?;
                        outcome.bytes_copied += bytes;
                        remove_any(source)?;
                    }
                    Err(err) => return Err(err),
                }
                outcome.copied.push(target);
            } else {
                let bytes = copy_entry(source, &target, cancel, &mut progress)?;
                outcome.bytes_copied += bytes;
                outcome.copied.push(target);
            }
            if cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
        }
        Ok(outcome)
    }

    /// Renames a path within its parent directory (raw byte name validation).
    pub fn rename_path(&self, path: &Path, new_name: &[u8]) -> io::Result<PathBuf> {
        validate_file_name(new_name)?;
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
        })?;
        let target = parent.join(OsStr::from_bytes(new_name));
        if fs::symlink_metadata(&target).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "rename target already exists",
            ));
        }
        fs::rename(path, &target)?;
        Ok(target)
    }

    /// Creates a symbolic link at `link_path` pointing at `target`.
    pub fn create_symlink(&self, target: &Path, link_path: &Path) -> io::Result<()> {
        if fs::symlink_metadata(link_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "link path already exists",
            ));
        }
        symlink(target, link_path)
    }

    /// Lists `Open With` applications from XDG `.desktop` files.
    #[must_use]
    pub fn list_open_with(&self, path: &Path) -> Vec<OpenWithApp> {
        let is_dir = fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
        let mime = mime_type_for_path(path, is_dir);
        let mut apps = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for dir in &self.desktop_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let file_path = entry.path();
                if file_path.extension().and_then(OsStr::to_str) != Some("desktop") {
                    continue;
                }
                if let Some(app) = parse_desktop_file(&file_path) {
                    if !seen.insert(app.id.clone()) {
                        continue;
                    }
                    if app_matches_mime(&file_path, &mime) {
                        apps.push(app);
                    }
                }
            }
        }
        apps.sort_by_key(|app| app.name.to_lowercase());
        apps.truncate(30);
        apps
    }

    /// Launches `app` with `path` using argv substitution (no shell).
    pub fn launch_open_with(&self, app: &OpenWithApp, path: &Path) -> io::Result<()> {
        let argv = build_launch_argv(&app.exec, path)?;
        let Some((program, args)) = argv.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "desktop entry has empty Exec",
            ));
        };
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }

    /// Sets an image as desktop wallpaper using available desktop tools.
    pub fn set_wallpaper(&self, path: &Path) -> io::Result<()> {
        let uri = file_uri(path.as_os_str().as_bytes());
        let gdbus = Command::new(&self.gdbus_program)
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
                "--method",
                "org.freedesktop.portal.Wallpaper.SetWallpaper",
            ])
            .arg("")
            .arg(&uri)
            .arg("{}")
            .status();
        if gdbus.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        let gsettings = Command::new("gsettings")
            .args(["set", "org.gnome.desktop.background", "picture-uri"])
            .arg(&uri)
            .status();
        if gsettings.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        let plasma = Command::new("plasma-apply-wallpaperimage")
            .arg(path)
            .status();
        if plasma.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no supported wallpaper backend found",
        ))
    }

    /// Prints a file via `lp` when available.
    pub fn print_file(&self, path: &Path) -> io::Result<()> {
        let status = Command::new(&self.lp_program)
            .arg("--")
            .arg(path)
            .stdin(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("lp exited with {status}")))
        }
    }

    /// Opens a terminal emulator in `dir` when one is installed.
    pub fn open_terminal(&self, dir: &Path) -> io::Result<()> {
        for program in ["x-terminal-emulator", "konsole", "gnome-terminal"] {
            if !find_program(program) {
                continue;
            }
            let mut command = Command::new(program);
            if program == "gnome-terminal" {
                command.arg("--working-directory").arg(dir);
            } else if program == "konsole" {
                command.arg("--workdir").arg(dir);
            } else {
                command.current_dir(dir);
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if command.spawn().is_ok() {
                return Ok(());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no terminal emulator found",
        ))
    }
}

fn is_cross_device(err: &io::Error) -> bool {
    // Linux EXDEV = 18; std exposes ErrorKind::CrossesDevices on newer Rust.
    err.raw_os_error() == Some(18)
}

fn remove_any(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn unique_target(dir: &Path, name: &OsStr) -> PathBuf {
    let bytes = name.as_bytes();
    let (stem, ext) = match bytes.iter().rposition(|&b| b == b'.') {
        Some(pos) if pos > 0 => (&bytes[..pos], &bytes[pos..]),
        _ => (bytes, &b""[..]),
    };
    for n in 2..10_000u32 {
        let mut candidate = stem.to_vec();
        candidate.extend_from_slice(format!(" ({n})").as_bytes());
        candidate.extend_from_slice(ext);
        let path = dir.join(OsString::from_vec(candidate));
        if fs::symlink_metadata(&path).is_err() {
            return path;
        }
    }
    dir.join(OsString::from_vec({
        let mut v = stem.to_vec();
        v.extend_from_slice(b" (copy)");
        v.extend_from_slice(ext);
        v
    }))
}

fn copy_entry(
    source: &Path,
    target: &Path,
    cancel: &CancelToken,
    progress: &mut impl FnMut(&Path, u64),
) -> io::Result<u64> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let meta = fs::symlink_metadata(source)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let link = fs::read_link(source)?;
        symlink(link, target)?;
        return Ok(0);
    }
    if ft.is_dir() {
        fs::create_dir(target)?;
        let mut bytes = 0u64;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let child_target = target.join(entry.file_name());
            bytes += copy_entry(&entry.path(), &child_target, cancel, progress)?;
        }
        fs::set_permissions(
            target,
            fs::Permissions::from_mode(meta.permissions().mode() & 0o7777),
        )?;
        return Ok(bytes);
    }
    let mut src_file = fs::File::open(source)?;
    let mut dst_file = fs::File::create(target)?;
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let read = src_file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        dst_file.write_all(&buf[..read])?;
        total += read as u64;
        progress(target, read as u64);
    }
    dst_file.flush()?;
    fs::set_permissions(
        target,
        fs::Permissions::from_mode(meta.permissions().mode() & 0o7777),
    )?;
    Ok(total)
}

/// Validates a raw Linux filename (single component).
pub fn validate_file_name(name: &[u8]) -> io::Result<()> {
    if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file name",
        ));
    }
    if name == b"." || name == b".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved file name",
        ));
    }
    Ok(())
}

/// Converts raw path bytes into a `file://` URI with percent-encoding.
#[must_use]
pub fn file_uri(path_bytes: &[u8]) -> String {
    let mut out = String::from("file://");
    for &byte in path_bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Splits a desktop Entry `Exec` value into argv tokens (double-quote rules).
#[must_use]
pub fn split_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut has_token = false;
    for ch in exec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        args.push(current);
    }
    args
}

fn parse_desktop_file(path: &Path) -> Option<OpenWithApp> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = None;
    let mut exec = None;
    let mut no_display = false;
    let mut hidden = false;
    let mut kind = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "Name" => name = Some(value.to_owned()),
            "Exec" => exec = Some(split_exec(value)),
            "NoDisplay" => no_display = value == "true",
            "Hidden" => hidden = value == "true",
            "Type" => kind = Some(value.to_owned()),
            _ => {}
        }
    }
    if no_display || hidden || kind.as_deref().is_some_and(|k| k != "Application") {
        return None;
    }
    let exec = exec?;
    if exec.is_empty() {
        return None;
    }
    let id = path.file_name()?.to_string_lossy().into_owned();
    let name = name.unwrap_or_else(|| id.clone());
    Some(OpenWithApp {
        id,
        name,
        exec,
        desktop_file: path.to_path_buf(),
    })
}

fn app_matches_mime(desktop_file: &Path, mime: &str) -> bool {
    let Ok(text) = fs::read_to_string(desktop_file) else {
        return false;
    };
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_entry && let Some(value) = line.strip_prefix("MimeType=") {
            return value
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|candidate| {
                    if candidate == mime || candidate == "all/all" || candidate == "*/*" {
                        return true;
                    }
                    if let Some(prefix) = candidate.strip_suffix("/*") {
                        return mime.starts_with(&format!("{prefix}/"));
                    }
                    false
                });
        }
    }
    false
}

/// Maps a path to an approximate MIME type for Open With matching.
#[must_use]
pub fn mime_type_for_path(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "inode/directory".to_owned();
    }
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "tiff" | "avif" => {
            format!("image/{}", if ext == "jpg" { "jpeg" } else { ext.as_str() })
        }
        "pdf" => "application/pdf".to_owned(),
        "txt" | "md" | "log" | "csv" => "text/plain".to_owned(),
        "html" | "htm" => "text/html".to_owned(),
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" => "audio/mpeg".to_owned(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video/mp4".to_owned(),
        _ => "application/octet-stream".to_owned(),
    }
}

/// Builds launch argv from a desktop Exec template and target path.
pub fn build_launch_argv(exec: &[String], path: &Path) -> io::Result<Vec<OsString>> {
    if exec.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty Exec"));
    }
    let path_os = path.as_os_str();
    let mut out: Vec<OsString> = Vec::with_capacity(exec.len());
    let mut inserted_path = false;
    for token in exec {
        if token == "%i" || token == "%c" || token == "%k" {
            continue;
        }
        if matches!(token.as_str(), "%f" | "%F" | "%u" | "%U") {
            out.push(path_os.to_os_string());
            inserted_path = true;
            continue;
        }
        let mut replaced = String::new();
        let mut had_path_code = false;
        let mut chars = token.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                match chars.peek().copied() {
                    Some('%') => {
                        chars.next();
                        replaced.push('%');
                    }
                    Some('f' | 'F' | 'u' | 'U') => {
                        chars.next();
                        replaced.push_str(&path.to_string_lossy());
                        had_path_code = true;
                        inserted_path = true;
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => replaced.push('%'),
                }
            } else {
                replaced.push(ch);
            }
        }
        if had_path_code && replaced.is_empty() {
            continue;
        }
        out.push(OsString::from(replaced));
    }
    let program = out
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty Exec program"))?;
    if program.to_string_lossy().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty Exec program",
        ));
    }
    if !inserted_path {
        out.push(path_os.to_os_string());
    }
    Ok(out)
}

/// Desktop entry contents shared by autostart/application/desktop launchers.
#[must_use]
pub fn desktop_entry_contents(exec: &str, extra: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=LeapSearch\nComment=Fast local filename and path search\nExec={exec}\nIcon=dev.leapsearch\nTerminal=false\nStartupWMClass=dev.leapsearch\nCategories=Utility;FileTools;\nStartupNotify=true\n{extra}"
    )
}

fn write_private_file(path: &Path, contents: &str, executable: bool) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mode = if executable { 0o700 } else { 0o600 };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Creates or removes the XDG autostart entry.
pub fn set_autostart(config_home: &Path, exec: &str, enabled: bool) -> io::Result<PathBuf> {
    let path = config_home.join("autostart/leapsearch.desktop");
    if enabled {
        write_private_file(
            &path,
            &desktop_entry_contents(exec, "X-GNOME-Autostart-enabled=true\n"),
            false,
        )?;
    } else if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(path)
}

/// Creates an application menu launcher and optionally a desktop launcher.
pub fn install_launchers(
    data_home: &Path,
    desktop_dir: Option<&Path>,
    exec: &str,
    application_menu: bool,
    desktop_shortcut: bool,
) -> io::Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    let contents = desktop_entry_contents(exec, "");
    if application_menu {
        let path = data_home.join("applications/leapsearch.desktop");
        write_private_file(&path, &contents, false)?;
        written.push(path);
    }
    if desktop_shortcut {
        let dir = desktop_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_home.join("../Desktop"));
        let path = dir.join("leapsearch.desktop");
        write_private_file(&path, &contents, true)?;
        written.push(path);
    }
    Ok(written)
}

/// Quotes one argv token for generated `/bin/sh` scripts when needed.
fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._+-=".contains(&byte))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Paths used by the optional folder-only search context-menu entries.
#[must_use]
pub fn search_folder_context_menu_paths(data_home: &Path) -> [PathBuf; 2] {
    [
        data_home.join("kio/servicemenus/leapsearch-folder.desktop"),
        data_home.join("nautilus/scripts/Search Folder in LeapSearch"),
    ]
}

/// Writes optional per-user file-manager context-menu integrations.
///
/// Dolphin service menu and Nautilus script are generated user-privately;
/// unsupported file managers simply never read these files.
pub fn install_file_manager_integration(data_home: &Path, exec: &str) -> io::Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    let dolphin = data_home.join("kio/servicemenus/leapsearch.desktop");
    let service_menu = format!(
        "[Desktop Entry]\nType=Service\nServiceTypes=KonqPopupMenu/Plugin\nMimeType=all/all;\nActions=OpenInLeapsearch;\nX-KDE-Priority=TopLevel\n\n[Desktop Action OpenInLeapsearch]\nName=Search in LeapSearch\nExec={exec} --search-path %f\n"
    );
    write_private_file(&dolphin, &service_menu, false)?;
    written.push(dolphin);

    let nautilus = data_home.join("nautilus/scripts/Search in LeapSearch");
    let script = format!(
        "#!/bin/sh\nexec {} --search-path \"$1\"\n",
        shell_quote(exec)
    );
    write_private_file(&nautilus, &script, true)?;
    written.push(nautilus);
    Ok(written)
}

/// Writes optional folder-only search entries for file-manager context menus.
///
/// Dolphin's service menu is restricted to directories; Nautilus scripts have
/// no menu-level MIME filter, so the generated script exits unless the first
/// selected path is a directory. The entry launches LeapSearch with the folder
/// path as its initial path-scoped query.
pub fn install_search_folder_context_menu(
    data_home: &Path,
    exec: &str,
) -> io::Result<Vec<PathBuf>> {
    let paths = search_folder_context_menu_paths(data_home);
    let dolphin = format!(
        "[Desktop Entry]\nType=Service\nServiceTypes=KonqPopupMenu/Plugin\nMimeType=inode/directory;\nActions=SearchFolderInLeapsearch;\nX-KDE-Priority=TopLevel\n\n[Desktop Action SearchFolderInLeapsearch]\nName=Search Folder in LeapSearch\nExec={exec} --search-path %f\n"
    );
    write_private_file(&paths[0], &dolphin, false)?;

    let script = format!(
        "#!/bin/sh\npath=\"$1\"\nif [ -z \"$path\" ] && [ -n \"$NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\" ]; then\n  path=\"$(printf '%s\\n' \"$NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\" | head -n 1)\"\nfi\n[ -d \"$path\" ] || exit 0\nexec {} --search-path \"$path\"\n",
        shell_quote(exec)
    );
    write_private_file(&paths[1], &script, true)?;
    Ok(paths.to_vec())
}

/// Removes generated folder context-menu entries without touching other files.
pub fn uninstall_search_folder_context_menu(data_home: &Path) -> io::Result<()> {
    for path in search_folder_context_menu_paths(data_home) {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Builds human-readable metadata lines for the Properties dialog.
///
/// Runs off the UI thread; raw paths are used so non-UTF-8 names work.
pub fn describe_file_properties(path: &Path) -> io::Result<Vec<String>> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::symlink_metadata(path)?;
    let bytes = path.as_os_str().as_bytes();
    let kind = if meta.file_type().is_symlink() {
        "Symbolic link"
    } else if meta.is_dir() {
        "Directory"
    } else if meta.is_file() {
        "Regular file"
    } else {
        "Special file"
    };
    let mode = meta.mode();
    let perms = format!(
        "{}{}{}{}{}{}{}{}{}",
        if mode & 0o400 != 0 { 'r' } else { '-' },
        if mode & 0o200 != 0 { 'w' } else { '-' },
        if mode & 0o100 != 0 { 'x' } else { '-' },
        if mode & 0o040 != 0 { 'r' } else { '-' },
        if mode & 0o020 != 0 { 'w' } else { '-' },
        if mode & 0o010 != 0 { 'x' } else { '-' },
        if mode & 0o004 != 0 { 'r' } else { '-' },
        if mode & 0o002 != 0 { 'w' } else { '-' },
        if mode & 0o001 != 0 { 'x' } else { '-' },
    );
    let mut lines = vec![
        format!("Path: {}", escape_display(bytes)),
        format!("Kind: {kind}"),
        format!("Size: {} bytes", meta.size()),
        format!("Mode: {:04o} ({perms})", mode & 0o7777),
        format!("Owner: uid {} · gid {}", meta.uid(), meta.gid()),
        format!("Modified: {}.{:09}", meta.mtime(), meta.mtime_nsec()),
        format!("Changed: {}.{:09}", meta.ctime(), meta.ctime_nsec()),
        format!("Accessed: {}.{:09}", meta.atime(), meta.atime_nsec()),
        format!(
            "Device: {}:{} · inode {}",
            major(meta.dev()),
            minor(meta.dev()),
            meta.ino()
        ),
    ];
    if meta.file_type().is_symlink()
        && let Ok(target) = fs::read_link(path)
    {
        lines.push(format!(
            "Link target: {}",
            escape_display(target.as_os_str().as_bytes())
        ));
    }
    Ok(lines)
}

fn major(dev: u64) -> u64 {
    ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)
}

fn minor(dev: u64) -> u64 {
    (dev & 0xff) | ((dev >> 12) & !0xff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_encoding_handles_spaces_and_invalid_utf8() {
        assert_eq!(file_uri(b"/tmp/a b"), "file:///tmp/a%20b");
        assert_eq!(file_uri(b"/tmp/a\xff"), "file:///tmp/a%FF");
    }

    #[test]
    fn transfer_copy_move_conflict_and_symlinks_preserve_raw_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dest = temp.path().join("dest");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("dir/b.txt"), b"nested").unwrap();
        symlink("a.txt", src.join("link")).unwrap();
        let desktop = LinuxDesktop::default();
        let cancel = CancelToken::new();
        let outcome = desktop
            .transfer_paths(
                &[src.as_path()],
                &dest,
                false,
                ConflictPolicy::Error,
                &cancel,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(outcome.bytes_copied, 11);
        assert_eq!(fs::read(dest.join("src/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dest.join("src/dir/b.txt")).unwrap(), b"nested");
        assert_eq!(
            fs::read_link(dest.join("src/link")).unwrap(),
            PathBuf::from("a.txt")
        );

        // Conflict handling: skip, rename and replace.
        let skipped = desktop
            .transfer_paths(
                &[src.as_path()],
                &dest,
                false,
                ConflictPolicy::Skip,
                &cancel,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(skipped.skipped.len(), 1);
        let renamed = desktop
            .transfer_paths(
                &[src.as_path()],
                &dest,
                false,
                ConflictPolicy::Rename,
                &cancel,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(renamed.copied[0], dest.join("src (2)"));
        let replaced = desktop
            .transfer_paths(
                &[src.as_path()],
                &dest,
                false,
                ConflictPolicy::Replace,
                &cancel,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(replaced.copied[0], dest.join("src"));

        // Move via rename.
        let moved = temp.path().join("moved");
        fs::create_dir(&moved).unwrap();
        desktop
            .transfer_paths(
                &[src.as_path()],
                &moved,
                true,
                ConflictPolicy::Error,
                &cancel,
                |_, _| {},
            )
            .unwrap();
        assert!(!src.exists());
        assert!(moved.join("src/a.txt").exists());
    }

    #[test]
    fn rename_validates_raw_names_and_rejects_existing_target() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("old");
        fs::write(&file, b"x").unwrap();
        let desktop = LinuxDesktop::default();
        assert!(desktop.rename_path(&file, b"").is_err());
        assert!(desktop.rename_path(&file, b"a/b").is_err());
        assert!(desktop.rename_path(&file, b"..").is_err());
        let target = desktop.rename_path(&file, b"new\xffname").unwrap();
        assert_eq!(target.file_name().unwrap().as_bytes(), b"new\xffname");
        assert_eq!(target.parent().unwrap(), temp.path());
        assert!(target.exists());
        fs::write(temp.path().join("other"), b"y").unwrap();
        assert!(desktop.rename_path(&target, b"other").is_err());
    }

    #[test]
    fn desktop_entries_are_parsed_and_launch_argv_built_safely() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("applications");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("photo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Photo Viewer\nExec=viewer --open \"%f\" %U\nMimeType=image/png;image/jpeg;\n",
        )
        .unwrap();
        fs::write(
            dir.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=x %f\nMimeType=image/png;\nNoDisplay=true\n",
        )
        .unwrap();
        fs::write(
            dir.join("other.desktop"),
            "[Desktop Entry]\nType=Application\nName=Text\nExec=text %f\nMimeType=text/plain;\n",
        )
        .unwrap();
        let desktop = LinuxDesktop {
            desktop_dirs: vec![dir],
            ..LinuxDesktop::default()
        };
        let image = temp.path().join("pic.png");
        fs::write(&image, b"png").unwrap();
        let apps = desktop.list_open_with(&image);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "Photo Viewer");
        let argv = build_launch_argv(&apps[0].exec, &image).unwrap();
        assert_eq!(
            argv,
            vec![
                OsString::from("viewer"),
                OsString::from("--open"),
                image.as_os_str().to_os_string(),
                image.as_os_str().to_os_string()
            ]
        );
    }

    #[test]
    fn desktop_files_and_autostart_are_written_privately() {
        let temp = tempfile::tempdir().unwrap();
        let config_home = temp.path().join("config");
        let entry = set_autostart(&config_home, "leapsearch-ui", true).unwrap();
        assert!(entry.exists());
        assert_eq!(
            fs::metadata(&entry).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            fs::read_to_string(&entry)
                .unwrap()
                .contains("Exec=leapsearch-ui")
        );
        set_autostart(&config_home, "leapsearch-ui", false).unwrap();
        assert!(!entry.exists());

        let data_home = temp.path().join("data");
        let desktop_dir = temp.path().join("desktop");
        let written =
            install_launchers(&data_home, Some(&desktop_dir), "leapsearch-ui", true, true).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(
            fs::metadata(&written[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&written[1]).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let menu_contents = fs::read_to_string(&written[0]).unwrap();
        assert!(menu_contents.contains("Name=LeapSearch\n"));
        assert!(menu_contents.contains("Icon=dev.leapsearch\n"));
        assert!(menu_contents.contains("StartupWMClass=dev.leapsearch\n"));

        let integration = install_file_manager_integration(&data_home, "leapsearch-ui").unwrap();
        assert_eq!(integration.len(), 2);
        let dolphin = fs::read_to_string(&integration[0]).unwrap();
        assert!(dolphin.contains("KonqPopupMenu"));
        assert!(dolphin.contains("\nExec=leapsearch-ui --search-path %f\n"));
        assert_eq!(dolphin.matches("%f").count(), 1);
        let nautilus = fs::read_to_string(&integration[1]).unwrap();
        assert!(nautilus.contains("exec leapsearch-ui --search-path \"$1\""));
        assert!(!nautilus.contains("%f"));
        assert_eq!(
            fs::metadata(&integration[1]).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Folder-only context menu entry is independent and removed cleanly.
        let folder = install_search_folder_context_menu(&data_home, "leapsearch-ui").unwrap();
        assert_eq!(folder.len(), 2);
        assert_eq!(
            folder[0],
            data_home.join("kio/servicemenus/leapsearch-folder.desktop")
        );
        assert_eq!(
            folder[1],
            data_home.join("nautilus/scripts/Search Folder in LeapSearch")
        );
        let folder_dolphin = fs::read_to_string(&folder[0]).unwrap();
        assert!(folder_dolphin.contains("MimeType=inode/directory;"));
        assert!(folder_dolphin.contains("Name=Search Folder in LeapSearch"));
        assert!(folder_dolphin.contains("\nExec=leapsearch-ui --search-path %f\n"));
        assert_eq!(folder_dolphin.matches("%f").count(), 1);
        let folder_nautilus = fs::read_to_string(&folder[1]).unwrap();
        assert!(folder_nautilus.contains("[ -d \"$path\" ] || exit 0"));
        assert!(folder_nautilus.contains("exec leapsearch-ui --search-path \"$path\""));
        assert!(!folder_nautilus.contains("%f"));
        assert_eq!(
            fs::metadata(&folder[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&folder[1]).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // General integration remains intact when folder entries are removed.
        uninstall_search_folder_context_menu(&data_home).unwrap();
        assert!(!folder[0].exists());
        assert!(!folder[1].exists());
        assert!(integration[0].exists());
        assert!(integration[1].exists());
        // Uninstall is idempotent when already absent.
        uninstall_search_folder_context_menu(&data_home).unwrap();
    }

    #[test]
    fn exec_substitution_handles_quotes_and_percent_codes() {
        assert_eq!(
            split_exec(r#"app --flag "two words" \%f %%"#),
            vec!["app", "--flag", "two words", "%f", "%%"]
        );
        let argv = build_launch_argv(
            &["app".to_owned(), "--x=%f".to_owned(), "%c".to_owned()],
            Path::new("/tmp/a b"),
        )
        .unwrap();
        assert_eq!(
            argv,
            vec![OsString::from("app"), OsString::from("--x=/tmp/a b")]
        );
    }

    #[test]
    fn symlink_creation_and_trash_adapter_args() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::write(&target, b"x").unwrap();
        let link = temp.path().join("link");
        LinuxDesktop::default()
            .create_symlink(&target, &link)
            .unwrap();
        assert!(link.is_symlink());
        assert!(
            LinuxDesktop::default()
                .create_symlink(&target, &link)
                .is_err()
        );

        // Verify argv-based gio trash invocation with a fake script.
        let args_file = temp.path().join("gio.args");
        let script = temp.path().join("fake-gio");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                args_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let fake = LinuxDesktop {
            gio_program: script.to_string_lossy().into_owned(),
            ..LinuxDesktop::default()
        };
        fake.trash_paths(&[target.as_path()]).unwrap();
        let recorded = fs::read_to_string(args_file).unwrap();
        assert!(recorded.lines().any(|line| line == "trash"), "{recorded}");
        assert!(recorded.lines().any(|line| line == "--"), "{recorded}");
        assert!(
            recorded
                .lines()
                .any(|line| line == target.to_string_lossy()),
            "{recorded}"
        );
    }
}

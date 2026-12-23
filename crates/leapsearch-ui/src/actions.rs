//! File actions on search results.
//!
//! Paths are passed to the desktop as raw OS strings; they are never
//! interpolated into a shell command.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::Command;

/// Opens `path` with the desktop's default application.
pub fn open_path(path: &Path) -> std::io::Result<()> {
    Command::new("xdg-open").arg(path).spawn()?;
    Ok(())
}

/// Reveals `path` in the file manager (falls back to its parent directory).
pub fn reveal_path(path: &Path) -> std::io::Result<()> {
    let target = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    Command::new("xdg-open").arg(target).spawn()?;
    Ok(())
}

/// Opens raw path bytes (including non-UTF-8 paths) without a shell.
pub fn open_bytes(bytes: &[u8]) -> std::io::Result<()> {
    open_path(Path::new(OsStr::from_bytes(bytes)))
}

/// Reveals raw path bytes in the file manager without a shell.
pub fn reveal_bytes(bytes: &[u8]) -> std::io::Result<()> {
    reveal_path(Path::new(OsStr::from_bytes(bytes)))
}

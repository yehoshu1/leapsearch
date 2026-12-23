//! Iterative fd-relative directory traversal.
//!
//! The scanner walks a root using `statx`/`openat` relative to open directory
//! descriptors and produces a flat pre-order [`ScannedRoot`]. It never recurses
//! on the call stack; an explicit stack of open directory frames bounds open
//! file descriptors by the traversal depth.

use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use leapsearch_types::{CancelToken, FileKind, ScanStats, ScannedEntry, ScannedRoot, ValidField};
use rustix::fs::{Dir, Mode, OFlags, open, openat};
use rustix::io::Errno;

use crate::exclude::ExclusionSet;
use crate::statx::stat_entry;

/// Policy and limits for one root scan.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Descend into directories on other devices/mounts. Defaults to `false`.
    pub cross_mounts: bool,
    /// Reserved policy flag: v1.0 never recursively follows symlinked
    /// directories even when this is `true`. Symlinks are always indexed as
    /// entries.
    pub follow_symlinks: bool,
    /// Include dot-prefixed entries. Defaults to `true`.
    pub include_hidden: bool,
    /// Exclusion patterns evaluated against full absolute path bytes before
    /// stat'ing or descending. Defaults to empty.
    pub exclusions: ExclusionSet,
    /// Maximum directory depth to descend. The root is depth 0; child
    /// directories encountered at depth `>= max_depth` are indexed but marked
    /// incomplete and not descended into. Defaults to 256.
    pub max_depth: usize,
    /// When non-empty, regular files must match every configured name-pattern
    /// set (global and per-root include lists are intersected).
    pub include_only_files: Vec<ExclusionSet>,
    /// Regular files whose names match any pattern here are skipped.
    pub exclude_files: ExclusionSet,
}

impl ScanOptions {
    /// Returns whether a directory entry name/kind passes the optional
    /// per-file include/exclude name patterns.
    #[must_use]
    pub fn name_allowed(&self, name: &[u8], kind: FileKind) -> bool {
        if kind != FileKind::File {
            return true;
        }
        if !self.exclude_files.is_empty() && self.exclude_files.is_excluded(name) {
            return false;
        }
        self.include_only_files
            .iter()
            .all(|set| set.is_empty() || set.is_excluded(name))
    }
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            cross_mounts: false,
            follow_symlinks: false,
            include_hidden: true,
            exclusions: ExclusionSet::default(),
            max_depth: 256,
            include_only_files: Vec::new(),
            exclude_files: ExclusionSet::default(),
        }
    }
}

struct Frame {
    dir: Dir,
    parent: Option<usize>,
    depth: usize,
    abs_path: Vec<u8>,
}

/// Scans `root` iteratively, producing a flat pre-order [`ScannedRoot`].
///
/// The root is opened following a symlink at the root path itself (so a root
/// may be a symlink to a directory); entries below it are never followed.
/// Failure to open, stat or start reading the root returns an `Err`. Errors on
/// descendants are recorded in [`ScanStats::errors`] and mark the affected
/// entry `incomplete` instead of aborting the scan.
///
/// `stats.dirs_visited` counts directories whose entries were opened for
/// reading, including the root directory (so it starts at 1 once the root is
/// open).
///
/// `progress` is called once before traversal starts and after each directory
/// finishes (including when traversal stops early because of cancellation).
/// Cancellation is checked before every directory entry; a cancelled scan
/// returns the entries and statistics collected so far with
/// [`ScannedRoot::cancelled`] set.
pub fn scan_root(
    root: &Path,
    options: &ScanOptions,
    progress: &mut dyn FnMut(&ScanStats),
    cancel: &CancelToken,
) -> io::Result<ScannedRoot> {
    let root_bytes = root.as_os_str().as_bytes().to_vec();
    let root_fd = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let root_meta = stat_entry(&root_fd, c".")?;
    let root_dir = Dir::new(root_fd)?;

    let mut scanned = ScannedRoot {
        path: root_bytes.clone(),
        root_meta,
        entries: Vec::new(),
        stats: ScanStats {
            dirs_visited: 1,
            ..ScanStats::default()
        },
        cancelled: false,
    };

    progress(&scanned.stats);
    if cancel.is_cancelled() {
        scanned.cancelled = true;
        return Ok(scanned);
    }

    let root_mount_id = root_meta
        .has(ValidField::MOUNT_ID)
        .then_some(root_meta.mount_id);

    let mut stack = vec![Frame {
        dir: root_dir,
        parent: None,
        depth: 0,
        abs_path: root_bytes,
    }];

    loop {
        if cancel.is_cancelled() {
            scanned.cancelled = true;
            break;
        }
        let Some(top) = stack.last() else {
            break;
        };
        let parent = top.parent;
        let depth = top.depth;

        let next = stack.last_mut().expect("stack has a top frame").dir.read();
        let dir_entry = match next {
            Some(Ok(entry)) => entry,
            Some(Err(err)) => {
                if parent.is_none() {
                    return Err(err.into());
                }
                stack.pop();
                scanned.stats.errors += 1;
                if let Some(index) = parent {
                    scanned.entries[index].incomplete = true;
                }
                progress(&scanned.stats);
                if cancel.is_cancelled() {
                    scanned.cancelled = true;
                    break;
                }
                continue;
            }
            None => {
                stack.pop();
                progress(&scanned.stats);
                if cancel.is_cancelled() {
                    scanned.cancelled = true;
                    break;
                }
                continue;
            }
        };

        let name_c = dir_entry.file_name();
        let name_bytes = name_c.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let name = name_bytes.to_vec();

        let abs_path = {
            let frame = stack.last().expect("stack has a top frame");
            join_child(&frame.abs_path, &name)
        };

        scanned.stats.entries_seen += 1;

        if name.starts_with(b".") && !options.include_hidden {
            scanned.stats.hidden_skipped += 1;
            continue;
        }
        if options.exclusions.is_excluded(&abs_path) {
            scanned.stats.skipped_excluded += 1;
            continue;
        }

        let stat_result = {
            let frame = stack.last().expect("stack has a top frame");
            match frame.dir.fd() {
                Ok(dir_fd) => stat_entry(dir_fd, name_c),
                Err(err) => Err(err.into()),
            }
        };
        let meta = match stat_result {
            Ok(meta) => meta,
            Err(err) => {
                if !is_race_error(&err) {
                    scanned.stats.errors += 1;
                }
                continue;
            }
        };

        let kind = meta.kind;
        if !options.name_allowed(&name, kind) {
            scanned.stats.skipped_excluded += 1;
            continue;
        }
        let entry_index = scanned.entries.len();
        scanned.entries.push(ScannedEntry {
            name,
            parent,
            meta,
            incomplete: false,
        });

        match kind {
            FileKind::Symlink => {
                scanned.stats.symlinks += 1;
            }
            FileKind::Dir => {
                if depth >= options.max_depth {
                    scanned.entries[entry_index].incomplete = true;
                    continue;
                }
                let child_mount_id = meta.has(ValidField::MOUNT_ID).then_some(meta.mount_id);
                if !options.cross_mounts
                    && crosses_mount(root_meta.dev, root_mount_id, meta.dev, child_mount_id)
                {
                    scanned.entries[entry_index].incomplete = true;
                    scanned.stats.skipped_mounts += 1;
                    continue;
                }

                let open_result = {
                    let frame = stack.last().expect("stack has a top frame");
                    match frame.dir.fd() {
                        Ok(dir_fd) => openat(
                            dir_fd,
                            name_c,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                            Mode::empty(),
                        ),
                        Err(err) => Err(err),
                    }
                };
                let child_fd = match open_result {
                    Ok(fd) => fd,
                    Err(_) => {
                        scanned.entries[entry_index].incomplete = true;
                        scanned.stats.errors += 1;
                        continue;
                    }
                };
                match Dir::new(child_fd) {
                    Ok(dir) => {
                        scanned.stats.dirs_visited += 1;
                        stack.push(Frame {
                            dir,
                            parent: Some(entry_index),
                            depth: depth + 1,
                            abs_path,
                        });
                    }
                    Err(_) => {
                        scanned.entries[entry_index].incomplete = true;
                        scanned.stats.errors += 1;
                    }
                }
            }
            FileKind::File | FileKind::Other => {}
        }
    }

    Ok(scanned)
}

/// Returns whether a child directory crosses a mount boundary relative to the
/// scan root.
///
/// A different device always crosses. When both sides report a mount ID, a
/// different mount ID also crosses (for example a bind mount on the same
/// device). If either mount ID is unknown, only the device is compared.
pub(crate) fn crosses_mount(
    root_dev: u64,
    root_mount_id: Option<u64>,
    child_dev: u64,
    child_mount_id: Option<u64>,
) -> bool {
    if root_dev != child_dev {
        return true;
    }
    match (root_mount_id, child_mount_id) {
        (Some(root_id), Some(child_id)) => root_id != child_id,
        _ => false,
    }
}

fn is_race_error(error: &io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    let errno = Errno::from_raw_os_error(code);
    errno == Errno::NOENT || errno == Errno::NOTDIR
}

fn join_child(dir_path: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(dir_path.len() + 1 + name.len());
    path.extend_from_slice(dir_path);
    if !path.ends_with(b"/") {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs::{self, File, Permissions};
    use std::io::Write as _;
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::path::PathBuf;

    use rustix::fs::{major, minor};
    use rustix::process::geteuid;

    use leapsearch_types::dev_from_major_minor;

    fn scan_with(root: &Path, options: &ScanOptions) -> ScannedRoot {
        let token = CancelToken::new();
        let mut progress = |_: &ScanStats| {};
        scan_root(root, options, &mut progress, &token).unwrap()
    }

    fn entry_path(entries: &[ScannedEntry], mut index: usize) -> Vec<u8> {
        let mut parts: Vec<&[u8]> = Vec::new();
        loop {
            let entry = &entries[index];
            parts.push(&entry.name);
            match entry.parent {
                Some(parent) => index = parent,
                None => break,
            }
        }
        parts.reverse();
        let mut out = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(part);
        }
        out
    }

    fn find<'a>(entries: &'a [ScannedEntry], path: &[u8]) -> Option<(usize, &'a ScannedEntry)> {
        entries
            .iter()
            .enumerate()
            .find(|(index, _)| entry_path(entries, *index) == path)
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    #[test]
    fn default_options_match_documented_policy() {
        let options = ScanOptions::default();
        assert!(!options.cross_mounts);
        assert!(!options.follow_symlinks);
        assert!(options.include_hidden);
        assert!(options.exclusions.is_empty());
        assert_eq!(options.max_depth, 256);
    }

    #[test]
    fn nested_tree_counts_parents_and_root_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join("a.txt"), b"12345");
        fs::create_dir(root.join("dir1")).unwrap();
        write_file(&root.join("dir1/b.txt"), b"bb");
        fs::create_dir(root.join("dir1/sub")).unwrap();
        write_file(&root.join("dir1/sub/c.txt"), b"ccc");
        fs::create_dir(root.join("dir2")).unwrap();
        write_file(&root.join("dir2/d.txt"), b"d");

        let scanned = scan_with(root, &ScanOptions::default());

        assert_eq!(scanned.path, root.as_os_str().as_bytes());
        assert_eq!(scanned.root_meta.kind, FileKind::Dir);
        assert!(scanned.root_meta.has(ValidField::KIND));
        assert!(scanned.root_meta.has(ValidField::MODE));
        assert!(!scanned.root_meta.has(ValidField::FS_ID));
        assert_eq!(scanned.root_meta.fs_id, 0);
        let std_root = fs::metadata(root).unwrap();
        assert_eq!(scanned.root_meta.ino, std_root.ino());
        assert_eq!(
            scanned.root_meta.dev,
            dev_from_major_minor(major(std_root.dev()), minor(std_root.dev()))
        );
        assert_ne!(scanned.root_meta.ino, 0);

        assert!(!scanned.cancelled);
        assert_eq!(scanned.stats.dirs_visited, 4);
        assert_eq!(scanned.stats.entries_seen, 7);
        assert_eq!(scanned.stats.errors, 0);
        assert_eq!(scanned.stats.skipped_mounts, 0);
        assert_eq!(scanned.stats.skipped_excluded, 0);
        assert_eq!(scanned.stats.hidden_skipped, 0);
        assert_eq!(scanned.stats.symlinks, 0);
        assert_eq!(scanned.entries.len(), 7);

        for (index, entry) in scanned.entries.iter().enumerate() {
            assert_ne!(entry.name, b".");
            assert_ne!(entry.name, b"..");
            assert!(entry.parent.is_none() || entry.parent < Some(index));
            assert!(!entry.incomplete);
            assert!(entry.meta.has(ValidField::SIZE));
        }

        let (dir1_index, dir1) = find(&scanned.entries, b"dir1").unwrap();
        assert!(dir1.parent.is_none());
        assert_eq!(dir1.meta.kind, FileKind::Dir);

        let (_, b) = find(&scanned.entries, b"dir1/b.txt").unwrap();
        assert_eq!(b.parent, Some(dir1_index));
        assert_eq!(b.meta.kind, FileKind::File);
        assert_eq!(b.meta.size, 2);

        let (sub_index, sub) = find(&scanned.entries, b"dir1/sub").unwrap();
        assert_eq!(sub.parent, Some(dir1_index));
        assert_eq!(sub.meta.kind, FileKind::Dir);

        let (_, c) = find(&scanned.entries, b"dir1/sub/c.txt").unwrap();
        assert_eq!(c.parent, Some(sub_index));
        assert_eq!(c.meta.size, 3);

        assert!(find(&scanned.entries, b"a.txt").is_some());
        assert!(find(&scanned.entries, b"dir2").is_some());
        assert!(find(&scanned.entries, b"dir2/d.txt").is_some());
    }

    #[test]
    fn symlinked_directory_is_indexed_but_never_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        write_file(&root.join("real/x.txt"), b"x");
        symlink("real", root.join("link")).unwrap();

        for follow in [false, true] {
            let options = ScanOptions {
                follow_symlinks: follow,
                ..ScanOptions::default()
            };
            let scanned = scan_with(root, &options);
            assert_eq!(scanned.stats.symlinks, 1);
            assert_eq!(scanned.stats.dirs_visited, 2);
            assert_eq!(scanned.entries.len(), 3);

            let (_, link) = find(&scanned.entries, b"link").unwrap();
            assert_eq!(link.meta.kind, FileKind::Symlink);
            assert!(find(&scanned.entries, b"link/x.txt").is_none());
            assert!(find(&scanned.entries, b"real/x.txt").is_some());
        }
    }

    #[test]
    fn non_utf8_names_are_preserved() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let raw_name = b"bad\xff-name-\x80".to_vec();
        let path = root.join(OsString::from_vec(raw_name.clone()));
        write_file(&path, b"data");

        let scanned = scan_with(root, &ScanOptions::default());
        let entry = scanned
            .entries
            .iter()
            .find(|entry| entry.name == raw_name)
            .expect("non-UTF-8 name is preserved");
        assert_eq!(entry.meta.kind, FileKind::File);
        assert_eq!(entry.meta.size, 4);
    }

    #[test]
    fn hidden_entries_are_skipped_when_policy_disables_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join(".secret"), b"s");
        fs::create_dir(root.join(".hdir")).unwrap();
        write_file(&root.join(".hdir/inside.txt"), b"i");
        write_file(&root.join("visible.txt"), b"v");

        let options = ScanOptions {
            include_hidden: false,
            ..ScanOptions::default()
        };
        let scanned = scan_with(root, &options);
        assert_eq!(scanned.stats.entries_seen, 3);
        assert_eq!(scanned.stats.hidden_skipped, 2);
        assert_eq!(scanned.stats.dirs_visited, 1);
        assert_eq!(scanned.entries.len(), 1);
        assert_eq!(scanned.entries[0].name, b"visible.txt");

        let included = scan_with(root, &ScanOptions::default());
        assert_eq!(included.entries.len(), 4);
        assert!(find(&included.entries, b".hdir/inside.txt").is_some());
        assert_eq!(included.stats.hidden_skipped, 0);
    }

    #[test]
    fn exclusions_skip_whole_subtrees_before_stat() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("skip/nested")).unwrap();
        write_file(&root.join("skip/a.txt"), b"a");
        write_file(&root.join("skip/nested/b.txt"), b"b");
        fs::create_dir_all(root.join("nested/skip")).unwrap();
        write_file(&root.join("nested/skip/c.txt"), b"c");
        write_file(&root.join("keep.txt"), b"k");

        let mut pattern = root.as_os_str().as_bytes().to_vec();
        pattern.extend_from_slice(b"/skip/**");
        let exclusions = ExclusionSet::new(&[pattern], b"").unwrap();
        let options = ScanOptions {
            exclusions,
            ..ScanOptions::default()
        };
        let scanned = scan_with(root, &options);

        assert_eq!(scanned.stats.skipped_excluded, 1);
        assert_eq!(scanned.stats.dirs_visited, 3);
        assert!(find(&scanned.entries, b"skip").is_none());
        assert!(find(&scanned.entries, b"skip/a.txt").is_none());
        assert!(find(&scanned.entries, b"skip/nested/b.txt").is_none());
        assert!(find(&scanned.entries, b"nested/skip/c.txt").is_some());
        assert!(find(&scanned.entries, b"keep.txt").is_some());
    }

    #[test]
    fn cancellation_before_scan_returns_empty_cancelled_result() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("file.txt"), b"x");
        let token = CancelToken::new();
        token.cancel();
        let mut progress = |_: &ScanStats| {};
        let scanned =
            scan_root(tmp.path(), &ScanOptions::default(), &mut progress, &token).unwrap();
        assert!(scanned.cancelled);
        assert!(scanned.entries.is_empty());
        assert_eq!(scanned.stats.entries_seen, 0);
        assert_eq!(scanned.root_meta.kind, FileKind::Dir);
    }

    #[test]
    fn cancellation_in_progress_callback_returns_partial_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("sub1")).unwrap();
        write_file(&root.join("sub1/a.txt"), b"a");
        fs::create_dir(root.join("sub2")).unwrap();
        write_file(&root.join("sub2/b.txt"), b"b");

        let full = scan_with(root, &ScanOptions::default());
        assert_eq!(full.entries.len(), 4);

        let token = CancelToken::new();
        let callback_token = token.clone();
        let mut calls = 0usize;
        let mut progress = |stats: &ScanStats| {
            calls += 1;
            if calls == 2 && stats.entries_seen > 0 {
                callback_token.cancel();
            }
        };
        let scanned = scan_root(root, &ScanOptions::default(), &mut progress, &token).unwrap();

        assert!(scanned.cancelled);
        assert!(!scanned.entries.is_empty());
        assert!(scanned.entries.len() < full.entries.len());
        assert_eq!(calls, 2);
    }

    #[test]
    fn progress_counts_are_monotonic_and_reach_final_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        write_file(&root.join("a/b/c.txt"), b"c");
        write_file(&root.join("top.txt"), b"t");

        let token = CancelToken::new();
        let mut seen: Vec<(u64, u64)> = Vec::new();
        let mut progress = |stats: &ScanStats| {
            seen.push((stats.dirs_visited, stats.entries_seen));
        };
        let scanned = scan_root(root, &ScanOptions::default(), &mut progress, &token).unwrap();

        assert!(seen.len() >= 2);
        assert_eq!(seen[0], (1, 0));
        for pair in seen.windows(2) {
            assert!(pair[1].0 >= pair[0].0);
            assert!(pair[1].1 >= pair[0].1);
        }
        let last = *seen.last().unwrap();
        assert_eq!(
            last,
            (scanned.stats.dirs_visited, scanned.stats.entries_seen)
        );
        assert!(last.1 > seen[0].1);
    }

    #[test]
    fn max_depth_marks_deeper_directories_incomplete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        write_file(&root.join("a/b/c.txt"), b"c");

        let options = ScanOptions {
            max_depth: 1,
            ..ScanOptions::default()
        };
        let scanned = scan_with(root, &options);

        let (_, a) = find(&scanned.entries, b"a").unwrap();
        assert_eq!(a.meta.kind, FileKind::Dir);
        assert!(!a.incomplete);
        let (_, b) = find(&scanned.entries, b"a/b").unwrap();
        assert_eq!(b.meta.kind, FileKind::Dir);
        assert!(b.incomplete);
        assert!(find(&scanned.entries, b"a/b/c.txt").is_none());
        assert_eq!(scanned.stats.dirs_visited, 2);
        assert_eq!(scanned.stats.errors, 0);

        let shallow = ScanOptions {
            max_depth: 0,
            ..ScanOptions::default()
        };
        let scanned = scan_with(root, &shallow);
        assert!(find(&scanned.entries, b"a").unwrap().1.incomplete);
        assert_eq!(scanned.stats.dirs_visited, 1);
    }

    #[test]
    fn unreadable_directory_is_incomplete_and_siblings_continue() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        write_file(&locked.join("secret.txt"), b"s");
        write_file(&root.join("ok.txt"), b"ok");

        fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        let scanned = scan_with(root, &ScanOptions::default());
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();

        let (_, locked_entry) = find(&scanned.entries, b"locked").unwrap();
        assert_eq!(locked_entry.meta.kind, FileKind::Dir);
        assert!(locked_entry.incomplete);
        assert!(scanned.stats.errors >= 1);
        assert!(find(&scanned.entries, b"ok.txt").is_some());
        assert!(find(&scanned.entries, b"locked/secret.txt").is_none());
    }

    #[test]
    fn crosses_mount_detects_device_and_mount_id_boundaries() {
        assert!(!crosses_mount(10, Some(1), 10, Some(1)));
        assert!(crosses_mount(10, Some(1), 11, Some(1)));
        assert!(crosses_mount(10, Some(1), 10, Some(2)));
        assert!(!crosses_mount(10, None, 10, Some(1)));
        assert!(!crosses_mount(10, Some(1), 10, None));
        assert!(!crosses_mount(10, None, 10, None));
        assert!(crosses_mount(10, None, 11, None));
    }

    #[test]
    fn root_trailing_slash_does_not_produce_double_separators() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join("file.txt"), b"x");
        let mut bytes = tmp.path().as_os_str().as_bytes().to_vec();
        bytes.push(b'/');
        let with_slash = PathBuf::from(OsString::from_vec(bytes));
        let scanned = scan_with(&with_slash, &ScanOptions::default());
        assert!(find(&scanned.entries, b"file.txt").is_some());
        assert_eq!(scanned.stats.entries_seen, 1);
    }
}

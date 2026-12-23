//! Off-UI-thread system information helpers for the Options dialog.

use std::path::Path;

use leapsearch_fs::bytes::escape_display;
use leapsearch_fs::mountinfo::{self, MountInfo};

use crate::config::AppConfig;

/// One mounted filesystem row adapted for the Mounts/Filesystems pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountView {
    pub mount_id: u64,
    pub mount_point: String,
    pub mount_point_raw: Vec<u8>,
    pub fs_type: String,
    pub source: String,
    pub device: String,
    pub mount_options: String,
    pub under_root: bool,
    pub monitoring: &'static str,
    pub tier: &'static str,
}

/// Returns all mounts from `/proc/self/mountinfo` as UI-safe rows.
///
/// This performs file I/O and must only be called from a worker thread.
pub fn current_mounts(config: &AppConfig) -> std::io::Result<Vec<MountView>> {
    let mounts = mountinfo::current_mounts()?;
    Ok(mounts
        .into_iter()
        .map(|mount| mount_view(&mount, config))
        .collect())
}

/// Converts one parsed mount to a UI row.
#[must_use]
pub fn mount_view(mount: &MountInfo, config: &AppConfig) -> MountView {
    let mount_point_raw = mount.mount_point.clone();
    let under_root = config.roots.iter().any(|root| {
        let Ok(root_path) = root.raw_path() else {
            return false;
        };
        path_within(&mount_point_raw, &root_path)
    });
    let (tier, monitoring) = classify(&mount.fs_type);
    MountView {
        mount_id: mount.mount_id,
        mount_point: escape_display(&mount.mount_point),
        mount_point_raw,
        fs_type: mount.fs_type.clone(),
        source: escape_display(&mount.source),
        device: format!("{}:{}", mount.major, mount.minor),
        mount_options: mount.mount_options.clone(),
        under_root,
        monitoring,
        tier,
    }
}

/// Whether `path` is equal to or below `root` in raw path terms.
pub fn path_within(path: &[u8], root: &[u8]) -> bool {
    let mut root = root;
    while root.len() > 1 && root.ends_with(b"/") {
        root = &root[..root.len() - 1];
    }
    if path == root {
        return true;
    }
    if !path.starts_with(root) {
        return false;
    }
    matches!(path.get(root.len()), Some(b'/') | None)
}

fn classify(fs_type: &str) -> (&'static str, &'static str) {
    match fs_type {
        "ext2" | "ext3" | "ext4" | "btrfs" | "xfs" | "f2fs" | "zfs" | "jfs" | "reiserfs"
        | "vfat" | "exfat" | "ntfs" | "ntfs3" => ("local", "inotify + reconciliation"),
        "proc" | "sysfs" | "devtmpfs" | "devpts" | "cgroup" | "cgroup2" | "pstore" | "debugfs"
        | "tracefs" | "securityfs" | "bpf" | "autofs" | "mqueue" | "hugetlbfs" | "configfs"
        | "fusectl" | "binfmt_misc" | "nsfs" | "rpc_pipefs" => {
            ("pseudo", "not indexed (pseudo filesystem)")
        }
        "nfs" | "nfs4" | "cifs" | "smb3" | "fuse" | "fuseblk" | "sshfs" | "overlay" | "9p"
        | "vboxsf" | "virtiofs" => ("network/fuse", "reconciliation-only (polling)"),
        _ => ("other", "inotify when supported; reconciliation fallback"),
    }
}

/// Checks whether the current process can write to a directory (off UI thread).
pub fn directory_writable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_dir() && !meta.permissions().readonly())
        .unwrap_or(false)
}

/// Returns the home directory raw bytes from `HOME`.
#[must_use]
pub fn home_bytes() -> Vec<u8> {
    std::env::var_os("HOME")
        .map(|value| {
            use std::os::unix::ffi::OsStrExt as _;
            value.as_bytes().to_vec()
        })
        .unwrap_or_else(|| b"/".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_app_types_test::root;

    mod leapsearch_app_types_test {
        pub use crate::config::RootConfig;

        #[allow(dead_code)]
        pub fn root(path: &[u8]) -> RootConfig {
            RootConfig::from_raw_path(0, path, &[])
        }
    }

    #[test]
    fn classifies_filesystems_and_root_coverage() {
        let mut config = AppConfig::default_with_home(b"/home/alice").unwrap();
        config.roots = vec![root(b"/home/alice")];
        let mount = MountInfo {
            mount_id: 1,
            parent_id: 0,
            major: 8,
            minor: 1,
            root: b"/".to_vec(),
            mount_point: b"/home/alice/sub".to_vec(),
            mount_options: "rw,relatime".to_owned(),
            optional: Vec::new(),
            fs_type: "ext4".to_owned(),
            source: b"/dev/sda1".to_vec(),
            super_options: "rw".to_owned(),
        };
        let view = mount_view(&mount, &config);
        assert!(view.under_root);
        assert_eq!(view.monitoring, "inotify + reconciliation");
        assert_eq!(view.device, "8:1");
        assert!(path_within(b"/home/alice", b"/home/alice"));
        assert!(!path_within(b"/home/alice2", b"/home/alice"));
    }
}

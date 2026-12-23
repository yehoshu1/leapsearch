//! Parser for `/proc/self/mountinfo`.
//!
//! The kernel prints one mount per line:
//!
//! ```text
//! 36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue
//!  ^  ^  ^    ^     ^      ^        ^        ^  ^    ^      ^
//!  |  |  |    |     |      |        |        |  |    |      +-- super options
//!  |  |  |    |     |      |        |        |  |    +--------- mount source
//!  |  |  |    |     |      |        |        |  +-------------- filesystem type
//!  |  |  |    |     |      |        |        +----------------- separator
//!  |  |  |    |     |      |        +-------------------------- optional fields
//!  |  |  |    |     |      +----------------------------------- mount options
//!  |  |  |    |     +------------------------------------------ mount point
//!  |  |  |    +------------------------------------------------ root within fs
//!  |  |  +----------------------------------------------------- device major:minor
//!  |  +-------------------------------------------------------- parent mount ID
//!  +----------------------------------------------------------- mount ID
//! ```
//!
//! Whitespace, tabs, newlines and backslashes inside path fields are printed
//! as octal escapes (`\040`, `\011`, `\012`, `\134`). Paths are kept as raw
//! bytes so non-UTF-8 mount points survive.

use std::fmt;
use std::path::PathBuf;

/// One parsed mount entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    /// Unique mount ID in this mount namespace.
    pub mount_id: u64,
    /// ID of the parent mount.
    pub parent_id: u64,
    /// Device major number.
    pub major: u32,
    /// Device minor number.
    pub minor: u32,
    /// Root of the mount within the filesystem, as raw bytes.
    pub root: Vec<u8>,
    /// Mount point, as raw bytes (after octal-escape decoding).
    pub mount_point: Vec<u8>,
    /// Per-mount VFS options (`rw`, `noatime`, ...).
    pub mount_options: String,
    /// Optional tag fields (`shared:1`, `master:2`, ...), as raw bytes.
    pub optional: Vec<Vec<u8>>,
    /// Filesystem type name (`ext4`, `btrfs`, `proc`, ...).
    pub fs_type: String,
    /// Mount source (device or synthetic name).
    pub source: Vec<u8>,
    /// Filesystem-specific superblock options.
    pub super_options: String,
}

impl MountInfo {
    /// Mount point as a [`PathBuf`], preserving arbitrary bytes.
    #[must_use]
    pub fn mount_point_path(&self) -> PathBuf {
        use std::os::unix::ffi::OsStringExt as _;
        PathBuf::from(std::ffi::OsString::from_vec(self.mount_point.clone()))
    }

    /// Device number as `(major, minor)`.
    #[must_use]
    pub const fn device(&self) -> (u32, u32) {
        (self.major, self.minor)
    }
}

/// Error returned when a mountinfo line cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfoError {
    /// 1-based line number in the input.
    pub line: usize,
    /// Human-readable reason.
    pub reason: &'static str,
}

impl fmt::Display for MountInfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mountinfo line {}: {}", self.line, self.reason)
    }
}

impl std::error::Error for MountInfoError {}

/// Parses a complete mountinfo document.
///
/// Blank lines are ignored. Returns the first parse error.
pub fn parse_mountinfo(content: &[u8]) -> Result<Vec<MountInfo>, MountInfoError> {
    let mut mounts = Vec::new();
    for (idx, line) in content.split(|b| *b == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        mounts.push(parse_line(line, idx + 1)?);
    }
    Ok(mounts)
}

/// Reads and parses the current mount namespace from `/proc/self/mountinfo`.
pub fn current_mounts() -> std::io::Result<Vec<MountInfo>> {
    let content = std::fs::read("/proc/self/mountinfo")?;
    parse_mountinfo(&content).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn parse_line(line: &[u8], line_no: usize) -> Result<MountInfo, MountInfoError> {
    let err = |reason| MountInfoError {
        line: line_no,
        reason,
    };
    let mut fields = line.split(|b| *b == b' ').filter(|f| !f.is_empty());

    let mount_id = parse_u64(
        fields.next().ok_or_else(|| err("missing mount ID"))?,
        line_no,
    )?;
    let parent_id = parse_u64(
        fields.next().ok_or_else(|| err("missing parent ID"))?,
        line_no,
    )?;
    let dev = fields.next().ok_or_else(|| err("missing device"))?;
    let (major, minor) = parse_device(dev, line_no)?;
    let root = fields.next().ok_or_else(|| err("missing root"))?.to_vec();
    let mount_point = unescape_octal(fields.next().ok_or_else(|| err("missing mount point"))?);
    let mount_options = to_lossy(fields.next().ok_or_else(|| err("missing mount options"))?);

    let mut optional = Vec::new();
    let mut fs_type = None;
    let mut source = None;
    let mut super_options = None;
    for field in fields.by_ref() {
        if field == b"-" {
            fs_type = Some(to_lossy(
                fields.next().ok_or_else(|| err("missing fs type"))?,
            ));
            source = Some(
                fields
                    .next()
                    .ok_or_else(|| err("missing mount source"))?
                    .to_vec(),
            );
            super_options = Some(to_lossy(
                fields.next().ok_or_else(|| err("missing super options"))?,
            ));
            if fields.next().is_some() {
                return Err(err("trailing fields after super options"));
            }
            break;
        }
        optional.push(unescape_octal(field));
    }

    Ok(MountInfo {
        mount_id,
        parent_id,
        major,
        minor,
        root,
        mount_point,
        mount_options,
        optional,
        fs_type: fs_type.ok_or_else(|| err("missing '-' separator"))?,
        source: source.unwrap_or_default(),
        super_options: super_options.unwrap_or_default(),
    })
}

fn parse_u64(field: &[u8], line_no: usize) -> Result<u64, MountInfoError> {
    std::str::from_utf8(field)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(MountInfoError {
            line: line_no,
            reason: "invalid integer field",
        })
}

fn parse_device(field: &[u8], line_no: usize) -> Result<(u32, u32), MountInfoError> {
    let err = MountInfoError {
        line: line_no,
        reason: "invalid device major:minor",
    };
    let s = std::str::from_utf8(field).map_err(|_| err.clone())?;
    let (major, minor) = s.split_once(':').ok_or(err.clone())?;
    Ok((
        major.parse::<u32>().map_err(|_| err.clone())?,
        minor.parse::<u32>().map_err(|_| err)?,
    ))
}

fn to_lossy(field: &[u8]) -> String {
    String::from_utf8_lossy(&unescape_octal(field)).into_owned()
}

/// Decodes the kernel's octal escapes for whitespace and backslash.
#[must_use]
pub fn unescape_octal(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\'
            && i + 3 < field.len()
            && field[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value =
                (field[i + 1] - b'0') * 64 + (field[i + 2] - b'0') * 8 + (field[i + 3] - b'0');
            out.push(value);
            i += 4;
        } else {
            out.push(field[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro
23 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:5 - proc proc rw
24 22 0:23 / /sys rw,nosuid,nodev,noexec,relatime shared:6 - sysfs sysfs rw
25 22 0:5 / /dev rw,nosuid shared:2 - devtmpfs udev rw,size=8123456k
26 22 0:24 / /home/me/My\\040Documents rw shared:8 - ext4 /dev/sdb2 rw
27 22 0:25 / /run/user/1000 rw,nosuid,nodev shared:9 - tmpfs tmpfs rw
28 22 8:1 /var/lib/docker /var/lib/docker rw master:3 - ext4 /dev/sda1 rw
29 22 0:26 / /mnt/odd\\134name rw - fuse.sshfs host:/x rw
";

    #[test]
    fn parses_sample_with_escapes_and_optional_fields() {
        let mounts = parse_mountinfo(SAMPLE).expect("valid sample");
        assert_eq!(mounts.len(), 8);

        let root = &mounts[0];
        assert_eq!(root.mount_id, 22);
        assert_eq!(root.parent_id, 1);
        assert_eq!(root.device(), (8, 1));
        assert_eq!(root.fs_type, "ext4");
        assert_eq!(root.mount_point, b"/");
        assert_eq!(root.optional, vec![b"shared:1".to_vec()]);

        let docs = &mounts[4];
        assert_eq!(docs.mount_point, b"/home/me/My Documents");
        assert_eq!(
            docs.mount_point_path(),
            PathBuf::from("/home/me/My Documents")
        );

        let odd = &mounts[7];
        assert_eq!(odd.mount_point, b"/mnt/odd\\name");
        assert_eq!(odd.fs_type, "fuse.sshfs");
        assert_eq!(odd.source, b"host:/x");
    }

    #[test]
    fn blank_lines_are_ignored() {
        let mounts = parse_mountinfo(b"\n\n22 1 8:1 / / rw - ext4 /dev/sda1 rw\n\n").unwrap();
        assert_eq!(mounts.len(), 1);
    }

    #[test]
    fn missing_separator_is_an_error_with_line_number() {
        let err = parse_mountinfo(b"22 1 8:1 / / rw shared:1\n").unwrap_err();
        assert_eq!(err.line, 1);
        assert_eq!(err.reason, "missing '-' separator");
    }

    #[test]
    fn trailing_fields_are_rejected() {
        let err = parse_mountinfo(b"22 1 8:1 / / rw - ext4 /dev/sda1 rw extra\n").unwrap_err();
        assert_eq!(err.reason, "trailing fields after super options");
    }

    #[test]
    fn bad_device_is_rejected() {
        let err = parse_mountinfo(b"22 1 eight / / rw - ext4 /dev/sda1 rw\n").unwrap_err();
        assert_eq!(err.reason, "invalid device major:minor");
    }

    #[test]
    fn unescape_leaves_non_octal_backslashes_alone() {
        assert_eq!(unescape_octal(b"a\\134b"), b"a\\b");
        assert_eq!(unescape_octal(b"a\\04"), b"a\\04");
        assert_eq!(unescape_octal(b"a\\040b"), b"a b");
    }

    #[test]
    fn reads_current_mount_namespace() {
        let mounts = current_mounts().expect("/proc/self/mountinfo is readable in tests");
        assert!(!mounts.is_empty());
        assert!(mounts.iter().any(|m| m.mount_point == b"/"));
    }
}

//! GitHub release update checks and Linux update installation.
//!
//! Network access, checksum verification and package-manager execution all run
//! through argv-based external tools (`curl`, `sha256sum`, `pkexec` and the
//! distribution package manager). Callers run these functions off the UI
//! thread.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

/// GitHub repository that publishes LeapSearch releases.
pub const REPOSITORY: &str = "yehoshu1/leapsearch";
/// Latest stable GitHub release endpoint.
pub const RELEASE_API_URL: &str =
    "https://api.github.com/repos/yehoshu1/leapsearch/releases/latest";
/// Public release page used when automatic installation is not available.
pub const RELEASE_PAGE_URL: &str = "https://github.com/yehoshu1/leapsearch/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/yehoshu1/leapsearch/releases/download/";

/// External commands used by update checks and installations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateTools {
    pub curl_program: String,
    pub sha256sum_program: String,
    pub pkexec_program: String,
    pub api_url: String,
}

impl Default for UpdateTools {
    fn default() -> Self {
        Self {
            curl_program: "curl".to_owned(),
            sha256sum_program: "sha256sum".to_owned(),
            pkexec_program: "pkexec".to_owned(),
            api_url: RELEASE_API_URL.to_owned(),
        }
    }
}

/// One downloadable GitHub release asset.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

/// Parsed GitHub release metadata.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseInfo {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    /// Version text without the tag's leading `v`.
    #[must_use]
    pub fn version(&self) -> &str {
        release_tag_version(&self.tag_name)
            .or_else(|| self.tag_name.trim().strip_prefix('v'))
            .unwrap_or(self.tag_name.trim())
    }
}

/// How this LeapSearch installation is deployed and updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallChannel {
    /// Portable AppImage replaced in place.
    AppImage { path: PathBuf },
    /// Debian/Ubuntu `.deb` installed through `apt-get`.
    Debian,
    /// Fedora RPM installed through `dnf`.
    FedoraRpm,
    /// RHEL-family RPM installed through `dnf`.
    El9Rpm,
    /// openSUSE RPM installed through `zypper`.
    OpenSuseRpm,
    /// Arch Linux package installed through `pacman`.
    Arch,
    /// Portable tarball or unknown layout; updates open the release page.
    Manual,
}

impl InstallChannel {
    /// Human-readable channel label.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::AppImage { .. } => "AppImage (in place)",
            Self::Debian => "Debian/Ubuntu package (apt)",
            Self::FedoraRpm => "Fedora package (dnf)",
            Self::El9Rpm => "RHEL-family package (dnf)",
            Self::OpenSuseRpm => "openSUSE package (zypper)",
            Self::Arch => "Arch Linux package (pacman)",
            Self::Manual => "manual / portable install",
        }
    }

    /// Whether this channel can download and install its release asset itself.
    #[must_use]
    pub fn supports_auto_install(&self) -> bool {
        !matches!(self, Self::Manual)
    }
}

/// Result of checking GitHub for a newer release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheck {
    pub current_version: String,
    pub release: ReleaseInfo,
    pub available: bool,
    pub channel: InstallChannel,
    pub asset: Option<ReleaseAsset>,
    pub checksums_url: Option<String>,
    pub can_install: bool,
}

impl UpdateCheck {
    /// Latest release version without the leading `v`.
    #[must_use]
    pub fn latest_version(&self) -> &str {
        self.release.version()
    }
}

/// Parses a GitHub `releases/latest` JSON response.
pub fn parse_release_json(bytes: &[u8]) -> Result<ReleaseInfo, String> {
    let release: ReleaseInfo = serde_json::from_slice(bytes)
        .map_err(|err| format!("invalid GitHub release JSON: {err}"))?;
    if release.draft {
        return Err("GitHub returned a draft release".to_owned());
    }
    let tag = release.tag_name.trim();
    if release_tag_version(tag).is_none() {
        return Err(format!("unsupported GitHub release tag {tag:?}"));
    }
    Ok(release)
}

/// Returns the numeric version part of a release tag such as `v0.1.2`.
#[must_use]
pub fn release_tag_version(tag: &str) -> Option<&str> {
    let text = tag.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
    {
        return None;
    }
    parse_version(text)?;
    Some(text)
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches('v').trim_start_matches('V');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = match parts.next() {
        Some(value) => value.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns whether `latest` is newer than `current`.
#[must_use]
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Checks the configured GitHub endpoint for a newer release.
pub fn check_for_update(current_version: &str, tools: &UpdateTools) -> Result<UpdateCheck, String> {
    check_for_update_with(current_version, tools, None)
}

/// Checks GitHub with an optional channel override (used by deterministic tests).
pub fn check_for_update_with(
    current_version: &str,
    tools: &UpdateTools,
    channel_override: Option<&InstallChannel>,
) -> Result<UpdateCheck, String> {
    let output = Command::new(&tools.curl_program)
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--connect-timeout",
            "10",
            "--max-time",
            "25",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: leapsearch/{current_version}"),
        ])
        .arg(&tools.api_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("cannot run {}: {err}", tools.curl_program))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("GitHub release check failed ({})", output.status)
        } else {
            format!("GitHub release check failed: {detail}")
        });
    }
    let release = parse_release_json(&output.stdout)?;
    let latest = release.version();
    let available = is_newer_version(current_version, latest);
    let channel = channel_override
        .cloned()
        .unwrap_or_else(detect_install_channel);
    let asset = available
        .then(|| select_asset(&release, &channel))
        .flatten();
    let checksums_url = release_checksums_url(&release);
    let can_install =
        available && channel.supports_auto_install() && asset.is_some() && checksums_url.is_some();
    Ok(UpdateCheck {
        current_version: current_version.to_owned(),
        release,
        available,
        channel,
        asset,
        checksums_url,
        can_install,
    })
}

fn release_checksums_url(release: &ReleaseInfo) -> Option<String> {
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == "SHA256SUMS")?;
    is_expected_download_url(&release.tag_name, "SHA256SUMS", &asset.browser_download_url)
        .then(|| asset.browser_download_url.clone())
}

fn is_expected_download_url(tag: &str, name: &str, url: &str) -> bool {
    let expected = format!("{DOWNLOAD_PREFIX}{tag}/{name}");
    url == expected
}

/// Expected release asset filename for a channel and release version.
#[must_use]
pub fn asset_name_for(channel: &InstallChannel, version: &str) -> Option<String> {
    Some(match channel {
        InstallChannel::AppImage { .. } => format!("LeapSearch-{version}-x86_64.AppImage"),
        InstallChannel::Debian => format!("leapsearch_{version}-1_amd64.deb"),
        InstallChannel::FedoraRpm => format!("leapsearch-{version}-1.fedora.x86_64.rpm"),
        InstallChannel::El9Rpm => format!("leapsearch-{version}-1.el9.x86_64.rpm"),
        InstallChannel::OpenSuseRpm => format!("leapsearch-{version}-1.opensuse.x86_64.rpm"),
        InstallChannel::Arch => format!("leapsearch-{version}-1-x86_64.pkg.tar.zst"),
        InstallChannel::Manual => return None,
    })
}

fn select_asset(release: &ReleaseInfo, channel: &InstallChannel) -> Option<ReleaseAsset> {
    let name = asset_name_for(channel, release.version())?;
    release
        .assets
        .iter()
        .find(|asset| {
            asset.name == name
                && is_expected_download_url(&release.tag_name, &name, &asset.browser_download_url)
        })
        .cloned()
}

/// Detects how the running binary is installed.
#[must_use]
pub fn detect_install_channel() -> InstallChannel {
    let exe = env::current_exe().unwrap_or_default();
    let appimage = env::var_os("APPIMAGE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(path) = appimage {
        return InstallChannel::AppImage { path };
    }
    if exe
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("AppImage"))
    {
        return InstallChannel::AppImage { path: exe };
    }
    if !exe.as_os_str().is_empty()
        && command_succeeds("dpkg-query", &[OsStr::new("-S"), exe.as_os_str()])
    {
        return InstallChannel::Debian;
    }
    if !exe.as_os_str().is_empty() && command_succeeds("rpm", &[OsStr::new("-qf"), exe.as_os_str()])
    {
        let os = fs::read_to_string("/etc/os-release")
            .map(|text| parse_os_release(&text))
            .unwrap_or_default();
        return rpm_channel(&os);
    }
    if !exe.as_os_str().is_empty()
        && command_succeeds("pacman", &[OsStr::new("-Qo"), exe.as_os_str()])
    {
        return InstallChannel::Arch;
    }
    InstallChannel::Manual
}

fn command_succeeds(program: &str, args: &[&OsStr]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[derive(Debug, Default, Clone)]
struct OsRelease {
    id: String,
    id_like: Vec<String>,
}

fn parse_os_release(text: &str) -> OsRelease {
    let mut fields = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        fields.insert(key.trim(), value.to_owned());
    }
    OsRelease {
        id: fields
            .get("ID")
            .cloned()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        id_like: fields
            .get("ID_LIKE")
            .map(|value| {
                value
                    .split_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn rpm_channel(os: &OsRelease) -> InstallChannel {
    if os.id.contains("suse") || os.id_like.iter().any(|id| id.contains("suse")) {
        return InstallChannel::OpenSuseRpm;
    }
    if os.id == "fedora" {
        return InstallChannel::FedoraRpm;
    }
    let rhel_like = matches!(
        os.id.as_str(),
        "rhel" | "centos" | "rocky" | "almalinux" | "ol"
    ) || os
        .id_like
        .iter()
        .any(|id| matches!(id.as_str(), "rhel" | "centos" | "fedora"));
    if rhel_like {
        return InstallChannel::El9Rpm;
    }
    InstallChannel::El9Rpm
}

/// Extracts the expected hex digest for `name` from a `SHA256SUMS` file.
#[must_use]
pub fn checksum_for_asset(sums: &str, name: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let file = parts.next()?;
        let file = file.strip_prefix('*').unwrap_or(file);
        if file == name && digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

fn download_file(curl: &str, url: &str, destination: &Path) -> Result<(), String> {
    let output = Command::new(curl)
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--retry",
            "2",
            "--connect-timeout",
            "10",
            "--max-time",
            "600",
            "-o",
        ])
        .arg(destination)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("cannot run {curl}: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        Err(if detail.is_empty() {
            format!("download failed ({})", output.status)
        } else {
            format!("download failed: {detail}")
        })
    }
}

fn sha256_file(program: &str, path: &Path) -> Result<String, String> {
    let output = Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("cannot run {program}: {err}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("checksum command failed: {}", detail.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let digest = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| "checksum command returned no digest".to_owned())?;
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("checksum command returned an invalid digest".to_owned());
    }
    Ok(digest.to_ascii_lowercase())
}

fn verify_checksum(
    tools: &UpdateTools,
    file: &Path,
    expected: &str,
    label: &str,
) -> Result<(), String> {
    let actual = sha256_file(&tools.sha256sum_program, file)?;
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch for {label}: expected {expected}, got {actual}"
        ))
    }
}

struct UpdateTempDir {
    path: PathBuf,
}

impl UpdateTempDir {
    fn create() -> Result<Self, String> {
        let base = env::temp_dir();
        for attempt in 0..100u32 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos() as u64)
                .unwrap_or(0);
            let path = base.join(format!(
                "leapsearch-update-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            // World-readable (not writable) so apt's `_apt` sandbox user can read the
            // verified local package when root hands it to the package manager.
            match fs::DirBuilder::new().mode(0o755).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(format!("cannot create update directory: {err}")),
            }
        }
        Err("cannot create a unique update directory".to_owned())
    }
}

impl Drop for UpdateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sidecar_path(target: &Path) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .ok_or_else(|| "AppImage path has no parent directory".to_owned())?;
    let name = target
        .file_name()
        .ok_or_else(|| "AppImage path has no file name".to_owned())?
        .to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    Ok(parent.join(format!(
        ".{name}.leapsearch-update-{}-{nanos}",
        std::process::id()
    )))
}

/// Builds the package-manager argv passed to `pkexec` for system packages.
#[must_use]
pub fn package_install_argv(channel: &InstallChannel, artifact: &Path) -> Option<Vec<OsString>> {
    let mut argv: Vec<OsString> = match channel {
        InstallChannel::Debian => vec![
            "env".into(),
            "DEBIAN_FRONTEND=noninteractive".into(),
            "apt-get".into(),
            "install".into(),
            "-y".into(),
        ],
        InstallChannel::FedoraRpm | InstallChannel::El9Rpm => {
            vec!["dnf".into(), "install".into(), "-y".into()]
        }
        InstallChannel::OpenSuseRpm => vec![
            "zypper".into(),
            "--non-interactive".into(),
            "--no-refresh".into(),
            "--allow-unsigned-rpm".into(),
            "install".into(),
        ],
        InstallChannel::Arch => vec!["pacman".into(), "-U".into(), "--noconfirm".into()],
        InstallChannel::AppImage { .. } | InstallChannel::Manual => return None,
    };
    argv.push(artifact.as_os_str().to_owned());
    Some(argv)
}

/// Downloads, verifies and installs the release described by `check`.
///
/// AppImages are verified and atomically replaced in place. Package-managed
/// installations are handed to the native package manager through `pkexec`.
/// Never runs on the UI thread.
pub fn install_update(check: &UpdateCheck, tools: &UpdateTools) -> Result<String, String> {
    if !check.available {
        return Err("LeapSearch is already up to date".to_owned());
    }
    let version = check.latest_version().to_owned();
    let tag = check.release.tag_name.trim();
    let asset = check.asset.as_ref().ok_or_else(|| {
        format!(
            "no release package is available for {}.",
            check.channel.label()
        )
    })?;
    if asset.name.is_empty()
        || asset.name == "."
        || asset.name == ".."
        || asset.name.contains('/')
        || asset.name.contains('\0')
    {
        return Err("release asset has an unsafe filename".to_owned());
    }
    if !is_expected_download_url(tag, &asset.name, &asset.browser_download_url) {
        return Err(
            "release package URL does not point to the official LeapSearch GitHub release"
                .to_owned(),
        );
    }
    let checksums_url = check
        .checksums_url
        .as_deref()
        .ok_or_else(|| "the GitHub release does not publish SHA256SUMS".to_owned())?;
    if !is_expected_download_url(tag, "SHA256SUMS", checksums_url) {
        return Err("SHA256SUMS URL does not point to the official GitHub release".to_owned());
    }

    match &check.channel {
        InstallChannel::AppImage { path } => {
            install_appimage(check, tools, asset, checksums_url, path, &version)
        }
        InstallChannel::Manual => {
            Err("automatic installation is not available for portable/manual installs".to_owned())
        }
        channel => install_system_package(tools, channel, asset, checksums_url, &version),
    }
}

fn install_appimage(
    check: &UpdateCheck,
    tools: &UpdateTools,
    asset: &ReleaseAsset,
    checksums_url: &str,
    target: &Path,
    version: &str,
) -> Result<String, String> {
    let temp = UpdateTempDir::create()?;
    let sums_path = temp.path.join("SHA256SUMS");
    download_file(&tools.curl_program, checksums_url, &sums_path)?;
    let sums = fs::read_to_string(&sums_path)
        .map_err(|err| format!("cannot read downloaded SHA256SUMS: {err}"))?;
    let expected = checksum_for_asset(&sums, &asset.name)
        .ok_or_else(|| format!("SHA256SUMS has no entry for {}", asset.name))?;

    let staged = sidecar_path(target)?;
    let download_result = download_file(&tools.curl_program, &asset.browser_download_url, &staged)
        .and_then(|()| verify_checksum(tools, &staged, &expected, &asset.name))
        .and_then(|()| {
            let mode = fs::metadata(target)
                .map(|meta| meta.permissions().mode())
                .unwrap_or(0o755);
            fs::set_permissions(&staged, fs::Permissions::from_mode(mode | 0o111))
                .map_err(|err| format!("cannot make updated AppImage executable: {err}"))
        });
    if let Err(err) = download_result {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    if let Err(err) = fs::rename(&staged, target) {
        let _ = fs::remove_file(&staged);
        return Err(format!("cannot replace AppImage: {err}"));
    }
    Ok(format!(
        "Updated AppImage to LeapSearch v{version} ({}; verified with SHA-256)",
        check.channel.label()
    ))
}

fn install_system_package(
    tools: &UpdateTools,
    channel: &InstallChannel,
    asset: &ReleaseAsset,
    checksums_url: &str,
    version: &str,
) -> Result<String, String> {
    let temp = UpdateTempDir::create()?;
    let sums_path = temp.path.join("SHA256SUMS");
    download_file(&tools.curl_program, checksums_url, &sums_path)?;
    let sums = fs::read_to_string(&sums_path)
        .map_err(|err| format!("cannot read downloaded SHA256SUMS: {err}"))?;
    let expected = checksum_for_asset(&sums, &asset.name)
        .ok_or_else(|| format!("SHA256SUMS has no entry for {}", asset.name))?;
    let artifact = temp.path.join(&asset.name);
    download_file(&tools.curl_program, &asset.browser_download_url, &artifact)?;
    verify_checksum(tools, &artifact, &expected, &asset.name)?;
    let argv = package_install_argv(channel, &artifact)
        .ok_or_else(|| format!("{} cannot be installed automatically", channel.label()))?;
    let output = Command::new(&tools.pkexec_program)
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| {
            format!(
                "cannot run {} for system package installation: {err}",
                tools.pkexec_program
            )
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("{} failed ({})", argv[0].to_string_lossy(), output.status)
        } else {
            format!("{} failed: {detail}", argv[0].to_string_lossy())
        });
    }
    Ok(format!(
        "Installed LeapSearch v{version} through {} (verified with SHA-256)",
        channel.label()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(version: &str) -> String {
        let appimage = format!("LeapSearch-{version}-x86_64.AppImage");
        let deb = format!("leapsearch_{version}-1_amd64.deb");
        format!(
            r#"{{
                "tag_name": "v{version}",
                "name": "LeapSearch v{version}",
                "html_url": "https://github.com/yehoshu1/leapsearch/releases/tag/v{version}",
                "body": "notes",
                "prerelease": false,
                "draft": false,
                "assets": [
                    {{"name": "{appimage}", "browser_download_url": "https://github.com/yehoshu1/leapsearch/releases/download/v{version}/{appimage}", "size": 10}},
                    {{"name": "{deb}", "browser_download_url": "https://github.com/yehoshu1/leapsearch/releases/download/v{version}/{deb}", "size": 10}},
                    {{"name": "SHA256SUMS", "browser_download_url": "https://github.com/yehoshu1/leapsearch/releases/download/v{version}/SHA256SUMS", "size": 10}}
                ]
            }}"#
        )
    }

    #[test]
    fn version_parsing_and_comparison() {
        assert!(is_newer_version("0.1.1", "0.1.2"));
        assert!(is_newer_version("0.1.1", "v0.2.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.1.1", "0.1.1"));
        assert!(!is_newer_version("0.1.1", "0.1.0"));
        assert_eq!(release_tag_version("v0.1.1"), Some("0.1.1"));
        assert_eq!(release_tag_version("0.1.1"), Some("0.1.1"));
        assert_eq!(release_tag_version("latest"), None);
    }

    #[test]
    fn release_json_selects_channel_asset() {
        let release = parse_release_json(release_json("0.2.0").as_bytes()).unwrap();
        assert_eq!(release.version(), "0.2.0");
        let appimage = select_asset(
            &release,
            &InstallChannel::AppImage {
                path: PathBuf::from("/tmp/LeapSearch.AppImage"),
            },
        )
        .unwrap();
        assert_eq!(appimage.name, "LeapSearch-0.2.0-x86_64.AppImage");
        let deb = select_asset(&release, &InstallChannel::Debian).unwrap();
        assert_eq!(deb.name, "leapsearch_0.2.0-1_amd64.deb");
        assert!(select_asset(&release, &InstallChannel::Arch).is_none());
        assert_eq!(
            release_checksums_url(&release)
                .as_deref()
                .map(|u| u.rsplit('/').next()),
            Some(Some("SHA256SUMS"))
        );
    }

    #[test]
    fn os_release_maps_rpm_distributions() {
        assert_eq!(
            rpm_channel(&parse_os_release("ID=fedora\nVERSION_ID=42\n")),
            InstallChannel::FedoraRpm
        );
        assert_eq!(
            rpm_channel(&parse_os_release(
                "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n"
            )),
            InstallChannel::OpenSuseRpm
        );
        assert_eq!(
            rpm_channel(&parse_os_release(
                "ID=almalinux\nID_LIKE=\"rhel centos fedora\"\nVERSION_ID=9.5\n"
            )),
            InstallChannel::El9Rpm
        );
    }

    #[test]
    fn checksum_manifest_and_package_argv() {
        let sums = format!("{}  package.deb\n", "ab".repeat(32));
        assert_eq!(
            checksum_for_asset(&sums, "package.deb"),
            Some("ab".repeat(32))
        );
        assert_eq!(checksum_for_asset(&sums, "other.deb"), None);
        let argv =
            package_install_argv(&InstallChannel::Debian, Path::new("/tmp/pkg file.deb")).unwrap();
        let strings: Vec<String> = argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            strings,
            vec![
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "install",
                "-y",
                "/tmp/pkg file.deb"
            ]
        );
        assert!(package_install_argv(&InstallChannel::Manual, Path::new("/tmp/x")).is_none());
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn appimage_update_verifies_and_replaces_in_place() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("LeapSearch-old.AppImage");
        fs::write(&target, b"old appimage").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let fixture = temp.path().join("new.AppImage");
        fs::write(&fixture, b"new appimage bytes").unwrap();
        let digest = {
            let output = Command::new("sha256sum").arg(&fixture).output().unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        };
        let sums_fixture = temp.path().join("SHA256SUMS");
        fs::write(
            &sums_fixture,
            format!("{digest}  LeapSearch-0.2.0-x86_64.AppImage\n"),
        )
        .unwrap();
        let curl = temp.path().join("fake-curl");
        write_script(
            &curl,
            &format!(
                "#!/bin/sh\nout=''\nlast=''\nwhile [ $# -gt 0 ]; do\n  last=\"$1\"\n  if [ \"$1\" = '-o' ]; then shift; out=\"$1\"; fi\n  shift\ndone\ncase \"$last\" in\n  */SHA256SUMS) cp '{}' \"$out\" ;;\n  *.AppImage) cp '{}' \"$out\" ;;\n  *) exit 22 ;;\nesac\n",
                sums_fixture.display(),
                fixture.display()
            ),
        );
        let release = parse_release_json(release_json("0.2.0").as_bytes()).unwrap();
        let asset = select_asset(
            &release,
            &InstallChannel::AppImage {
                path: target.clone(),
            },
        )
        .unwrap();
        let check = UpdateCheck {
            current_version: "0.1.1".to_owned(),
            release: release.clone(),
            available: true,
            channel: InstallChannel::AppImage {
                path: target.clone(),
            },
            asset: Some(asset),
            checksums_url: release_checksums_url(&release),
            can_install: true,
        };
        let tools = UpdateTools {
            curl_program: curl.to_string_lossy().into_owned(),
            sha256sum_program: "sha256sum".to_owned(),
            pkexec_program: "pkexec".to_owned(),
            api_url: RELEASE_API_URL.to_owned(),
        };
        let outcome = install_update(&check, &tools).unwrap();
        assert!(outcome.contains("0.2.0"));
        assert_eq!(fs::read(&target).unwrap(), b"new appimage bytes");
        assert_ne!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o111,
            0
        );
        assert!(fs::read_dir(temp.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".leapsearch-update")
        }));
    }

    #[test]
    fn package_update_uses_native_package_manager_after_verification() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let artifact = temp.path().join("pkg.deb");
        fs::write(&artifact, b"deb bytes").unwrap();
        let digest = {
            let output = Command::new("sha256sum").arg(&artifact).output().unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        };
        let sums_fixture = temp.path().join("SHA256SUMS");
        fs::write(
            &sums_fixture,
            format!("{digest}  leapsearch_0.2.0-1_amd64.deb\n"),
        )
        .unwrap();
        let curl = temp.path().join("fake-curl");
        write_script(
            &curl,
            &format!(
                "#!/bin/sh\nout=''\nlast=''\nwhile [ $# -gt 0 ]; do\n  last=\"$1\"\n  if [ \"$1\" = '-o' ]; then shift; out=\"$1\"; fi\n  shift\ndone\ncase \"$last\" in\n  */SHA256SUMS) cp '{}' \"$out\" ;;\n  *.deb) cp '{}' \"$out\" ;;\n  *) exit 22 ;;\nesac\n",
                sums_fixture.display(),
                artifact.display()
            ),
        );
        let log = temp.path().join("pkexec.log");
        let pkexec = temp.path().join("fake-pkexec");
        write_script(
            &pkexec,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                log.display()
            ),
        );
        let release = parse_release_json(release_json("0.2.0").as_bytes()).unwrap();
        let asset = select_asset(&release, &InstallChannel::Debian).unwrap();
        let check = UpdateCheck {
            current_version: "0.1.1".to_owned(),
            release: release.clone(),
            available: true,
            channel: InstallChannel::Debian,
            asset: Some(asset),
            checksums_url: release_checksums_url(&release),
            can_install: true,
        };
        let tools = UpdateTools {
            curl_program: curl.to_string_lossy().into_owned(),
            sha256sum_program: "sha256sum".to_owned(),
            pkexec_program: pkexec.to_string_lossy().into_owned(),
            api_url: RELEASE_API_URL.to_owned(),
        };
        let outcome = install_update(&check, &tools).unwrap();
        assert!(outcome.contains("Debian/Ubuntu package"));
        let logged = fs::read_to_string(&log).unwrap();
        assert!(
            logged.contains("DEBIAN_FRONTEND=noninteractive"),
            "{logged}"
        );
        assert!(logged.contains("apt-get"), "{logged}");
        assert!(logged.contains("install"), "{logged}");
        assert!(logged.contains("-y"), "{logged}");
        assert!(logged.contains("leapsearch_0.2.0-1_amd64.deb"), "{logged}");
        assert_ne!(
            fs::metadata(&artifact).unwrap().permissions().mode() & 0o777,
            0
        );
    }
}

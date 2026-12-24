# LeapSearch

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![Platform: Linux](https://img.shields.io/badge/platform-Linux-2a78d6.svg)](#install)

Fast, local filename and path search for Linux desktops.

LeapSearch keeps a compact in-memory path index backed by validated on-disk snapshots and a
journal, watches configured roots with per-root inotify instances, and reconciles against fresh
filesystem scans whenever notifications are incomplete. Raw filename bytes are authoritative:
invalid UTF-8 names are preserved and never dropped. The desktop UI is built with Rune and keeps
all filesystem, scanning, persistence, preview and query work off the UI thread.

## Screenshots

| Main results window | Thumbnail grid |
| --- | --- |
| ![LeapSearch main results window](docs/screenshots/main-window.png) | ![LeapSearch thumbnail grid view](docs/screenshots/thumbnail-grid.png) |

| Options — appearance and themes | Options — interface settings | Options — folders and schedules |
| --- | --- | --- |
| ![Options appearance and theme controls](docs/screenshots/options-appearance.png) | ![Options interface settings](docs/screenshots/options-ui.png) | ![Options folders and rescan schedules](docs/screenshots/options-folders.png) |

## Features

- **Fast filename and path search** with live indexing, background scanning and reconciliation.
- **Everything-style interface**: full menu bar with nested submenus, context menus, keyboard
  shortcuts, virtualised results, thumbnail grids, preview pane and status bar.
- **Raw-byte correctness**: invalid UTF-8 paths are indexed, searched, copied and escaped safely.
- **Search syntax**: wildcards, regex (`re:`), fuzzy matching, path/name scopes, metadata filters
  (`ext:`, `kind:`, `size:`, `mtime:`, `ctime:`, `uid:`, `gid:`), boolean operators and
  configurable operator precedence.
- **Deep configuration**: roots, exclusions, per-root schedules and monitoring, metadata policy,
  filters, bookmarks, history retention, file lists and app/global keyboard shortcuts.
- **Appearance**: 27 app-wide color themes with System/Light/Dark color scheme, adjustable UI
  scale, fonts and per-state colors with accessible selection contrast.
- **Desktop integration**: XDG autostart, application/desktop launchers, Dolphin and Nautilus
  context-menu entries, system tray support and global shortcuts where the desktop permits.
- **Files and previews**: open, reveal, copy path/URI/JSON, rename, move/copy, trash via
  `gio trash`, symlinks, properties, file-type icons and image/text previews.
- **Updates**: checks the latest GitHub release, prompts when a newer version is available, and
  optionally auto-updates. AppImage updates are SHA-256 verified and replaced in place; package
  installs are delegated to the distribution package manager (`apt`, `dnf`, `zypper` or
  `pacman`) through `pkexec` so the system package database stays consistent.

## Install

Linux x86_64 release packages are attached to each GitHub Release. Choose the package for your
distribution, or use the AppImage on any glibc 2.34+ desktop distribution with a working Vulkan
driver.

| Artifact | Distribution | Install |
|---|---|---|
| `leapsearch_<version>-1_amd64.deb` | Ubuntu 22.04+ · Debian 12+ · Linux Mint · Pop!_OS | `sudo apt install ./leapsearch_0.1.1-1_amd64.deb` |
| `leapsearch-<version>-1.fedora.x86_64.rpm` | Fedora | `sudo dnf install ./leapsearch-0.1.1-1.fedora.x86_64.rpm` |
| `leapsearch-<version>-1.el9.x86_64.rpm` | RHEL 9 · Rocky Linux 9 · AlmaLinux 9 | `sudo dnf install ./leapsearch-0.1.1-1.el9.x86_64.rpm` |
| `leapsearch-<version>-1.opensuse.x86_64.rpm` | openSUSE Tumbleweed | `sudo zypper install ./leapsearch-0.1.1-1.opensuse.x86_64.rpm` |
| `leapsearch-<version>-1-x86_64.pkg.tar.zst` | Arch Linux · Manjaro | `sudo pacman -U ./leapsearch-0.1.1-1-x86_64.pkg.tar.zst` |
| `LeapSearch-<version>-x86_64.AppImage` | Any glibc 2.34+ distro with Vulkan | `chmod +x LeapSearch-0.1.1-x86_64.AppImage && ./LeapSearch-0.1.1-x86_64.AppImage` |
| `leapsearch-<version>-x86_64-linux.tar.gz` | Portable fallback | extract and run `./leapsearch-ui` |
| `SHA256SUMS` | All artifacts | `sha256sum -c SHA256SUMS` |

The AppImage is built on AlmaLinux 9 (glibc 2.34) so it runs on Ubuntu 22.04+, Debian 12+, Fedora,
RHEL 9+, openSUSE, Arch Linux and derivatives. Like every AppImage it uses the host display stack,
Vulkan loader/GPU driver and glibc. If FUSE is unavailable, run it with
`./LeapSearch-0.1.1-x86_64.AppImage --appimage-extract-and-run`.

### Runtime requirements

- A Wayland or X11 desktop session.
- A working Vulkan driver (e.g. `mesa-vulkan-drivers` on Debian/Ubuntu/Fedora, `mesa` +
  `vulkan-intel`/`vulkan-radeon` on Arch, or your GPU vendor's driver).
- `libxkbcommon` and `libwayland-client` runtime libraries (installed by the native packages).
- `curl` for GitHub release update checks and downloads.
- Optional: `pkexec` (polkit) for authenticated system package-manager updates; desktop-file
  utilities for menu/icon cache refresh; FUSE for launching AppImages directly (otherwise use
  `--appimage-extract-and-run`).

## Build from source

### Dependencies and toolchain

LeapSearch requires Rust 1.88 or newer (stable is fine), `git`, a C compiler/linker, `make`,
`pkg-config`, and the usual XDG desktop libraries. On most distributions the dependency helper
script installs everything needed:

```bash
./scripts/install-linux-deps.sh
./scripts/install-rust.sh
```

If you prefer to install packages manually, the equivalents are below. Package names can vary
slightly between releases.

**Debian 12/13 · Ubuntu 22.04/24.04 · Linux Mint · Pop!_OS (`apt`)**

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates curl git build-essential pkg-config binutils \
  patchelf desktop-file-utils libxkbcommon0 libwayland-client0 libvulkan1 \
  mesa-vulkan-drivers
```

**Fedora (`dnf`)**

```bash
sudo dnf install -y ca-certificates curl git gcc gcc-c++ make glibc-devel binutils \
  pkgconf-pkg-config patchelf desktop-file-utils libxkbcommon wayland-devel \
  libwayland-client vulkan-loader mesa-vulkan-drivers rpm-build
```

**RHEL 9 · Rocky Linux 9 · AlmaLinux 9 (`dnf`)**

```bash
# Rocky/Alma/CentOS Stream:
sudo dnf install -y epel-release dnf-plugins-core
sudo crb enable
# RHEL 9 with a subscription:
sudo subscription-manager repos --enable codeready-builder-for-rhel-9-$(uname -m)-rpms

sudo dnf install -y ca-certificates curl git gcc gcc-c++ make glibc-devel binutils \
  pkgconf-pkg-config desktop-file-utils libxkbcommon wayland-devel \
  libwayland-client vulkan-loader mesa-vulkan-drivers rpm-build
```

**openSUSE Tumbleweed (`zypper`)**

```bash
sudo zypper refresh
sudo zypper install --no-recommends ca-certificates curl git gcc gcc-c++ make \
  glibc-devel binutils pkgconf-pkg-config patchelf desktop-file-utils \
  wayland-devel libxkbcommon-devel libxkbcommon0 libwayland-client0 libvulkan1 rpm-build
# Install a Vulkan driver for your GPU (e.g. Mesa Vulkan drivers) as well.
```

**Arch Linux · Manjaro (`pacman`)**

```bash
sudo pacman -Syu --needed base-devel git ca-certificates curl pkgconf patchelf \
  desktop-file-utils libxkbcommon wayland vulkan-icd-loader mesa
```

**Alpine Linux (`apk`, best-effort musl build)**

```bash
sudo apk add --no-cache bash git ca-certificates curl build-base binutils pkgconf \
  patchelf desktop-file-utils libxkbcommon wayland vulkan-loader mesa
```

Alpine uses musl rather than glibc; builds and prebuilt glibc packages/AppImages are not drop-in
compatible. For Alpine we recommend building inside a glibc container or using a matching musl
build after installing the dependencies above.

**Other distributions**: install the equivalent of `rustup`/Rust, `git`, GCC/Make, `pkg-config`,
`patchelf`, `libxkbcommon`, `libwayland-client`, and a Vulkan loader/driver (for example on Void:
`git base-devel pkg-config patchelf libxkbcommon wayland vulkan-loader mesa`; on Gentoo:
`dev-vcs/git dev-lang/rust dev-build/make dev-util/pkgconf dev-util/patchelf x11-libs/libxkbcommon
dev-libs/wayland media-libs/vulkan-loader media-libs/mesa`; on NixOS add them to a dev shell).

### Build and run

```bash
git clone https://github.com/yehoshu1/leapsearch.git
cd leapsearch
cargo build --release --locked -p leapsearch-ui
./target/release/leapsearch-ui
```

Useful commands:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace       # or: cargo test --workspace
./target/release/leapsearch-ui --version
./target/release/leapsearch-ui --help
```

### Build distribution packages

Run each packaging script in its matching distribution or inside a container for that
distribution. Outputs go to `dist/`.

```bash
./packaging/build-deb.sh              # Debian/Ubuntu -> leapsearch_<version>-1_amd64.deb
./packaging/build-rpm.sh fedora       # Fedora/openSUSE/RHEL-family -> leapsearch-<version>-1.<label>.x86_64.rpm
./packaging/build-arch.sh             # Arch/Manjaro -> leapsearch-<version>-1-x86_64.pkg.tar.zst
./packaging/build-appimage.sh         # x86_64 AppImage -> LeapSearch-<version>-x86_64.AppImage
./packaging/build-tarball.sh          # portable tarball -> leapsearch-<version>-x86_64-linux.tar.gz
```

Example container builds:

```bash
docker run --rm -v "$PWD:/src" -w /src ubuntu:22.04 bash -lc \
  './scripts/install-linux-deps.sh && ./scripts/install-rust.sh && ./packaging/build-deb.sh'

docker run --rm -v "$PWD:/src" -w /src almalinux:9 bash -lc \
  './scripts/install-linux-deps.sh && ./scripts/install-rust.sh && ./packaging/build-appimage.sh'

docker run --rm -v "$PWD:/src" -w /src fedora:latest bash -lc \
  './scripts/install-linux-deps.sh && ./scripts/install-rust.sh && ./packaging/build-rpm.sh fedora'
```

Pushing a `v*` tag runs [`.github/workflows/release.yml`](.github/workflows/release.yml), which
builds the Debian, Fedora, RHEL/AlmaLinux, openSUSE, Arch, portable tarball and AppImage artifacts
in parallel containers, smoke-tests `leapsearch-ui --version`, writes `SHA256SUMS`, and publishes
them to a GitHub Release.

Build the AppImage on the oldest glibc baseline you need to support for broad compatibility.
The release workflow builds it on AlmaLinux 9 (glibc 2.34). The `build-appimage.sh` script uses
`linuxdeploy` and `appimagetool` (downloaded and extracted into `target/appimage-tools` on first
run, or supplied through the `LINUXDEPLOY` and `APPIMAGETOOL` environment variables).

## Usage

- Launch `leapsearch-ui` from your application menu or terminal.
- Search box accepts plain filenames and Everything-style syntax, for example:
  - `report ext:pdf,docx`
  - `kind:dir path:projects`
  - `size:>100M mtime:now-7d..`
  - `re:^screenshot.*\.png$`
  - `fuzzy:project notes`
  - `(ext:rs OR ext:toml) -path:target`
- Right-click any result for context actions, or press `Shift+F10` / the Menu key.
- Open **Options** (`Ctrl+,`) to configure roots, exclusions, search defaults, view columns,
  themes, keyboard bindings, history, file lists and desktop integration.
- First run creates config indexing your home folder with standard exclusions (`/proc`, `/sys`,
  `/dev`, `/run`, `~/.cache/**`, `~/.local/share/Trash/**`, `**/lost+found`).

### Files and configuration

LeapSearch follows XDG user directories:

- Config: `$XDG_CONFIG_HOME/leapsearch/config.toml` (fallback `~/.config/leapsearch/config.toml`)
- History sidecar: `$XDG_CONFIG_HOME/leapsearch/history.toml` (`0600`)
- Cache: `$XDG_CACHE_HOME/leapsearch/` (`snapshot.a`, `snapshot.b`, `journal.log`)
- Runtime: `$XDG_RUNTIME_DIR/leapsearch/` (`instance.lock`, `ipc.sock` in a private directory)
- Optional Database directory override in **Options → Indexes**

Configuration is schema v2; older v1 files are migrated in memory, and invalid values are rejected
without deleting your config. File scanning, monitoring, persistence and queries run in the
background; closing the window keeps the app available through the tray when configured.

## Project layout

| Crate | Role |
|---|---|
| `leapsearch-types` | Shared raw-byte path/object/root/scan records, cancellation, Unicode folding |
| `leapsearch-fs` | fd-relative scanner (`statx`/`statat`), exclusions, mountinfo parser |
| `leapsearch-index` | Chunked copy-on-write tables, arenas, mutations, snapshots and derived indexes |
| `leapsearch-persist` | Snapshot/journal formats, two-slot checkpoints, recovery, instance lock |
| `leapsearch-monitor` | Per-root inotify instances, watch table, event decoding/coalescing |
| `leapsearch-query` | Parser/AST, planner, regex/fuzzy/metadata matching, paging and ranking |
| `leapsearch-app` | Config, root manager, coordinator, monitor runtime, IPC, status, platform adapters |
| `leapsearch-ui` | Rune + anomaly-rune-ui desktop shell, menus, themes, Options, tray, activation |

Core crates are display-independent; `leapsearch-ui` depends only on `leapsearch-app` and
`leapsearch-types` and never touches filesystem/index/monitor/persistence internals directly.

## License

LeapSearch is licensed under the **MIT + No Claude License (MITNC-1.0)**. See [`LICENSE`](LICENSE)
for the full terms. The license is derived from MIT and includes an exclusion for Anthropic, PBC
and its affiliates; see <https://github.com/the-shop/mitnc> for details.

Third-party components are summarized in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

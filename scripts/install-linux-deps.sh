#!/usr/bin/env bash
# Install build and runtime dependencies for LeapSearch on common Linux distributions.
# Supports Debian/Ubuntu, Fedora, RHEL/Rocky/AlmaLinux, openSUSE and Arch/Manjaro.
# Alpine Linux is supported on a best-effort basis (build against musl or use a glibc
# container/AppImage for release builds).
set -euo pipefail

log() { printf '\n== %s ==\n' "$*"; }

if [ "$(id -u)" -eq 0 ]; then
  SUDO=()
elif command -v sudo >/dev/null 2>&1; then
  SUDO=(sudo)
else
  echo "error: root privileges or sudo are required to install packages" >&2
  exit 1
fi

if command -v apt-get >/dev/null 2>&1; then
  log "Installing dependencies with apt-get (Debian/Ubuntu)"
  "${SUDO[@]}" apt-get update
  "${SUDO[@]}" apt-get install -y --no-install-recommends \
    ca-certificates curl git build-essential pkg-config binutils dpkg-dev \
    libxkbcommon0 libwayland-client0 libvulkan1 mesa-vulkan-drivers \
    desktop-file-utils
  "${SUDO[@]}" apt-get install -y --no-install-recommends patchelf || true
elif command -v dnf >/dev/null 2>&1; then
  log "Installing dependencies with dnf (Fedora/RHEL family)"
  "${SUDO[@]}" dnf install -y \
    ca-certificates git gcc gcc-c++ make glibc-devel binutils pkgconf-pkg-config \
    desktop-file-utils rpm-build
  if ! command -v curl >/dev/null 2>&1; then
    # RHEL-family images often provide curl-minimal, which conflicts with curl.
    "${SUDO[@]}" dnf install -y curl || "${SUDO[@]}" dnf install -y curl-minimal || true
  fi
  # Optional runtime/build helpers: package names vary slightly between releases
  # (for example RHEL 9 may need CRB/EPEL enabled for wayland-devel or patchelf).
  "${SUDO[@]}" dnf install -y \
    patchelf wayland-devel libxkbcommon libwayland-client \
    vulkan-loader mesa-vulkan-drivers || true
elif command -v zypper >/dev/null 2>&1; then
  log "Installing dependencies with zypper (openSUSE)"
  "${SUDO[@]}" zypper --non-interactive refresh || true
  "${SUDO[@]}" zypper --non-interactive install --no-recommends \
    ca-certificates curl git gcc gcc-c++ make glibc-devel binutils pkgconf-pkg-config \
    desktop-file-utils rpm-build
  "${SUDO[@]}" zypper --non-interactive install --no-recommends \
    patchelf wayland-devel libxkbcommon-devel libxkbcommon0 libwayland-client0 libvulkan1 || true
elif command -v pacman >/dev/null 2>&1; then
  log "Installing dependencies with pacman (Arch Linux/Manjaro)"
  "${SUDO[@]}" pacman -Sy --noconfirm --needed \
    base-devel git ca-certificates curl pkgconf desktop-file-utils
  "${SUDO[@]}" pacman -S --noconfirm --needed \
    patchelf libxkbcommon wayland vulkan-icd-loader mesa || true
elif command -v apk >/dev/null 2>&1; then
  log "Installing dependencies with apk (Alpine Linux, best-effort musl build)"
  "${SUDO[@]}" apk add --no-cache \
    bash git ca-certificates curl build-base binutils pkgconf patchelf \
    desktop-file-utils libxkbcommon wayland vulkan-loader mesa
else
  echo "error: unsupported package manager. Install a Rust toolchain, git, a C linker," >&2
  echo "pkg-config, patchelf, libxkbcommon, libwayland-client and Vulkan runtime/manual deps," >&2
  echo "or use a prebuilt package/AppImage from the releases page." >&2
  exit 1
fi

log "Done"
echo "Next: run ./scripts/install-rust.sh (if Rust is not installed yet), then:"
echo "  cargo build --release --locked -p leapsearch-ui"

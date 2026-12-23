#!/usr/bin/env bash
# Build a portable x86_64 AppImage for LeapSearch.
# For broad glibc compatibility build on the oldest baseline you support
# (AlmaLinux 9 / glibc 2.34 is used by the release workflow).
#   ./packaging/build-appimage.sh
# Optional overrides:
#   LINUXDEPLOY=/path/to/extracted/AppRun APPIMAGETOOL=/path/to/extracted/AppRun \
#     ./packaging/build-appimage.sh
# Output: dist/LeapSearch-<version>-x86_64.AppImage
set -euo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

VERSION="$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)"
ARCH="$(uname -m)"
OUT="${LEAPSEARCH_OUT:-$ROOT/dist}"

if [ "$ARCH" != "x86_64" ]; then
  echo "error: the AppImage build currently supports x86_64 only (got $ARCH)" >&2
  exit 1
fi

LINUXDEPLOY_URL="${LINUXDEPLOY_URL:-https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage}"
APPIMAGETOOL_URL="${APPIMAGETOOL_URL:-https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage}"

TOOLS="$ROOT/target/appimage-tools"
LD_TOOL="${LINUXDEPLOY:-$TOOLS/linuxdeploy/squashfs-root/AppRun}"
AT_TOOL="${APPIMAGETOOL:-$TOOLS/appimagetool/squashfs-root/AppRun}"

if [ ! -x "$LD_TOOL" ]; then
  rm -rf "$TOOLS/linuxdeploy"
  mkdir -p "$TOOLS/linuxdeploy"
  echo "==> Fetching linuxdeploy"
  curl -fsSL --retry 3 -o "$TOOLS/linuxdeploy/linuxdeploy-x86_64.AppImage" "$LINUXDEPLOY_URL"
  chmod +x "$TOOLS/linuxdeploy/linuxdeploy-x86_64.AppImage"
  (cd "$TOOLS/linuxdeploy" && ./linuxdeploy-x86_64.AppImage --appimage-extract >/dev/null)
  LD_TOOL="$TOOLS/linuxdeploy/squashfs-root/AppRun"
fi

if [ ! -x "$AT_TOOL" ]; then
  rm -rf "$TOOLS/appimagetool"
  mkdir -p "$TOOLS/appimagetool"
  echo "==> Fetching appimagetool"
  curl -fsSL --retry 3 -o "$TOOLS/appimagetool/appimagetool-x86_64.AppImage" "$APPIMAGETOOL_URL"
  chmod +x "$TOOLS/appimagetool/appimagetool-x86_64.AppImage"
  (cd "$TOOLS/appimagetool" && ./appimagetool-x86_64.AppImage --appimage-extract >/dev/null)
  AT_TOOL="$TOOLS/appimagetool/squashfs-root/AppRun"
fi

# linuxdeploy ships its own patchelf/mksquashfs/strip helpers; prefer them.
LD_ROOT="$(cd "$(dirname "$LD_TOOL")" && pwd)"
if [ -d "$LD_ROOT/usr/bin" ]; then
  export PATH="$LD_ROOT/usr/bin:$PATH"
fi
if ! command -v patchelf >/dev/null 2>&1; then
  echo "error: patchelf is required to bundle libraries into the AppImage" >&2
  echo "Install patchelf (or use linuxdeploy's extracted squashfs-root with bundled tools)." >&2
  exit 1
fi

echo "==> Building release binary (LeapSearch $VERSION, $ARCH)"
cargo build --release --locked -p leapsearch-ui --bin leapsearch-ui
if [ ! -x target/release/leapsearch-ui ]; then
  echo "error: target/release/leapsearch-ui was not produced" >&2
  exit 1
fi

APPDIR="$ROOT/target/AppDir"
OUTDIR="$ROOT/target/appimage-out"
rm -rf "$APPDIR" "$OUTDIR"
mkdir -p "$APPDIR" "$OUTDIR"

echo "==> Assembling AppDir and bundling libraries with linuxdeploy"
NO_STRIP=1 "$LD_TOOL" \
  --appdir "$APPDIR" \
  --executable "$ROOT/target/release/leapsearch-ui" \
  --desktop-file "$ROOT/packaging/dev.leapsearch.desktop" \
  --icon-file "$ROOT/packaging/dev.leapsearch.png"

install -Dm0644 "$ROOT/packaging/dev.leapsearch.metainfo.xml" \
  "$APPDIR/usr/share/metainfo/dev.leapsearch.metainfo.xml"
install -d "$APPDIR/usr/share/doc/leapsearch"
for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
  [ -f "$ROOT/$doc" ] && install -m 0644 "$ROOT/$doc" "$APPDIR/usr/share/doc/leapsearch/$doc"
done
install -Dm0644 "$ROOT/LICENSE" "$APPDIR/usr/share/licenses/leapsearch/LICENSE"

chmod -R a+rX "$APPDIR"
chmod a+rx "$APPDIR/AppRun"

APPIMAGE_NAME="LeapSearch-${VERSION}-${ARCH}.AppImage"
TARGET="$OUT/$APPIMAGE_NAME"
mkdir -p "$OUT" "$OUTDIR"
echo "==> Packaging AppDir with appimagetool"
RUNTIME_ARGS=()
if [ -n "${APPIMAGE_RUNTIME_FILE:-}" ]; then
  if [ ! -f "$APPIMAGE_RUNTIME_FILE" ]; then
    echo "error: APPIMAGE_RUNTIME_FILE does not exist: $APPIMAGE_RUNTIME_FILE" >&2
    exit 1
  fi
  RUNTIME_ARGS=(--runtime-file "$APPIMAGE_RUNTIME_FILE")
fi
ARCH="$ARCH" VERSION="$VERSION" "$AT_TOOL" "${RUNTIME_ARGS[@]}" "$APPDIR" "$OUTDIR/$APPIMAGE_NAME"

APPIMAGE="$(find "$OUTDIR" -maxdepth 1 -type f -name '*.AppImage' | head -n 1)"
if [ -z "$APPIMAGE" ]; then
  echo "error: appimagetool did not produce an AppImage" >&2
  exit 1
fi

install -m 0755 "$APPIMAGE" "$TARGET"
echo "==> Built $TARGET ($(du -h "$TARGET" | cut -f1))"

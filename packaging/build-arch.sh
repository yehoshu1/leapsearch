#!/usr/bin/env bash
# Build an Arch Linux package (.pkg.tar.zst) on Arch Linux/Manjaro.
#   ./packaging/build-arch.sh
# Output: dist/leapsearch-<version>-1-<arch>.pkg.tar.zst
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

if ! command -v makepkg >/dev/null 2>&1; then
  echo "error: makepkg is required (run this script on Arch Linux/Manjaro or in an archlinux container)" >&2
  exit 1
fi

echo "==> Building release binary (LeapSearch $VERSION, $ARCH)"
cargo build --release --locked -p leapsearch-ui --bin leapsearch-ui
if [ ! -x target/release/leapsearch-ui ]; then
  echo "error: target/release/leapsearch-ui was not produced" >&2
  exit 1
fi

WORK="$(mktemp -d /tmp/leapsearch-archpkg.XXXXXX)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

mkdir -p "$WORK/files/packaging"
install -m 0755 target/release/leapsearch-ui "$WORK/files/leapsearch-ui"
for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
  [ -f "$doc" ] && install -m 0644 "$doc" "$WORK/files/$doc"
done
install -m 0644 packaging/dev.leapsearch.desktop "$WORK/files/packaging/leapsearch.desktop"
install -m 0644 packaging/dev.leapsearch.metainfo.xml "$WORK/files/packaging/leapsearch.metainfo.xml"
install -m 0644 packaging/dev.leapsearch.png "$WORK/files/packaging/leapsearch.png"

cat > "$WORK/PKGBUILD" <<PKGBUILD_EOF
pkgname=leapsearch
pkgver=${VERSION}
pkgrel=1
pkgdesc="Fast local filename and path search for Linux desktops"
arch=('${ARCH}')
license=('custom:LicenseRef-MITNC-1.0')
depends=('glibc' 'gcc-libs' 'libxkbcommon' 'wayland' 'vulkan-icd-loader' 'curl')
optdepends=('mesa: software Vulkan driver'
            'vulkan-intel: Intel GPU Vulkan driver'
            'vulkan-radeon: AMD GPU Vulkan driver'
            'polkit: authenticated system package updates')
options=('!strip' '!debug')
source=()
sha256sums=()

package() {
  install -Dm0755 "\$startdir/files/leapsearch-ui" "\$pkgdir/usr/bin/leapsearch-ui"
  install -Dm0644 "\$startdir/files/packaging/leapsearch.desktop" "\$pkgdir/usr/share/applications/leapsearch.desktop"
  install -Dm0644 "\$startdir/files/packaging/leapsearch.metainfo.xml" "\$pkgdir/usr/share/metainfo/dev.leapsearch.metainfo.xml"
  install -Dm0644 "\$startdir/files/packaging/leapsearch.png" "\$pkgdir/usr/share/icons/hicolor/256x256/apps/dev.leapsearch.png"
  install -Dm0644 "\$startdir/files/LICENSE" "\$pkgdir/usr/share/licenses/leapsearch/LICENSE"
  install -d "\$pkgdir/usr/share/doc/leapsearch"
  for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
    if [ -f "\$startdir/files/\$doc" ]; then
      install -Dm0644 "\$startdir/files/\$doc" "\$pkgdir/usr/share/doc/leapsearch/\$doc"
    fi
  done
}
PKGBUILD_EOF

mkdir -p "$WORK/out"
if [ "$(id -u)" -eq 0 ]; then
  if ! id -u leapsearchbuilder >/dev/null 2>&1; then
    useradd --create-home --shell /bin/bash leapsearchbuilder
  fi
  chown -R leapsearchbuilder "$WORK"
  su -s /bin/bash leapsearchbuilder -c "cd '$WORK' && PKGDEST='$WORK/out' makepkg -f --nodeps --noconfirm"
else
  (cd "$WORK" && PKGDEST="$WORK/out" makepkg -f --nodeps --noconfirm)
fi

PKG_FILE="$(find "$WORK/out" -maxdepth 1 -type f -name '*.pkg.tar.*' | head -n 1)"
if [ -z "$PKG_FILE" ]; then
  echo "error: makepkg did not produce a package" >&2
  exit 1
fi

mkdir -p "$OUT"
TARGET="$OUT/leapsearch-${VERSION}-1-${ARCH}.pkg.tar.zst"
install -m 0644 "$PKG_FILE" "$TARGET"
echo "==> Built $TARGET"

#!/usr/bin/env bash
# Build an installable Debian package for LeapSearch.
# Run on Debian/Ubuntu (or in a Debian/Ubuntu container).
# Output: dist/leapsearch_<version>-<revision>_<arch>.deb
set -euo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

PACKAGE="leapsearch"
APP_BIN="leapsearch-ui"
VERSION="${LEAPSEARCH_VERSION:-$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)}"
REVISION="${LEAPSEARCH_DEB_REVISION:-1}"
DEB_VERSION="${VERSION}-${REVISION}"
ARCH="${LEAPSEARCH_DEB_ARCH:-$(dpkg --print-architecture)}"
MAINTAINER="${LEAPSEARCH_MAINTAINER:-LeapSearch contributors <leapsearch@users.noreply.github.com>}"
OUT_DIR="${LEAPSEARCH_OUT:-${LEAPSEARCH_DEB_OUT:-$ROOT/dist}}"

if [ -z "$VERSION" ]; then
  echo "leapsearch: could not read workspace version from Cargo.toml" >&2
  exit 1
fi

echo "==> Building release binary (LeapSearch $VERSION)"
cargo build --release --locked -p leapsearch-ui --bin "$APP_BIN"
if [ ! -x "target/release/$APP_BIN" ]; then
  echo "error: target/release/$APP_BIN was not produced" >&2
  exit 1
fi

STAGE="$ROOT/target/deb/${PACKAGE}_${DEB_VERSION}_${ARCH}"
rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/metainfo" \
  "$STAGE/usr/share/icons/hicolor/256x256/apps" \
  "$STAGE/usr/share/doc/$PACKAGE"
chmod 0755 "$STAGE" "$STAGE/DEBIAN"

install -m 0755 "target/release/$APP_BIN" "$STAGE/usr/bin/$APP_BIN"
if command -v strip >/dev/null 2>&1; then
  strip --strip-unneeded "$STAGE/usr/bin/$APP_BIN"
fi
install -m 0644 packaging/dev.leapsearch.desktop \
  "$STAGE/usr/share/applications/leapsearch.desktop"
install -m 0644 packaging/dev.leapsearch.metainfo.xml \
  "$STAGE/usr/share/metainfo/dev.leapsearch.metainfo.xml"
install -m 0644 packaging/dev.leapsearch.png \
  "$STAGE/usr/share/icons/hicolor/256x256/apps/dev.leapsearch.png"
install -m 0644 README.md "$STAGE/usr/share/doc/$PACKAGE/README.md"
for doc in CHANGELOG.md THIRD_PARTY_NOTICES.md; do
  if [ -f "$doc" ]; then
    install -m 0644 "$doc" "$STAGE/usr/share/doc/$PACKAGE/$doc"
  fi
done
install -m 0644 LICENSE "$STAGE/usr/share/doc/$PACKAGE/LICENSE"
install -m 0644 packaging/debian/copyright \
  "$STAGE/usr/share/doc/$PACKAGE/copyright"
gzip -9nc packaging/debian/changelog > \
  "$STAGE/usr/share/doc/$PACKAGE/changelog.Debian.gz"
chmod 0644 "$STAGE/usr/share/doc/$PACKAGE/changelog.Debian.gz"

if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$STAGE/usr/share/applications/leapsearch.desktop"
fi

INSTALLED_KIB="$(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)"
sed \
  -e "s/@VERSION@/$DEB_VERSION/g" \
  -e "s/@ARCH@/$ARCH/g" \
  -e "s/@INSTALLED_SIZE@/$INSTALLED_KIB/g" \
  -e "s|@MAINTAINER@|$MAINTAINER|g" \
  packaging/debian/control.in > "$STAGE/DEBIAN/control"
chmod 0644 "$STAGE/DEBIAN/control"

if [ -n "${SOURCE_DATE_EPOCH:-}" ]; then
  find "$STAGE" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
fi

mkdir -p "$OUT_DIR"
DEB="$OUT_DIR/${PACKAGE}_${DEB_VERSION}_${ARCH}.deb"
dpkg-deb --root-owner-group --build "$STAGE" "$DEB" >/dev/null
( cd "$OUT_DIR" && sha256sum "$(basename "$DEB")" > "$(basename "$DEB").sha256" )

echo "==> Built $DEB"
dpkg-deb --info "$DEB" | sed -n '1,24p'

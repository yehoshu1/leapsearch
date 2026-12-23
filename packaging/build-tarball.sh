#!/usr/bin/env bash
# Build the portable Linux x86_64 tarball.
#   ./packaging/build-tarball.sh
# Output: dist/leapsearch-<version>-<arch>-linux.tar.gz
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
NAME="leapsearch-${VERSION}-${ARCH}-linux"
OUT="${LEAPSEARCH_OUT:-$ROOT/dist}"
STAGE="$OUT/$NAME"

echo "==> Building release binary (LeapSearch $VERSION)"
cargo build --release --locked -p leapsearch-ui --bin leapsearch-ui
if [ ! -x target/release/leapsearch-ui ]; then
  echo "error: target/release/leapsearch-ui was not produced" >&2
  exit 1
fi

rm -rf "$STAGE"
mkdir -p "$STAGE/share/applications" "$STAGE/share/metainfo" \
  "$STAGE/share/icons/hicolor/256x256/apps" "$STAGE/share/licenses/leapsearch"
install -m 0755 target/release/leapsearch-ui "$STAGE/leapsearch-ui"
for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
  [ -f "$doc" ] && install -m 0644 "$doc" "$STAGE/$doc"
done
install -m 0644 packaging/dev.leapsearch.desktop "$STAGE/share/applications/leapsearch.desktop"
install -m 0644 packaging/dev.leapsearch.metainfo.xml "$STAGE/share/metainfo/dev.leapsearch.metainfo.xml"
install -m 0644 packaging/dev.leapsearch.png "$STAGE/share/icons/hicolor/256x256/apps/dev.leapsearch.png"
install -m 0644 LICENSE "$STAGE/share/licenses/leapsearch/LICENSE"
chmod -R u+rwX,go+rX,go-w "$STAGE"

mkdir -p "$OUT"
tar -C "$OUT" -czf "$OUT/${NAME}.tar.gz" "$NAME"
echo "==> Built $OUT/${NAME}.tar.gz"

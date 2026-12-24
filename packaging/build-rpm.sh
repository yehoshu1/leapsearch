#!/usr/bin/env bash
# Build an RPM package for LeapSearch.
# Run this inside Fedora, RHEL/Rocky/AlmaLinux, or openSUSE (or their container).
#   ./packaging/build-rpm.sh <distro-label>    # fedora | el9 | opensuse
# Output: dist/leapsearch-<version>-1.<label>.<arch>.rpm
set -euo pipefail
umask 022

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

LABEL="${1:-local}"
VERSION="$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)"
ARCH="$(uname -m)"
OUT="${LEAPSEARCH_OUT:-$ROOT/dist}"

if ! command -v rpmbuild >/dev/null 2>&1; then
  echo "error: rpmbuild is required (install rpm-build on Fedora/RHEL/openSUSE)" >&2
  exit 1
fi

case "$LABEL" in
  opensuse*) RUNTIME_REQUIRES="libxkbcommon0, libwayland-client0, libvulkan1, curl" ;;
  *) RUNTIME_REQUIRES="libxkbcommon, libwayland-client, vulkan-loader, curl" ;;
esac

echo "==> Building release binary (LeapSearch $VERSION, $ARCH)"
cargo build --release --locked -p leapsearch-ui --bin leapsearch-ui
if [ ! -x target/release/leapsearch-ui ]; then
  echo "error: target/release/leapsearch-ui was not produced" >&2
  exit 1
fi

TOPDIR="$ROOT/target/rpm"
rm -rf "$TOPDIR"
mkdir -p "$TOPDIR"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
install -m 0755 target/release/leapsearch-ui "$TOPDIR/SOURCES/leapsearch-ui"
install -m 0644 packaging/dev.leapsearch.desktop "$TOPDIR/SOURCES/leapsearch.desktop"
install -m 0644 packaging/dev.leapsearch.metainfo.xml "$TOPDIR/SOURCES/leapsearch.metainfo.xml"
install -m 0644 packaging/dev.leapsearch.png "$TOPDIR/SOURCES/leapsearch.png"
for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
  [ -f "$doc" ] && install -m 0644 "$doc" "$TOPDIR/SOURCES/$doc"
done

CHANGELOG_DATE="$(LC_ALL=C date '+%a %b %d %Y')"
SPEC="$TOPDIR/SPECS/leapsearch.spec"
cat > "$SPEC" <<SPEC_EOF
%global debug_package %{nil}
Name:           leapsearch
Version:        ${VERSION}
Release:        1.${LABEL}
Summary:        Fast local filename and path search for Linux desktops
License:        LicenseRef-MITNC-1.0
Source0:        leapsearch-ui
Source1:        leapsearch.desktop
Source2:        leapsearch.metainfo.xml
Source3:        leapsearch.png
Source4:        README.md
Source5:        CHANGELOG.md
Source6:        THIRD_PARTY_NOTICES.md
Source7:        LICENSE
BuildArch:      ${ARCH}
AutoReqProv:    yes
Requires:       ${RUNTIME_REQUIRES}
Recommends:     polkit

%description
LeapSearch indexes local filenames and paths using a compact snapshot-backed
index, watches configured roots with inotify and reconciles against fresh
filesystem traversals whenever notifications are incomplete. The Rune desktop
interface provides Everything-style menus, virtual result lists, thumbnail
grids, a preview pane, themes and options dialogs. Raw filename bytes are
authoritative and invalid UTF-8 names are preserved.

%prep
# Prebuilt binary and packaging sources are supplied.

%build
# Nothing to build.

%install
rm -rf %{buildroot}
install -Dp -m 0755 %{_sourcedir}/leapsearch-ui %{buildroot}%{_bindir}/leapsearch-ui
install -Dp -m 0644 %{_sourcedir}/leapsearch.desktop %{buildroot}%{_datadir}/applications/leapsearch.desktop
install -Dp -m 0644 %{_sourcedir}/leapsearch.metainfo.xml %{buildroot}%{_datadir}/metainfo/dev.leapsearch.metainfo.xml
install -Dp -m 0644 %{_sourcedir}/leapsearch.png %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/dev.leapsearch.png
install -Dp -m 0644 %{_sourcedir}/LICENSE %{buildroot}%{_datadir}/licenses/leapsearch/LICENSE
install -d %{buildroot}%{_datadir}/doc/leapsearch
for doc in README.md CHANGELOG.md THIRD_PARTY_NOTICES.md LICENSE; do
  install -Dp -m 0644 "%{_sourcedir}/\$doc" "%{buildroot}%{_datadir}/doc/leapsearch/\$doc"
done

%files
%{_bindir}/leapsearch-ui
%{_datadir}/applications/leapsearch.desktop
%{_datadir}/metainfo/dev.leapsearch.metainfo.xml
%{_datadir}/icons/hicolor/256x256/apps/dev.leapsearch.png
%{_datadir}/licenses/leapsearch/LICENSE
%{_datadir}/doc/leapsearch

%changelog
* ${CHANGELOG_DATE} LeapSearch contributors <leapsearch@users.noreply.github.com> - ${VERSION}-1
- Initial public release
SPEC_EOF

echo "==> Running rpmbuild (${LABEL})"
rpmbuild -bb --define "_topdir $TOPDIR" "$SPEC"

RPM_FILE="$(find "$TOPDIR/RPMS" -type f -name '*.rpm' | head -n 1)"
if [ -z "$RPM_FILE" ]; then
  echo "error: rpmbuild did not produce an RPM" >&2
  exit 1
fi

mkdir -p "$OUT"
TARGET="$OUT/leapsearch-${VERSION}-1.${LABEL}.${ARCH}.rpm"
install -m 0644 "$RPM_FILE" "$TARGET"
echo "==> Built $TARGET"

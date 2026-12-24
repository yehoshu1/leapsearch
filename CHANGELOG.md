# Changelog

All notable changes to LeapSearch are documented here.

## [0.1.1] - 2026-12-24

Bug fixes and desktop integration improvements.

- Copy and Cut now publish real file clipboard entries (`text/uri-list`, GNOME/KDE file-manager markers and plain-text path fallback) so pasting into file managers and other apps copies the selected files instead of only path text.
- Result rows, thumbnail tiles and the preview pane can now be dragged into other applications as files, preserving raw filename bytes for non-UTF-8 paths.
- Copy Path, Copy Name, Copy as JSON and Copy as URI List remain available as explicit text-only commands.
- Added GitHub release update checks with an update-available prompt, manual Check Now actions in Options and About, and Settings → Updates controls for check-on-startup and automatic updates.
- Auto update verifies downloads against the release `SHA256SUMS`; AppImages are replaced in place and package installs are delegated to `apt`, `dnf`, `zypper` or `pacman` through `pkexec` so the native package database stays consistent.

## [0.1.0] - 2026-12-23

Initial public release.

- Fast local filename and path search with snapshot + journal persistence and inotify monitoring.
- Raw-byte-authoritative paths: invalid UTF-8 filenames are preserved and escaped for display.
- Everything-style menus, submenus, context menus, keyboard shortcuts and Options dialog.
- Virtualised details table, responsive thumbnail grids, docked preview pane and status bar.
- Full search syntax: wildcards, regex, fuzzy matching, metadata filters, boolean grouping and precedence.
- Configurable roots, exclusions, schedules, metadata indexing, history, bookmarks, filters and file lists.
- 27 app-wide color themes with System/Light/Dark color scheme and accessible selection contrast.
- XDG desktop integration: autostart, launchers, Dolphin/Nautilus context-menu entries and global shortcuts.
- Packages for Debian/Ubuntu, Fedora, RHEL-family, openSUSE, Arch Linux, portable tarball and AppImage.

[0.1.1]: https://github.com/yehoshu1/leapsearch/releases/tag/v0.1.1
[0.1.0]: https://github.com/yehoshu1/leapsearch/releases/tag/v0.1.0

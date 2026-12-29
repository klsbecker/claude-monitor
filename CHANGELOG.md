# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.1] - 2026-12-29

**Coming from 1.1.0 or 1.2.0? Download `ClaudeMonitor.exe` below once and run it in place of the old one.** Those
versions close by themselves when they find an update, so they cannot install this one.

### Fixed

- The app closed by itself when it found a newer version, so automatic updates never got installed.
- After an update or a second start, the app could end up closed instead of being replaced.
- An update check that fails, for example without network, is tried again after 30 minutes instead of six hours.
- The release notes shown after an update no longer have `**` around some words.

## [1.2.0] - 2026-12-29

### Added

- Hold Ctrl and drag a widget to put it anywhere on the taskbar. **Back to the default position** undoes it.
- **Separate widgets**: the session and the week each get their own widget, on the left or on the right of the
  taskbar.
- **Show usage as** a number, a circle that fills up, or both.
- **Check for updates…** in the menu checks right away and offers to install a newer version.

### Changed

- New menu in the Windows 11 style: usage bars at the top, icons, switches, light and dark themes, and options
  grouped into Taskbar, Appearance, Settings and Updates. It stays open while options are switched.

### Removed

- The menu's position and height lists in pixels, replaced by dragging. A position already chosen is kept.

## [1.1.0] - 2026-12-11

### Added

- Automatic updates: the app checks the latest GitHub release at start and every six hours, verifies the
  SHA-256 of the download, replaces itself, restarts and shows the release notes. Turn it off with
  **Update automatically** in the menu.
- Middle click on the strip or the notification-area icon refreshes the usage right away.

## [1.0.0] - 2026-11-26

First public release.

### Added

- Session (5 h) and weekly usage on a strip in the Windows taskbar, next to the notification area.
- Notification-area icon mode with both numbers stacked.
- Hover card with progress bars, reset times, usage charts, hover read-out and a pace forecast.
- Notifications at a chosen usage level and when a limit resets.
- Menu options: limits to show, red level, refresh interval, icon color, position and height, background
  plate, language, start with Windows, clear history.
- English, Brazilian Portuguese and Spanish, following the Windows language by default.
- Automatic refresh of an expired Claude Code token, and an offer to install Claude Code and sign in.
- Choice of the Claude Code folder to read the sign-in from (several accounts), with one history per account.
- `--demo` mode with made-up data.
- Migration of settings, autostart and history from the earlier private build ("ClaudeUsage").

[Unreleased]: https://github.com/klsbecker/claude-monitor/compare/v1.2.1...HEAD
[1.2.1]: https://github.com/klsbecker/claude-monitor/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/klsbecker/claude-monitor/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/klsbecker/claude-monitor/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/klsbecker/claude-monitor/releases/tag/v1.0.0

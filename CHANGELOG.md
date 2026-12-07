# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0.0, any release may change settings, data or command-line behaviour.

## [Unreleased]

## [0.2.0] - 2026-12-07

### Added

- Collapsible details pane with General, Options, Files, Peers, and Trackers
  tabs.
- Per-torrent speed limits, seeding goals, DHT toggle, file selection, and
  download-first file ordering (including by file extension).
- Live tracker status reporting, runtime tracker editing, manual re-announce
  ("Update Tracker" / "Update All"), and manual peer addition (GUI and
  `torrentide-cli`).
- Open containing folder, Move data files (with moving state and automatic
  resume), Force Recheck, and Copy info hash / Copy magnet link actions.
- Search bar (`Ctrl+F`) and collapsible state filter sidebar with live counts.
- Optional `ETA`, `Seeds`, `Peers`, and `Added On` columns with horizontal
  table scrolling.
- Send `event=stopped` to trackers on pause, remove, and shutdown for clean
  private-tracker sessions.

### Fixed

- Report previously announced trackers as `Stopped` when a torrent is paused
  instead of leaving stale `Working` status.

## [0.1.0] - 2026-12-01

### Added

- Desktop app with a sortable, configurable torrent table, status bar, keyboard
  navigation and multi-selection.
- Add torrents from `.torrent` files and magnet links; pause, resume, force
  start and remove them, optionally deleting their files.
- Queue with download, seed and total limits, and queue order controls.
- Share ratio and seeding time goals that pause a torrent once reached.
- Preferences for downloads, connection (listen port, UPnP, DHT, Local Peer
  Discovery), speed limits, queueing, seeding goals, appearance and behaviour,
  applied without restarting the app.
- Desktop notifications for finished downloads.
- System tray icon with close-to-tray and start-minimized options.
- Single instance per data set: launching again forwards files and magnet
  links to the running app.
- `torrentide-cli` to run the engine without a window and to add, list, pause
  and resume torrents in a running instance.
- Nix package with a desktop entry, icon and magnet link handler.

[Unreleased]: https://github.com/alsaghir/torrentide/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/alsaghir/torrentide/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/alsaghir/torrentide/releases/tag/v0.1.0

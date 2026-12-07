# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0.0, any release may change settings, data or command-line behaviour.

## [Unreleased]

## [0.3.0] - 2026-12-07

### Added

- Configurable accent colour (`Default`, `Blue`, `Teal`, `Green`, `Purple`,
  `Orange`, `Red`), row density (`Compact`, `Normal`, `Comfortable`), and
  alternating row shading in Preferences → General.
- Configurable subfolder creation for multi-file torrents (enabled by default).
- Per-file numeric priorities, sortable Files columns, multi-selection
  (`Ctrl`, `Shift`, `Ctrl+A`), and right-click `Auto Decreasing` priority
  assignment.
- Per-file segmented piece-map bar showing downloaded, downloading, and
  remaining pieces.
- Draggable horizontal details splitter and resizable columns across the Files,
  Peers, and Trackers tabs.
- Multi-select `Add peers…` support across mixed torrent selections.

### Changed

- Replaced `std-widgets` buttons, checkboxes, combo boxes, text fields, and
  text areas with custom `Theme`-driven controls so custom accents and compact
  desktop sizing stay consistent across Fluent, Material, Cupertino, and COSMIC
  without leaking desktop accent tints into neutral surfaces.
- Preferences and Details → Options disable `Apply` until values change;
  Preferences stays open on `Apply` with an explicit `Close` button.
- Clicking a file row selects it instead of toggling its download checkbox, and
  removed the redundant "Download first" column in favour of numeric priority.
- Right-aligned the compact toolbar search bar and added column dividers and
  drag-reorder drop indicators.

### Fixed

- Apply Files tab priority, skip, and `Auto Decreasing` updates immediately on
  paused torrents.
- Preserve existing disjoint selections on `Ctrl+Shift+Click`.
- Apply live rate limits below 16 KiB/s without requiring pause/resume.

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

[Unreleased]: https://github.com/alsaghir/torrentide/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/alsaghir/torrentide/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/alsaghir/torrentide/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/alsaghir/torrentide/releases/tag/v0.1.0

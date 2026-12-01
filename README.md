# Torrentide

An open-source BitTorrent desktop client written in Rust, built on
[librqbit](https://github.com/ikatson/rqbit) with a native Slint UI. Focused on
file sharing only.

Built for learning purposes.

Status: first release (0.1.0) for Linux. Settings, data and command-line
behaviour may still change between releases; see [CHANGELOG.md](CHANGELOG.md).

## Install

With Nix (flakes enabled):

```sh
nix run github:alsaghir/torrentide            # try it
nix profile install github:alsaghir/torrentide # install the app and torrentide-cli
```

The package installs a desktop entry that opens `.torrent` files and magnet links.

## Preferences

Open **Preferences…** in the desktop toolbar. The download folder applies to
new torrents; it does not move existing downloads. Widget style (Fluent,
Material, Cupertino, or COSMIC), colour scheme, and log level apply when saved.
A valid `RUST_LOG` setting overrides the configured log level. Download and
upload limits apply without reconnecting peers. Changes to the listen port,
UPnP port forwarding, DHT, and Local Peer Discovery reconnect peers without
relaunching the app.

Finished downloads show a desktop notification unless disabled in
**Preferences…**. The app remembers the window size and maximized state on close.

**Close to tray** and **Start minimized** require a StatusNotifierItem host.
On GNOME, enable the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/).
Click the tray icon to show or hide Torrentide, or choose **Quit** to stop it.

Started torrents wait in **#** order when the download, seed, or total limit
is full. Use **Queue** to change priority or **Force Start** to bypass limits.

Set a share ratio or a seeding time goal in **Preferences…**. Reaching either
goal pauses the torrent once; resuming it or using **Force Start** lets it
seed without that automatic pause. Enable **Ratio** and **Seeding time** in
the table's column menu to see lifetime progress.

## Keyboard shortcuts

- **Ctrl+O** adds a torrent file; **Ctrl+Shift+O** opens the magnet link dialog.
- In the torrent table, use **↑/↓**, **Home/End**, or **Page Up/Page Down** to
  move the selection. Hold **Shift** to extend it from the anchor.
- **Ctrl+A** selects all torrents; **Delete** opens the removal confirmation.

## Desktop launcher and CLI

Pass `.torrent` paths, local `file://` URIs, or quoted magnet links to
`torrentide`. If the desktop app is already open (including in the tray),
the new launch forwards those inputs and raises the existing window.

The CLI uses that same instance, or you can run the engine without a window:

```sh
torrentide-cli run
torrentide-cli add --paused example.torrent 'magnet:?xt=urn:btih:…'
torrentide-cli list
torrentide-cli resume INFO_HASH
torrentide-cli pause INFO_HASH
```

Only one process can own a data set. `run` refuses to start if the desktop app
or another `run` already owns it. Use `--portable DIR` on **each** CLI invocation
to select a separate data set. With a running instance, `list` prints
tab-separated position, info hash, state, progress (percent or blank), and name.
Without one, `list` prints position, info hash, and Unix added time, and `add`
saves torrents for the next launch. `pause` and `resume` require a running instance.

## License

[MPL-2.0](LICENSE)

The GUI binary includes [Slint](https://slint.dev) under its GPL-3.0 option and
is therefore distributed under GPL-3.0; the source code and the headless
`torrentide-cli` stay MPL-2.0.
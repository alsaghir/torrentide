# Torrentide

An open-source BitTorrent desktop client written in Rust, built on
[librqbit](https://github.com/ikatson/rqbit) with a native Slint UI. Focused on
file sharing only.

Built for learning purposes.

Status: early development - not usable yet.

## Preferences

Open **Preferences…** in the desktop toolbar. The download folder applies to
new torrents; it does not move existing downloads. Widget style (Fluent,
Material, Cupertino, or COSMIC), colour scheme, and log level apply when saved.
A valid `RUST_LOG` setting overrides the configured log
level. Changes to the listen port, DHT, and Local Peer Discovery require a
restart.

## Keyboard shortcuts

- **Ctrl+O** adds a torrent file; **Ctrl+Shift+O** opens the magnet link dialog.
- In the torrent table, use **↑/↓**, **Home/End**, or **Page Up/Page Down** to
  move the selection. Hold **Shift** to extend it from the anchor.
- **Ctrl+A** selects all torrents; **Delete** opens the removal confirmation.

## License

[MPL-2.0](LICENSE)

The GUI binary includes [Slint](https://slint.dev) under its GPL-3.0 option and
is therefore distributed under GPL-3.0; the source code and the headless
`torrentide-cli` stay MPL-2.0.
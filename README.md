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

## Torrent details

**Details** in the toolbar shows a pane below the table for the one selected
torrent. **Options** sets its own download and upload limits, which apply on
top of the global ones, its ratio and seeding time goals (use the global goal,
no goal, or a value), and DHT (use the global setting, on, or off; on needs
DHT enabled in **Preferences…**, and private torrents never use it). **Files**
chooses which files to download, and **Peers** lists the connected peers.
In **Files**, mark individual files **Download first** to prioritize them
without changing which files download. In **Preferences… → Downloads**, enter
space- or comma-separated extensions (such as `mkv, mp4`) to prioritize
matching files in newly added torrents, including magnets once their metadata
arrives. Matching ignores case, and each torrent's choices survive restart.
For a running public torrent, **Add peers…** in the toolbar or row menu
accepts one numeric address per line: `192.0.2.1:6881` or `[2001:db8::1]:6881`.
These addresses are tried for the current run, not saved.
**Trackers** shows each tracker's status (working, updating, not contacted,
rejected with the tracker's reason, or the error), its seeds, leechers and
peers, and when it announces next; edit the list one URL per line (http, https
or udp) and **Apply** it, which takes effect at once. Torrent options and trackers
are kept across restarts.

## Keyboard shortcuts

- **Ctrl+O** adds a torrent file; **Ctrl+Shift+O** opens the magnet link dialog.
- **Ctrl+I** shows or hides the torrent details pane.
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
torrentide-cli trackers INFO_HASH
torrentide-cli set-trackers INFO_HASH udp://tracker.example:6969/announce
torrentide-cli add-peer INFO_HASH 192.0.2.1:6881 '[2001:db8::1]:6881'
```

Only one process can own a data set. `run` refuses to start if the desktop app
or another `run` already owns it. Use `--portable DIR` on **each** CLI invocation
to select a separate data set. With a running instance, `list` prints
tab-separated position, info hash, state, progress (percent or blank), and name.
Without one, `list` prints position, info hash, and Unix added time, and `add`
saves torrents for the next launch. `trackers` prints tab-separated URL, status,
seeds, leechers, and peers; `set-trackers` replaces the list, and without URLs
clears it. `add-peer` requires a running public torrent. `pause`, `resume`,
`trackers`, `set-trackers`, and `add-peer` require a running
instance.

## Development

### With Nix

The flake provides the pinned Rust toolchain (`rust-toolchain.toml`), native libraries, `cargo-nextest`, `cargo-deny`, and `nixfmt`.

```sh
nix develop              # enter the dev shell (or run `direnv allow` once)
nix fmt                  # format all .nix files
nix build                # build the release package (torrentide + torrentide-cli)
nix run                  # run the packaged desktop app
nix flake check -L       # run every check (fmt, clippy, nextest, deny, nixfmt, rust-version, VM system-e2e)
```

Run a single flake check (replace `x86_64-linux` with `aarch64-linux` if needed):

```sh
nix build --no-link .#checks.x86_64-linux.clippy -L
nix build --no-link .#checks.x86_64-linux.nextest -L
nix build --no-link .#checks.x86_64-linux.system-e2e -L
```

Inside `nix develop` / `direnv`, use the Cargo commands below for fast iteration before running `nix flake check -L`.

### Without Nix (standard Linux)

Prerequisites:

- `rustup` (automatically selects the pinned toolchain from `rust-toolchain.toml` with `rustfmt` and `clippy`)
- `cargo-nextest` and `cargo-deny` (`cargo install cargo-nextest cargo-deny --locked`)
- Native build/runtime libraries: `pkg-config`, `fontconfig` development headers, `dbus`, and Wayland/X11/OpenGL runtime libraries (see `nativeBuildInputs`, `buildInputs`, and `runtimeLibs` in `flake.nix` for the exact list)

Inner development loop:

```sh
cargo check -p <crate> --all-targets
cargo nextest run -p <crate>
cargo nextest run -p <crate> <test_name_substring>
cargo clippy -p <crate> --all-targets -- --deny warnings
cargo fmt --all
cargo run --bin torrentide
cargo run --bin torrentide-cli -- list
```

Full pre-commit check suite (mirrors the Nix CI checks):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- --deny warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace
cargo nextest run --workspace
cargo deny check bans licenses sources
cargo deny check advisories # online security advisory audit
cargo build --release --locked -p torrentide -p torrentide-cli
```

GUI end-to-end test (runs against a live display or `xvfb-run` without needing the NixOS VM):

```sh
cargo build -p torrentide --features system-testing -p torrentide-systest
xvfb-run -a cargo run -p torrentide-systest -- --app target/debug/torrentide
```

Only `nixfmt`, `rust-version`, and the isolated NixOS VM desktop-entry test (`--desktop`) require Nix.

## License

[MPL-2.0](LICENSE)

The GUI binary includes [Slint](https://slint.dev) under its GPL-3.0 option and
is therefore distributed under GPL-3.0; the source code and the headless
`torrentide-cli` stay MPL-2.0.
{
  description = "Torrentide — BitTorrent desktop client written in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      crane,
      rust-overlay,
      ...
    }:
    let
      inherit (nixpkgs) lib;

      app = (lib.importTOML ./crates/torrentide/Cargo.toml).package;
      inherit (app) name description;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      workspace = (lib.importTOML ./Cargo.toml).workspace.package;
      toolchainFile = ./rust-toolchain.toml;
      toolchainChannel = (lib.importTOML toolchainFile).toolchain.channel;

      perSystem =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain (
            p: p.rust-bin.fromRustupToolchainFile toolchainFile
          );

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              # Build scripts read UI sources, images and protobuf schemas outside crane's
              # default Cargo fileset.
              (lib.fileset.fileFilter (
                file:
                file.hasExt "slint" || file.hasExt "svg" || file.hasExt "proto" || file.name == "slint-project.json"
              ) ./.)
            ];
          };
          nixSrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
          };

          # deny.toml is not a Cargo source, so cargo-deny gets its own source set; editing
          # the policy then doesn't rebuild the other checks.
          denySrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              ./deny.toml
            ];
          };

          # winit and glutin dlopen these at runtime instead of linking them.
          guiRuntimeLibs = [
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.libGL
            pkgs.fontconfig
            pkgs.libx11
            pkgs.libxcursor
            pkgs.libxi
            pkgs.libxrandr
            pkgs.dbus.lib # rfd dlopens libdbus-1.so.3 to reach the file-chooser portal.
          ];

          commonArgs = {
            inherit src;
            inherit (workspace) version;
            pname = name;
            strictDeps = true;
            # Slint's font stack (fontique) links fontconfig at build time.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.fontconfig ];
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          # The installable app; `args` selects the crates and features it is built from.
          mkPackage =
            args:
            craneLib.buildPackage (
              args
              // {
                inherit cargoArtifacts;
                # Tests run as the `nextest` check.
                doCheck = false;
                nativeBuildInputs = args.nativeBuildInputs ++ [ pkgs.copyDesktopItems ];
                desktopItems = [
                  (pkgs.makeDesktopItem {
                    inherit name;
                    desktopName = "Torrentide";
                    genericName = "BitTorrent Client";
                    comment = description;
                    exec = "${name} %U";
                    icon = name;
                    categories = [
                      "Network"
                      "FileTransfer"
                      "P2P"
                    ];
                    mimeTypes = [
                      "application/x-bittorrent"
                      "x-scheme-handler/magnet"
                    ];
                    keywords = [
                      "torrent"
                      "magnet"
                    ];
                    startupWMClass = name;
                  })
                ];
                postInstall = ''
                  install -Dm644 assets/${name}.svg $out/share/icons/hicolor/scalable/apps/${name}.svg
                '';
                # winit and glutin dlopen their libraries; an rpath finds them without a wrapper
                # whose LD_LIBRARY_PATH would leak into child processes.
                postFixup = ''
                  patchelf --add-rpath ${lib.makeLibraryPath guiRuntimeLibs} $out/bin/${name}
                '';
                meta = {
                  inherit description;
                  homepage = workspace.repository;
                  license = lib.getLicenseFromSpdxId workspace.license;
                  mainProgram = name;
                  platforms = systems;
                };
              }
            );

          # The desktop app and its command-line client; test tools stay out of the release.
          package = mkPackage (
            commonArgs // { cargoExtraArgs = "--locked --package ${name} --package ${name}-cli"; }
          );

          # The app with Slint's system-testing bridge, plus the end-to-end driver that uses it.
          systestPackage = mkPackage (
            commonArgs
            // {
              pname = "${name}-systest";
              cargoExtraArgs = "--locked --package ${name} --package ${name}-systest --features ${name}/system-testing";
            }
          );

          checks = {
            # Builds the installable app, so its desktop entry, icon and rpath are checked too.
            inherit package;

            # The installed app in a logged-in X11 session (Xorg, IceWM, auto-login as root),
            # driven end to end over Slint's system-testing bridge.
            system-e2e = pkgs.testers.runNixOSTest {
              name = "${name}-system-e2e";
              nodes.machine = {
                imports = [ "${nixpkgs}/nixos/tests/common/x11.nix" ];
                environment.systemPackages = [
                  systestPackage
                  pkgs.xdg-utils
                ];
                virtualisation.memorySize = 2048;
              };
              testScript = ''
                machine.wait_for_x()
                # The X server only accepts clients holding the cookie LightDM writes here.
                machine.wait_for_file("/root/.Xauthority")
                machine.succeed(
                    "env DISPLAY=:0 XAUTHORITY=/root/.Xauthority"
                    " DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus"
                    " ${name}-systest --desktop >&2"
                )
              '';
            };
            fmt = craneLib.cargoFmt { inherit (commonArgs) src pname version; };
            clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );

            nextest = craneLib.cargoNextest (
              commonArgs
              // {
                inherit cargoArtifacts;
                # librqbit builds a rustls HTTPS client at session start, which fails without CA
                # certificates; the sandbox has none, so provide the same bundle NixOS ships.
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
              }
            );

            # Licences, bans and sources only: the advisory database needs network access,
            # which the Nix sandbox does not allow; advisories run as a CI job instead.
            deny = craneLib.cargoDeny {
              inherit (commonArgs) pname version;
              src = denySrc;
            };

            nixfmt = pkgs.runCommand "${name}-nixfmt" { nativeBuildInputs = [ pkgs.nixfmt ]; } ''
              find ${nixSrc} -name '*.nix' -exec nixfmt --check {} +
              touch $out
            '';
            # Cargo cannot read rust-toolchain.toml, so `rust-version` is the one unavoidable copy.
            rust-version = pkgs.runCommand "${name}-rust-version" { } (
              if lib.versions.majorMinor toolchainChannel == workspace.rust-version then
                "touch $out"
              else
                ''
                  echo "Cargo.toml rust-version (${workspace.rust-version}) != rust-toolchain.toml channel (${toolchainChannel})" >&2
                  exit 1
                ''
            );
          };
        in
        {
          inherit checks;
          packages.default = package;
          # `checks` pulls in every check's build inputs (toolchain, cargo-nextest) without re-listing them.
          devShells.default =
            let
              # Mason's prebuilt codelldb does not run on NixOS; LazyVim finds this one on PATH.
              codelldb = pkgs.vscode-extensions.vadimcn.vscode-lldb;
            in
            craneLib.devShell {
              inherit checks;
              name = "${name}-devshell";
              shellHook = ''
                mkdir -p .sdk/bin
                ln -sf "${codelldb}/share/vscode/extensions/vadimcn.vscode-lldb/adapter/codelldb" .sdk/bin/codelldb
                export PATH="$PWD/.sdk/bin:$PATH"
                export LD_LIBRARY_PATH="${lib.makeLibraryPath guiRuntimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
                echo "${name} dev shell: $(rustc --version)"
              '';
            };
          formatter = pkgs.nixfmt-tree;
        };

      bySystem = lib.genAttrs systems perSystem;
    in
    {
      checks = lib.mapAttrs (_: outputs: outputs.checks) bySystem;
      packages = lib.mapAttrs (_: outputs: outputs.packages) bySystem;
      devShells = lib.mapAttrs (_: outputs: outputs.devShells) bySystem;
      formatter = lib.mapAttrs (_: outputs: outputs.formatter) bySystem;
    };
}

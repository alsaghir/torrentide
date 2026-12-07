{
  description = "Torrentide — BitTorrent desktop client written in Rust";

  # ============================================================================
  # Flake inputs (exact revisions are pinned in flake.lock)
  # ============================================================================
  inputs = {
    # Package set providing system libraries (Wayland, OpenGL, fontconfig, etc.),
    # CLI tools (cargo-nextest, cargo-deny, nixfmt), and the NixOS VM test runner.
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # Crane builds Cargo workspaces in Nix by splitting dependency compilation
    # (`buildDepsOnly`) from workspace compilation (`buildPackage`/checks), so
    # editing your own Rust/Slint files does not recompile third-party crates.
    crane.url = "github:ipetkov/crane";

    # Reads the exact Rust toolchain declared in `rust-toolchain.toml` without
    # re-importing nixpkgs with an overlay (`nixpkgs.legacyPackages` is used
    # directly). `follows` avoids evaluating a second copy of nixpkgs.
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      crane,
      fenix,
      ...
    }:
    let
      inherit (nixpkgs) lib;

      # ========================================================================
      # Project configuration — SINGLE SOURCE OF TRUTH
      #
      # To reuse this flake in another Rust project, edit ONLY this block.
      # Everything below derives from `project` and the Cargo/toolchain TOMLs.
      # ========================================================================
      workspace = (lib.importTOML ./Cargo.toml).workspace.package;
      app = (lib.importTOML ./crates/torrentide/Cargo.toml).package;
      toolchainFile = ./rust-toolchain.toml;
      toolchainChannel = (lib.importTOML toolchainFile).toolchain.channel;

      project = {
        # Derived directly from Cargo.toml so names, version, licence and URLs never drift.
        inherit (app) name description;
        inherit (workspace) version repository license;
        rustVersion = workspace.rust-version;

        # Target architectures exposed by packages, checks, devShells and formatter.
        systems = [
          "x86_64-linux"
          "aarch64-linux"
        ];

        # Paths to manifests and policy files outside Cargo's default source set.
        inherit toolchainFile;
        # Hash of the rustup manifest for `rust-toolchain.toml` (update on Rust bumps).
        toolchainSha256 = "sha256-W3A3rtdDaQW5yOvFr5JVTfngRUCKKUqPCPIW/3aH0nM=";
        denyFile = ./deny.toml;

        # Non-Rust files read by build scripts (`build.rs`) that crane's
        # `commonCargoSources` filter would otherwise strip out of the sandbox.
        extraSourceExtensions = [
          "slint"
          "svg"
          "proto"
        ];
        extraSourceNames = [ "slint-project.json" ];

        # Workspace crates installed by `packages.default` (excludes test-only crates).
        releasePackages = [
          app.name
          "${app.name}-cli"
        ];

        # Freedesktop desktop entry and icon installed alongside the GUI binary.
        desktop = {
          desktopName = "Torrentide";
          genericName = "BitTorrent Client";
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
          iconPath = "assets/${app.name}.svg";
        };

        # End-to-end GUI system test (`runNixOSTest` boots a real X11 VM and drives
        # the app over Slint's system-testing bridge).
        systest = {
          package = "${app.name}-systest";
          feature = "${app.name}/system-testing";
          vmMemoryMb = 2048;
        };

        # Build-time tools executed on the build host (e.g. pkg-config, cmake).
        nativeBuildInputs = pkgs: [ pkgs.pkg-config ];

        # Native C libraries linked at compile time (Slint's fontique links fontconfig).
        buildInputs = pkgs: [ pkgs.fontconfig ];

        # Shared libraries loaded dynamically at runtime via `dlopen` (winit/glutin
        # GUI stack, plus libdbus for rfd's XDG file-chooser portal). Injected via
        # `patchelf --add-rpath` on packaged binaries and `LD_LIBRARY_PATH` in devShell.
        runtimeLibs = pkgs: [
          pkgs.wayland
          pkgs.libxkbcommon
          pkgs.libGL
          pkgs.fontconfig
          pkgs.libx11
          pkgs.libxcursor
          pkgs.libxi
          pkgs.libxrandr
          pkgs.dbus.lib
        ];

        # Extra tools added only to the interactive devShell (beyond check tools).
        extraDevPackages = _pkgs: [ ];
      };

      # ========================================================================
      # Generic Rust + Crane builder (reusable across projects as-is)
      # ========================================================================
      perSystem =
        system:
        let
          # Reuse nixpkgs directly without applying an overlay (faster evaluation).
          pkgs = nixpkgs.legacyPackages.${system};

          # Bind crane to the exact Rust version and components declared in
          # `rust-toolchain.toml` via fenix. Passing a function lets crane splice
          # the toolchain properly if cross-compiling.
          craneLib = (crane.mkLib pkgs).overrideToolchain (
            p:
            fenix.packages.${p.stdenv.hostPlatform.system}.fromToolchainFile {
              file = project.toolchainFile;
              sha256 = project.toolchainSha256;
            }
          );

          # --------------------------------------------------------------------
          # Filtered source sets (`lib.fileset`)
          #
          # Nix hashes the input directory to decide whether to rebuild. Filtering
          # out docs, README, flake.nix, etc. ensures unrelated edits never
          # invalidate Rust builds.
          # --------------------------------------------------------------------
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              # Cargo.toml, Cargo.lock, .rs files, and standard Cargo assets.
              (craneLib.fileset.commonCargoSources ./.)
              # Additional files consumed by build.rs (UI definitions, icons, protos).
              (lib.fileset.fileFilter (
                file:
                (lib.any file.hasExt project.extraSourceExtensions) || (lib.elem file.name project.extraSourceNames)
              ) ./.)
            ];
          };

          # Only `.nix` files — editing Rust code will not re-run `nixfmt`.
          nixSrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
          };

          # Cargo manifests + `deny.toml` — editing `deny.toml` re-runs only `deny`
          # without triggering clippy/nextest/package rebuilds.
          denySrc = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              project.denyFile
            ];
          };

          guiRuntimeLibs = project.runtimeLibs pkgs;
          packageFlags = lib.concatMapStringsSep " " (p: "--package ${p}") project.releasePackages;

          # --------------------------------------------------------------------
          # Shared Cargo build arguments & cached dependency layers
          #
          # `buildDepsOnly` replaces all workspace `.rs` files with empty stubs
          # (`mkDummySrc`) and compiles every Cargo.lock dependency once into a
          # Nix store artifact (`target/`). Downstream derivations copy that
          # store artifact and compile only our workspace crates.
          # --------------------------------------------------------------------
          commonArgs = {
            inherit src;
            inherit (project) version;
            pname = project.name;
            # Enforces clean separation between build-host tools (`nativeBuildInputs`)
            # and target-host libraries (`buildInputs`).
            strictDeps = true;
            nativeBuildInputs = project.nativeBuildInputs pkgs;
            buildInputs = project.buildInputs pkgs;
          };

          # Cached dependencies for default feature flags (shared by `package`,
          # `clippy`, and `nextest`). Rebuilt ONLY when Cargo.toml/Cargo.lock changes.
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          # `systestPackage` enables an extra Cargo feature (`system-testing`), which
          # changes Slint's compile flags. Giving it its own `buildDepsOnly` layer
          # keeps its compiled Slint/dependency cache warm across `.rs`/`.slint` edits.
          systestArgs = commonArgs // {
            pname = project.systest.package;
            cargoExtraArgs = "--locked --package ${project.name} --package ${project.systest.package} --features ${project.systest.feature}";
          };
          systestCargoArtifacts = craneLib.buildDepsOnly (
            systestArgs
            // {
              # systest only builds binaries, so skip caching unit-test dev-deps here.
              doCheck = false;
            }
          );

          # --------------------------------------------------------------------
          # Package builder (installs binaries, .desktop file, icon, and rpath)
          # --------------------------------------------------------------------
          mkPackage =
            args:
            craneLib.buildPackage (
              {
                inherit cargoArtifacts;
              }
              // args
              // {
                # Unit/integration tests run in the dedicated `checks.nextest` derivation.
                doCheck = false;
                nativeBuildInputs = args.nativeBuildInputs ++ [ pkgs.copyDesktopItems ];
                desktopItems = [
                  (pkgs.makeDesktopItem {
                    inherit (project) name;
                    inherit (project.desktop)
                      desktopName
                      genericName
                      categories
                      mimeTypes
                      keywords
                      ;
                    comment = project.description;
                    exec = "${project.name} %U";
                    icon = project.name;
                    startupWMClass = project.name;
                  })
                ];
                postInstall = ''
                  install -Dm644 ${project.desktop.iconPath} \
                    $out/share/icons/hicolor/scalable/apps/${project.name}.svg
                '';
                # Patch ELF rpath instead of wrapping with LD_LIBRARY_PATH so library
                # paths never leak into child processes (file managers, browsers, etc.).
                postFixup = ''
                  patchelf --add-rpath ${lib.makeLibraryPath guiRuntimeLibs} $out/bin/${project.name}
                '';
                meta = {
                  inherit (project) description;
                  homepage = project.repository;
                  license = lib.getLicenseFromSpdxId project.license;
                  mainProgram = project.name;
                  platforms = project.systems;
                };
              }
            );

          # Installable release package (`nix build` / `nix run`).
          package = mkPackage (commonArgs // { cargoExtraArgs = "--locked ${packageFlags}"; });

          # Instrumented desktop binary + end-to-end driver used inside the NixOS VM.
          systestPackage = mkPackage (systestArgs // { cargoArtifacts = systestCargoArtifacts; });

          # --------------------------------------------------------------------
          # Checks (`nix flake check -L` runs all of these plus `packages.default`)
          # Run a single check with:
          #   nix build --no-link .#checks.<system>.<name> -L
          # --------------------------------------------------------------------
          checks = {
            # Full-OS GUI end-to-end test in a headless X11 VM (Xorg + IceWM + D-Bus)
            # verifying desktop launch, magnet handler, downloads, and persistence.
            system-e2e = pkgs.testers.runNixOSTest {
              name = "${project.name}-system-e2e";
              nodes.machine = {
                imports = [ "${nixpkgs}/nixos/tests/common/x11.nix" ];
                environment.systemPackages = [
                  systestPackage
                  pkgs.xdg-utils
                ];
                virtualisation.memorySize = project.systest.vmMemoryMb;
              };
              testScript = ''
                machine.wait_for_x()
                # Xorg requires clients to present the auth cookie written by LightDM.
                machine.wait_for_file("/root/.Xauthority")
                machine.succeed(
                    "env DISPLAY=:0 XAUTHORITY=/root/.Xauthority"
                    " DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus"
                    " ${project.systest.package} --desktop >&2"
                )
              '';
            };

            # Rust formatting check (`cargo fmt --all -- --check`).
            fmt = craneLib.cargoFmt {
              inherit (commonArgs) src pname version;
            };

            # Lint check across all targets (lib, bins, tests, examples) with warnings denied.
            clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );

            # Workspace test suite via cargo-nextest (one isolated process per test).
            nextest = craneLib.cargoNextest (
              commonArgs
              // {
                inherit cargoArtifacts;
                # The Nix build sandbox has no /etc/ssl/certs; librqbit initializes a
                # rustls HTTPS client on startup, so provide nixpkgs' CA bundle.
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
              }
            );

            # Licence, dependency-ban, and source-origin checks (offline; advisories
            # require network access and run in CI via `cargo deny check advisories`).
            deny = craneLib.cargoDeny {
              inherit (commonArgs) pname version;
              src = denySrc;
            };

            # Verify every `.nix` file follows RFC 166 formatting (`nix fmt`).
            nixfmt = pkgs.runCommand "${project.name}-nixfmt" { nativeBuildInputs = [ pkgs.nixfmt ]; } ''
              find ${nixSrc} -name '*.nix' -exec nixfmt --check {} +
              touch $out
            '';

            # Guard against Cargo.toml `rust-version` drifting from `rust-toolchain.toml`
            # (Cargo cannot read rust-toolchain.toml directly).
            rust-version = pkgs.runCommand "${project.name}-rust-version" { } (
              if lib.versions.majorMinor toolchainChannel == project.rustVersion then
                "touch $out"
              else
                ''
                  echo "Cargo.toml rust-version (${project.rustVersion}) != rust-toolchain.toml channel (${toolchainChannel})" >&2
                  exit 1
                ''
            );
          };
        in
        {
          inherit checks;
          packages.default = package;

          # --------------------------------------------------------------------
          # Interactive dev shell (`nix develop` / direnv `.envrc`)
          #
          # Passing `inherit checks;` tells `craneLib.devShell` to automatically
          # include the Rust toolchain and every build/check tool (pkg-config,
          # fontconfig, cargo-nextest, cargo-deny, nixfmt) without re-listing them.
          # --------------------------------------------------------------------
          devShells.default =
            let
              # Mason's prebuilt codelldb binary is dynamically linked against FHS paths
              # and fails on NixOS; symlink nixpkgs' adapter into `.sdk/bin` for LazyVim.
              codelldb = pkgs.vscode-extensions.vadimcn.vscode-lldb;
            in
            craneLib.devShell {
              inherit checks;
              name = "${project.name}-devshell";
              packages = project.extraDevPackages pkgs;
              shellHook = ''
                mkdir -p .sdk/bin
                ln -sf "${codelldb}/share/vscode/extensions/vadimcn.vscode-lldb/adapter/codelldb" .sdk/bin/codelldb
                export PATH="$PWD/.sdk/bin:$PATH"
                export LD_LIBRARY_PATH="${lib.makeLibraryPath guiRuntimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
                echo "${project.name} dev shell: $(rustc --version)"
              '';
            };

          # `nix fmt` formats all `.nix` files in the repo using RFC 166 `nixfmt`.
          formatter = pkgs.nixfmt-tree;
        };

      # Evaluate `perSystem` once per supported architecture, then transpose into
      # the standard flake output schema (`<output>.<system>.<attr>`).
      bySystem = lib.genAttrs project.systems perSystem;
    in
    {
      checks = lib.mapAttrs (_: outputs: outputs.checks) bySystem;
      packages = lib.mapAttrs (_: outputs: outputs.packages) bySystem;
      devShells = lib.mapAttrs (_: outputs: outputs.devShells) bySystem;
      formatter = lib.mapAttrs (_: outputs: outputs.formatter) bySystem;
    };
}

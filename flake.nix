{
  description = "krax — a terminal multiplexer driven by Alt chords (Rust + libghostty-vt + Lua)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?rev=78cc855faf4382e44b781c23bf9f456b924ef0e2";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Exact vt-1.0.2 commit matching libghostty-rs, forn and hexe.
    ghostty.url = "github:ghostty-org/ghostty/573c4a21e02311ae87844af26b6a7a179f82858e";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      ghostty,
      ...
    }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        rustToolchain = pkgs.rust-bin.stable."1.100.0".default.override {
          extensions = [
            "rust-src"
            "clippy"
            "rustfmt"
            "rust-analyzer"
          ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        ghosttyLib = ghostty.packages.${system}.libghostty-vt;

        muslTarget = "${pkgs.stdenv.hostPlatform.parsed.cpu.name}-unknown-linux-musl";
        zigMuslTarget = "${pkgs.stdenv.hostPlatform.parsed.cpu.name}-linux-musl";
        muslTargetUnderscore = pkgs.lib.replaceStrings [ "-" ] [ "_" ] muslTarget;
        muslTargetUpper = pkgs.lib.toUpper muslTargetUnderscore;
        muslCc = pkgs.pkgsStatic.stdenv.cc;

        ghosttyLibStatic = ghosttyLib.overrideAttrs (old: {
          zigBuildFlags = (old.zigBuildFlags or [ ]) ++ [
            "-Dtarget=${zigMuslTarget}"
          ];
        });

        rustToolchainStatic = rustToolchain.override {
          targets = [ muslTarget ];
        };

        rustPlatformStatic = pkgs.makeRustPlatform {
          cargo = rustToolchainStatic;
          rustc = rustToolchainStatic;
        };

        krax = rustPlatform.buildRustPackage {
          pname = "krax";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };

          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.clang
            pkgs.mold
          ];
          buildInputs = [ ghosttyLib ];

          # Integration tests spawn PTYs and a server; run them in the dev shell instead.
          doCheck = false;

          postInstall = ''
            mkdir -p $out/share/krax
            cp -r runtime $out/share/krax/runtime
            cp config/init.lua $out/share/krax/init.lua.example
          '';

          meta = {
            description = "Terminal multiplexer with Alt-chord bindings, floats and a Lua config";
            mainProgram = "krax";
            platforms = [
              "x86_64-linux"
              "aarch64-linux"
            ];
          };
        };

        kraxStatic = rustPlatformStatic.buildRustPackage (
          {
            pname = "krax-static";
            version = "0.1.0";
            src = pkgs.lib.cleanSource ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
              allowBuiltinFetchGit = true;
            };

            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.removeReferencesTo
            ];
            buildInputs = [ ghosttyLibStatic ];

            buildPhase = ''
              runHook preBuild
              export PKG_CONFIG_ALLOW_CROSS=1
              cargo build --release --offline --target ${muslTarget}
              runHook postBuild
            '';

            installPhase = ''
              runHook preInstall
              install -Dm755 target/${muslTarget}/release/krax $out/bin/krax
              runHook postInstall
            '';

            postFixup = ''
              remove-references-to -t ${rustToolchainStatic} $out/bin/*
            '';

            allowedReferences = [ ];

            doCheck = false;

            meta = {
              description = "Static musl build of krax for portable use across Linux distros";
              mainProgram = "krax";
              platforms = [
                "x86_64-linux"
                "aarch64-linux"
              ];
            };
          }
          // {
            "CC_${muslTargetUnderscore}" = "${muslCc}/bin/${muslCc.targetPrefix}cc";
            "AR_${muslTargetUnderscore}" = "${muslCc}/bin/${muslCc.targetPrefix}ar";
            "CARGO_TARGET_${muslTargetUpper}_LINKER" = "${muslCc}/bin/${muslCc.targetPrefix}cc";
            "CARGO_TARGET_${muslTargetUpper}_RUSTFLAGS" =
              "-C target-feature=+crt-static --remap-path-prefix=${rustToolchainStatic}=/rustc";
          }
        );
      in
      {
        packages = {
          inherit krax;
          static = kraxStatic;
          default = krax;
        };

        apps = {
          krax = {
            type = "app";
            program = "${krax}/bin/krax";
            meta.description = "Run krax";
          };
          default = self.apps.${system}.krax;
        };

        devShells.default = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.clang
            pkgs.mold
            pkgs.pkg-config
            ghosttyLib
            pkgs.lua5_4
            pkgs.socat
          ];

          RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
        };
      }
    );
}

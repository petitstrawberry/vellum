{
  description = "Vellum image and PDF viewer development environment";

  nixConfig = {
    extra-substituters = [ "https://scarlet-rust-toolchain.cachix.org" ];
    extra-trusted-public-keys = [
      "scarlet-rust-toolchain.cachix.org-1:p+coBExi0nNTIvWF/oM9H9/1/GhwFtqGZ2Vs+4pYl6o="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    # The Scarlet toolchain and its Cargo builder.
    scarlet-rust-toolchain.url = "github:petitstrawberry/scarlet-rust-nix/4fc8f51c28700bcdf99d3e6a9df8efe7345ccef7";
    scarlet-sdk = {
      url = "github:petitstrawberry/scarlet-sdk";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      scarlet-rust-toolchain,
      scarlet-sdk,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f system);

      mkSystem =
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          rustToolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          imageTools = [
            pkgs.coreutils
            pkgs.e2fsprogs
            pkgs.mtools
          ];

          cargo-scarlet-plugin-limine = rustPlatform.buildRustPackage {
            pname = "cargo-scarlet-plugin-limine";
            version = "0.1.0";
            src = scarlet-sdk;
            buildAndTestSubdir = "cargo-scarlet-plugin-limine";
            cargoLock.lockFile = "${scarlet-sdk}/Cargo.lock";
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postInstall = ''
              wrapProgram "$out/bin/cargo-scarlet-plugin-limine" \
                --prefix PATH : ${pkgs.lib.makeBinPath ([ pkgs.git ] ++ imageTools)}
            '';
          };

          cargoScarletRuntimeTools = [
            rustToolchain
            cargo-scarlet-plugin-limine
            pkgs.git
            pkgs.pkg-config
            pkgs.curl
          ]
          ++ imageTools;

          cargo-scarlet = rustPlatform.buildRustPackage {
            pname = "cargo-scarlet";
            version = "0.1.0";
            src = scarlet-sdk;
            buildAndTestSubdir = "cargo-scarlet";
            cargoLock.lockFile = "${scarlet-sdk}/Cargo.lock";
            nativeBuildInputs = [ pkgs.makeWrapper ];
            nativeCheckInputs = imageTools ++ [ pkgs.curl ];
            postInstall = ''
              wrapProgram "$out/bin/cargo-scarlet" \
                --prefix PATH : ${pkgs.lib.makeBinPath cargoScarletRuntimeTools} \
                --set CARGO_NET_GIT_FETCH_WITH_CLI true \
                --set SCARLET_CACHED_RUST_TOOLCHAIN ${rustToolchain} \
                --set SCARLET_RUST_TOOLCHAIN ${rustToolchain}
            '';
          };

          # Scarlet artifacts, for Scarlet images to compose:
          #
          #   scarlet-aarch64  bin/vellum
          #   scarlet-riscv64  bin/vellum
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./.cargo
              ./Cargo.toml
              ./Cargo.lock
              ./LICENSE
              ./vendor
              ./vellum-core
              ./vellum
            ];
          };
          scarlet = arch: target: scarlet-rust-toolchain.lib.buildRustPackage {
            inherit pkgs src target;
            name = "vellum-scarlet-${arch}";
            cargoHash = "sha256-/xzTKE9Tq+DB0y4nKsH2ZM+UlY2VTaW//NVu8xLoRtA=";
            package = "vellum";
            bins = [ "vellum" ];
            postInstall = ''
              install -Dm644 ${src}/LICENSE $out/share/licenses/vellum/LICENSE
            '';
          };
          scarlet-aarch64 = scarlet "aarch64" "aarch64-unknown-scarlet";
          scarlet-riscv64 = scarlet "riscv64" "riscv64gc-unknown-scarlet";
        in
        {
          packages = {
            inherit cargo-scarlet cargo-scarlet-plugin-limine scarlet-aarch64 scarlet-riscv64;
            default = cargo-scarlet;
          };

          devShell = pkgs.mkShell {
            packages = [
              rustToolchain
              cargo-scarlet
              cargo-scarlet-plugin-limine
              pkgs.git
              pkgs.pkg-config
              pkgs.curl
            ]
            ++ imageTools;

            shellHook = ''
              export CARGO_NET_GIT_FETCH_WITH_CLI=true
              export SCARLET_CACHED_RUST_TOOLCHAIN=${rustToolchain}
              export SCARLET_RUST_TOOLCHAIN=${rustToolchain}
            '';
          };
        };
    in
    {
      packages = forAllSystems (system: (mkSystem system).packages);
      devShells = forAllSystems (system: {
        default = (mkSystem system).devShell;
      });
    };
}

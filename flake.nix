{
  description = "Disposable development VMs driven from a CLI";

  # CI pushes main's builds here. Nix asks before trusting a flake's
  # substituter, so this offers the cache rather than imposing it.
  nixConfig = {
    extra-substituters = [ "https://vitro.cachix.org" ];
    extra-trusted-public-keys = [ "vitro.cachix.org-1:649aPpp2DJa0LqG49qsSUpoE50NavN5WGKwaLwyL+h8=" ];
  };

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";
    rust-overlay = {
      url = "git+https://github.com/oxalica/rust-overlay?shallow=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    nix-github-release = {
      url = "github:lambdalisue/nix-github-release/v0.1.3";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
      nix-github-release,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: rust);
          # The tag this flake was fetched at, from VERSION; see
          # github:lambdalisue/nix-github-release.
          version = nix-github-release.lib.version { inherit self; };
          build = {
            pname = "vitro";
            # Cargo.toml's placeholder, so the dependency layer stays cached
            # across releases; the package itself is stamped with the version.
            version = "0.0.0";
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
              ];
            };
            strictDeps = true;
            buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.libiconv ];
            # The tests run in CI and with `just test`.
            doCheck = false;
          };
          vitro = craneLib.buildPackage (
            nix-github-release.lib.stampCargo { inherit pkgs version; } (
              build
              // {
                cargoArtifacts = craneLib.buildDepsOnly build;
                nativeBuildInputs = [ pkgs.installShellFiles ];
                # The scripts come from the binary itself, so they can only be
                # made where it runs.
                postInstall = lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
                  installShellCompletion --cmd vitro \
                    --bash <($out/bin/vitro completions bash) \
                    --fish <($out/bin/vitro completions fish) \
                    --zsh <($out/bin/vitro completions zsh)
                '';
                meta = {
                  description = "Disposable development VMs driven from a CLI";
                  homepage = "https://github.com/lambdalisue/vitro";
                  license = lib.licenses.mit;
                  mainProgram = "vitro";
                };
              }
            )
          );
        in
        {
          inherit vitro;
          default = vitro;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        in
        {
          # Compile and link the macOS binaries on Linux; running them still
          # takes a Mac. The SDK is a build input only.
          cross = pkgs.mkShell {
            packages = [
              (rust.override {
                targets = [
                  "aarch64-apple-darwin"
                  "x86_64-apple-darwin"
                ];
              })
              pkgs.cargo-zigbuild
              pkgs.just
            ];
            # Rust's own minimum macOS versions. cargo-zigbuild before 0.24 ignores
            # MACOSX_DEPLOYMENT_TARGET and drops every other way to name one, and zig's
            # default is newer; so name them where it calls zig.
            CARGO_ZIGBUILD_ZIG_PATH = pkgs.writeShellScript "zig" ''
              set -- "''${@/aarch64-macos-none/aarch64-macos.11.0-none}"
              exec ${pkgs.zig}/bin/zig "''${@/x86_64-macos-none/x86_64-macos.10.12-none}"
            '';
            SDKROOT = pkgs.runCommand "macos-sdk-26.1" { } ''
              mkdir -p "$out"
              tar -xJf ${
                pkgs.fetchurl {
                  url = "https://github.com/joseluisq/macosx-sdks/releases/download/26.1/MacOSX26.1.sdk.tar.xz";
                  sha256 = "beee7212d265a6d2867d0236cc069314b38d5fb3486a6515734e76fa210c784c";
                }
              } --strip-components=1 -C "$out"
            '';
          };
          default = pkgs.mkShell {
            packages = [
              rust
              pkgs.just
              # vitro drives guests by spawning these; pinning them keeps the
              # QEMU command line reproducible across contributors.
              pkgs.qemu
              pkgs.openssh
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.libiconv ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}

{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-parts.url = "github:hercules-ci/flake-parts";
  };

  outputs =
    { flake-parts, ... }@inputs:
    flake-parts.lib.mkFlake { inherit inputs; } {
      perSystem =
        {
          system,
          ...
        }:
        let
          pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [
              inputs.rust-overlay.overlays.default
            ];
          };
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          nixConfig = ''
            experimental-features = nix-command flakes
            sandbox = false
            build-users-group =
          '';
          buildMoatBinary =
            name: description:
            pkgs.rustPlatform.buildRustPackage {
              pname = name;
              inherit version;
              # Exclude the host devshell's clang/mold linker configuration from the
              # Nix build, which uses the standard Nix toolchain instead.
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.unions [
                  ./Cargo.lock
                  ./Cargo.toml
                  ./src
                  ./tests
                ];
              };
              cargoLock = {
                lockFile = ./Cargo.lock;
              };
              cargoBuildFlags = [
                "--bin"
                name
              ];
              doCheck = false;
              meta = {
                inherit description;
                mainProgram = name;
              };
            };
          image = pkgs.dockerTools.buildImage {
            name = "nix-moat";
            # Leaving tag unset lets nixpkgs derive a deterministic tag from the image.
            copyToRoot = with pkgs; [
              bash
              coreutils
              dockerTools.binSh
              dockerTools.caCertificates
              dockerTools.fakeNss
              dockerTools.usrBinEnv
              gitMinimal
              nix
            ];
            includeNixDB = true;
            config = {
              Cmd = [
                "/bin/nix"
                "develop"
                ".#moat"
                "--command"
                "moat-server"
              ];
              Env = [
                "HOME=/root"
                "NIX_CONFIG=${nixConfig}"
                "PATH=/bin"
                "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt"
              ];
              WorkingDir = "/";
            };
            extraCommands = ''
              chmod u+w etc
              mkdir -p etc/nix root tmp
              cat > etc/nix/nix.conf <<EOF
              ${nixConfig}EOF
              chmod 1777 tmp
              chmod 700 root
            '';
            meta = {
              description = "Pinned Nix OCI image with minimal bootstrap tools for moat containers";
            };
          };
        in
        {
          packages = {
            inherit image;
            moat = buildMoatBinary "moat" "Client forwarding commands to a project's moat server";
            moat-server = buildMoatBinary "moat-server" "Server running commands forwarded by the moat client";
          };
          devShells = {
            default = pkgs.mkShellNoCC {
              packages = with pkgs; [
                (rust-bin.stable."1.100.1".default.override {
                  extensions = [
                    "rust-src"
                    "rust-analyzer"
                    "llvm-tools-preview"
                  ];
                })

                cargo-llvm-cov
                clang
                git
                mold
                nixfmt
                skills
                typos
              ];
            };
          };
        };

      systems = [
        "x86_64-linux"
      ];
    };
}

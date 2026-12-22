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
        in
        {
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

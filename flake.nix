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
    let
      nixMoat = import ./lib {
        src = ./.;
        rustOverlay = inputs.rust-overlay.overlays.default;
      };
    in
    flake-parts.lib.mkFlake { inherit inputs; } {
      flake.lib = {
        inherit (nixMoat) mkMoat;
      };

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
          packages = nixMoat.mkPackages pkgs;
        in
        {
          packages = {
            inherit (packages)
              image
              moat
              moat-ctl
              moat-launcher
              moat-server
              ;
          };
          devShells = {
            default = pkgs.mkShellNoCC {
              packages = with pkgs; [
                (pkgs.rust-bin.stable.${nixMoat.rustVersion}.default.override {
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

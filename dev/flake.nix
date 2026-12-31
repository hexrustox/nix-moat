{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixpkgs-unstable";
    release.url = "path:../release";
    rust-overlay.follows = "release/rust-overlay";
    flake-parts.url = "github:hercules-ci/flake-parts";
  };

  outputs =
    { flake-parts, ... }@inputs:
    let
      nixMoat = import ../lib;
      inherit (import ../lib/rust-version.nix) rustVersion;
    in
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
          packages = nixMoat.mkMoatPackages {
            inherit pkgs;
            prebuilt = false;
          };
          devShells = {
            default = pkgs.mkShell {
              packages = with pkgs; [
                (pkgs.rust-bin.stable.${rustVersion}.default.override {
                  extensions = [
                    "rust-src"
                    "rust-analyzer"
                  ];
                })

                cargo-nextest
                convco
                go-task
                lefthook
                nixfmt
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

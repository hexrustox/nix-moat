{
  description = "Pinned x86_64-linux Rust toolchain for nix-moat releases";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      inherit (import ../lib/rust-version.nix) rustVersion;
      nixMoat = import ../lib;
    in
    {
      packages.${system} = nixMoat.mkMoatPackages {
        inherit pkgs;
        prebuilt = false;
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          pkgs.rust-bin.stable.${rustVersion}.default
        ];
      };
    };
}

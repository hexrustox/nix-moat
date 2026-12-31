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
      compiled = nixMoat.mkMoatPackages {
        inherit pkgs;
        prebuilt = false;
      };
      archive =
        pkgs.runCommand "nix-moat-release-archive"
          {
            nativeBuildInputs = [
              pkgs.gnutar
              pkgs.gzip
            ];
          }
          ''
            mkdir -p staging/bin
            ${pkgs.lib.concatMapStrings
              (binary: ''
                install -Dm0755 "${compiled.${binary}}/bin/${binary}" "staging/bin/${binary}"
              '')
              [
                "moat"
                "moat-ctl"
                "moat-launcher"
                "moat-server"
              ]
            }
            tar \
              --sort=name \
              --mtime='@0' \
              --owner=0 \
              --group=0 \
              --numeric-owner \
              -C staging \
              -cf archive.tar \
              bin
            gzip -n archive.tar
            install -Dm0644 archive.tar.gz "$out"
          '';
    in
    {
      packages.${system} = compiled // {
        inherit archive;
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          pkgs.rust-bin.stable.${rustVersion}.default
        ];
      };
    };
}

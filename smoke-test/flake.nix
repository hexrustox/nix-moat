{
  inputs = {
    nix-moat.url = "git+file://@NIX_MOAT_CHECKOUT@";
    dev.url = "git+file://@NIX_MOAT_CHECKOUT@?dir=dev";
    nixpkgs.follows = "dev/nixpkgs";
    rust-overlay.follows = "dev/rust-overlay";
  };

  outputs =
    {
      nix-moat,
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
      moat = nix-moat.lib.mkMoat {
        inherit pkgs;
        prebuilt = false;
        watchFiles = [
          "flake.nix"
          "flake.lock"
        ];
        podmanOptions = builtins.fromJSON (builtins.readFile ./podman-options.json);
      };
    in
    {
      devShells.${system} = {
        default = pkgs.mkShellNoCC {
          name = "smoke-test";
          packages = moat.hostDevShell.packages;
          shellHook = moat.hostDevShell.shellHook;
        };
        moat = pkgs.mkShellNoCC {
          packages =
            moat.moatDevShell.packages
            ++ (with pkgs; [
              hello
              fishMinimal
              helix
            ]);
          shellHook = moat.moatDevShell.shellHook;
        };
      };
    };
}

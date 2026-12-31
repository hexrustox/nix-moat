{
  inputs = {
    nix-moat.url = "github:hexrustox/nix-moat?ref=v0.1.0";
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixpkgs-unstable";
  };

  outputs =
    {
      nix-moat,
      nixpkgs,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      moat = nix-moat.lib.mkMoat {
        inherit pkgs;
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
            ]);
          shellHook = moat.moatDevShell.shellHook;
        };
      };
    };
}

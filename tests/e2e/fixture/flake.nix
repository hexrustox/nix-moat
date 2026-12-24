{
  inputs = {
    nix-moat.url = "path:./nix-moat";
    nixpkgs.follows = "nix-moat/rust-overlay/nixpkgs";
  };

  outputs =
    { nix-moat, nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      layers = nix-moat.lib.nixMoat.layers pkgs;
      fixtureMoatPackage = pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
        printf 'moat-tool\n'
      '';
      moat = nix-moat.lib.nixMoat.mkMoat {
        inherit pkgs;
        moatPackages = [ fixtureMoatPackage ];
        watchFiles = [ "flake.nix" ];
        podmanOptions = builtins.fromJSON (builtins.readFile ./podman-options.json);
      };
      layerStorePaths =
        layer:
        map (root: builtins.unsafeDiscardStringContext root.outPath) layer.roots
        ++ map (source: builtins.unsafeDiscardStringContext source) layer.pinnedSources;
    in
    {
      packages.${system} = {
        image = moat.image;
        layer-deps = layers.deps.target;
        layer-crates = layers.crates.target;
        layer-binaries = layers.binaries.target;
      };
      devShells.${system} = {
        host = moat.hostDevShell;
        moat = moat.moatDevShell;
      };
      layerKeys.${system} = {
        deps = layers.deps.key;
        crates = layers.crates.key;
        binaries = layers.binaries.key;
      };
      layerPaths.${system} = {
        deps = layerStorePaths layers.deps;
        crates = layerStorePaths layers.crates;
        binaries = layerStorePaths layers.binaries;
      };
      fixtureMoatPackagePaths.${system} = [
        (builtins.unsafeDiscardStringContext fixtureMoatPackage.outPath)
      ];
    };
}

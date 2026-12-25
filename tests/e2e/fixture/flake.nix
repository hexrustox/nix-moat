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
      withPathContext =
        source:
        builtins.appendContext source {
          ${source} = {
            path = true;
          };
        };
      extraDependencyEnabled = builtins.pathExists ./extra-dependency;
      dependencyWarmingFailureEnabled = builtins.pathExists ./fail-dependency-warming;
      controlledDependency = pkgs.writeText "nix-moat-e2e-controlled-dependency" (
        builtins.readFile ./controlled-dependency.txt
      );
      dependencyRoots =
        layers.deps.roots
        ++ layers.crates.roots
        ++ pkgs.lib.optionals extraDependencyEnabled [ controlledDependency ];
      dependencyPinnedSources = layers.deps.pinnedSources ++ layers.crates.pinnedSources;
      dependencyLayerPaths =
        map (root: builtins.unsafeDiscardStringContext root.outPath) dependencyRoots
        ++ map (source: builtins.unsafeDiscardStringContext source) dependencyPinnedSources;
      dependencyLayerTarget =
        pkgs.runCommand "nix-moat-e2e-layer-dependencies"
          {
            paths = dependencyRoots ++ map withPathContext dependencyPinnedSources;
          }
          (
            if dependencyWarmingFailureEnabled then
              "echo 'intentional dependency warming failure' >&2\nexit 1"
            else
              "mkdir -p $out"
          );
    in
    {
      packages.${system} = {
        image = moat.image;
        layer-dependencies = dependencyLayerTarget;
        layer-binaries = layers.binaries.target;
      };
      devShells.${system} = {
        host = moat.hostDevShell;
        moat = moat.moatDevShell;
      };
      layerKeys.${system} = {
        binaries = layers.binaries.key;
      };
      layerPaths.${system} = {
        dependencies = dependencyLayerPaths;
        binaries = layerStorePaths layers.binaries;
      };
      controlledDependencyPaths.${system} = [
        (builtins.unsafeDiscardStringContext controlledDependency.outPath)
      ];
      fixtureMoatPackagePaths.${system} = [
        (builtins.unsafeDiscardStringContext fixtureMoatPackage.outPath)
      ];
    };
}

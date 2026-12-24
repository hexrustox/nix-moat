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
      moat = nix-moat.lib.nixMoat.mkMoat { inherit pkgs; };
    in
    {
      packages.${system} = {
        image = moat.image;
        layer-deps = layers.deps.target;
      };
      layerKeys.${system} = {
        deps = layers.deps.key;
      };
      layerPaths.${system} = {
        deps =
          map (root: builtins.unsafeDiscardStringContext root.outPath) layers.deps.roots
          ++ map (source: builtins.unsafeDiscardStringContext source) layers.deps.pinnedSources;
      };
    };
}

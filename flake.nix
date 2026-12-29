{
  inputs = {
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs =
    { rust-overlay, ... }:
    let
      nixMoat = import ./lib {
        src = ./.;
        rustOverlay = rust-overlay.overlays.default;
      };
    in
    {
      lib.nixMoat = {
        inherit (nixMoat) mkMoat rustVersion;
      };
    };
}

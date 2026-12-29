{
  inputs = {
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs =
    { rust-overlay, ... }:
    {
      lib.mkMoat =
        (import ./lib {
          src = ./.;
          rustOverlay = rust-overlay.overlays.default;
        }).mkMoat;
    };
}

{
  outputs =
    _:
    let
      lib = import ./lib { src = ./.; };
    in
    {
      lib = {
        inherit (lib)
          mkMoat
          sourceFingerprint
          fingerprintSource
          ;
      };
    };
}

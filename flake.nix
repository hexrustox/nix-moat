{
  outputs = _: {
    lib.mkMoat = (import ./lib).mkMoat;
  };
}

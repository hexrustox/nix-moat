{
  outputs = _: {
    lib.mkMoat = (import ./lib { src = ./.; }).mkMoat;
  };
}

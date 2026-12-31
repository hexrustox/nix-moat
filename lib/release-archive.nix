{ src }:
let
  buildPlan = import ./build-plan.nix { inherit src; };
  binarySource = import ./binary-source.nix {
    inherit src;
    inherit (buildPlan) version rustVersion;
  };

  target = "x86_64-linux";
  archiveFileName = "nix-moat-${buildPlan.version}-${target}.tar.gz";
  binaryNames = [
    "moat"
    "moat-ctl"
    "moat-launcher"
    "moat-server"
  ];

  mkArchive =
    {
      pkgs,
      rustOverlay,
    }:
    let
      binaries = binarySource.mkCompiledBinaries pkgs rustOverlay;
      installBinary = name: ''
        install -m 0755 ${binaries.${name}}/bin/${name} staging/bin/${name}
      '';
    in
    pkgs.runCommand archiveFileName
      {
        nativeBuildInputs = [
          pkgs.coreutils
          pkgs.gnutar
          pkgs.gzip
        ];
        passthru = {
          inherit binaries;
          fileName = archiveFileName;
        };
      }
      ''
        export LC_ALL=C
        mkdir -p staging/bin
        ${pkgs.lib.concatMapStrings installBinary binaryNames}
        tar \
          --sort=name \
          --mtime='@0' \
          --owner=0 \
          --group=0 \
          --numeric-owner \
          --format=gnu \
          --no-recursion \
          -C staging \
          -cf - \
          ${pkgs.lib.concatStringsSep " " (map (name: "bin/${name}") binaryNames)} \
          | gzip -n -9 > "$out"
      '';
in
{
  inherit archiveFileName mkArchive;
  inherit (buildPlan) version rustVersion;
}

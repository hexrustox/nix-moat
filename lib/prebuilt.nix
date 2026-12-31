# Prebuilt release binary packaging.
#
# The archive is fetched as a fixed-output derivation pinned by the manifest
# SRI hash. Each executable is unpacked and its ELF interpreter and RPATH are
# rewritten to the consumer Nixpkgs glibc and libgcc before the package is
# installed; the raw archive is never executed. Rewriting also makes the
# consumer runtime libraries part of the package's normal Nix closure.
{ src, version }:
let
  releaseManifest = import ./release-manifest.nix { inherit src; };

  binaryDefinitions = {
    moat = "Client forwarding commands to a project's moat server";
    moat-ctl = "Host-side lifecycle manager for a project's moat container";
    moat-launcher = "Launcher that generates the moat devshell cache and starts moat-server";
    moat-server = "Server running commands forwarded by the moat client";
  };

  mkPrebuiltBinaries =
    pkgs:
    let
      manifest = releaseManifest.validate {
        inherit version;
        system = pkgs.stdenv.hostPlatform.system;
      };
      runtimeLibraries = import ./runtime-libraries.nix {
        inherit pkgs;
        reject = releaseManifest.reject;
      };
      runtimeCheck = runtimeLibraries.validateRuntime manifest.runtime;
      archiveFileName = releaseManifest.archiveFileName {
        inherit (manifest) version target;
      };

      archive = pkgs.fetchurl {
        name = archiveFileName;
        inherit (manifest) url;
        hash = manifest.sha256;
      };

      interpreter = "${pkgs.glibc}/lib/ld-linux-x86-64.so.2";
      rpath = pkgs.lib.makeLibraryPath [
        pkgs.glibc
        pkgs.libgcc
      ];

      mkPackage =
        name: description:
        builtins.seq runtimeCheck (
          pkgs.stdenv.mkDerivation {
            pname = name;
            inherit version;
            src = archive;
            dontUnpack = true;
            dontFixup = true;
            phases = [
              "buildPhase"
              "installPhase"
            ];
            nativeBuildInputs = [
              pkgs.gnutar
              pkgs.patchelf
            ];
            buildPhase = ''
              unpacked="$TMPDIR/unpacked"
              mkdir -p "$unpacked"
              tar -xzf "$src" -C "$unpacked" "bin/${name}"
              if [ ! -f "$unpacked/bin/${name}" ]; then
                printf "nix-moat: cannot package prebuilt binary '${name}': archive is missing 'bin/${name}'\n" >&2
                exit 1
              fi
              patchelf \
                --set-interpreter "${interpreter}" \
                --set-rpath "${rpath}" \
                "$unpacked/bin/${name}"
            '';
            installPhase = ''
              mkdir -p "$out/bin"
              install -m 0755 "$TMPDIR/unpacked/bin/${name}" "$out/bin/${name}"
            '';
            passthru.prebuiltArchive = archive;
            meta = {
              inherit description;
              mainProgram = name;
            };
          }
        );
    in
    builtins.mapAttrs mkPackage binaryDefinitions;
in
{
  inherit mkPrebuiltBinaries;
}

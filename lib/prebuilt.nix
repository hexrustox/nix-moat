{ src, pkgs }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  system = pkgs.stdenv.hostPlatform.system;
  target = "x86_64-linux";
  archiveFileName = "nix-moat-${version}-${target}.tar.gz";

  archive = pkgs.fetchurl {
    name = archiveFileName;
    url = "https://github.com/hexrustox/nix-moat/releases/download/v${version}/${archiveFileName}";
    hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
  };

  binaryDefinitions = {
    moat = "Client forwarding commands to a project's moat server";
    moat-ctl = "Host-side lifecycle manager for a project's moat container";
    moat-launcher = "Launcher that generates the moat devshell cache and starts moat-server";
    moat-server = "Server running commands forwarded by the moat client";
  };

  mkPackage =
    name: description:
    if system != target then
      throw "nix-moat: cannot use prebuilt binaries on '${system}': only '${target}' is supported\nnix-moat: hint: set prebuilt = false to compile from source"
    else
      pkgs.stdenv.mkDerivation {
        pname = name;
        inherit version;
        src = archive;
        dontUnpack = true;
        phases = [
          "installPhase"
          "fixupPhase"
        ];
        nativeBuildInputs = [
          pkgs.autoPatchelfHook
          pkgs.gnutar
        ];
        buildInputs = [
          pkgs.glibc
          pkgs.libgcc
        ];
        installPhase = ''
          mkdir -p extracted
          tar -xzf "$src" -C extracted "bin/${name}"
          test -f "extracted/bin/${name}" || {
            printf "nix-moat: cannot package prebuilt binary '${name}': release archive does not contain 'bin/${name}'\n" >&2
            exit 1
          }
          install -Dm0755 "extracted/bin/${name}" "$out/bin/${name}"
        '';
        meta = {
          inherit description;
          mainProgram = name;
        };
      };
in
builtins.mapAttrs mkPackage binaryDefinitions

{
  src,
  version,
  rustVersion,
}:
let
  projectSource =
    pkgs:
    pkgs.lib.fileset.toSource {
      root = src;
      fileset = pkgs.lib.fileset.unions [
        (src + "/Cargo.lock")
        (src + "/Cargo.toml")
        (src + "/src")
      ];
    };

  mkCompiledBinaries =
    pkgs: rustOverlay:
    let
      rustPkgs = pkgs.appendOverlays [ rustOverlay ];
      rust = rustPkgs.rust-bin.stable.${rustVersion}.default;
      rustPlatform = rustPkgs.makeRustPlatform {
        rustc = rust;
        cargo = rust;
      };

      cargoDeps = rustPlatform.importCargoLock {
        lockFile = src + "/Cargo.lock";
      };

      buildMoatBinary =
        name: description:
        rustPlatform.buildRustPackage {
          pname = name;
          inherit version;
          src = projectSource pkgs;
          inherit cargoDeps;
          cargoBuildFlags = [
            "--bin"
            name
          ];
          # Keep Cargo's home inside the build directory. Inside the moat
          # container Nix runs with sandboxing disabled, so Cargo would
          # otherwise create /homeless-shelter on the container root and Nix
          # would reject subsequent builds.
          preBuild = ''
            export CARGO_HOME="$NIX_BUILD_TOP/cargo-home"
          '';
          doCheck = false;
          meta = {
            inherit description;
            mainProgram = name;
          };
        };
    in
    {
      moat = buildMoatBinary "moat" "Client forwarding commands to a project's moat server";
      moat-launcher = buildMoatBinary "moat-launcher" "Launcher that generates the moat devshell cache and starts moat-server";
      moat-server = buildMoatBinary "moat-server" "Server running commands forwarded by the moat client";
      moat-ctl = buildMoatBinary "moat-ctl" "Host-side lifecycle manager for a project's moat container";
    };

  # Prebuilt release packaging replaces this placeholder once a release
  # manifest can be consumed.
  mkPrebuiltBinaries =
    _pkgs:
    throw "nix-moat: cannot select prebuilt binaries: release manifest is missing; set localCompile = true and rustOverlay to compile from source";

  mkBinaries =
    pkgs:
    {
      localCompile ? false,
      rustOverlay ? null,
    }:
    if localCompile then
      if rustOverlay == null then
        throw "nix-moat: cannot compile locally: missing required rustOverlay input for localCompile = true"
      else
        mkCompiledBinaries pkgs rustOverlay
    else
      mkPrebuiltBinaries pkgs;
in
{
  inherit mkBinaries mkCompiledBinaries;
}

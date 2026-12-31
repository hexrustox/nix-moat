{ src, pkgs }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  inherit (import ./rust-version.nix) rustVersion;

  projectSource = pkgs.lib.fileset.toSource {
    root = src;
    fileset = pkgs.lib.fileset.unions [
      (src + "/Cargo.lock")
      (src + "/Cargo.toml")
      (src + "/src")
    ];
  };

  rust = pkgs.rust-bin.stable.${rustVersion}.default;
  rustPlatform = pkgs.makeRustPlatform {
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
      src = projectSource;
      inherit cargoDeps;
      cargoBuildFlags = [
        "--bin"
        name
      ];
      # Keep Cargo's home inside the build directory. Inside the moat
      # container Nix runs with sandboxing disabled, so Cargo would
      # otherwise create /homeless-shelter on the container root and Nix
      # would reject subsequent builds.
      #
      # Normalize the build directory so binaries do not embed the
      # sandboxed (/build) or randomized non-sandboxed build path. Add the
      # flag to the generated Cargo config instead of RUSTFLAGS, which
      # would override the config's rustflags.
      preBuild = ''
        export CARGO_HOME="$NIX_BUILD_TOP/cargo-home"
        sed -i -E "s|^(\"rustflags\" = \[)(.*)(\])$|\1\2, \"--remap-path-prefix=$NIX_BUILD_TOP=/build\"\3|" "$NIX_BUILD_TOP/.cargo/config.toml"
        grep -qF -- "--remap-path-prefix=$NIX_BUILD_TOP=/build" "$NIX_BUILD_TOP/.cargo/config.toml" || {
          printf 'nix-moat: failed to add build path remapping to Cargo config\n' >&2
          exit 1
        }
      '';
      doCheck = false;
      meta = {
        inherit description;
        mainProgram = name;
      };
    };
in
pkgs.lib.mapAttrs buildMoatBinary (import ./binary-descriptions.nix)

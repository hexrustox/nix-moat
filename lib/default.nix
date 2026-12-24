{ src, rustOverlay }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  rustVersion = "1.100.1";
  imageName = "nix-moat";
  moatDevShellNamePattern = "[A-Za-z_][A-Za-z0-9_'-]*";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  quoteMessageValue =
    value: if builtins.length (builtins.split "'" value) > 1 then "\"${value}\"" else "'${value}'";

  validateMoatDevShellName =
    name:
    if builtins.isString name && builtins.match moatDevShellNamePattern name != null then
      name
    else if builtins.isString name then
      throw "mkMoat: invalid moatDevShellName ${quoteMessageValue name}: must match ${quoteMessageValue moatDevShellNamePattern}"
    else
      throw "mkMoat: invalid moatDevShellName: must be a string matching ${quoteMessageValue moatDevShellNamePattern}";

  mkPackages =
    pkgs:
    let
      rustPkgs = pkgs.appendOverlays [ rustOverlay ];
      rust = rustPkgs.rust-bin.stable.${rustVersion}.default;
      rustPlatform = rustPkgs.makeRustPlatform {
        rustc = rust;
        cargo = rust;
      };
      source = pkgs.lib.fileset.toSource {
        root = src;
        fileset = pkgs.lib.fileset.unions [
          (src + "/Cargo.lock")
          (src + "/Cargo.toml")
          (src + "/src")
          (src + "/tests")
        ];
      };
      buildMoatBinary =
        name: description:
        rustPlatform.buildRustPackage {
          pname = name;
          inherit version;
          # Exclude the host devshell's clang/mold linker configuration from the
          # Nix build, which uses the standard Nix toolchain instead.
          src = source;
          cargoLock = {
            lockFile = src + "/Cargo.lock";
          };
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
      moat = buildMoatBinary "moat" "Client forwarding commands to a project's moat server";
      moat-launcher = buildMoatBinary "moat-launcher" "Launcher that generates the moat devshell cache and starts moat-server";
      moat-server = buildMoatBinary "moat-server" "Server running commands forwarded by the moat client";
      moat-ctl = buildMoatBinary "moat-ctl" "Host-side lifecycle manager for a project's moat container";
      image = pkgs.dockerTools.buildImage {
        name = imageName;
        # Leaving tag unset lets nixpkgs derive a deterministic tag from the image.
        copyToRoot = with pkgs; [
          bash
          coreutils
          dockerTools.binSh
          dockerTools.caCertificates
          dockerTools.fakeNss
          dockerTools.usrBinEnv
          nix
          moat-launcher
        ];
        includeNixDB = true;
        config = {
          Cmd = [
            "/bin/moat-launcher"
          ];
          Env = [
            "HOME=/root"
            "PATH=/bin"
            "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt"
          ];
          WorkingDir = "/";
        };
        extraCommands = ''
          chmod u+w etc
          mkdir -p etc/nix root tmp
          cat > etc/nix/nix.conf <<EOF
          ${nixConfig}EOF
          chmod 1777 tmp
          chmod 700 root
        '';
        meta = {
          description = "Pinned Nix OCI image with minimal bootstrap tools for moat containers";
        };
      };
    in
    {
      inherit
        image
        moat
        moat-launcher
        moat-ctl
        moat-server
        ;
    };
in
{
  inherit mkPackages rustVersion;

  mkMoat =
    {
      pkgs,
      packages ? [ ],
      moatPackages ? [ ],
      shellHook ? "",
      moatShellHook ? "",
      watchFiles ? [ ],
      moatDevShellName ? "moat",
      podmanOptions ? [ ],
    }:
    let
      builtPackages = mkPackages pkgs;
      validatedMoatDevShellName = validateMoatDevShellName moatDevShellName;
      imageRef = "${imageName}:${builtPackages.image.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${builtPackages.image}";
      imageDrv = builtins.unsafeDiscardStringContext builtPackages.image.drvPath;
      lifecycleConfig = builtins.toJSON {
        inherit
          imageRef
          imagePath
          imageDrv
          watchFiles
          ;
        moatDevShellName = validatedMoatDevShellName;
        podmanCreateOptions = podmanOptions;
      };

      managedHostShellHook = ''
        export NIX_MOAT_CTL_CONFIG=${pkgs.lib.escapeShellArg lifecycleConfig}
        if ! __nix_moat_ctl_assignments="$(moat-ctl)"; then
          exit 1
        fi
        eval "$__nix_moat_ctl_assignments"
        unset __nix_moat_ctl_assignments
      '';

      hostShell = managedHostShellHook + pkgs.lib.optionalString (shellHook != "") ("\n" + shellHook);
    in
    builtins.seq validatedMoatDevShellName {
      inherit (builtPackages) image;
      hostDevShell = pkgs.mkShellNoCC {
        packages = [
          builtPackages.moat
          builtPackages.moat-ctl
        ]
        ++ packages;
        shellHook = hostShell;
      };
      moatDevShell = pkgs.mkShellNoCC {
        packages = [ builtPackages.moat-server ] ++ moatPackages;
        shellHook = moatShellHook;
      };
    };
}

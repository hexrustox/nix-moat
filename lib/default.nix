{ src }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  imageName = "nix-moat";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  mkPackages =
    pkgs:
    let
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
        pkgs.rustPlatform.buildRustPackage {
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
          gitMinimal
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
            "NIX_CONFIG=${nixConfig}"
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
  inherit mkPackages;

  mkMoat =
    {
      pkgs,
      hostPackages ? [ ],
      moatPackages ? [ ],
      hostShellHook ? "",
      moatShellHook ? "",
      watchFiles ? [ ],
      podmanCreateOptions ? [ ],
    }:
    let
      packages = mkPackages pkgs;
      imageRef = "${imageName}:${packages.image.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${packages.image}";
      imageDrvPath = builtins.unsafeDiscardStringContext packages.image.drvPath;
      imagePathArg = pkgs.lib.escapeShellArg imagePath;
      imageDrvArg = pkgs.lib.escapeShellArg imageDrvPath;
      imageRefArg = pkgs.lib.escapeShellArg imageRef;
      watchFileArgs = pkgs.lib.concatMapStrings (
        watchFile: " --watch-file ${pkgs.lib.escapeShellArg watchFile}"
      ) watchFiles;
      podmanCreateOptionArgs = pkgs.lib.concatMapStrings (
        option: " --podman-create-option ${pkgs.lib.escapeShellArg option}"
      ) podmanCreateOptions;

      managedHostShellHook = ''
        if ! __nix_moat_ctl_assignments="$(moat-ctl \
          --image-ref ${imageRefArg} \
          --image-path ${imagePathArg} \
          --image-drv ${imageDrvArg}${watchFileArgs}${podmanCreateOptionArgs}
        )"; then
          exit 1
        fi
        eval "$__nix_moat_ctl_assignments"
        unset __nix_moat_ctl_assignments
      '';

      hostShell =
        managedHostShellHook + pkgs.lib.optionalString (hostShellHook != "") ("\n" + hostShellHook);
    in
    {
      inherit (packages) image;
      hostDevShell = pkgs.mkShellNoCC {
        packages = [
          packages.moat
          packages.moat-ctl
        ]
        ++ hostPackages;
        shellHook = hostShell;
      };
      moatDevShell = pkgs.mkShellNoCC {
        packages = [ packages.moat-server ] ++ moatPackages;
        shellHook = moatShellHook;
      };
    };
}

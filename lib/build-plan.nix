{
  src,
  rustOverlay,
}:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  rustVersion = "1.100.1";
  imageName = "nix-moat";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  mkBuildPlan =
    pkgs:
    {
      baseImage ? null,
    }:
    let
      baseImageSanitizer = import ./base-image.nix { inherit pkgs; };

      projectSource = pkgs.lib.fileset.toSource {
        root = src;
        fileset = pkgs.lib.fileset.unions [
          (src + "/Cargo.lock")
          (src + "/Cargo.toml")
          (src + "/src")
        ];
      };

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
          # Exclude the host devshell's clang/mold linker configuration from the
          # Nix build, which uses the standard Nix toolchain instead.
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

      imageSupportPackages = with pkgs; [
        bash
        coreutils
        dockerTools.binSh
        dockerTools.caCertificates
        dockerTools.fakeNss
        dockerTools.usrBinEnv
        nix
      ];

      imageContents = imageSupportPackages ++ [
        moat-launcher
        moat-server
      ];
      managedStorePaths = pkgs.writeClosure imageContents;
      sanitizedBaseImage =
        if baseImage == null then
          null
        else
          baseImageSanitizer.sanitize {
            image = baseImage;
            inherit managedStorePaths;
          };

      managedEnv = [
        "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt"
      ];
      imageEnv =
        if baseImage == null then
          [
            "HOME=/root"
            "PATH=/bin"
          ]
          ++ managedEnv
        else
          managedEnv;

      image = pkgs.dockerTools.buildImage {
        name = imageName;
        fromImage = sanitizedBaseImage;
        # Leaving tag unset lets nixpkgs derive a deterministic tag from the image.
        copyToRoot = imageContents;
        includeNixDB = true;
        config = {
          Cmd = [
            "/bin/moat-launcher"
          ];
          Env = imageEnv;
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
          description = "Pinned Nix OCI image with the moat launcher, moat server, and minimal bootstrap tools for moat containers";
        };
      };

      packages = {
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
      inherit packages;
    };
in
{
  inherit
    mkBuildPlan
    rustVersion
    imageName
    ;
}

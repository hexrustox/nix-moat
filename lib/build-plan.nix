{ src }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  rustVersion = "1.100.1";
  imageName = "nix-moat";
  binarySource = import ./binary-source.nix {
    inherit
      src
      version
      rustVersion
      ;
  };
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  mkBuildPlan =
    pkgs:
    {
      baseImage ? null,
      localCompile ? false,
      rustOverlay ? null,
    }:
    let
      baseImageSanitizer = import ./base-image.nix { inherit pkgs; };
      binaries = binarySource.mkBinaries pkgs { inherit localCompile rustOverlay; };
      inherit (binaries)
        moat
        moat-launcher
        moat-server
        moat-ctl
        ;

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
    version
    rustVersion
    imageName
    ;
}

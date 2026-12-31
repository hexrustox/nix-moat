{ pkgs }:
let
  imageName = "nix-moat";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';
  baseImageSanitizer = import ./base-image.nix { inherit pkgs; };

  mkImage =
    {
      binaries,
      baseImage ? null,
    }:
    let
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
        binaries.moat-launcher
        binaries.moat-server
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
    in
    pkgs.dockerTools.buildImage {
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
in
{
  inherit imageName mkImage;
}

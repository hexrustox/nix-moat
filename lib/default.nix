{ src }:
let
  binaries = import ./binaries.nix { inherit src; };

  forPkgs =
    pkgs:
    let
      imageModule = import ./image.nix { inherit pkgs; };
      builtBinaries = binaries.mkBinaries pkgs;
    in
    {
      inherit imageModule builtBinaries;
    };

  mkPackages =
    pkgs:
    let
      pkgsContext = forPkgs pkgs;
    in
    pkgsContext.builtBinaries
    // {
      image = pkgsContext.imageModule.mkImage { binaries = pkgsContext.builtBinaries; };
    };
in
{
  inherit mkPackages;

  mkMoat =
    {
      pkgs,
      forwardEnv ? [ ],
      watchFiles ? [ ],
      moatDevShellName ? "moat",
      logLevel ? "info",
      podmanOptions ? [ ],
      image ? null,
      commandWrappers ? [ ],
    }:
    let
      lib = pkgs.lib;
      validation = import ./validation.nix { inherit pkgs; };

      validated = {
        forwardEnv = validation.validate "forwardEnv" validation.nonEmptyPlainStringList forwardEnv;
        watchFiles = validation.validate "watchFiles" validation.nonEmptyPlainStringList watchFiles;
        moatDevShellName =
          validation.validate "moatDevShellName" validation.nonEmptyPlainString
            moatDevShellName;
        logLevel = validation.validate "logLevel" validation.logLevel logLevel;
        podmanOptions =
          validation.validate "podmanOptions" validation.nonEmptyPlainStringList
            podmanOptions;
        commandWrappers = validation.validateCommandWrappers "commandWrappers" commandWrappers;
        baseImage = validation.validate "image" validation.imageArchive image;
      };
      inherit (validated)
        forwardEnv
        watchFiles
        moatDevShellName
        logLevel
        podmanOptions
        commandWrappers
        baseImage
        ;

      pkgsContext = forPkgs pkgs;
      inherit (pkgsContext) imageModule builtBinaries;

      moatImage = imageModule.mkImage {
        binaries = builtBinaries;
        baseImage = baseImage;
      };
      inherit (imageModule) imageName;
      imageRef = "${imageName}:${moatImage.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${moatImage}";
      imageDrv = builtins.unsafeDiscardStringContext moatImage.drvPath;

      commandWrapperCompilation =
        (import ./command-wrappers.nix { inherit pkgs; }).compile
          commandWrappers;
      explicitCommandWrappers = commandWrapperCompilation.wrappers;
      commandWrapperPackages = commandWrapperCompilation.packages;
      commandWrapperPackagePaths = map (
        package: builtins.unsafeDiscardStringContext "${package}"
      ) commandWrapperPackages;
      moatDevShellHook =
        "export __NIX_MOAT_COMMAND_WRAPPER_PACKAGES="
        + lib.escapeShellArg (builtins.toJSON commandWrapperPackagePaths)
        + "\n";

      clientConfig = builtins.toJSON {
        forwardEnv = forwardEnv;
      };

      builtInBinPaths = [
        "${lib.getBin builtBinaries.moat}/bin"
        "${lib.getBin builtBinaries.moat-ctl}/bin"
      ];
      explicitCommandWrapperBinPaths = map (wrapper: "${lib.getBin wrapper}/bin") explicitCommandWrappers;
      configuredHostBinPaths = builtInBinPaths ++ explicitCommandWrapperBinPaths;
      controlConfig = builtins.toJSON {
        inherit
          imageRef
          imagePath
          imageDrv
          ;
        watchFiles = watchFiles;
        moatDevShellName = moatDevShellName;
        logLevel = logLevel;
        hostBinPaths = map builtins.unsafeDiscardStringContext configuredHostBinPaths;
        podmanCreateOptions = podmanOptions;
      };

      hostDevShellHook = ''
        export __NIX_MOAT_CTL_CONFIG=${lib.escapeShellArg controlConfig}
        export __NIX_MOAT_CLIENT_CONFIG=${lib.escapeShellArg clientConfig}
        if ! __nix_moat_ctl_assignments="$(moat-ctl shell-hook)"; then
          exit 1
        fi
        eval "$__nix_moat_ctl_assignments"
        unset __nix_moat_ctl_assignments
      '';
    in
    {
      image = moatImage;
      hostDevShell = {
        packages = [
          builtBinaries.moat
          builtBinaries.moat-ctl
        ]
        ++ explicitCommandWrappers;
        shellHook = hostDevShellHook;
      };
      moatDevShell = {
        packages = commandWrapperPackages;
        shellHook = moatDevShellHook;
      };
    };
}

let
  src = ../.;

  forPkgs =
    pkgs:
    {
      prebuilt ? true,
    }:
    let
      imageModule = import ./image.nix { inherit pkgs; };
      builtBinaries =
        if prebuilt then
          import ./prebuilt.nix { inherit src pkgs; }
        else
          import ./binaries.nix { inherit src pkgs; };
    in
    {
      inherit imageModule builtBinaries;
    };

  mkMoatPackages =
    {
      pkgs,
      prebuilt ? true,
    }:
    let
      pkgsContext = forPkgs pkgs { inherit prebuilt; };
    in
    pkgsContext.builtBinaries
    // {
      image = pkgsContext.imageModule.mkImage { binaries = pkgsContext.builtBinaries; };
    };
in
{
  inherit mkMoatPackages;

  mkMoat =
    {
      pkgs,
      prebuilt ? true,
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

      validatedForwardEnv =
        validation.validate "forwardEnv" validation.nonEmptyPlainStringList
          forwardEnv;
      validatedWatchFiles =
        validation.validate "watchFiles" validation.nonEmptyPlainStringList
          watchFiles;
      validatedMoatDevShellName =
        validation.validate "moatDevShellName" validation.nonEmptyPlainString
          moatDevShellName;
      validatedLogLevel = validation.validate "logLevel" validation.logLevel logLevel;
      validatedPodmanOptions =
        validation.validate "podmanOptions" validation.nonEmptyPlainStringList
          podmanOptions;
      validatedCommandWrappers = validation.validateCommandWrappers "commandWrappers" commandWrappers;
      validatedBaseImage = validation.validate "image" validation.imageArchive image;

      pkgsContext = forPkgs pkgs { inherit prebuilt; };
      inherit (pkgsContext) imageModule builtBinaries;

      moatImage = imageModule.mkImage {
        binaries = builtBinaries;
        baseImage = validatedBaseImage;
      };
      inherit (imageModule) imageName;
      imageRef = "${imageName}:${moatImage.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${moatImage}";
      imageDrv = builtins.unsafeDiscardStringContext moatImage.drvPath;

      commandWrapperCompilation =
        (import ./command-wrappers.nix { inherit pkgs; }).compile
          validatedCommandWrappers;
      explicitCommandWrappers = commandWrapperCompilation.wrappers;
      commandWrapperPackages = commandWrapperCompilation.packages;
      commandWrapperPackagePaths = map (
        package: builtins.unsafeDiscardStringContext "${package}"
      ) commandWrapperPackages;
      moatDevShellHook =
        "export __NIX_MOAT_LOG_LEVEL="
        + lib.escapeShellArg validatedLogLevel
        + "\n"
        + "export __NIX_MOAT_COMMAND_WRAPPER_PACKAGES="
        + lib.escapeShellArg (builtins.toJSON commandWrapperPackagePaths)
        + "\n";

      clientConfig = builtins.toJSON {
        forwardEnv = validatedForwardEnv;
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
        watchFiles = validatedWatchFiles;
        moatDevShellName = validatedMoatDevShellName;
        hostBinPaths = map builtins.unsafeDiscardStringContext configuredHostBinPaths;
        podmanCreateOptions = validatedPodmanOptions;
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

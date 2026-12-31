{ src }:
let
  buildPlan = import ./build-plan.nix { inherit src; };
  releaseArchive = import ./release-archive.nix { inherit src; };
  sourceFingerprintModule = import ./source-fingerprint.nix { inherit src; };
  inherit (buildPlan)
    rustVersion
    imageName
    ;

  mkPackages =
    pkgs:
    {
      localCompile ? false,
      rustOverlay ? null,
    }:
    (buildPlan.mkBuildPlan pkgs { inherit localCompile rustOverlay; }).packages;
in
{
  inherit mkPackages rustVersion;
  sourceFingerprint = sourceFingerprintModule.value;
  fingerprintSource = sourceSrc: (import ./source-fingerprint.nix { src = sourceSrc; }).value;
  inherit (releaseArchive)
    mkArchive
    archiveFileName
    version
    ;
  mkReleaseArchive = releaseArchive.mkArchive;
  releaseArchiveFileName = releaseArchive.archiveFileName;
  releaseArchiveVersion = releaseArchive.version;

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
      localCompile ? false,
      rustOverlay ? null,
    }:
    let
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
      validImage = validation.validate "image" validation.imageArchive image;
      plan = buildPlan.mkBuildPlan pkgs {
        baseImage = validImage;
        inherit localCompile rustOverlay;
      };
      builtPackages = plan.packages;
      imageRef = "${imageName}:${builtPackages.image.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${builtPackages.image}";
      imageDrv = builtins.unsafeDiscardStringContext builtPackages.image.drvPath;
      commandWrapperCompilation =
        (import ./command-wrappers.nix { inherit pkgs; }).compile
          validatedCommandWrappers;
      commandWrapperPackagePaths = map (
        package: builtins.unsafeDiscardStringContext "${package}"
      ) commandWrapperCompilation.packages;
      moatShellHook =
        "export __NIX_MOAT_COMMAND_WRAPPER_PACKAGES="
        + pkgs.lib.escapeShellArg (builtins.toJSON commandWrapperPackagePaths)
        + "\n";
      clientConfig = builtins.toJSON {
        forwardEnv = validatedForwardEnv;
      };

      builtInBinPaths = [
        "${pkgs.lib.getBin builtPackages.moat}/bin"
        "${pkgs.lib.getBin builtPackages.moat-ctl}/bin"
      ];
      explicitCommandWrapperBinPaths = map (
        wrapper: "${pkgs.lib.getBin wrapper}/bin"
      ) commandWrapperCompilation.wrappers;
      configuredHostBinPaths = builtInBinPaths ++ explicitCommandWrapperBinPaths;
      controlConfig = builtins.toJSON {
        inherit
          imageRef
          imagePath
          imageDrv
          ;
        watchFiles = validatedWatchFiles;
        moatDevShellName = validatedMoatDevShellName;
        logLevel = validatedLogLevel;
        hostBinPaths = map builtins.unsafeDiscardStringContext configuredHostBinPaths;
        podmanCreateOptions = validatedPodmanOptions;
      };

      hostShellHook = ''
        export __NIX_MOAT_CTL_CONFIG=${pkgs.lib.escapeShellArg controlConfig}
        export __NIX_MOAT_CLIENT_CONFIG=${pkgs.lib.escapeShellArg clientConfig}
        if ! __nix_moat_ctl_assignments="$(moat-ctl shell-hook)"; then
          exit 1
        fi
        eval "$__nix_moat_ctl_assignments"
        unset __nix_moat_ctl_assignments
      '';
    in
    {
      inherit (builtPackages) image;
      hostDevShell = {
        packages = [
          builtPackages.moat
          builtPackages.moat-ctl
        ]
        ++ commandWrapperCompilation.wrappers;
        shellHook = hostShellHook;
      };
      moatDevShell = {
        packages = commandWrapperCompilation.packages;
        shellHook = moatShellHook;
      };
    };
}

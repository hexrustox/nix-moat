{
  src,
  rustOverlay,
  rustOverlaySrc,
}:
let
  buildPlan = import ./build-plan.nix {
    inherit
      src
      rustOverlay
      rustOverlaySrc
      ;
  };
  inherit (buildPlan)
    version
    rustVersion
    imageName
    nixConfig
    ;

  mkPackages =
    pkgs:
    let
      plan = buildPlan.mkBuildPlan pkgs;
    in
    {
      inherit (plan)
        image
        moat
        moat-launcher
        moat-ctl
        moat-server
        ;
    };

  layers = pkgs: (buildPlan.mkBuildPlan pkgs).layers;
in
{
  inherit mkPackages rustVersion layers;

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
      plan = buildPlan.mkBuildPlan pkgs;
      builtPackages = plan.packages;
      imageRef = "${imageName}:${builtPackages.image.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${builtPackages.image}";
      imageDrv = builtins.unsafeDiscardStringContext builtPackages.image.drvPath;
      lifecycleConfig = builtins.toJSON {
        inherit
          imageRef
          imagePath
          imageDrv
          watchFiles
          moatDevShellName
          ;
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
    {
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

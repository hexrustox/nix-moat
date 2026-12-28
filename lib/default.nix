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
    rustVersion
    imageName
    ;

  mkPackages = pkgs: (buildPlan.mkBuildPlan pkgs { }).packages;

  layers = pkgs: (buildPlan.mkBuildPlan pkgs { }).layers;
in
{
  inherit mkPackages rustVersion layers;

  mkMoat =
    {
      pkgs,
      packages ? [ ],
      shellHook ? "",
      forwardEnv ? [ ],
      watchFiles ? [ ],
      moatDevShellName ? "moat",
      podmanOptions ? [ ],
      image ? null,
    }:
    let
      validImage =
        if image == null then
          null
        else if builtins.isPath image then
          image
        else if builtins.isAttrs image && (image.type or null) == "derivation" then
          image
        else
          throw "nix-moat: invalid image: expected a Nix derivation or path to a single-image Docker archive";
      plan = buildPlan.mkBuildPlan pkgs { baseImage = validImage; };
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
      clientConfig = builtins.toJSON {
        inherit forwardEnv;
      };

      managedHostShellHook = ''
        export NIX_MOAT_CTL_CONFIG=${pkgs.lib.escapeShellArg lifecycleConfig}
        export NIX_MOAT_CLIENT_CONFIG=${pkgs.lib.escapeShellArg clientConfig}
        if ! __nix_moat_ctl_assignments="$(moat-ctl shell-hook)"; then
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
    };
}

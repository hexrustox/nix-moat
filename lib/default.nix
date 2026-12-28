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
      commandWrappers ? [ ],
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
      moatClientPath = builtins.unsafeDiscardStringContext "${builtPackages.moat}/bin/moat";
      normalizedCommandWrappers =
        (import ./command-wrappers.nix { inherit (pkgs) lib; }).normalize
          commandWrappers;
      lifecycleConfig = builtins.toJSON {
        inherit
          imageRef
          imagePath
          imageDrv
          watchFiles
          moatDevShellName
          moatClientPath
          ;
        podmanCreateOptions = podmanOptions;
        commandWrappers = normalizedCommandWrappers;
      };
      clientConfig = builtins.toJSON {
        inherit forwardEnv;
      };

      builtInBinPaths = [
        "${builtPackages.moat}/bin"
        "${builtPackages.moat-ctl}/bin"
      ];
      hostPackageBinPaths = map (package: "${pkgs.lib.getBin package}/bin") packages;
      shellArray =
        values:
        "( " + builtins.concatStringsSep " " (map (value: pkgs.lib.escapeShellArg value) values) + " )";

      managedHostShellHook = ''
        export NIX_MOAT_CTL_CONFIG=${pkgs.lib.escapeShellArg lifecycleConfig}
        export NIX_MOAT_CLIENT_CONFIG=${pkgs.lib.escapeShellArg clientConfig}
        unset NIX_MOAT_COMMAND_WRAPPER_DIR
        if ! __nix_moat_ctl_assignments="$(moat-ctl shell-hook)"; then
          exit 1
        fi
        eval "$__nix_moat_ctl_assignments"
        unset __nix_moat_ctl_assignments
        if [ -n "''${NIX_MOAT_COMMAND_WRAPPER_DIR-}" ]; then
          __nix_moat_ctl_builtin_bins=${shellArray builtInBinPaths}
          __nix_moat_ctl_host_bins=${shellArray hostPackageBinPaths}
          __nix_moat_ctl_entries=()
          __nix_moat_ctl_old_ifs=$IFS
          if [ -n "''${PATH-}" ]; then
            IFS=:
            read -r -a __nix_moat_ctl_path_entries <<< "$PATH"
            IFS=$__nix_moat_ctl_old_ifs
            for __nix_moat_ctl_entry in "''${__nix_moat_ctl_path_entries[@]}"; do
              if [ "$__nix_moat_ctl_entry" != "$NIX_MOAT_COMMAND_WRAPPER_DIR" ]; then
                __nix_moat_ctl_entries+=("$__nix_moat_ctl_entry")
              fi
            done
          fi
          __nix_moat_ctl_builtin_last=-1
          __nix_moat_ctl_index=0
          for __nix_moat_ctl_entry in "''${__nix_moat_ctl_entries[@]}"; do
            for __nix_moat_ctl_builtin in "''${__nix_moat_ctl_builtin_bins[@]}"; do
              if [ "$__nix_moat_ctl_entry" = "$__nix_moat_ctl_builtin" ]; then
                __nix_moat_ctl_builtin_last=$__nix_moat_ctl_index
              fi
            done
            __nix_moat_ctl_index=$((__nix_moat_ctl_index + 1))
          done
          __nix_moat_ctl_insert=$((__nix_moat_ctl_builtin_last + 1))
          __nix_moat_ctl_index=0
          __nix_moat_ctl_host_checked=0
          for __nix_moat_ctl_entry in "''${__nix_moat_ctl_entries[@]}"; do
            if [ "$__nix_moat_ctl_host_checked" -eq 0 ] && [ "$__nix_moat_ctl_index" -ge "$__nix_moat_ctl_insert" ]; then
              for __nix_moat_ctl_host in "''${__nix_moat_ctl_host_bins[@]}"; do
                if [ "$__nix_moat_ctl_entry" = "$__nix_moat_ctl_host" ]; then
                  __nix_moat_ctl_insert=$__nix_moat_ctl_index
                  __nix_moat_ctl_host_checked=1
                fi
              done
            fi
            __nix_moat_ctl_index=$((__nix_moat_ctl_index + 1))
          done
          __nix_moat_ctl_new_entries=()
          __nix_moat_ctl_inserted=0
          __nix_moat_ctl_index=0
          for __nix_moat_ctl_entry in "''${__nix_moat_ctl_entries[@]}"; do
            if [ "$__nix_moat_ctl_inserted" -eq 0 ] && [ "$__nix_moat_ctl_index" -eq "$__nix_moat_ctl_insert" ]; then
              __nix_moat_ctl_new_entries+=("$NIX_MOAT_COMMAND_WRAPPER_DIR")
              __nix_moat_ctl_inserted=1
            fi
            __nix_moat_ctl_new_entries+=("$__nix_moat_ctl_entry")
            __nix_moat_ctl_index=$((__nix_moat_ctl_index + 1))
          done
          if [ "$__nix_moat_ctl_inserted" -eq 0 ]; then
            __nix_moat_ctl_new_entries+=("$NIX_MOAT_COMMAND_WRAPPER_DIR")
          fi
          IFS=:
          export PATH="''${__nix_moat_ctl_new_entries[*]}"
          IFS=$__nix_moat_ctl_old_ifs
          unset __nix_moat_ctl_builtin_bins __nix_moat_ctl_host_bins __nix_moat_ctl_entries
          unset __nix_moat_ctl_path_entries __nix_moat_ctl_entry __nix_moat_ctl_builtin __nix_moat_ctl_host
          unset __nix_moat_ctl_builtin_last __nix_moat_ctl_index __nix_moat_ctl_insert __nix_moat_ctl_host_checked
          unset __nix_moat_ctl_new_entries __nix_moat_ctl_inserted __nix_moat_ctl_old_ifs
        fi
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

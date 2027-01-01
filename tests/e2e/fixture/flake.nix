{
  inputs = {
    nix-moat.url = "git+file://@NIX_MOAT_CHECKOUT@";
    dev.url = "git+file://@NIX_MOAT_CHECKOUT@?dir=dev";
    nixpkgs.follows = "dev/nixpkgs";
    rust-overlay.follows = "dev/rust-overlay";
  };

  outputs =
    {
      dev,
      nix-moat,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      devPackages = dev.packages.${system};
      mkMoatArgs = {
        inherit pkgs;
        prebuilt = false;
        watchFiles = [ "flake.nix" ];
        podmanOptions = builtins.fromJSON (builtins.readFile ./podman-options.json);
      };
      fixtureMoatPackage = pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
        if [ -n "''${MOAT_E2E_FORWARDED+x}" ]; then
          printf 'forwarded=%s\n' "$MOAT_E2E_FORWARDED"
        else
          printf 'moat-tool\n'
        fi
      '';
      fixtureArgumentPackage = pkgs.writeShellScriptBin "moat-e2e-args-tool" ''
        printf 'args:%s\n' "$*"
      '';
      fixtureExitPackage = pkgs.writeShellScriptBin "moat-e2e-exit-tool" ''
        printf 'failing\n'
        exit 7
      '';
      fixtureOptionsPackage = pkgs.writeShellScriptBin "moat-e2e-options-tool" ''
        printf 'options-pwd:%s\n' "$(pwd -P)"
        printf 'options-env:%s\n' "''${MOAT_E2E_WRAPPER_ENV-unset}"
        printf 'options-args:%s\n' "$*"
      '';
      fixtureAlternateMoatPackage = pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
        printf 'moat-tool-alt\n'
      '';
      fixtureHostMoatTool = pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
        printf 'host-tool\n'
      '';
      fixtureHostArgsTool = pkgs.writeShellScriptBin "moat-e2e-args-tool" ''
        printf 'host-args-tool\n'
      '';
      fixtureHostOptionsWrapper = pkgs.writeShellScriptBin "moat-e2e-options-wrapper" ''
        printf 'host-options-wrapper\n'
      '';
      fixtureHostPackage = pkgs.symlinkJoin {
        name = "nix-moat-e2e-host-package";
        paths = [
          fixtureHostMoatTool
          fixtureHostArgsTool
          fixtureHostOptionsWrapper
        ];
      };
      fixtureHostReservedMoat = pkgs.writeShellScriptBin "moat" ''
        printf 'host-moat\n'
      '';
      fixtureHostReservedMoatCtl = pkgs.writeShellScriptBin "moat-ctl" ''
        printf 'host-moat-ctl\n'
      '';
      fixtureHostReservedPackage = pkgs.symlinkJoin {
        name = "nix-moat-e2e-host-reserved-package";
        paths = [
          fixtureHostReservedMoat
          fixtureHostReservedMoatCtl
        ];
      };
      fixtureInventoryTool = pkgs.writeShellScriptBin "moat-e2e-inventory-tool" ''
        printf 'inventory-tool\n'
      '';
      fixtureProjectDevshellTool = pkgs.writeShellScriptBin "moat-e2e-project-tool" ''
        printf 'project-tool\n'
      '';
      fixtureReservedRuntimePackage = pkgs.runCommand "nix-moat-e2e-reserved-runtime-package" { } ''
        mkdir -p $out/bin
        printf '#!/bin/sh\nprintf "runtime-moat\\n"\n' > $out/bin/moat
        chmod 755 $out/bin/moat
        printf '#!/bin/sh\nprintf "runtime-moat-ctl\\n"\n' > $out/bin/moat-ctl
        chmod 755 $out/bin/moat-ctl
        printf '#!/bin/sh\nprintf "reserved-tool\\n"\n' > $out/bin/moat-e2e-reserved-tool
        chmod 755 $out/bin/moat-e2e-reserved-tool
      '';
      fixtureInventoryPackage = pkgs.runCommand "nix-moat-e2e-inventory-package" { } ''
        mkdir -p $out/bin $out/bin/ignored-dir
        cp ${fixtureInventoryTool}/bin/moat-e2e-inventory-tool $out/bin/moat-e2e-inventory-tool
        chmod 755 $out/bin/moat-e2e-inventory-tool
        ln -s moat-e2e-inventory-tool $out/bin/moat-e2e-inventory-link
        printf 'not executable\n' > $out/bin/moat-e2e-not-executable
        chmod 644 $out/bin/moat-e2e-not-executable
        ln -s missing-target $out/bin/moat-e2e-broken-link
      '';
      fixtureInvalidNamePackage = pkgs.runCommand "nix-moat-e2e-invalid-name-package" { } ''
        mkdir -p $out/bin
        printf '#!/bin/sh\nprintf "invalid-name-tool\\n"\n' > "$out/bin/bad name"
        chmod 755 "$out/bin/bad name"
        printf '#!/bin/sh\nprintf "valid-tool\\n"\n' > $out/bin/moat-e2e-good-tool
        chmod 755 $out/bin/moat-e2e-good-tool
      '';
      fixtureSplitPackage =
        pkgs.runCommand "nix-moat-e2e-split-package"
          {
            outputs = [
              "out"
              "bin"
            ];
          }
          ''
            mkdir -p $out $bin/bin
            printf '#!/bin/sh\nprintf "split-tool\\n"\n' > $bin/bin/moat-e2e-split-tool
            chmod 755 $bin/bin/moat-e2e-split-tool
          '';
      fixtureWatchValue = lib.strings.trim (builtins.readFile ./fixture-watch.txt);
      fixtureWatchedPackage = pkgs.writeShellScriptBin "moat-e2e-watched-tool" ''
        printf 'watched-tool:%s env:%s\n' ${lib.escapeShellArg fixtureWatchValue} "''${MOAT_E2E_WATCHED_ENV-unset}"
      '';
      fixtureStateTool = pkgs.writeShellScriptBin "moat-e2e-state-tool" ''
        case "''${1-}" in
          write)
            mkdir -p "$(dirname "$2")"
            printf '%s' "$3" > "$2"
            ;;
          read)
            if [ -f "$2" ]; then
              cat "$2"
            else
              printf 'absent\n'
            fi
            ;;
          exists)
            if [ -f "$2" ]; then
              printf 'present\n'
            else
              printf 'absent\n'
            fi
            ;;
          *)
            printf 'usage: moat-e2e-state-tool <write|read|exists> <path> [value]\n' >&2
            exit 2
            ;;
        esac
      '';
      fixtureActiveTool = pkgs.writeShellScriptBin "moat-e2e-active-tool" ''
        started=$1
        terminated=$2
        trap 'printf "term\n" > "$terminated"; exit 0' TERM
        : > "$started"
        while :; do sleep 0.1; done
      '';
      freshnessMoatShellHook =
        if fixtureWatchValue == "broken" then
          throw "fixture watched input is broken"
        else
          "export MOAT_E2E_WATCHED_ENV=${lib.escapeShellArg fixtureWatchValue}";
      mkFixtureMoat = extra: nix-moat.lib.mkMoat (mkMoatArgs // extra);
      moat = mkFixtureMoat { };
      moatWithForwardEnv = mkFixtureMoat {
        forwardEnv = [
          "MOAT_E2E_FORWARDED=forwarded 'single' \"double\" $dollar \\backslash space"
        ];
      };
      moatWithCommandWrappers = mkFixtureMoat {
        commandWrappers = [
          {
            name = "moat-e2e-moat-wrapper";
            command = "moat-e2e-moat-tool";
            package = fixtureMoatPackage;
          }
          {
            name = "moat-e2e-args-wrapper";
            command = "moat-e2e-args-tool";
            package = fixtureArgumentPackage;
          }
          {
            name = "moat-e2e-exit-wrapper";
            command = "moat-e2e-exit-tool";
            package = fixtureExitPackage;
          }
          {
            name = "moat-e2e-options-wrapper";
            command = "moat-e2e-options-tool";
            package = fixtureOptionsPackage;
            options = [
              "--cwd"
              "/tmp"
              "-e"
              "MOAT_E2E_WRAPPER_ENV=from-wrapper-options"
            ];
          }
          {
            command = "moat";
            package = fixtureMoatPackage;
          }
          {
            command = "moat-ctl";
            package = fixtureMoatPackage;
          }
          fixtureReservedRuntimePackage
        ];
      };
      moatWithMixedCommandWrappers = mkFixtureMoat {
        commandWrappers = [
          {
            name = "moat-e2e-moat-tool";
            command = "moat-e2e-args-tool";
            package = fixtureArgumentPackage;
          }
          fixtureMoatPackage
          fixtureArgumentPackage
          {
            name = "moat-e2e-args-tool";
            command = "moat-e2e-moat-tool";
            package = fixtureMoatPackage;
          }
        ];
      };
      moatWithPackageCommandWrappers = mkFixtureMoat {
        forwardEnv = [
          "MOAT_E2E_FORWARDED=runtime-wrapper-env"
        ];
        commandWrappers = [
          fixtureMoatPackage
          fixtureArgumentPackage
          fixtureExitPackage
          fixtureOptionsPackage
          fixtureInventoryPackage
          fixtureInvalidNamePackage
          fixtureReservedRuntimePackage
        ];
      };
      moatWithSplitPackageCommandWrappers = mkFixtureMoat {
        commandWrappers = [ fixtureSplitPackage ];
      };
      moatWithCompiledCommandWrappers = mkFixtureMoat {
        commandWrappers = [
          fixtureMoatPackage
          { command = "hello"; }
          {
            name = "pytest";
            command = [
              "python3"
              "-m"
              "pytest"
            ];
            options = [
              "--cwd"
              "/work dir"
              "-e"
              "X=it's"
            ];
            package = fixtureArgumentPackage;
          }
          {
            name = "pytest";
            command = "hello";
            package = fixtureExitPackage;
          }
          {
            name = "shorthand";
            command = "python -m pytest";
            package = fixtureMoatPackage;
          }
          fixtureSplitPackage
          fixtureMoatPackage
        ];
      };
      moatWithChangedContributedCommandWrappers = mkFixtureMoat {
        commandWrappers = [
          fixtureMoatPackage
          fixtureArgumentPackage
          {
            name = "moat-e2e-changed-options-wrapper";
            command = "moat-e2e-options-tool";
            package = fixtureOptionsPackage;
            options = [
              "--cwd"
              "/tmp"
              "-e"
              "MOAT_E2E_WRAPPER_ENV=contributed-change"
            ];
          }
          fixtureSplitPackage
        ];
      };
      moatWithChangedMoatDevshellCommandWrappers = mkFixtureMoat {
        moatDevShellName = "moat-alt";
        commandWrappers = [
          {
            command = "moat-e2e-moat-tool";
            package = fixtureAlternateMoatPackage;
          }
          {
            name = "moat-e2e-alt-tool";
            command = "moat-e2e-moat-tool";
            package = fixtureAlternateMoatPackage;
          }
          {
            command = "moat-e2e-args-tool";
            package = fixtureArgumentPackage;
          }
          {
            name = "moat-e2e-options-wrapper";
            command = "moat-e2e-options-tool";
            package = fixtureOptionsPackage;
            options = [
              "--cwd"
              "/tmp"
              "-e"
              "MOAT_E2E_WRAPPER_ENV=after-change"
            ];
          }
        ];
      };
      moatWithBase = mkFixtureMoat { image = baseImage; };
      moatWithAlternateBase = mkFixtureMoat { image = alternateBaseImage; };
      moatWithBaseMissingEnvKey = mkFixtureMoat { image = missingEnvKeyArchive; };
      moatWithBaseMissingEnvKeys = mkFixtureMoat { image = baseImageMissingEnvKeys; };
      moatWithBaseEmptyEnv = mkFixtureMoat { image = baseImageEmptyEnv; };
      moatWithBaseEmptyEnvValues = mkFixtureMoat { image = baseImageEmptyEnvValues; };
      moatWithBaseLiteralPath = mkFixtureMoat { image = baseImageLiteralPath; };
      moatWithBasePath = mkFixtureMoat { image = ./base-image.tar; };
      moatWithMalformedBase = mkFixtureMoat { image = malformedBaseArchive; };
      moatWithMissingManifestBase = mkFixtureMoat { image = missingManifestArchive; };
      moatWithMissingConfigBase = mkFixtureMoat { image = missingConfigArchive; };
      moatWithMultiImageBase = mkFixtureMoat { image = multiImageArchive; };
      moatWithMissingLayerBase = mkFixtureMoat { image = missingLayerArchive; };
      freshnessMoat = mkFixtureMoat {
        moatDevShellName = "freshness";
        watchFiles = [ "fixture-watch.txt" ];
        commandWrappers = [ fixtureWatchedPackage ];
      };
      freshnessEmptyMoat = mkFixtureMoat {
        moatDevShellName = "freshness";
        watchFiles = [ ];
        commandWrappers = [ fixtureWatchedPackage ];
      };
      freshnessAltImageMoat = mkFixtureMoat {
        moatDevShellName = "freshness";
        watchFiles = [ "fixture-watch.txt" ];
        commandWrappers = [ fixtureWatchedPackage ];
        image = baseImage;
      };
      managedStoreCollision = builtins.unsafeDiscardStringContext "${pkgs.bash}";
      mkBaseRoot =
        name: marker:
        pkgs.runCommand name { } ''
          collision=${pkgs.lib.escapeShellArg managedStoreCollision}
          mkdir -p $out/opt/moat-e2e-base $out/bin $out/etc/nix $out/base-working-dir
          mkdir -p $out/nix/store/00000000000000000000000000000000-moat-base-sentinel
          mkdir -p "$out$collision/bin"
          mkdir -p $out/nix/var/nix/db
          printf '%s\n' ${pkgs.lib.escapeShellArg marker} > $out/opt/moat-e2e-base/non-managed.txt
          printf 'nix-moat-e2e-base-sentinel\n' > $out/nix/store/00000000000000000000000000000000-moat-base-sentinel/marker
          printf 'base-store-shadow\n' > "$out$collision/base-shadow-marker"
          printf '#!/bin/sh\necho base-store-shadow >&2\nexit 1\n' > "$out$collision/bin/bash"
          chmod 755 "$out$collision/bin/bash"
          printf 'base-nix-conf\n' > $out/etc/nix/nix.conf
          printf 'base-invalid-db\n' > $out/nix/var/nix/db/db.sqlite
          printf 'base-validity-db-sibling\n' > $out/nix/var/nix/db/db.sqlite-wal
          printf 'base-validity-db-sibling-shm\n' > $out/nix/var/nix/db/db.sqlite-shm
          printf 'base-validity-db-sibling-marker\n' > $out/nix/var/nix/db/base-sibling-marker
          printf '#!/bin/sh\necho base-launcher >&2\nexit 1\n' > $out/bin/moat-launcher
          printf '#!/bin/sh\necho base-server >&2\nexit 1\n' > $out/bin/moat-server
          printf '#!/bin/sh\necho base-cmd >&2\nexit 1\n' > $out/bin/base-cmd
          printf '#!/bin/sh\necho base-entrypoint >&2\nexit 1\n' > $out/bin/base-entrypoint
          chmod 755 $out/bin/moat-launcher $out/bin/moat-server $out/bin/base-cmd $out/bin/base-entrypoint
        '';
      baseRoot = mkBaseRoot "nix-moat-e2e-base-root" "nix-moat-e2e-base-file";
      alternateBaseRoot = mkBaseRoot "nix-moat-e2e-alternate-base-root" "nix-moat-e2e-alternate-base-file";
      baseConfig = {
        Cmd = [ "/bin/base-cmd" ];
        Entrypoint = [ "/bin/base-entrypoint" ];
        Env = [
          "BASE_ONLY=base-env"
          "HOME=/base-home"
          "PATH=/base-path"
          "SSL_CERT_FILE=/base-cert"
        ];
        Labels = {
          "org.example.base-image" = "true";
        };
        User = "12345:12345";
        WorkingDir = "/base-working-dir";
      };
      baseImage = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "base-tag";
        copyToRoot = [ baseRoot ];
        config = baseConfig;
      };
      alternateBaseImage = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "alternate-base-tag";
        copyToRoot = [ alternateBaseRoot ];
        config = {
          Cmd = [ "/bin/base-cmd" ];
        };
      };
      baseImageMissingEnvKeys = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "missing-env-keys";
        copyToRoot = [ baseRoot ];
        config = {
          Env = [ "BASE_ONLY=missing-env-keys" ];
        };
      };
      baseImageEmptyEnv = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "empty-env";
        copyToRoot = [ baseRoot ];
        config = {
          Env = [ ];
        };
      };
      baseImageEmptyEnvValues = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "empty-env-values";
        copyToRoot = [ baseRoot ];
        config = {
          Env = [
            "BASE_ONLY=empty-env-values"
            "HOME="
            "PATH="
          ];
        };
      };
      baseImageLiteralPath = pkgs.dockerTools.buildImage {
        name = "nix-moat-e2e-base";
        tag = "literal-path";
        copyToRoot = [ baseRoot ];
        config = {
          Env = [
            "HOME=/literal-home"
            "PATH=/bin:"
            "BASE_ONLY=literal-path"
            "SSL_CERT_FILE=/base-cert"
          ];
        };
      };
      mkTarArchive =
        name: script:
        pkgs.runCommand name { nativeBuildInputs = [ pkgs.gnutar ]; } ''
          mkdir root
          ${script}
          tar --sort=name --mtime=@0 --owner=0 --group=0 -C root -cf $out .
        '';
      mkRawBaseArchive =
        name: config:
        pkgs.runCommand name { nativeBuildInputs = [ pkgs.gnutar ]; } ''
          mkdir root archive archive/layer
          cp -a ${baseRoot}/. root/
          tar --sort=name --mtime=@0 --owner=0 --group=0 -C root -cf archive/layer/layer.tar .
          printf '%s\n' ${pkgs.lib.escapeShellArg (builtins.toJSON config)} > archive/config.json
          printf '[{"Config":"config.json","RepoTags":["raw-base:raw-base-tag"],"Layers":["layer/layer.tar"]}]\n' > archive/manifest.json
          tar --sort=name --mtime=@0 --owner=0 --group=0 -C archive -cf $out .
        '';
      missingEnvKeyArchive = mkRawBaseArchive "nix-moat-e2e-missing-env-key.tar" {
        architecture = "amd64";
        os = "linux";
        config = {
          Cmd = [ "/bin/base-cmd" ];
          Entrypoint = [ "/bin/base-entrypoint" ];
          Labels = {
            "org.example.base-image" = "true";
          };
          User = "12345:12345";
          WorkingDir = "/base-working-dir";
        };
        container_config = {
          Cmd = [ "/bin/base-cmd" ];
          Env = [
            "HOME=/container-home"
            "PATH=/container-path"
            "SSL_CERT_FILE=/container-cert"
          ];
          Labels = {
            "org.example.container-config" = "true";
          };
        };
      };
      malformedBaseArchive = pkgs.writeText "nix-moat-e2e-malformed-base.tar" "not a tar archive\n";
      missingManifestArchive = mkTarArchive "nix-moat-e2e-missing-manifest.tar" ''
        printf 'unrelated\n' > root/unrelated.txt
      '';
      missingConfigArchive = mkTarArchive "nix-moat-e2e-missing-config.tar" ''
        printf '[{"Config":"missing-config.json","RepoTags":[],"Layers":[]}]\n' > root/manifest.json
      '';
      multiImageArchive = mkTarArchive "nix-moat-e2e-multi-image.tar" ''
        printf '[{"Config":"one.json","RepoTags":["one:tag"],"Layers":[]},{"Config":"two.json","RepoTags":["two:tag"],"Layers":[]}]\n' > root/manifest.json
      '';
      missingLayerArchive = mkTarArchive "nix-moat-e2e-missing-layer.tar" ''
        printf '{"config":{}}\n' > root/config.json
        printf '[{"Config":"config.json","RepoTags":[],"Layers":["missing-layer/layer.tar"]}]\n' > root/manifest.json
      '';
      lib = pkgs.lib;
      composeDevShell =
        fragment:
        {
          packages ? [ ],
          shellHook ? "",
        }:
        pkgs.mkShellNoCC {
          packages = fragment.packages ++ packages;
          shellHook = fragment.shellHook + lib.optionalString (shellHook != "") ("\n" + shellHook);
        };
      composeHostDevShell = composeDevShell;
      composeMoatDevShell = composeDevShell;
      extraHostShellHook = "printf 'fixture-host-hook\\n'";
      hostShell = composeHostDevShell moat.hostDevShell { };
      forwardEnvHostShell = composeHostDevShell moatWithForwardEnv.hostDevShell { };
      baseHostShell = composeHostDevShell moatWithBase.hostDevShell { };
      alternateBaseHostShell = composeHostDevShell moatWithAlternateBase.hostDevShell { };
      commandWrapperHostShell = composeHostDevShell moatWithCommandWrappers.hostDevShell {
        packages = [
          fixtureHostPackage
          fixtureHostReservedPackage
        ];
      };
      mixedCommandWrapperHostShell = composeHostDevShell moatWithMixedCommandWrappers.hostDevShell {
        packages = [ fixtureHostPackage ];
      };
      packageCommandWrapperHostShell = composeHostDevShell moatWithPackageCommandWrappers.hostDevShell {
        packages = [ fixtureHostPackage ];
      };
      changedCommandWrapperHostShell =
        composeHostDevShell moatWithChangedMoatDevshellCommandWrappers.hostDevShell
          {
            packages = [ fixtureHostPackage ];
          };
      changedContributedCommandWrapperHostShell =
        composeHostDevShell moatWithChangedContributedCommandWrappers.hostDevShell
          {
            packages = [ fixtureHostPackage ];
          };
      composedMoatShell = composeMoatDevShell moatWithPackageCommandWrappers.moatDevShell {
        packages = [ fixtureProjectDevshellTool ];
      };
      composedHostShell = composeHostDevShell moat.hostDevShell {
        packages = [ fixtureHostPackage ];
        shellHook = extraHostShellHook;
      };
      freshnessMoatDevShell = composeMoatDevShell freshnessMoat.moatDevShell {
        packages = [
          fixtureStateTool
          fixtureActiveTool
          pkgs.coreutils
        ];
        shellHook = freshnessMoatShellHook;
      };
      freshnessHostShell = composeHostDevShell freshnessMoat.hostDevShell { };
      freshnessEmptyHostShell = composeHostDevShell freshnessEmptyMoat.hostDevShell { };
      freshnessAltImageHostShell = composeHostDevShell freshnessAltImageMoat.hostDevShell { };
      packagePath = package: builtins.unsafeDiscardStringContext "${package}";
      packagePaths = map packagePath;
      controlConfigFromMoat =
        fixtureMoat:
        let
          hook = fixtureMoat.hostDevShell.shellHook;
          prefix = "export __NIX_MOAT_CTL_CONFIG=";
          line = builtins.head (
            builtins.filter (candidate: lib.hasPrefix prefix candidate) (lib.splitString "\n" hook)
          );
          quoted = lib.removePrefix prefix line;
          inner = lib.removeSuffix "'" (lib.removePrefix "'" quoted);
          unescaped = lib.concatStringsSep "'" (lib.splitString "'\\''" inner);
        in
        builtins.fromJSON (builtins.unsafeDiscardStringContext unescaped);
    in
    {
      packages.${system} = {
        image = moat.image;
        image-with-base = moatWithBase.image;
        image-with-alternate-base = moatWithAlternateBase.image;
        image-with-base-missing-env-key = moatWithBaseMissingEnvKey.image;
        image-with-base-missing-env-keys = moatWithBaseMissingEnvKeys.image;
        image-with-base-empty-env = moatWithBaseEmptyEnv.image;
        image-with-base-empty-env-values = moatWithBaseEmptyEnvValues.image;
        image-with-base-literal-path = moatWithBaseLiteralPath.image;
        image-with-base-path = moatWithBasePath.image;
        base-image = baseImage;
        alternate-base-image = alternateBaseImage;
        invalid-base-malformed = moatWithMalformedBase.image;
        invalid-base-missing-manifest = moatWithMissingManifestBase.image;
        invalid-base-missing-config = moatWithMissingConfigBase.image;
        invalid-base-multi-image = moatWithMultiImageBase.image;
        invalid-base-missing-layer = moatWithMissingLayerBase.image;
      };
      devShells.${system} = {
        host = hostShell;
        host-forward-env = forwardEnvHostShell;
        host-base = baseHostShell;
        host-base-alternate = alternateBaseHostShell;
        host-wrappers = commandWrapperHostShell;
        host-mixed-wrappers = mixedCommandWrapperHostShell;
        host-package-wrappers = packageCommandWrapperHostShell;
        host-wrappers-alt = changedCommandWrapperHostShell;
        host-contributed-change = changedContributedCommandWrapperHostShell;
        host-freshness = freshnessHostShell;
        host-freshness-empty = freshnessEmptyHostShell;
        host-freshness-alt-image = freshnessAltImageHostShell;
        moat = composedMoatShell;
        moat-alt = composeMoatDevShell moatWithChangedMoatDevshellCommandWrappers.moatDevShell {
          packages = [ fixtureProjectDevshellTool ];
        };
        freshness = freshnessMoatDevShell;
      };
      fixtureMoatPackagePaths.${system} = [
        (builtins.unsafeDiscardStringContext fixtureMoatPackage.outPath)
      ];
      defaultImagePaths.${system} = {
        moatImage = builtins.unsafeDiscardStringContext moat.image.outPath;
        moatImageDrv = builtins.unsafeDiscardStringContext moat.image.drvPath;
        devImage = builtins.unsafeDiscardStringContext devPackages.image.outPath;
        devImageDrv = builtins.unsafeDiscardStringContext devPackages.image.drvPath;
      };
      forwardEnvImagePaths.${system} = {
        moatImage = builtins.unsafeDiscardStringContext moatWithForwardEnv.image.outPath;
        moatImageDrv = builtins.unsafeDiscardStringContext moatWithForwardEnv.image.drvPath;
      };
      baseImageTags.${system} = {
        withDerivation = moatWithBase.image.imageTag;
        withAlternateDerivation = moatWithAlternateBase.image.imageTag;
        withMissingEnvKey = moatWithBaseMissingEnvKey.image.imageTag;
        withMissingEnvKeys = moatWithBaseMissingEnvKeys.image.imageTag;
        withEmptyEnv = moatWithBaseEmptyEnv.image.imageTag;
        withEmptyEnvValues = moatWithBaseEmptyEnvValues.image.imageTag;
        withLiteralPath = moatWithBaseLiteralPath.image.imageTag;
        withPath = moatWithBasePath.image.imageTag;
      };
      managedStoreCollision.${system} = managedStoreCollision;
      invalidImages.${system} = {
        registryReference = (mkFixtureMoat { image = "ghcr.io/example/base:latest"; }).image.imageTag;
        absolutePathString = (mkFixtureMoat { image = "/tmp/base-image.tar"; }).image.imageTag;
        storePathString =
          (mkFixtureMoat {
            image = builtins.unsafeDiscardStringContext "${baseImage}";
          }).image.imageTag;
        list = (mkFixtureMoat { image = [ baseImage ]; }).image.imageTag;
        number = (mkFixtureMoat { image = 42; }).image.imageTag;
        attrset = (mkFixtureMoat { image = { }; }).image.imageTag;
      };
      lazyInvalidImageArguments.${system} = {
        moatDevShellShellHook =
          (mkFixtureMoat { image = "ghcr.io/example/base:latest"; }).moatDevShell.shellHook;
        defaultMoatDevShellShellHook = moat.moatDevShell.shellHook;
      };
      logLevelConfigs.${system} = {
        default = controlConfigFromMoat moat;
        error = controlConfigFromMoat (mkFixtureMoat {
          logLevel = "error";
        });
        warning = controlConfigFromMoat (mkFixtureMoat {
          logLevel = "warning";
        });
        info = controlConfigFromMoat (mkFixtureMoat {
          logLevel = "info";
        });
      };
      logLevelMoatDevShellHooks.${system} = {
        default = moat.moatDevShell.shellHook;
        error = (mkFixtureMoat { logLevel = "error"; }).moatDevShell.shellHook;
        warning = (mkFixtureMoat { logLevel = "warning"; }).moatDevShell.shellHook;
        info = (mkFixtureMoat { logLevel = "info"; }).moatDevShell.shellHook;
      };
      commandWrapperConfigs.${system} = {
        default = controlConfigFromMoat moat;
        explicit = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [ { command = "cargo"; } ];
        });
        absoluteCommand = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [ { command = "/usr/bin/cargo"; } ];
        });
        listCommand = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              command = [
                "/usr/bin/python3"
                "-m"
                "pytest"
              ];
            }
          ];
        });
        explicitNameAndOptions = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              command = "python -m pytest";
              name = "pytest";
              package = fixtureMoatPackage;
              options = [
                "--cwd"
                "/work dir"
                "-e"
                "X=it's"
              ];
            }
          ];
        });
        multipleSpecs = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              command = "first";
              package = fixtureMoatPackage;
              options = [
                "--cwd"
                "."
              ];
            }
            {
              command = [
                "second"
                "--flag"
              ];
              package = fixtureMoatPackage;
            }
          ];
        });
        package = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [ fixtureMoatPackage ];
        });
        splitPackage = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [ fixtureSplitPackage ];
        });
        mixed = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              command = "before";
              package = fixtureMoatPackage;
              options = [
                "--cwd"
                "."
              ];
            }
            fixtureMoatPackage
            {
              name = "after";
              command = [
                "python"
                "-m"
                "pytest"
              ];
              package = fixtureMoatPackage;
            }
          ];
        });
        duplicates = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              name = "shared";
              command = "first";
              package = fixtureMoatPackage;
            }
            {
              name = "shared";
              command = [
                "second"
                "--flag"
              ];
              package = fixtureMoatPackage;
              options = [
                "--cwd"
                "/"
              ];
            }
          ];
        });
        identicalWrappers = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              name = "repeated";
              command = "hello";
              package = fixtureMoatPackage;
            }
            {
              name = "repeated";
              command = "hello";
              package = fixtureMoatPackage;
            }
          ];
        });
        reserved = controlConfigFromMoat (mkFixtureMoat {
          commandWrappers = [
            {
              command = "moat";
              package = fixtureMoatPackage;
            }
            {
              command = "moat-ctl";
              package = fixtureMoatPackage;
            }
          ];
        });
      };
      commandWrapperPackagePaths.${system} = {
        splitOut = builtins.unsafeDiscardStringContext "${fixtureSplitPackage}";
        splitBin = builtins.unsafeDiscardStringContext "${fixtureSplitPackage.bin}";
        splitDrv = builtins.unsafeDiscardStringContext fixtureSplitPackage.drvPath;
        packageWrapperHostDrv = builtins.unsafeDiscardStringContext packageCommandWrapperHostShell.drvPath;
        splitPackageWrapperHostDrv =
          builtins.unsafeDiscardStringContext
            (composeHostDevShell moatWithSplitPackageCommandWrappers.hostDevShell { }).drvPath;
        packageWrapperPackageDrvs = [
          (builtins.unsafeDiscardStringContext fixtureMoatPackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureArgumentPackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureExitPackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureOptionsPackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureInventoryPackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureInvalidNamePackage.drvPath)
          (builtins.unsafeDiscardStringContext fixtureReservedRuntimePackage.drvPath)
        ];
      };
      commandWrapperCompilation.${system} = {
        builtInPackagePaths = {
          moat = packagePath devPackages.moat;
          moat-ctl = packagePath devPackages.moat-ctl;
        };
        expectedPackagePaths = {
          fixtureMoat = packagePath fixtureMoatPackage;
          fixtureArgument = packagePath fixtureArgumentPackage;
          fixtureExit = packagePath fixtureExitPackage;
          fixtureOptions = packagePath fixtureOptionsPackage;
          fixtureInventory = packagePath fixtureInventoryPackage;
          fixtureInvalidName = packagePath fixtureInvalidNamePackage;
          fixtureReservedRuntime = packagePath fixtureReservedRuntimePackage;
          fixtureSplitOut = packagePath fixtureSplitPackage;
          fixtureSplitBin = packagePath fixtureSplitPackage.bin;
          fixtureAlternate = packagePath fixtureAlternateMoatPackage;
          projectMoat = packagePath fixtureProjectDevshellTool;
          hello = packagePath (lib.getBin pkgs.hello);
        };
        defaultMoatPackages = packagePaths moat.moatDevShell.packages;
        defaultMoatShellHook = moat.moatDevShell.shellHook;
        packageOnlyHostPackages = packagePaths moatWithPackageCommandWrappers.hostDevShell.packages;
        packageOnlyMoatPackages = packagePaths moatWithPackageCommandWrappers.moatDevShell.packages;
        packageOnlyMoatShellHook = moatWithPackageCommandWrappers.moatDevShell.shellHook;
        splitHostPackages = packagePaths moatWithSplitPackageCommandWrappers.hostDevShell.packages;
        splitMoatPackages = packagePaths moatWithSplitPackageCommandWrappers.moatDevShell.packages;
        splitMoatShellHook = moatWithSplitPackageCommandWrappers.moatDevShell.shellHook;
        compiledHostPackages = packagePaths moatWithCompiledCommandWrappers.hostDevShell.packages;
        compiledHostWrapperNames = map (wrapper: wrapper.name) (
          lib.drop 2 moatWithCompiledCommandWrappers.hostDevShell.packages
        );
        compiledHostWrapperScripts = map (wrapper: wrapper.text) (
          lib.drop 2 moatWithCompiledCommandWrappers.hostDevShell.packages
        );
        compiledMoatPackages = packagePaths moatWithCompiledCommandWrappers.moatDevShell.packages;
        compiledMoatShellHook = moatWithCompiledCommandWrappers.moatDevShell.shellHook;
        changedHostPackages = packagePaths moatWithChangedMoatDevshellCommandWrappers.hostDevShell.packages;
        changedHostWrapperNames = map (wrapper: wrapper.name) (
          lib.drop 2 moatWithChangedMoatDevshellCommandWrappers.hostDevShell.packages
        );
        changedMoatPackages = packagePaths moatWithChangedMoatDevshellCommandWrappers.moatDevShell.packages;
        changedMoatShellHook = moatWithChangedMoatDevshellCommandWrappers.moatDevShell.shellHook;
        changedHostWrapperScripts = map (wrapper: wrapper.text) (
          lib.drop 2 moatWithChangedMoatDevshellCommandWrappers.hostDevShell.packages
        );
        composedMoatPackages = map packagePath composedMoatShell.nativeBuildInputs;
        composedMoatShellHook = composedMoatShell.shellHook;
        composedMoatDevShellDrv = builtins.unsafeDiscardStringContext composedMoatShell.drvPath;
        composedMoatPackageDrvs = map (
          package: builtins.unsafeDiscardStringContext package.drvPath
        ) moatWithPackageCommandWrappers.moatDevShell.packages;
      };
      moatFragments.${system} = {
        returnKeys = builtins.attrNames moat;
        hostDevShellKeys = builtins.attrNames moat.hostDevShell;
        moatDevShellKeys = builtins.attrNames moat.moatDevShell;
        hostDevShellPackagePaths = packagePaths moat.hostDevShell.packages;
        moatDevShellPackagePaths = packagePaths moat.moatDevShell.packages;
        hostShellHook = moat.hostDevShell.shellHook;
        compiledHostShellHook = moatWithCompiledCommandWrappers.hostDevShell.shellHook;
        compiledHostDevShellPackagePaths = packagePaths moatWithCompiledCommandWrappers.hostDevShell.packages;
        moatShellHook = moat.moatDevShell.shellHook;
        builtInPackagePaths = {
          moat = packagePath devPackages.moat;
          moat-ctl = packagePath devPackages.moat-ctl;
        };
        extraHostPackagePaths = packagePaths [ fixtureHostPackage ];
        extraHostShellHook = extraHostShellHook;
        composedHostDevShellPackagePaths = map packagePath composedHostShell.nativeBuildInputs;
        composedHostShellHook = composedHostShell.shellHook;
        composedHostDevShellDrv = builtins.unsafeDiscardStringContext composedHostShell.drvPath;
        imagePath = builtins.unsafeDiscardStringContext moat.image.outPath;
        imageDrvPath = builtins.unsafeDiscardStringContext moat.image.drvPath;
        devImagePath = builtins.unsafeDiscardStringContext devPackages.image.outPath;
        devImageDrvPath = builtins.unsafeDiscardStringContext devPackages.image.drvPath;
        commandWrappersImagePath = builtins.unsafeDiscardStringContext moatWithCommandWrappers.image.outPath;
        commandWrappersImageDrvPath = builtins.unsafeDiscardStringContext moatWithCommandWrappers.image.drvPath;
      };
      invalidMkMoatArguments.${system} = {
        hostPackages = (mkFixtureMoat { packages = [ fixtureHostPackage ]; }).hostDevShell.shellHook;
        hostShellHook = (mkFixtureMoat { shellHook = "printf 'fixture-hook\\n'"; }).hostDevShell.shellHook;
      };
      lazyInvalidPlainStringArguments.${system} = {
        imageTag =
          (mkFixtureMoat {
            forwardEnv = [ "" ];
            watchFiles = [ "" ];
            moatDevShellName = "";
            podmanOptions = [ "" ];
          }).image.imageTag;
        defaultImageTag = moat.image.imageTag;
      };
      lazyInvalidLogLevelArguments.${system} = {
        imageTag = (mkFixtureMoat { logLevel = "unsupported"; }).image.imageTag;
        defaultImageTag = moat.image.imageTag;
      };
      invalidLogLevelArguments.${system} = {
        nonString = (mkFixtureMoat { logLevel = 42; }).moatDevShell.shellHook;
        nullValue = (mkFixtureMoat { logLevel = null; }).moatDevShell.shellHook;
        listValue = (mkFixtureMoat { logLevel = [ "info" ]; }).moatDevShell.shellHook;
        empty = (mkFixtureMoat { logLevel = ""; }).moatDevShell.shellHook;
        uppercase = (mkFixtureMoat { logLevel = "INFO"; }).moatDevShell.shellHook;
        mixedCase = (mkFixtureMoat { logLevel = "Warning"; }).moatDevShell.shellHook;
        unsupported = (mkFixtureMoat { logLevel = "debug"; }).moatDevShell.shellHook;
        leadingWhitespace = (mkFixtureMoat { logLevel = " info"; }).moatDevShell.shellHook;
        trailingWhitespace = (mkFixtureMoat { logLevel = "warning "; }).moatDevShell.shellHook;
        context = (mkFixtureMoat { logLevel = "${pkgs.hello}"; }).moatDevShell.shellHook;
      };
      invalidPlainStringArguments.${system} = {
        forwardEnvNonList =
          (mkFixtureMoat { forwardEnv = "MOAT_E2E_FORWARDED=value"; }).hostDevShell.shellHook;
        forwardEnvEmptyEntry = (mkFixtureMoat { forwardEnv = [ "" ]; }).hostDevShell.shellHook;
        forwardEnvWhitespaceEntry = (mkFixtureMoat { forwardEnv = [ " \t\n" ]; }).hostDevShell.shellHook;
        forwardEnvContextEntry =
          (mkFixtureMoat { forwardEnv = [ "${pkgs.hello}" ]; }).hostDevShell.shellHook;
        forwardEnvNonStringEntry = (mkFixtureMoat { forwardEnv = [ 42 ]; }).hostDevShell.shellHook;
        watchFilesNonList = (mkFixtureMoat { watchFiles = "flake.nix"; }).hostDevShell.shellHook;
        watchFilesEmptyEntry = (mkFixtureMoat { watchFiles = [ "" ]; }).hostDevShell.shellHook;
        watchFilesWhitespaceEntry = (mkFixtureMoat { watchFiles = [ " \t\n" ]; }).hostDevShell.shellHook;
        watchFilesContextEntry =
          (mkFixtureMoat { watchFiles = [ "${pkgs.hello}" ]; }).hostDevShell.shellHook;
        watchFilesNonStringEntry = (mkFixtureMoat { watchFiles = [ 42 ]; }).hostDevShell.shellHook;
        moatDevShellNameNonString = (mkFixtureMoat { moatDevShellName = 42; }).hostDevShell.shellHook;
        moatDevShellNameEmpty = (mkFixtureMoat { moatDevShellName = ""; }).hostDevShell.shellHook;
        moatDevShellNameWhitespace = (mkFixtureMoat { moatDevShellName = " \t\n"; }).hostDevShell.shellHook;
        moatDevShellNameContext =
          (mkFixtureMoat { moatDevShellName = "${pkgs.hello}"; }).hostDevShell.shellHook;
        podmanOptionsNonList = (mkFixtureMoat { podmanOptions = "--cwd"; }).hostDevShell.shellHook;
        podmanOptionsEmptyEntry = (mkFixtureMoat { podmanOptions = [ "" ]; }).hostDevShell.shellHook;
        podmanOptionsWhitespaceEntry =
          (mkFixtureMoat { podmanOptions = [ " \t\n" ]; }).hostDevShell.shellHook;
        podmanOptionsContextEntry =
          (mkFixtureMoat { podmanOptions = [ "${pkgs.hello}" ]; }).hostDevShell.shellHook;
        podmanOptionsNonStringEntry = (mkFixtureMoat { podmanOptions = [ 42 ]; }).hostDevShell.shellHook;
      };
      invalidCommandWrappers.${system} = {
        nonList = (mkFixtureMoat { commandWrappers = "cargo"; }).moatDevShell.shellHook;
        nonSpecEntry = (mkFixtureMoat { commandWrappers = [ 42 ]; }).moatDevShell.shellHook;
        secondEntryCommandType =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                package = fixtureMoatPackage;
              }
              { command = 42; }
            ];
          }).moatDevShell.shellHook;
        unknownField =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                extra = true;
              }
            ];
          }).moatDevShell.shellHook;
        unknownFieldWithSingleQuote =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                "it's" = true;
              }
            ];
          }).moatDevShell.shellHook;
        missingCommand = (mkFixtureMoat { commandWrappers = [ { } ]; }).moatDevShell.shellHook;
        emptyCommand = (mkFixtureMoat { commandWrappers = [ { command = ""; } ]; }).moatDevShell.shellHook;
        whitespaceCommand =
          (mkFixtureMoat { commandWrappers = [ { command = " \t\n"; } ]; }).moatDevShell.shellHook;
        emptyListCommand =
          (mkFixtureMoat { commandWrappers = [ { command = [ ]; } ]; }).moatDevShell.shellHook;
        emptyListCommandToken =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = [
                  "python"
                  ""
                ];
              }
            ];
          }).moatDevShell.shellHook;
        whitespaceListCommandToken =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = [
                  "python"
                  " \t\n"
                ];
              }
            ];
          }).moatDevShell.shellHook;
        wrongCommandType =
          (mkFixtureMoat { commandWrappers = [ { command = 42; } ]; }).moatDevShell.shellHook;
        wrongCommandListTokenType =
          (mkFixtureMoat { commandWrappers = [ { command = [ 42 ]; } ]; }).moatDevShell.shellHook;
        invalidDerivedName =
          (mkFixtureMoat { commandWrappers = [ { command = "not a command"; } ]; }).moatDevShell.shellHook;
        invalidDerivedListName =
          (mkFixtureMoat { commandWrappers = [ { command = [ "not a command" ]; } ]; })
          .moatDevShell.shellHook;
        contextCommand =
          (mkFixtureMoat { commandWrappers = [ { command = "${pkgs.hello}"; } ]; }).moatDevShell.shellHook;
        contextListCommand =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = [
                  "python"
                  "${pkgs.hello}"
                ];
              }
            ];
          }).moatDevShell.shellHook;
        emptyOption =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                options = [ "" ];
              }
            ];
          }).moatDevShell.shellHook;
        whitespaceOption =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                options = [ " \t\n" ];
              }
            ];
          }).moatDevShell.shellHook;
        wrongOptionsType =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                options = "--cwd";
              }
            ];
          }).moatDevShell.shellHook;
        wrongOptionTokenType =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                options = [ 42 ];
              }
            ];
          }).moatDevShell.shellHook;
        contextOption =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                options = [ "${pkgs.hello}" ];
              }
            ];
          }).moatDevShell.shellHook;
        wrongNameType =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = 42;
              }
            ];
          }).moatDevShell.shellHook;
        emptyName =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = "";
              }
            ];
          }).moatDevShell.shellHook;
        whitespaceName =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = " \t\n";
              }
            ];
          }).moatDevShell.shellHook;
        invalidExplicitName =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = "bad/name";
              }
            ];
          }).moatDevShell.shellHook;
        invalidExplicitNameWithSingleQuote =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = "bad'name";
              }
            ];
          }).moatDevShell.shellHook;
        contextName =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                name = "${pkgs.hello}/bin/cargo";
              }
            ];
          }).moatDevShell.shellHook;
        explicitPackageNull =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                package = null;
              }
            ];
          }).moatDevShell.shellHook;
        explicitPackageString =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                package = "cargo";
              }
            ];
          }).moatDevShell.shellHook;
        explicitPackageAttrset =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "cargo";
                package = { };
              }
            ];
          }).moatDevShell.shellHook;
        missingDefaultPackage =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "nix-moat-e2e-missing-package";
              }
            ];
          }).moatDevShell.shellHook;
        nonDerivationDefaultPackage =
          (mkFixtureMoat {
            commandWrappers = [
              {
                command = "lib";
              }
            ];
          }).moatDevShell.shellHook;
      };
    };
}

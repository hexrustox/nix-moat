{
  inputs = {
    nix-moat.url = "path:./nix-moat";
    nixpkgs.follows = "nix-moat/rust-overlay/nixpkgs";
  };

  outputs =
    { nix-moat, nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      layers = nix-moat.lib.nixMoat.layers pkgs;
      nixMoatLibrary = import ./nix-moat/lib {
        src = ./nix-moat;
        rustOverlay = nix-moat.inputs.rust-overlay.overlays.default;
        rustOverlaySrc = nix-moat.inputs.rust-overlay.outPath;
      };
      mkMoatArgs = {
        inherit pkgs;
        watchFiles = [ "flake.nix" ];
        podmanOptions = builtins.fromJSON (builtins.readFile ./podman-options.json);
      };
      libraryMoat = nixMoatLibrary.mkMoat mkMoatArgs;
      fixtureMoatPackage = pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
        if [ -n "''${MOAT_E2E_FORWARDED+x}" ]; then
          printf 'forwarded=%s\n' "$MOAT_E2E_FORWARDED"
        else
          printf 'moat-tool\n'
        fi
      '';
      mkFixtureMoat = extra: nix-moat.lib.nixMoat.mkMoat (mkMoatArgs // extra);
      moat = mkFixtureMoat { };
      moatWithForwardEnv = mkFixtureMoat {
        forwardEnv = [
          "MOAT_E2E_FORWARDED=forwarded 'single' \"double\" $dollar \\backslash space"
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
      mapLayerPaths =
        roots: pinnedSources:
        map (root: builtins.unsafeDiscardStringContext root.outPath) roots
        ++ map (source: builtins.unsafeDiscardStringContext source) pinnedSources;
      layerStorePaths = layer: mapLayerPaths layer.roots layer.pinnedSources;
      withPathContext =
        source:
        builtins.appendContext source {
          ${source} = {
            path = true;
          };
        };
      extraDependencyEnabled = builtins.pathExists ./extra-dependency;
      dependencyWarmingFailureEnabled = builtins.pathExists ./fail-dependency-warming;
      controlledDependency = pkgs.writeText "nix-moat-e2e-controlled-dependency" (
        builtins.readFile ./controlled-dependency.txt
      );
      dependencyRoots =
        layers.deps.roots ++ pkgs.lib.optionals extraDependencyEnabled [ controlledDependency ];
      dependencyPinnedSources = layers.deps.pinnedSources;
      dependencyLayerPaths = mapLayerPaths dependencyRoots dependencyPinnedSources;
      dependencyLayerTarget =
        pkgs.runCommand "nix-moat-e2e-layer-dependencies"
          {
            paths = dependencyRoots ++ map withPathContext dependencyPinnedSources;
          }
          (
            if dependencyWarmingFailureEnabled then
              "echo 'intentional dependency warming failure' >&2\nexit 1"
            else
              "mkdir -p $out"
          );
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
        layer-dependencies = dependencyLayerTarget;
        layer-binaries = layers.binaries.target;
      };
      devShells.${system} = {
        host = moat.hostDevShell;
        host-forward-env = moatWithForwardEnv.hostDevShell;
        host-base = moatWithBase.hostDevShell;
        host-base-alternate = moatWithAlternateBase.hostDevShell;
        moat = pkgs.mkShellNoCC {
          packages = [ fixtureMoatPackage ];
        };
      };
      layerKeys.${system} = {
        binaries = layers.binaries.key;
      };
      layerPaths.${system} = {
        dependencies = dependencyLayerPaths;
        binaries = layerStorePaths layers.binaries;
      };
      controlledDependencyPaths.${system} = [
        (builtins.unsafeDiscardStringContext controlledDependency.outPath)
      ];
      fixtureMoatPackagePaths.${system} = [
        (builtins.unsafeDiscardStringContext fixtureMoatPackage.outPath)
      ];
      defaultImagePaths.${system} = {
        moatImage = builtins.unsafeDiscardStringContext libraryMoat.image.outPath;
        moatImageDrv = builtins.unsafeDiscardStringContext libraryMoat.image.drvPath;
        mkPackagesImage = builtins.unsafeDiscardStringContext (nixMoatLibrary.mkPackages pkgs)
          .image.outPath;
        mkPackagesImageDrv = builtins.unsafeDiscardStringContext (nixMoatLibrary.mkPackages pkgs)
          .image.drvPath;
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
        list = (mkFixtureMoat { image = [ baseImage ]; }).image.imageTag;
        number = (mkFixtureMoat { image = 42; }).image.imageTag;
        attrset = (mkFixtureMoat { image = { }; }).image.imageTag;
      };
    };
}

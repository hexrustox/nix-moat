{
  src,
  rustOverlay,
  rustOverlaySrc,
}:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  rustVersion = "1.100.1";
  imageName = "nix-moat";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  layerKeyFormat = "nix-moat-layer-v1";

  normalizeStorePath = p: builtins.unsafeDiscardStringContext (toString p);

  sortStorePaths = paths: builtins.sort builtins.lessThan (map normalizeStorePath paths);

  mkLayerKey =
    layerName: chainedKey: roots: layerPinnedSources:
    let
      lines = [
        "${layerKeyFormat}:${layerName}"
      ]
      ++ (if chainedKey == null then [ ] else [ "chained:${chainedKey}" ])
      ++ map (p: "root:${p}") (sortStorePaths (map (r: r.outPath) roots))
      ++ map (p: "pinned:${p}") (sortStorePaths layerPinnedSources);
    in
    "${layerKeyFormat}:${layerName}:"
    + builtins.hashString "sha256" (builtins.concatStringsSep "\n" lines);

  withPathContext =
    s:
    builtins.appendContext s {
      ${s} = {
        path = true;
      };
    };

  mkBuildPlan =
    pkgs:
    let
      source = pkgs.lib.fileset.toSource {
        root = src;
        fileset = pkgs.lib.fileset.unions [
          (src + "/Cargo.lock")
          (src + "/Cargo.toml")
          (src + "/src")
          (src + "/tests")
        ];
      };

      rustPkgs = pkgs.appendOverlays [ rustOverlay ];
      rust = rustPkgs.rust-bin.stable.${rustVersion}.default;
      rustPlatform = rustPkgs.makeRustPlatform {
        rustc = rust;
        cargo = rust;
      };

      cargoDeps = rustPlatform.importCargoLock {
        lockFile = src + "/Cargo.lock";
      };

      buildMoatBinary =
        name: description:
        rustPlatform.buildRustPackage {
          pname = name;
          inherit version;
          # Exclude the host devshell's clang/mold linker configuration from the
          # Nix build, which uses the standard Nix toolchain instead.
          src = source;
          inherit cargoDeps;
          cargoBuildFlags = [
            "--bin"
            name
          ];
          # Keep Cargo's home inside the build directory. Inside the moat
          # container Nix runs with sandboxing disabled, so Cargo would
          # otherwise create /homeless-shelter on the container root and Nix
          # would reject subsequent builds.
          preBuild = ''
            export CARGO_HOME="$NIX_BUILD_TOP/cargo-home"
          '';
          doCheck = false;
          meta = {
            inherit description;
            mainProgram = name;
          };
        };

      moat = buildMoatBinary "moat" "Client forwarding commands to a project's moat server";
      moat-launcher = buildMoatBinary "moat-launcher" "Launcher that generates the moat devshell cache and starts moat-server";
      moat-server = buildMoatBinary "moat-server" "Server running commands forwarded by the moat client";
      moat-ctl = buildMoatBinary "moat-ctl" "Host-side lifecycle manager for a project's moat container";

      imageSupportPackages = with pkgs; [
        bash
        coreutils
        dockerTools.binSh
        dockerTools.caCertificates
        dockerTools.fakeNss
        dockerTools.usrBinEnv
        nix
      ];

      image = pkgs.dockerTools.buildImage {
        name = imageName;
        # Leaving tag unset lets nixpkgs derive a deterministic tag from the image.
        copyToRoot = imageSupportPackages ++ [ moat-launcher ];
        includeNixDB = true;
        config = {
          Cmd = [
            "/bin/moat-launcher"
          ];
          Env = [
            "HOME=/root"
            "PATH=/bin"
            "SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt"
          ];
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
          description = "Pinned Nix OCI image with minimal bootstrap tools for moat containers";
        };
      };

      # Shared build inputs fed into the project binary builds, owned here so
      # later layer selection uses the same derivations as the package builds.
      sharedBuildInputs = [
        rust
        rustPlatform.cargoBuildHook
        rustPlatform.cargoCheckHook
        rustPlatform.cargoInstallHook
        rustPlatform.cargoSetupHook
        (rustPkgs.cargo-auditable-cargo-wrapper.override {
          cargo = rust;
          cargo-auditable = rustPkgs.cargo-auditable;
        })
      ];

      pinnedSources = [
        (normalizeStorePath pkgs.path)
        (normalizeStorePath rustOverlaySrc)
      ];

      # Layer membership is explicit data owned by the build plan, so layer
      # consumers use the same derivations as the package builds.
      depsRoots = sharedBuildInputs ++ imageSupportPackages;
      crateRoots = [ cargoDeps ];
      binaryRoots = [
        moat
        moat-ctl
        moat-launcher
        moat-server
      ];

      makeLayerTarget =
        layerName: roots: layerPinnedSources:
        pkgs.runCommand "nix-moat-layer-${layerName}" {
          paths = roots ++ map withPathContext layerPinnedSources;
        } "mkdir -p $out";

      makeLayer = layerName: roots: layerPinnedSources: chainedKey: {
        key = mkLayerKey layerName chainedKey roots layerPinnedSources;
        inherit roots;
        pinnedSources = layerPinnedSources;
        target = makeLayerTarget layerName roots layerPinnedSources;
      };

      depsLayer = makeLayer "deps" depsRoots pinnedSources null;
      cratesLayer = makeLayer "crates" crateRoots [ ] depsLayer.key;
      binariesLayer = makeLayer "binaries" binaryRoots [ ] cratesLayer.key;

      layers = {
        deps = depsLayer;
        crates = cratesLayer;
        binaries = binariesLayer;
      };

      allRoots = depsRoots ++ crateRoots ++ binaryRoots;
      allRootsAreDerivations = builtins.all (
        r: builtins.isAttrs r && r ? outPath && r ? drvPath
      ) allRoots;
      pinnedSourcesValid =
        pinnedSources != [ ]
        && builtins.all (
          s: builtins.isString s && s != "" && !(builtins.hasContext s) && pkgs.lib.isStorePath s
        ) pinnedSources;
      excludedDepsPaths = [
        (normalizeStorePath source.outPath)
        (normalizeStorePath cargoDeps.outPath)
      ]
      ++ map (r: normalizeStorePath r.outPath) binaryRoots;
      depsRootOutPaths = map (r: normalizeStorePath r.outPath) depsRoots;
      depsRootsExcludeProjectPaths = builtins.all (
        p: !(builtins.elem p depsRootOutPaths)
      ) excludedDepsPaths;
      layerKeys = map (l: l.key) [
        depsLayer
        cratesLayer
        binariesLayer
      ];
      layerKeysValid = builtins.all (
        k: builtins.isString k && k != "" && !(builtins.hasContext k)
      ) layerKeys;
      layerKeysDistinct =
        depsLayer.key != cratesLayer.key
        && depsLayer.key != binariesLayer.key
        && cratesLayer.key != binariesLayer.key;

      assertInvariant =
        condition: message:
        if condition then true else throw "nix-moat build plan invariant violated: ${message}";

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
    assert assertInvariant depsRootsExcludeProjectPaths
      "deps roots must not contain the project source, cargo source, or project binaries";
    assert assertInvariant allRootsAreDerivations
      "layer roots must be derivations with outPath and drvPath";
    assert assertInvariant pinnedSourcesValid "pinned sources must be plain non-empty store paths";
    assert assertInvariant layerKeysValid "layer keys must be plain non-empty strings";
    assert assertInvariant layerKeysDistinct "layer keys must be pairwise distinct";
    {
      inherit
        version
        rustVersion
        imageName
        nixConfig
        source
        rustPkgs
        rust
        rustPlatform
        cargoDeps
        moat
        moat-launcher
        moat-server
        moat-ctl
        image
        imageSupportPackages
        sharedBuildInputs
        pinnedSources
        depsRoots
        crateRoots
        binaryRoots
        layers
        packages
        ;
    };
in
{
  inherit
    mkBuildPlan
    version
    rustVersion
    imageName
    nixConfig
    ;
}

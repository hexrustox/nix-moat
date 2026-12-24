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

  normalizeStorePath = p: builtins.unsafeDiscardStringContext (toString p);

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

      makeLayer = layerName: roots: layerPinnedSources: {
        inherit roots;
        pinnedSources = layerPinnedSources;
        target = makeLayerTarget layerName roots layerPinnedSources;
      };

      layers = {
        deps = makeLayer "deps" depsRoots pinnedSources;
        crates = makeLayer "crates" crateRoots [ ];
        binaries = makeLayer "binaries" binaryRoots [ ];
      };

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

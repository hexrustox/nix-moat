{ src }:
let
  version = (builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"))).package.version;
  imageName = "nix-moat";
  nixConfig = ''
    experimental-features = nix-command flakes
    sandbox = false
    build-users-group =
  '';

  mkPackages =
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
      buildMoatBinary =
        name: description:
        pkgs.rustPlatform.buildRustPackage {
          pname = name;
          inherit version;
          # Exclude the host devshell's clang/mold linker configuration from the
          # Nix build, which uses the standard Nix toolchain instead.
          src = source;
          cargoLock = {
            lockFile = src + "/Cargo.lock";
          };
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
      moatServer = buildMoatBinary "moat-server" "Server running commands forwarded by the moat client";
      image = pkgs.dockerTools.buildImage {
        name = imageName;
        # Leaving tag unset lets nixpkgs derive a deterministic tag from the image.
        copyToRoot = with pkgs; [
          bash
          coreutils
          dockerTools.binSh
          dockerTools.caCertificates
          dockerTools.fakeNss
          dockerTools.usrBinEnv
          gitMinimal
          nix
        ];
        includeNixDB = true;
        config = {
          Cmd = [
            "/bin/nix"
            "develop"
            ".#moat"
            "--command"
            "moat-server"
          ];
          Env = [
            "HOME=/root"
            "NIX_CONFIG=${nixConfig}"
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
    in
    {
      inherit image moat;
      moat-server = moatServer;
    };
in
{
  inherit mkPackages;

  mkMoat =
    {
      pkgs,
      hostPackages ? [ ],
      moatPackages ? [ ],
      hostShellHook ? "",
      moatShellHook ? "",
    }:
    let
      packages = mkPackages pkgs;
      imageRef = "${imageName}:${packages.image.imageTag}";
      imagePath = builtins.unsafeDiscardStringContext "${packages.image}";
      imageDrvPath = builtins.unsafeDiscardStringContext packages.image.drvPath;
      imagePathArg = pkgs.lib.escapeShellArg imagePath;
      imageDrvArg = pkgs.lib.escapeShellArg imageDrvPath;
      imageRefArg = pkgs.lib.escapeShellArg imageRef;

      managedHostShellHook = ''
        __nix_moat_fail() {
          printf '%s\n' "nix-moat: $*" >&2
          exit 1
        }

        __nix_moat_ensure_container() {
          local container="$NIX_MOAT_CONTAINER"
          local exists_status running

          if podman container exists "$container" >/dev/null; then
            if ! running="$(podman inspect --format '{{.State.Running}}' "$container")"; then
              __nix_moat_fail "failed to inspect container '$container'"
            fi
            if [ "$running" = "true" ]; then
              return 0
            fi
            if ! podman start "$container" >/dev/null; then
              __nix_moat_fail "failed to start existing container '$container'"
            fi
            return 0
          else
            exists_status=$?
            if [ "$exists_status" -ne 1 ]; then
              __nix_moat_fail "failed to check whether container '$container' exists (podman exited $exists_status)"
            fi
          fi

          if ! command -v nix-store >/dev/null 2>&1; then
            __nix_moat_fail "'nix-store' is required on PATH to realize the pinned image ${imageRefArg}"
          fi
          if ! nix-store --realise ${imageDrvArg} >/dev/null; then
            __nix_moat_fail "failed to realize pinned image ${imageRefArg} from ${imageDrvArg}"
          fi
          if ! podman load -i ${imagePathArg} >/dev/null; then
            __nix_moat_fail "failed to load pinned image ${imageRefArg} into Podman"
          fi
          if ! podman create \
            --name "$container" \
            --init \
            --workdir "$NIX_MOAT_PROJECT_ROOT" \
            --volume "$NIX_MOAT_PROJECT_ROOT:$NIX_MOAT_PROJECT_ROOT:rw" \
            ${imageRefArg} \
            /bin/nix develop .#moat --command moat-server >/dev/null; then
            __nix_moat_fail "failed to create container '$container' from image ${imageRefArg}"
          fi
          if ! podman start "$container" >/dev/null; then
            __nix_moat_fail "failed to start newly created container '$container'"
          fi
        }

        if ! __nix_moat_project_root="$(pwd -P)"; then
          __nix_moat_fail "failed to resolve the current directory"
        fi
        while :; do
          if [ -f "$__nix_moat_project_root/flake.nix" ]; then
            break
          fi
          if [ "$__nix_moat_project_root" = "/" ]; then
            __nix_moat_fail "could not find a flake.nix in '$PWD' or any parent directory"
          fi
          __nix_moat_project_root="''${__nix_moat_project_root%/*}"
          if [ -z "$__nix_moat_project_root" ]; then
            __nix_moat_project_root="/"
          fi
        done
        export NIX_MOAT_PROJECT_ROOT="$__nix_moat_project_root"
        unset __nix_moat_project_root

        if ! command -v sha256sum >/dev/null 2>&1; then
          __nix_moat_fail "'sha256sum' is required on PATH to compute the project id"
        fi
        if ! __nix_moat_hash="$(printf '%s' "$NIX_MOAT_PROJECT_ROOT" | sha256sum)"; then
          __nix_moat_fail "failed to compute the project id from '$NIX_MOAT_PROJECT_ROOT'"
        fi
        __nix_moat_id="''${__nix_moat_hash:0:12}"
        export NIX_MOAT_CONTAINER="nix-moat-''${__nix_moat_id}"
        unset __nix_moat_hash __nix_moat_id

        if ! command -v podman >/dev/null 2>&1; then
          __nix_moat_fail "system podman is required on PATH, but 'podman' was not found"
        fi

        __nix_moat_ensure_container
        unset -f __nix_moat_ensure_container __nix_moat_fail
      '';

      hostShell =
        managedHostShellHook + pkgs.lib.optionalString (hostShellHook != "") ("\n" + hostShellHook);
    in
    {
      inherit (packages) image;
      hostDevShell = pkgs.mkShellNoCC {
        packages = [ packages.moat ] ++ hostPackages;
        shellHook = hostShell;
      };
      moatDevShell = pkgs.mkShellNoCC {
        packages = [ packages.moat-server ] ++ moatPackages;
        shellHook = moatShellHook;
      };
    };
}

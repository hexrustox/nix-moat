{
  inputs = {
    nix-moat.url = "path:./nix-moat";
    nixpkgs.follows = "nix-moat/nixpkgs";
  };

  outputs =
    { nixpkgs, nix-moat, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      moat = nix-moat.lib.mkMoat {
        inherit pkgs;
        hostPackages = [
          (pkgs.writeShellScriptBin "moat-e2e-host-tool" ''
            printf 'host-tool\n'
          '')
        ];
        moatPackages = [
          (pkgs.writeShellScriptBin "moat-e2e-moat-tool" ''
            printf 'moat-tool\n'
          '')
        ];
        hostShellHook = ''
          if [ -z "''${NIX_MOAT_PROJECT_ROOT:-}" ] || [ -z "''${NIX_MOAT_CONTAINER:-}" ]; then
            printf '%s\n' "fixture hostShellHook: NIX_MOAT_PROJECT_ROOT and NIX_MOAT_CONTAINER must be exported before hostShellHook runs" >&2
            exit 1
          fi
          if [ "$(podman inspect --format '{{.State.Running}}' "$NIX_MOAT_CONTAINER" 2>/dev/null)" != "true" ]; then
            printf '%s\n' "fixture hostShellHook: container '$NIX_MOAT_CONTAINER' must be created and started before hostShellHook runs" >&2
            exit 1
          fi
          export NIX_MOAT_E2E_HOST_HOOK="host-hook-ok"
        '';
        moatShellHook = ''
          export NIX_MOAT_E2E_MOAT_HOOK="moat-hook-ok"
          # Let the host-level end-to-end check hold the server before it starts
          # so it can deterministically verify that entering the host devshell
          # neither waits for readiness nor creates or modifies .nix-moat/.
          if [ -e "e2e-server-gate" ]; then
            while [ ! -e "e2e-server-release" ]; do
              sleep 0.1
            done
          fi
        '';
      };
    in
    {
      packages.${system} = {
        image = moat.image;
      };
      devShells.${system} = {
        moat = moat.moatDevShell;
        host = moat.hostDevShell;
      };
    };
}

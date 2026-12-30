# Nix

Manuals:

- Nix reference manual — commands, language, flakes: https://nix.dev/manual/nix/latest/
- Nixpkgs manual — packages, `lib`, stdenv, language builders: https://nixos.org/manual/nixpkgs/stable/

Read the relevant manual page before changing Nix expressions, `flake.nix`, `flake.lock`, `nix` commands or flags, or Nix/flake configuration. Use the manuals for syntax and behavior over recalled details.

## Pinned Nixpkgs source

To inspect `lib` in the pinned Nixpkgs (for example `lib/types.nix`), resolve the `nixpkgs` input in `dev/flake.nix` to its store path:

```sh
nix eval --raw --impure --expr '(builtins.getFlake (toString ./dev)).inputs.nixpkgs.outPath'
```

## Common pages

Paths are relative to the Nix reference manual URL above.

### Commands

- `command-ref/new-cli/nix` — `nix` command index
- `command-ref/new-cli/nix3-build` — `nix build`
- `command-ref/new-cli/nix3-develop` — `nix develop`
- `command-ref/new-cli/nix3-eval` — `nix eval`
- `command-ref/new-cli/nix3-repl` — `nix repl`
- `command-ref/new-cli/nix3-run` — `nix run`
- `command-ref/new-cli/nix3-flake` — `nix flake`
  - `command-ref/new-cli/nix3-flake-lock` — `nix flake lock`
  - `command-ref/new-cli/nix3-flake-update` — `nix flake update`
  - `command-ref/new-cli/nix3-flake-show` — `nix flake show`
  - `command-ref/new-cli/nix3-flake-metadata` — `nix flake metadata`
  - `command-ref/new-cli/nix3-flake-check` — `nix flake check`
- `command-ref/new-cli/nix3-config-show` — `nix config show`
- `command-ref/new-cli/nix3-path-info` — `nix path-info`
- `command-ref/new-cli/nix3-store-gc` — `nix store gc`

### Language

- `language/syntax` — syntax and semantics
- `language/builtins` — built-in functions and constants
- `language/derivations` — derivations
- `language/string-context` — string context

### Configuration

- `command-ref/conf-file` — `nix.conf` settings, including flake and experimental-feature settings
- `development/experimental-features` — experimental features; flakes require `flakes` and `nix-command`
- `command-ref/opt-common` — common CLI options
- `command-ref/env-common` — common environment variables

# Nix

Before changing Nix expressions, flakes, commands, flags, or configuration,
verify the relevant syntax and behavior against the documentation.

## Sources

Prefer local documentation for the installed version.

- Commands and flags: run the exact subcommand with `--help`.
- Configuration: consult `man nix.conf`.
- Nixpkgs packages, `lib`, and builders: inspect the source pinned by
  the relevant flake.

When local documentation is insufficient, consult the official manuals:

- [Nix reference manual](https://nix.dev/manual/nix/latest/) — language,
  commands, flakes, and configuration.
- [Nixpkgs manual](https://nixos.org/manual/nixpkgs/stable/) — packages,
  `lib`, stdenv, and builders.

## Pinned Nixpkgs source

Resolve the Nixpkgs source used by the development flake from the repository root:

```sh
nix eval --raw --impure --expr '(builtins.getFlake (toString ./dev)).inputs.nixpkgs.outPath'
```

## What belongs here

Keep an addition only if it changes how an agent works and meets at least
one of these criteria:

- It identifies an authoritative source or explains how to reach it.
- It records a repository-specific convention or gotcha that is hard to
  discover from the repository or local documentation.

Leave command inventories, flag descriptions, and language reference to
the upstream documentation.

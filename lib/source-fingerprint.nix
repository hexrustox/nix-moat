# Shared source fingerprint for release manifests.
#
# The same Nix function is used by evaluation checks and release tooling. It
# selects a fixed set of runtime and library inputs by relative path, so both
# Git checkouts and flake store paths produce the same digest:
#
# - Cargo.toml and Cargo.lock (Rust dependency manifest)
# - src/** (Rust runtime source)
# - lib/** (Nix library source)
# - flake.nix (root flake API)
#
# Documentation, tests, smoke-test material, developer inputs, release tooling
# and the release manifest are intentionally outside that set. Entries are
# sorted and encoded with explicit path and content byte lengths.
{ src }:
let
  encodingVersion = "nix-moat-source-fingerprint-v1";
  includeFiles = [
    "Cargo.lock"
    "Cargo.toml"
    "flake.nix"
  ];
  includeDirectories = [
    "lib"
    "src"
  ];

  missingPath =
    relativePath:
    throw "nix-moat: cannot compute source fingerprint: missing source path '${relativePath}'";

  unsupportedEntry =
    relativePath: entryType:
    throw "nix-moat: cannot compute source fingerprint: unsupported entry type '${entryType}' at '${relativePath}'";

  listDirectory =
    relativePath:
    let
      entries = builtins.readDir (src + ("/" + relativePath));
      entryNames = builtins.attrNames entries;
      visit =
        name:
        let
          entryPath = relativePath + "/" + name;
          entryType = entries.${name};
        in
        if entryType == "directory" then
          listDirectory entryPath
        else if entryType == "regular" then
          [ entryPath ]
        else
          unsupportedEntry entryPath entryType;
    in
    builtins.concatLists (map visit entryNames);

  includedFiles = map (
    relativePath:
    if builtins.pathExists (src + ("/" + relativePath)) then relativePath else missingPath relativePath
  ) includeFiles;

  includedDirectoryFiles = builtins.concatLists (
    map (
      relativePath:
      if builtins.pathExists (src + ("/" + relativePath)) then
        listDirectory relativePath
      else
        missingPath relativePath
    ) includeDirectories
  );

  files = builtins.sort builtins.lessThan (includedFiles ++ includedDirectoryFiles);

  encodeEntry =
    relativePath:
    let
      contents = builtins.readFile (src + ("/" + relativePath));
    in
    "file:${toString (builtins.stringLength relativePath)}:${relativePath}\n"
    + "content:${toString (builtins.stringLength contents)}:\n"
    + contents
    + "\n";

  encoded = encodingVersion + "\n" + builtins.concatStringsSep "" (map encodeEntry files);
in
{
  inherit files;
  algorithm = "sha256";
  value = builtins.hashString "sha256" encoded;
}

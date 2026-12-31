# Consumer runtime-library boundary for prebuilt release binaries.
#
# The release manifest names runtime libraries by their minimum versions and
# required shared-object sonames. Packaging explicitly maps each known soname to
# the consumer Nixpkgs package that provides it, then verifies that the consumer
# runtime is present and at least as new as every manifest minimum. Unknown
# sonames and unknown minimum-version libraries are rejected rather than left
# unresolved.
{ pkgs, reject }:
let
  knownLibraries = [
    "glibc"
    "libgcc"
  ];

  # Explicit soname-to-library mapping. These sonames match the shared objects
  # referenced by the release archive executables.
  sonameLibraries = {
    "libc.so.6" = "glibc";
    "libgcc_s.so.1" = "libgcc";
    "ld-linux-x86-64.so.2" = "glibc";
  };

  validateRuntime =
    runtime:
    let
      minimumVersions = runtime.minimumVersions;
      requiredSonames = runtime.requiredSonames;

      requireKnownSoname =
        soname:
        if sonameLibraries ? ${soname} then
          true
        else
          reject "runtime requirements name unknown required soname '${soname}'";

      requireKnownMinimumLibrary =
        name:
        if builtins.elem name knownLibraries then
          true
        else
          reject "runtime requirements name unknown runtime library '${name}'";

      mappedLibraries = map (
        soname: if sonameLibraries ? ${soname} then [ sonameLibraries.${soname} ] else [ ]
      ) requiredSonames;

      libraryNames = builtins.sort builtins.lessThan (
        builtins.concatLists mappedLibraries ++ builtins.attrNames minimumVersions
      );

      checkLibrary =
        name:
        if !(pkgs ? ${name}) then
          reject "consumer Nixpkgs is missing required runtime library '${name}'"
        else
          let
            library = pkgs.${name};
          in
          if library == null || !(builtins.isAttrs library) then
            reject "consumer Nixpkgs does not provide runtime library '${name}'"
          else if !(library ? version) || !(builtins.isString library.version) then
            reject "consumer Nixpkgs runtime library '${name}' does not report a version"
          else if !(minimumVersions ? ${name}) then
            reject "release manifest does not specify a minimum version for runtime library '${name}'"
          else
            let
              actual = library.version;
              minimum = minimumVersions.${name};
            in
            if builtins.compareVersions actual minimum >= 0 then
              true
            else
              reject "consumer Nixpkgs runtime library '${name}' version '${actual}' is older than the release manifest minimum '${minimum}'";
    in
    builtins.deepSeq [
      (map requireKnownSoname requiredSonames)
      (map requireKnownMinimumLibrary (builtins.attrNames minimumVersions))
      (map checkLibrary libraryNames)
    ] true;
in
{
  inherit sonameLibraries knownLibraries validateRuntime;
}

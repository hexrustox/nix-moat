# Release manifest contract and prebuilt selection validation.
#
# The checked-in manifest lives at `release/manifest.json` (relative to the
# nix-moat source root). Its schema is:
#
# {
#   "schemaVersion": 1,                       # optional; must be 1 when present
#   "version": "<Cargo package version>",
#   "target": "x86_64-linux",                 # optional; defaults to x86_64-linux
#   "url": "https://github.com/hexrustox/nix-moat/releases/download/<tag>/nix-moat-<version>-<target>.tar.gz",
#                                           # <tag> is v<version> or v<version>-beta.1
#   "sha256": "sha256-<base64>",              # archive SRI hash
#   "sourceFingerprint": "<hex or SRI>",      # lib/source-fingerprint.nix value
#   "runtime": {
#     "minimumVersions": {
#       "glibc": "<minimum version>",
#       "libgcc": "<minimum version>"
#     },
#     "requiredSonames": [ "<soname>", ... ]
#   }
# }
#
# The manifest deliberately has no channel field: the beta/stable channel is
# carried by the download URL, so stable promotion changes only `url` while
# preserving the hash, fingerprint, runtime requirements and tested bytes.
{ src }:
let
  relativePath = "release/manifest.json";
  manifestPath = src + ("/" + relativePath);
  supportedTarget = "x86_64-linux";

  localCompileGuidance = "set localCompile = true and provide rustOverlay to compile locally";

  archiveFileName =
    {
      version,
      target ? supportedTarget,
    }:
    "nix-moat-${version}-${target}.tar.gz";

  invalid =
    detail:
    throw "nix-moat: invalid release manifest '${relativePath}': ${detail}; ${localCompileGuidance}";

  reject = detail: throw "nix-moat: cannot use prebuilt binaries: ${detail}; ${localCompileGuidance}";

  requireAttr =
    field: attrs:
    if builtins.isAttrs attrs && attrs ? ${field} then
      attrs.${field}
    else
      invalid "missing required field '${field}'";

  requireString =
    field: value:
    if builtins.isString value && value != "" then
      value
    else
      invalid "field '${field}' must be a non-empty string";

  requireAttrs =
    field: value:
    if builtins.isAttrs value then value else invalid "field '${field}' must be an object";

  requireStringList =
    field: value:
    if
      builtins.isList value
      && value != [ ]
      && builtins.all (entry: builtins.isString entry && entry != "") value
    then
      value
    else
      invalid "field '${field}' must be a non-empty list of non-empty strings";

  read =
    if !(builtins.pathExists manifestPath) then
      throw "nix-moat: cannot select prebuilt binaries: release manifest '${relativePath}' is missing; ${localCompileGuidance}"
    else
      let
        raw = builtins.readFile manifestPath;
        parsed = builtins.fromJSON raw;
      in
      if !(builtins.isAttrs parsed) then
        invalid "expected a JSON object"
      else if parsed ? schemaVersion && parsed.schemaVersion != 1 then
        invalid "field 'schemaVersion' must be 1"
      else
        let
          version = requireString "version" (requireAttr "version" parsed);
          target =
            if parsed ? target then requireString "target" (requireAttr "target" parsed) else supportedTarget;
          url = requireString "url" (requireAttr "url" parsed);
          sha256 = requireString "sha256" (requireAttr "sha256" parsed);
          sourceFingerprint = requireString "sourceFingerprint" (requireAttr "sourceFingerprint" parsed);
          runtime = requireAttrs "runtime" (requireAttr "runtime" parsed);
          minimumVersions = requireAttrs "runtime.minimumVersions" (requireAttr "minimumVersions" runtime);
          requiredSonames = requireStringList "runtime.requiredSonames" (
            requireAttr "requiredSonames" runtime
          );
          validateMinimumVersion =
            name: requireString "runtime.minimumVersions.${name}" (requireAttr name minimumVersions);
          validatedMinimumVersions = builtins.mapAttrs (
            name: value: requireString "runtime.minimumVersions.${name}" value
          ) minimumVersions;
        in
        builtins.seq (validateMinimumVersion "glibc") (
          builtins.seq (validateMinimumVersion "libgcc") {
            schemaVersion = if parsed ? schemaVersion then parsed.schemaVersion else 1;
            inherit
              version
              target
              url
              sha256
              sourceFingerprint
              ;
            runtime = {
              minimumVersions = validatedMinimumVersions;
              inherit requiredSonames;
            };
          }
        );

  fingerprintMatches =
    { expected, actualHex }:
    let
      actualSri = builtins.convertHash {
        hash = actualHex;
        hashAlgo = "sha256";
        toHashFormat = "sri";
      };
    in
    expected == actualHex || expected == actualSri;

  validate =
    {
      version,
      system ? supportedTarget,
    }:
    if system != supportedTarget then
      reject "unsupported platform '${system}' (only '${supportedTarget}' is supported)"
    else
      let
        manifest = read;
        expectedArchiveFileName = archiveFileName {
          version = manifest.version;
          target = manifest.target;
        };
        expectedStableTag = "v${manifest.version}";
        expectedBetaTag = "v${manifest.version}-beta.1";
        releaseUrlMatch = builtins.match "https://github\\.com/hexrustox/nix-moat/releases/download/([^/]+)/([^/]+)" manifest.url;
        fingerprint = (import ./source-fingerprint.nix { inherit src; }).value;
      in
      if manifest.target != supportedTarget then
        reject "release manifest target '${manifest.target}' is not supported on platform '${system}'"
      else if manifest.version != version then
        reject "release manifest version '${manifest.version}' does not match Cargo package version '${version}'"
      else if releaseUrlMatch == null then
        invalid "field 'url' must be a GitHub release download URL ending with archive filename '${expectedArchiveFileName}'"
      else if builtins.elemAt releaseUrlMatch 1 != expectedArchiveFileName then
        invalid "field 'url' must end with archive filename '${expectedArchiveFileName}'"
      else if
        builtins.elemAt releaseUrlMatch 0 != expectedStableTag
        && builtins.elemAt releaseUrlMatch 0 != expectedBetaTag
      then
        invalid "field 'url' channel tag '${builtins.elemAt releaseUrlMatch 0}' must be '${expectedStableTag}' or '${expectedBetaTag}' for manifest version '${manifest.version}'"
      else if builtins.match "sha256-[A-Za-z0-9+/]+=*" manifest.sha256 == null then
        invalid "field 'sha256' must be an SRI SHA-256 hash"
      else if
        !(fingerprintMatches {
          expected = manifest.sourceFingerprint;
          actualHex = fingerprint;
        })
      then
        reject "source fingerprint '${fingerprint}' does not match release manifest fingerprint '${manifest.sourceFingerprint}'"
      else
        manifest;
in
{
  inherit
    relativePath
    manifestPath
    supportedTarget
    localCompileGuidance
    archiveFileName
    read
    reject
    validate
    ;
}

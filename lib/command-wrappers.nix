{ pkgs }:
let
  lib = pkgs.lib;

  namePattern = "[A-Za-z0-9_][A-Za-z0-9._+-]*";

  isDerivation = value: builtins.isAttrs value && (value.type or null) == "derivation";

  isValidWrapperName = name: builtins.match namePattern name != null;

  quote =
    value:
    let
      text = toString value;
    in
    if lib.hasInfix "'" text then "\"${text}\"" else "'${text}'";

  shellQuote = value: "'" + lib.replaceStrings [ "'" ] [ "'\\''" ] value + "'";

  invalid = message: throw "nix-moat: invalid ${message}";

  normalizeEntry =
    index: entry:
    let
      prefix = "commandWrappers[${toString index}]";
    in
    if isDerivation entry then
      {
        packages = [ (lib.getBin entry) ];
        wrapper = null;
      }
    else
      let
        allowedFields = [
          "name"
          "command"
          "options"
          "package"
        ];
        unknownFields = builtins.filter (field: !(builtins.elem field allowedFields)) (
          builtins.attrNames entry
        );
        command = entry.command or (invalid "${prefix}: missing required field ${quote "command"}");
        commandTokens = if builtins.isString command then [ command ] else command;
        derivedName = builtins.baseNameOf (builtins.head commandTokens);
        name =
          if entry ? name then
            entry.name
          else if !isValidWrapperName derivedName then
            invalid "${prefix}: derived wrapper name ${quote derivedName}: must match ${quote namePattern}; set an explicit valid ${quote "name"}"
          else
            derivedName;
        options = entry.options or [ ];
        package =
          if entry ? package then
            entry.package
          else if !(builtins.hasAttr derivedName pkgs) then
            invalid "${prefix}: default package ${quote derivedName} does not exist in nixpkgs; set an explicit ${quote "package"}"
          else
            let
              candidate = builtins.getAttr derivedName pkgs;
            in
            if !isDerivation candidate then
              invalid "${prefix}: default package ${quote derivedName} is not a derivation; set an explicit ${quote "package"}"
            else
              candidate;
        validatedPackage = builtins.seq name (builtins.seq options package);
        binPackage = lib.getBin validatedPackage;
        wrapperScript =
          "exec moat " + lib.concatStringsSep " " (map shellQuote (options ++ commandTokens)) + " \"$@\"";
        wrapper = builtins.seq validatedPackage (pkgs.writeShellScriptBin name wrapperScript);
      in
      if unknownFields != [ ] then
        invalid "${prefix}: unknown field ${quote (builtins.head unknownFields)}"
      else if !(entry ? command) then
        invalid "${prefix}: missing required field ${quote "command"}"
      else
        {
          packages = builtins.seq validatedPackage [ binPackage ];
          inherit wrapper;
        };

  dedupePackages =
    packages:
    let
      step =
        accumulated: seen: remaining:
        if remaining == [ ] then
          accumulated
        else
          let
            package = builtins.head remaining;
            key = builtins.unsafeDiscardStringContext "${package}";
          in
          if builtins.elem key seen then
            step accumulated seen (builtins.tail remaining)
          else
            step (accumulated ++ [ package ]) (seen ++ [ key ]) (builtins.tail remaining);
    in
    step [ ] [ ] packages;
in
{
  compile =
    commandWrappers:
    let
      entries = builtins.genList (index: normalizeEntry index (builtins.elemAt commandWrappers index)) (
        builtins.length commandWrappers
      );
    in
    {
      packages = dedupePackages (builtins.concatLists (map (entry: entry.packages) entries));
      wrappers = builtins.filter (wrapper: wrapper != null) (map (entry: entry.wrapper) entries);
    };
}

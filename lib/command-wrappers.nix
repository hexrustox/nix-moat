{ pkgs }:
let
  lib = pkgs.lib;

  namePattern = "[A-Za-z0-9_][A-Za-z0-9._+-]*";

  isDerivation = value: builtins.isAttrs value && (value.type or null) == "derivation";

  isPlainString = value: builtins.isString value && !(builtins.hasContext value);

  isPlainNonEmptyString = value: isPlainString value && value != "";

  isPlainNonEmptyStringList =
    value: builtins.isList value && builtins.all isPlainNonEmptyString value;

  isValidWrapperName = name: builtins.match namePattern name != null;

  quote =
    value:
    let
      text = toString value;
    in
    if lib.hasInfix "'" text then "\"${text}\"" else "'${text}'";

  shellQuote = value: "'" + lib.replaceStrings [ "'" ] [ "'\\''" ] value + "'";

  invalid = message: throw "nix-moat: ${message}";

  normalizeEntry =
    index: entry:
    let
      prefix = "commandWrappers[${toString index}]";
    in
    if isDerivation entry then
      {
        lifecycle = {
          kind = "package";
          storePath = builtins.unsafeDiscardStringContext "${lib.getBin entry}";
        };
        packages = [ (lib.getBin entry) ];
        wrapper = null;
      }
    else if builtins.isAttrs entry then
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
        commandValid =
          isPlainNonEmptyString command
          || (builtins.isList command && command != [ ] && isPlainNonEmptyStringList command);
        commandTokens = if builtins.isString command then [ command ] else command;
        derivedName = builtins.baseNameOf (builtins.head commandTokens);
        name =
          if entry ? name then
            let
              explicitName = entry.name;
            in
            if !isPlainNonEmptyString explicitName then
              invalid "${prefix}.name must be a non-empty plain string without Nix string context"
            else if !isValidWrapperName explicitName then
              invalid "${prefix}.name ${quote explicitName} must match ${quote namePattern}"
            else
              explicitName
          else if !isValidWrapperName derivedName then
            invalid "${prefix}: derived wrapper name ${quote derivedName} must match ${quote namePattern}; set an explicit valid ${quote "name"}"
          else
            derivedName;
        options =
          if entry ? options then
            if !isPlainNonEmptyStringList entry.options then
              invalid "${prefix}.options must be a list of non-empty plain strings without Nix string context"
            else
              entry.options
          else
            [ ];
      in
      if unknownFields != [ ] then
        invalid "${prefix}: unknown field ${quote (builtins.head unknownFields)}"
      else if !(entry ? command) then
        invalid "${prefix}: missing required field ${quote "command"}"
      else if !commandValid then
        invalid "${prefix}.command must be a non-empty plain string or a non-empty list of non-empty plain strings without Nix string context"
      else
        let
          package =
            if entry ? package then
              if !isDerivation entry.package then
                invalid "${prefix}.package must be a derivation"
              else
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
        {
          lifecycle = builtins.seq validatedPackage {
            kind = "spec";
            inherit name;
            command = commandTokens;
            inherit options;
          };
          packages = builtins.seq validatedPackage [ binPackage ];
          inherit wrapper;
        }
    else
      invalid "${prefix}: expected an explicit wrapper spec attrset or package derivation";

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
      entries =
        if builtins.isList commandWrappers then
          builtins.genList (index: normalizeEntry index (builtins.elemAt commandWrappers index)) (
            builtins.length commandWrappers
          )
        else
          invalid "invalid commandWrappers: expected a list";
    in
    {
      lifecycle = map (entry: entry.lifecycle) entries;
      packages = dedupePackages (builtins.concatLists (map (entry: entry.packages) entries));
      wrappers = builtins.filter (wrapper: wrapper != null) (map (entry: entry.wrapper) entries);
    };
}

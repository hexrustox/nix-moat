{ lib }:
let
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

  invalid = message: throw "nix-moat: ${message}";

  normalizeEntry =
    index: entry:
    let
      prefix = "commandWrappers[${toString index}]";
    in
    if isDerivation entry then
      {
        kind = "package";
        storePath = builtins.unsafeDiscardStringContext "${lib.getBin entry}";
      }
    else if builtins.isAttrs entry then
      let
        allowedFields = [
          "name"
          "command"
          "options"
        ];
        unknownFields = builtins.filter (field: !(builtins.elem field allowedFields)) (
          builtins.attrNames entry
        );
        command = entry.command or (invalid "${prefix}: missing required field ${quote "command"}");
        commandValid =
          isPlainNonEmptyString command
          || (builtins.isList command && command != [ ] && isPlainNonEmptyStringList command);
        commandTokens = if builtins.isString command then [ command ] else command;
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
          else
            let
              derivedName = builtins.baseNameOf (builtins.head commandTokens);
            in
            if !isValidWrapperName derivedName then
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
        {
          kind = "spec";
          inherit name;
          command = commandTokens;
          inherit options;
        }
    else
      invalid "${prefix}: expected an explicit wrapper spec attrset or package derivation";
in
{
  normalize =
    commandWrappers:
    if builtins.isList commandWrappers then
      builtins.genList (index: normalizeEntry index (builtins.elemAt commandWrappers index)) (
        builtins.length commandWrappers
      )
    else
      invalid "invalid commandWrappers: expected a list";
}

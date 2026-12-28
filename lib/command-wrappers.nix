{ lib }:
let
  namePattern = "[A-Za-z0-9_][A-Za-z0-9._+-]*";

  isDerivation = value: builtins.isAttrs value && (value.type or null) == "derivation";

  isPlainNonEmptyString =
    value: builtins.isString value && value != "" && !(builtins.hasContext value);

  isValidWrapperName = name: builtins.match namePattern name != null;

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
        allowedFields = [ "command" ];
        unknownFields = builtins.filter (field: !(builtins.elem field allowedFields)) (
          builtins.attrNames entry
        );
        command = entry.command or (invalid "${prefix}: missing required field 'command'");
      in
      if unknownFields != [ ] then
        invalid "${prefix}: unknown field '${builtins.head unknownFields}'"
      else if !isPlainNonEmptyString command then
        invalid "${prefix}.command must be a non-empty plain string without Nix string context"
      else
        let
          name = builtins.baseNameOf command;
        in
        if !isValidWrapperName name then
          invalid "${prefix}: derived wrapper name '${name}' must match ${namePattern}"
        else
          {
            kind = "spec";
            inherit name;
            command = [ command ];
            options = [ ];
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

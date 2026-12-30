{ pkgs }:
let
  lib = pkgs.lib;
  types = lib.types;

  wrapperNameRule = import ./command-wrapper-name.nix;

  plainString = types.mkOptionType {
    name = "plainString";
    description = "string without Nix string context";
    descriptionClass = "noun";
    check = value: lib.isString value && !(lib.hasContext value);
  };

  nonEmptyPlainString = types.mkOptionType {
    name = "nonEmptyPlainString";
    description = "non-empty string without Nix string context";
    descriptionClass = "noun";
    check = value: plainString.check value && types.nonEmptyStr.check value;
  };

  nonEmptyPlainStringList = types.listOf nonEmptyPlainString;

  logLevel = types.mkOptionType {
    name = "logLevel";
    description = "one of 'error', 'warning', or 'info' without Nix string context";
    descriptionClass = "noun";
    check =
      value:
      plainString.check value
      && builtins.elem value [
        "error"
        "warning"
        "info"
      ];
  };

  derivation = types.mkOptionType {
    name = "derivation";
    description = "derivation";
    descriptionClass = "noun";
    check = lib.isDerivation;
  };

  imageArchive = types.mkOptionType {
    name = "imageArchive";
    description = "Nix derivation or path to a single-image Docker archive";
    descriptionClass = "noun";
    check = value: value == null || builtins.isPath value || derivation.check value;
  };

  wrapperName = types.mkOptionType {
    name = "wrapperName";
    description = "${nonEmptyPlainString.description} matching the pattern '${wrapperNameRule.pattern}'";
    descriptionClass = "noun";
    check = value: nonEmptyPlainString.check value && wrapperNameRule.isValid value;
  };

  wrappersCommand = types.either nonEmptyPlainString (types.nonEmptyListOf nonEmptyPlainString);

  wrapperSpec = types.mkOptionType {
    name = "wrapperSpec";
    description = "explicit wrapper spec attrset";
    descriptionClass = "noun";
    check = lib.isAttrs;
  };

  commandWrapperEntry = types.mkOptionType {
    name = "commandWrapperEntry";
    description = "${derivation.description} or ${wrapperSpec.description}";
    descriptionClass = "conjunction";
    check = value: derivation.check value || wrapperSpec.check value;
  };

  commandWrappers = types.listOf commandWrapperEntry;

  matches =
    type: value:
    type.check value
    && (
      if (type.nestedTypes or { }) ? elemType then
        lib.isList value && lib.all (matches type.nestedTypes.elemType) value
      else
        true
    );

  invalid = argument: type: throw "nix-moat: invalid ${argument}: expected ${type.description}";

  validate =
    argument: type: value:
    if matches type value then value else invalid argument type;

  validateCommandWrappers =
    argument: value:
    let
      validateField =
        path: type: fieldValue:
        if type.check fieldValue then fieldValue else invalid path type;
      validateCommand =
        path: fieldValue:
        if nonEmptyPlainString.check fieldValue then
          fieldValue
        else if
          lib.isList fieldValue && fieldValue != [ ] && lib.all nonEmptyPlainString.check fieldValue
        then
          fieldValue
        else
          invalid path wrappersCommand;
      validateEntry =
        path: entry:
        if derivation.check entry then
          entry
        else if lib.isAttrs entry then
          let
            checkedCommand = if entry ? command then validateCommand "${path}.command" entry.command else true;
            checkedName = if entry ? name then validateField "${path}.name" wrapperName entry.name else true;
            checkedOptions =
              if entry ? options then
                if matches nonEmptyPlainStringList entry.options then
                  entry.options
                else
                  invalid "${path}.options" nonEmptyPlainStringList
              else
                true;
            checkedPackage =
              if entry ? package then validateField "${path}.package" derivation entry.package else true;
          in
          builtins.seq checkedCommand (
            builtins.seq checkedName (builtins.seq checkedOptions (builtins.seq checkedPackage entry))
          )
        else
          invalid path commandWrapperEntry;
      validateEntries =
        index:
        if index == builtins.length value then
          true
        else
          builtins.seq (validateEntry "${argument}[${toString index}]" (builtins.elemAt value index)) (
            validateEntries (index + 1)
          );
    in
    if !(lib.isList value) then
      invalid argument commandWrappers
    else
      builtins.seq (validateEntries 0) value;
in
{
  inherit
    nonEmptyPlainString
    nonEmptyPlainStringList
    logLevel
    imageArchive
    validate
    validateCommandWrappers
    ;
}

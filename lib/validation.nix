{ pkgs }:
let
  lib = pkgs.lib;
  types = lib.types;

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

  matches =
    type: value:
    type.check value
    && (
      if (type.nestedTypes or { }) ? elemType then
        lib.isList value && lib.all (matches type.nestedTypes.elemType) value
      else
        true
    );

  validate =
    argument: type: value:
    if matches type value then
      value
    else
      throw "nix-moat: invalid ${argument}: expected ${type.description}";
in
{
  inherit
    plainString
    nonEmptyPlainString
    nonEmptyPlainStringList
    derivation
    imageArchive
    validate
    ;
}

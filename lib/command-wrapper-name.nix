let
  pattern = "[A-Za-z0-9_][A-Za-z0-9._+-]*";
in
{
  inherit pattern;
  isValid = name: builtins.match pattern name != null;
}

{ pkgs }:
let
  sanitizeScript = ./sanitize-base-image.py;
in
{
  sanitize =
    image:
    pkgs.runCommand "nix-moat-sanitized-base-image.tar"
      {
        nativeBuildInputs = [ pkgs.python3 ];
        baseImage = "${image}";
      }
      ''
        python3 ${sanitizeScript} "$baseImage" "$out"
      '';
}

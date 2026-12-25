{ pkgs }:
let
  sanitizeScript = ./sanitize-base-image.py;
in
{
  sanitize =
    {
      image,
      managedStorePaths,
    }:
    pkgs.runCommand "nix-moat-sanitized-base-image.tar"
      {
        nativeBuildInputs = [ pkgs.python3 ];
        baseImage = "${image}";
        inherit managedStorePaths;
      }
      ''
        python3 ${sanitizeScript} "$managedStorePaths" "$baseImage" "$out"
      '';
}

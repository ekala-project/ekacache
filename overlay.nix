# Nixpkgs overlay (implementation/13-rollout.md §Packaging): adds `ekacache` (bin/ec and the
# mode symlinks) and `ekacached` (bin/ecd), built with the final package set. The NixOS module
# applies it, so `pkgs.ekacache` and `pkgs.ekacached` exist wherever the module is imported.
#
#   nixpkgs.overlays = [ (import /path/to/ekacache/overlay.nix) ];
final: _prev:
let
  ekacachePkgs = import ./default.nix { pkgs = final; };
in
{
  inherit (ekacachePkgs) ekacache ekacached;
}

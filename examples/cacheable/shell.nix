# Tools for the cacheability demo: cargo and rustc, and perl for timing.
#
#   nix-shell examples/cacheable --run 'examples/cacheable/demo.sh'
{
  pkgs ? import <nixpkgs> { },
}:
pkgs.mkShell {
  packages = [
    pkgs.cargo
    pkgs.rustc
    pkgs.perl
  ];
}

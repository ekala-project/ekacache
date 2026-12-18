# Nix packaging (implementation/01-workspace.md §Nix packaging, 13-rollout.md §Packaging).
#
#   nix-build -A ekacache     # bin/ec and the mode symlink farm in libexec/ekacache; ecd in .ekacached
#   nix-build -A ekacached    # bin/ecd
#   nixosModules.ekacache     # the NixOS module (nixos/module.nix); it applies the overlay
#   overlays.default          # adds pkgs.ekacache and pkgs.ekacached (overlay.nix)
#   nix-build -A tests.nixos  # VM test of the module (nixos/test.nix; Linux with KVM)
#
# EKACACHE_STORE_DIR is a build-time constant of ec (keys and the default socket derive from it), so
# it is the store this package is built for: builtins.storeDir.
{
  pkgs ? import <nixpkgs> { },
}:
let
  inherit (pkgs) lib;
  fs = lib.fileset;

  # names ec answers to through argv[0] (behaviors/ec-dispatch.md §Mode selection): the
  # non-cc modes, and the compiler names cc mode takes its language from
  modes = [
    "cache"
    "slot"
    "rustcwrap"
    "gocacheprog"
    "reloc-fixup"
    "nix-store"
  ];
  compilers = [
    "cc"
    "c++"
    "gcc"
    "g++"
    "clang"
    "clang++"
    "gfortran"
  ];

  # ec is linked statically on glibc (implementation/16-performance.md B4): it runs once per
  # compile, so skipping the dynamic loader is time saved on every hit. ec does no NSS lookups
  # and no dlopen, so static glibc has nothing to load at run time; ecd (getgrnam_r) stays dynamic.
  staticEc = pkgs.stdenv.hostPlatform.libc == "glibc";
  # static-only, so the pkg-config probe of zstd-sys (statik) links libzstd.a
  zstdStatic = pkgs.zstd.override {
    static = true;
    buildContrib = false;
    doCheck = false;
  };
  hostTarget = pkgs.stdenv.hostPlatform.rust;

  ekacache = pkgs.rustPlatform.buildRustPackage {
    pname = "ekacache";
    version = "0.2.0";

    src = fs.toSource {
      root = ./.;
      # behaviors/, spec/ and tests/ hold vectors and traces that the test suite reads
      fileset = fs.unions [
        ./Cargo.toml
        ./Cargo.lock
        ./clippy.toml
        ./crates
        ./behaviors
        ./spec
        ./tests
      ];
    };
    cargoLock.lockFile = ./Cargo.lock;

    outputs = [
      "out"
      "ekacached"
    ];

    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.zstd ];

    env.EKACACHE_STORE_DIR = builtins.storeDir;

    cargoBuildFlags = [
      "-p"
      "ekacache"
      "-p"
      "ekacached"
    ];
    # the whole workspace; the real-compiler tests skip themselves without
    # EKACACHE_TEST_GCC/EKACACHE_TEST_CLANG
    cargoTestFlags = [ "--workspace" ];

    # ec again, with +crt-static, in its own target dir; --config adds to the rustflags the
    # cargo setup hook sets for the target rather than replacing them as RUSTFLAGS would
    postBuild = lib.optionalString staticEc ''
      PKG_CONFIG_PATH=${lib.getDev zstdStatic}/lib/pkgconfig \
        ${pkgs.rust.envVars.setEnv} cargo build -j "$NIX_BUILD_CORES" \
        --target ${hostTarget.rustcTargetSpec} --offline --profile "$cargoBuildType" \
        --target-dir target/static -p ekacache --bin ec \
        --config 'target."${hostTarget.rustcTarget}".rustflags = ["-Ctarget-feature=+crt-static", "-Lnative=${pkgs.glibc.static}/lib"]'
    '';

    postInstall = ''
      ${lib.optionalString staticEc ''
        install -m755 target/static/${hostTarget.cargoShortTarget}/"$cargoBuildType"/ec "$out/bin/ec"
      ''}
      moveToOutput bin/ecd "$ekacached"
      mkdir -p "$out/libexec/ekacache"
      for name in ${lib.escapeShellArgs (modes ++ compilers)}; do
        ln -s ../../bin/ec "$out/libexec/ekacache/$name"
      done
    '';

    # the installed ec has no interpreter and no NEEDED entries, and runs
    doInstallCheck = staticEc;
    installCheckPhase = ''
      runHook preInstallCheck
      if $READELF -lW "$out/bin/ec" | grep -q INTERP || $READELF -dW "$out/bin/ec" | grep -q NEEDED; then
        echo "bin/ec is not static:" >&2
        $READELF -ldW "$out/bin/ec" >&2
        exit 1
      fi
      "$out/bin/ec" --help >/dev/null
      runHook postInstallCheck
    '';

    passthru = {
      inherit modes compilers;
    };

    meta = {
      description = "Compile cache for Nix builds (ec) and its per-machine daemon (ecd)";
      license = lib.licenses.mit;
      platforms = lib.platforms.linux ++ lib.platforms.darwin;
      mainProgram = "ec";
    };
  };

in
{
  inherit ekacache;
  ekacached = ekacache.ekacached;
  default = ekacache;
  # not derivations, so nix-build without -A skips them
  overlays = {
    ekacache = import ./overlay.nix;
    default = import ./overlay.nix;
  };
  nixosModules = {
    ekacache = ./nixos/module.nix;
    default = ./nixos/module.nix;
  };
  # an attribute set without recurseForDerivations, so nix-build without -A skips it too
  tests = pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
    nixos = import ./nixos/test.nix { inherit pkgs; };
  };
}

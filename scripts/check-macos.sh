#!/bin/sh
# Type-checks and lints the workspace for macOS from a Linux host (implementation/11-macos.md
# §Work items 1-2), without a darwin std or an Apple SDK:
#
# - std is built from nixpkgs' rust-src for the pinned rustc (`-Zbuild-std`, allowed on the
#   stable toolchain by RUSTC_BOOTSTRAP);
# - nothing is linked, so zstd-sys may take the host's pkg-config answer, and blake3 is told
#   its `pure` feature is on, so its build script compiles no C or assembly for the target;
# - ring (rustls's crypto) has no pure build, so its C and assembly are compiled by an
#   unwrapped clang, with ring's no-libc switch and stub `TargetConditionals.h` and
#   `stdlib.h` in place of the Apple SDK's.
#   `-nostdlibinc` keeps the host's /usr/include (glibc on a CI runner) out.
#
# This proves that every cfg(target_vendor = "apple") branch compiles and is lint-clean. It runs
# nothing: the tests still need a Mac.
#
#   scripts/check-macos.sh                 # aarch64 and x86_64
#   scripts/check-macos.sh x86_64-apple-darwin
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

src=${RUST_LIB_SRC:-$(nix-build '<nixpkgs>' -A rustPlatform.rustLibSrc --no-out-link)}
targets=${*:-aarch64-apple-darwin x86_64-apple-darwin}

export RUSTC_BOOTSTRAP=1
export __CARGO_TESTS_ONLY_SRC_ROOT="$src"
export PKG_CONFIG_ALLOW_CROSS=1
export CARGO_FEATURE_PURE=1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/macos-check}"

clang=${MACOS_CHECK_CLANG:-$(nix-build '<nixpkgs>' -A llvmPackages.clang-unwrapped --no-out-link)/bin/clang}
stub="$CARGO_TARGET_DIR/sdk-stub"
mkdir -p "$stub"
cat >"$stub/TargetConditionals.h" <<'H'
/* check-macos.sh: enough of the SDK header for ring to compile; nothing is linked */
#define TARGET_OS_MAC 1
#define TARGET_OS_OSX 1
#define TARGET_OS_IPHONE 0
#define TARGET_OS_IOS 0
#define TARGET_OS_TV 0
#define TARGET_OS_WATCH 0
#define TARGET_OS_SIMULATOR 0
H
cat >"$stub/stdlib.h" <<'H'
/* check-macos.sh: what clang's mm_malloc.h (x86_64 intrinsics) needs */
#include <stddef.h>
void *malloc(size_t);
void free(void *);
H
for t in aarch64_apple_darwin x86_64_apple_darwin; do
  export "CC_$t=$clang" "AR_$t=ar" "CFLAGS_$t=-nostdlibinc -isystem $stub -DRING_CORE_NOSTDLIBINC"
done

for target in $targets; do
  echo "== $target"
  cargo clippy -Zbuild-std=std,panic_abort --target "$target" --workspace --all-targets -- -D warnings
done

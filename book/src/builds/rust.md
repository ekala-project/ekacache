# Rust

## Setting it up

Point cargo's `RUSTC_WRAPPER` at the `rustcwrap` symlink:

```console
$ export RUSTC_WRAPPER=$ekacache/libexec/ekacache/rustcwrap
$ cargo build
```

cargo then runs `rustcwrap <rustc> <args…>`. Launcher mode also works:
`ec /path/to/rustc …`.

## What is cached

`ec` caches a rustc invocation when all of these hold:

- there is exactly one `.rs` source;
- `--out-dir` is given and `--emit` includes `dep-info` (cargo does both);
- there is no `-o` and no `-C incremental=`.

So library crates, including all dependencies from crates.io, are cached, and on Linux so
are the crates that link: binaries, tests, build scripts, proc-macros, cdylibs and dylibs
([Crates that link](#crates-that-link)). These are not:

- on macOS, crates that link;
- crates that link with `-C split-debuginfo=packed` or `unpacked`;
- queries such as `--print`, `--version` and `-vV`;
- **failing crates**: a crate that fails to compile is compiled again every time.

Release profiles usually set `incremental = false`. A debug profile with incremental
compilation passes `-C incremental=…`, which makes every crate uncacheable.

## What is in the key

- the rustc binary and the standard library rlibs;
- the working directory, source path and arguments, minus `--out-dir`, `-L`,
  `-C metadata` and `-C extra-filename`;
- the contents of every `--extern` file, by crate name: the path it was found at is not
  in the key;
- `CARGO_PKG_NAME`, `CARGO_PKG_VERSION`, `CARGO_CFG_TARGET_FEATURE`, `RUSTFLAGS`,
  `CARGO_ENCODED_RUSTFLAGS` and `NIX_RUSTFLAGS` (which nixpkgs' rustc wrapper adds to
  rustc's arguments, for example `-g` in `separateDebugInfo` packages);
- environment variables the crate reads with `env!` or `option_env!`, as recorded in
  rustc's dep-info. A change shows as the miss reason `env-changed:NAME`.

Inside a Nix build whose directory is not `/build` (Nix on macOS, or an unsandboxed
build in `/nix/var/nix/builds/nix-<pid>-<n>`), `ec` writes that directory as `/build` in
the key and in the stored `.d` file, and puts the real directory back on a hit. So the same
crate built twice in different build directories hits, as it does in a Linux sandbox.
On macOS a proc-macro is a `.dylib` that records its own path, so `ec` identifies it by its
contents without that path, its UUID and its signature. On Linux it is a `.so` whose run
path starts with the package's `$out/lib`, so `ec` identifies it without the `$out`
entries. A crate that uses a derive macro therefore hits in another derivation too.

One case can go wrong outside a Linux sandbox: a crate that stores a build path as a
value, such as `env!("CARGO_MANIFEST_DIR")` kept in a string, and reads it at run time
later in the same build (from a test or a build script). A hit from another build
directory gives it that other, deleted, directory. Crates from `/nix/store`, such as
vendored dependencies, are not affected.

On a miss, `ec` passes rustc's messages through as rustc writes them. cargo starts the
crates that depend on one as soon as rustc reports its metadata, before codegen ends, and
that works with `ec` as it does without it.

## Crates that link

A crate that links is keyed like a library crate, plus what the linker reads:

- the linker (`-C linker=`, or `cc` on `PATH`), `LIBRARY_PATH`, and the `NIX_*` variables
  nixpkgs' cc and bintools wrappers read, as cc mode keys links;
- the `-L` search paths and `-C metadata`;
- every `.a` and `.so` file in the `-L native=` directories, such as the C library a `-sys`
  crate's build script leaves in its `OUT_DIR`.

A Nix linker wrapper writes the package's `$out/lib` into every RUNPATH, so every link names
`$out`. `ec` stores `$out`, and every other output in `$outputs`, as a placeholder of the
same length, and writes the current output path back on a hit. The restored binary is byte
for byte what the link would have produced. Because the placeholder keeps the length, a
crate hits in another derivation only when its output path is as long: `app-1.0` to `app-1.1`
hits, `app-1.9` to `app-1.10` misses once.

These links are compiled every time even so:

- links with a GNU build ID that names `$out`. nixpkgs adds `--build-id` in
  `separateDebugInfo` packages, and the ID is a hash over the file;
- under nixpkgs' stdenv, links in another derivation: its `-frandom-seed` (part of `$out`'s
  hash, in `NIX_CFLAGS_COMPILE`) is in the key. A package set that seeds from the package
  name keeps hitting.

rustc's dep-info does not name the rlibs a link pulls in through `-L dependency=`; `ec` relies
on the crate hashes each direct dependency records for them, as rustc does.

## On a hit

`ec` restores every output named in the dep-info into `--out-dir`, renamed to the current
`-C extra-filename`, prints the stored stderr, and exits 0. The rlib's embedded metadata is
that of the run that stored the entry. So is the restored `.d` file, apart from the build
directory, which is the current one.

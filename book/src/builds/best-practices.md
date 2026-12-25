# Getting the most from the cache

How much `ec` saves depends as much on the project as on the cache. A compile hits only when
everything in its [key](../concepts/keys.md) is the same as last time, and one miss often
causes others: in C a changed header misses every file that includes it, and in Rust and Go a
changed crate or package misses everything that depends on it. This page covers the habits
that keep keys stable, first those common to every toolchain, then C and C++, Rust and Go.

## Every toolchain

**Keep values that change on every build out of widely shared code.** A commit hash, a build
number, a timestamp or the build's own `$out` path changes on every build. Wherever it is
read, that compile misses, and so does everything built on top of it. Read such values in one
place near the top of the build: the binary's own crate or package, or one small source file
that only the final link uses.

**Keep code that changes often near the top.** A change to a header included everywhere, or
to a crate or package at the bottom of the dependency graph, rebuilds everything above it.
Code that changes on most commits does the least damage where little depends on it.

**Build in the same place every time.** The working directory is part of C, C++ and Rust
keys, and absolute paths in arguments are too. Nix builds already get this: a Linux sandbox
always builds in `/build`, and elsewhere `ec` writes the build directory as `/build` in keys.
Outside Nix, use the same checkout path and the same output directory on every machine and CI
runner that shares a cache.

**Use one set of flags per kind of build.** Different optimisation levels, sanitizers,
coverage, feature sets or target CPUs all give different keys, so two CI jobs that differ only
in such flags share nothing. Where jobs can agree on flags, they share entries.

**Keep expensive steps the cache can't skip out of the common path.** Links run every time
(C and C++ links of objects are cached on ELF; Rust and Go links are not). Link-time
optimisation moves most of the work into the link, where no cache helps. Build pull requests
without LTO and keep it for what ships.

**Look at the misses.** Build twice with `EKACACHE_LOG=<file>` and read the reasons
([Monitoring](../operating/monitoring.md#per-compile-log)):

- `inputs-changed:<path>` names a file that changed between the builds. If nothing in it
  should have changed, it is probably generated with a timestamp or a path in it.
- `env-changed:<NAME>` (Rust) names an environment variable a crate reads.
- `new-key` with no change of its own usually means something underneath missed first: a
  dependency's output or a header's contents changed. Follow the graph down to the first miss
  with a real reason.
- `uncacheable` means a flag or invocation shape `ec` cannot cache. For C and C++,
  `EKACACHE_LOG_ARGS` shows the full command line.

## C and C++

**Never put build IDs on the command line.** A `-DGIT_HASH=…` or `-DBUILD_DATE=…` in
`CFLAGS` is in the key of every compile, so every file misses on every commit. Put the value
in one generated source file, such as `version.c` defining `const char *build_id`, and
declare it in a header that doesn't change. Only that file recompiles.

**Don't generate widely included headers with volatile contents.** Headers in the build tree
are identified by their contents, so a `config.h` regenerated with the same bytes still hits.
One that embeds a timestamp, a build path or the output's store path misses for every file
that includes it, with `inputs-changed:config.h`. In Nix, `$out` changes whenever anything in
the derivation changes, so a `-DPREFIX="$out"` define or a header holding it misses every
compile that sees it. Keep installation paths in one source file too.

**Don't use `__DATE__`, `__TIME__` or `__TIMESTAMP__`.** A source that mentions them always
compiles. A build-tree header that mentions them keeps every file including it from being
stored.

**Keep defines free of the build directory.** A `-D`/`-U` define that names the build
directory is keyed as it is, so those compiles only hit in the same directory, even where
`ec` would otherwise map the directory to `/build`.

**Keep uncacheable flags to the jobs that need them.** Coverage (`--coverage`), split DWARF
(`-gsplit-dwarf`), `-save-temps`, `-ftime-trace`, profile-guided optimisation
(`-fprofile-use`), compiler plugins, precompiled-header generation and C++20 modules all run
uncached ([the full list](c-cpp.md#what-runs-uncached)). Run them in a dedicated job rather
than in every build.

**Link with the default linker or lld.** Links with `-fuse-ld=gold`, and all Mach-O and COFF
links, are not cached. Use the `-Wl,` form for linker side outputs such as `-Map`, which
makes that link uncacheable but never replays it without its map file.

**Leave environment include paths alone.** `CPATH`, `C_INCLUDE_PATH`, `CPLUS_INCLUDE_PATH`
and similar variables are in every compile's key, and `LIBRARY_PATH` and most `NIX_*`
variables are in every link's. A value that differs between builds misses everything.

Configure and CMake probes need nothing: single-source links are cached, and CMake's random
`TryCompile` directory names are masked out of keys.

## Rust

**Keep build IDs out of library crates.** A crate that reads a commit hash through `env!`,
usually set by a build script with `cargo:rustc-env`, misses whenever it changes (the log
says `env-changed:<NAME>`), and its changed output misses every crate that depends on it.
Read such values in the binary crate, or in a small crate only the binary depends on.

**Turn off incremental compilation.** A crate compiled with `-C incremental` is not cached.
Cargo's dev profile turns it on for workspace crates. Set `CARGO_INCREMENTAL=0` or
`incremental = false` in the profile for builds that should use the cache. Release profiles,
and so most Nix builds, already have it off.

**Keep the target directory in one place.** Crates that include a file from `OUT_DIR`, such
as `serde_core` and `thiserror`, have the target directory's path in their key, and every
crate built on them follows. Nix builds are not affected. With cargo directly, use the same
`CARGO_TARGET_DIR` path on every machine that shares a cache.

**Build pull requests without LTO.** Binaries, tests and proc-macros are never cached, so a
rebuild where every library hits still compiles the binary crate and links. With ThinLTO,
the link can take longer than all the rest.

**Keep crates that change often near the top of the workspace.** Unchanged dependencies
hit by content: if a crate's output is byte-identical to last time, the crates above it hit.
But a real change low in the graph recompiles everything above it.

These numbers come from the [`examples/cacheable`][demo] demo, which builds a generated
workspace both ways for each habit: four crates in a chain, `model ← store ← api ← app`, over
serde, regex, thiserror and clap, 32 library crates in all. Each side fills an empty cache
with one build, makes its change, then builds from an empty target directory, on an M4 Pro:

| Habit | Defeats the cache | plain | `ec` | Cacheable | plain | `ec` |
|---|---|---|---|---|---|---|
| build ID | read in `model`, then changed | 7.9 s | 6.7 s (3 compiled) | read in `app` | 7.6 s | 2.3 s (0) |
| layout | the change is in `model` | 7.8 s | 6.8 s (3 compiled) | the change is in `app` | 7.8 s | 2.5 s (0) |
| LTO | `cargo clean`, `--release` with ThinLTO | 16.6 s | 4.1 s | `cargo clean`, dev | 7.8 s | 2.2 s |
| incremental | `cargo clean`, `CARGO_INCREMENTAL=1` | 8.4 s | 7.2 s (3 uncacheable) | `CARGO_INCREMENTAL=0` | 7.8 s | 2.3 s (0) |
| target directory | `cargo clean`, rebuild in another one | 7.8 s | 7.4 s (7 compiled) | the same one | 7.7 s | 2.1 s (0) |

The counts are library crates compiled instead of hit. Every build also links the binary,
which takes about 0.5 s, or 2.3 s with ThinLTO.

[demo]: https://github.com/ekala-project/ekacache/tree/main/examples/cacheable

## Go

Go computes its own cache keys (action IDs), and `ec gocacheprog` stores what Go gives it
([Go](go.md)). So the habits are about what goes into Go's action IDs.

**Build with `-trimpath` outside Nix.** Without it, Go puts each package's directory into
its action ID, so two checkouts at different paths share nothing. nixpkgs' `buildGoModule`
already passes `-trimpath` unless `allowGoReference` is set.

**Stamp versions with `-ldflags=-X`, not a generated source file.** `-X main.version=…`
changes only the link, and every package stays cached. A `version.go` written into a package
by a build step changes that package, and every package importing it recompiles.

**Keep cgo packages small and stable.** The C compiles inside a cgo package run in Go's
temporary work directory, so `ec` does not cache them one by one. The package as a whole is
still cached as a Go action (per C environment, see [cgo packages](go.md#cgo-packages)), but
any change to it recompiles all of its C. Build a large C
library as its own library, where every compile is cached, and keep the cgo wrapper thin.

**Use the same build flags and environment across jobs.** Build tags, `-race`, `-cover`,
`-gcflags`, `GOFLAGS`, `GOEXPERIMENT`, `CGO_ENABLED`, `CGO_CFLAGS`, `GOOS`, `GOARCH` and the
Go toolchain itself are all part of action IDs. Jobs that agree on them share entries.

**Expect test results to be cached too.** `go test` stores its results in the build cache,
so through `GOCACHEPROG` an unchanged package's tests are skipped in the next build. Go runs
a test again when a file or environment variable it read has changed. `-count=1` turns this
off.

## Where the cache helps most

`ec` saves the most when a build has lost work it has already done: a Nix build, a CI run
from a fresh checkout, a new worktree, a `cargo clean`, or switching back to a branch built
before. It saves the least in a developer's edit loop with a warm build directory, where the
build tool already rebuilds only what changed, and what changed is new to the cache too.

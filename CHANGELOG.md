# Changelog

## Unreleased

- `ec gocacheprog` keys cgo package archives and other native outputs on the C environment as
  well as Go's action ID: the resolved `CC`, `CXX` and `FC`, and the `NIX_*`, `PKG_CONFIG*`
  and compiler search path variables, with the build's output paths masked. Go's action ID
  does not cover headers from `pkg-config` or a Nix compiler wrapper, so a shared cache could
  link a cgo package built against another library version. Pure-Go packages are keyed as
  before. cgo entries an older `ec` stored are not used, and an older `ec` misses on the new
  ones. Headers elsewhere in a package's own source tree are still not covered; see the
  book's "cgo packages".
- rustc mode caches crates that link on Linux: binaries, tests, build scripts,
  proc-macros, cdylibs and dylibs. Their key adds the linker, its `NIX_*` environment, the
  `-L` paths and the libraries in them. The package's output paths, which a Nix linker
  wrapper writes into every RUNPATH, are stored as placeholders of the same length, so a
  link hits in another derivation whose output path is as long. A warm build of this
  workspace no longer compiles anything. Links with a GNU build ID that names `$out`
  (`separateDebugInfo` packages) and links with split debuginfo are still compiled every
  time.
- Crates that use a proc-macro directly (`serde` with `derive`, `tokio` with `macros`, …) now
  hit across derivations on Linux. The proc-macro's `.so` names the package's `$out/lib` in its
  run path, which gave those crates a new key in every derivation; `ec` now identifies it
  without the `$out` entries.
- rustc keys include `NIX_RUSTFLAGS`, which nixpkgs' rustc wrapper adds to rustc's arguments.
  With `RUSTC_WRAPPER=rustcwrap` in front of that wrapper, a crate built without debug
  information could be replayed into a `separateDebugInfo` build. rustc entries miss once
  (`rs-schema=10`).
- cc mode no longer stores the links rustc makes through `cc`: a random directory name made
  each one a miss that could never hit again.
- On a rustc miss, `ec` passes rustc's messages through while rustc runs instead of after it
  exits. cargo starts a crate's dependents when rustc reports its metadata, so with `ec` every
  miss used to hold its dependents back until codegen finished.
- `ec stats` shows `ecd`'s lookups and hit rate, slots and store use, from the admin endpoint
  when `admin_listen` is set, and otherwise from the socket.
- Trusted and untrusted builds on one machine: the config's `local` section gives the local
  `ecd` more Unix sockets, each with namespaces it reads and at most one it writes, and local
  namespaces with their own budgets. A socket with no write namespace answers PUTs `OK` and
  drops them. Only `main`, the usual store, is uploaded upstream. The NixOS module's `trust`
  options map an untrusted socket into every build and install a `pre-build-hook` that gives
  a trusted user's command the trusted socket. See the book's "Trusted and untrusted builds".
  Without `local`, nothing changes.
- Documented that write-once results do not stop a build from redirecting a cached compile:
  a replaced manifest that lists nothing validates and points at a result key the build can
  fill. The fix is to keep untrusted writers off the socket trusted builds read.
- The local `ecd` never replaces a stored result: a PUT of an `o/`, `e/`, `d/`, `r/`, `b/` or
  `go/o/` key that is already stored is dropped (and still answered `OK`), so a build that can
  reach the socket can no longer overwrite an entry other builds replay. Manifests and Go action
  entries are replaced as before, and the central store is unchanged. Dropped PUTs are counted
  in `ekacache_store_puts_dropped_total`.
- rustc and cc keys no longer depend on the build directory: `--extern` is keyed by crate name
  and content, and a `NIX_BUILD_TOP` other than `/build` is keyed as `/build`. Crates and C
  compiles in different Nix build directories (macOS, unsandboxed builds) now share entries.
  On macOS a proc-macro dylib is identified without its install name, UUID and signature, so
  crates that use derive macros hit too. rustc entries from 0.2.0 miss once (`rs-schema=9`), as
  do cc entries written outside `/build`. A cc `-D`/`-U` define keeps the build directory in the
  key, because the program may read it at run time. A Rust crate that keeps a build path from
  `env!` as a run-time value is not detected: outside a Linux sandbox, a hit from another build
  directory gives it that other directory.
- NixOS module: applies the new `overlay.nix`, so `pkgs.ekacache` and `pkgs.ekacached` exist
  wherever the module is imported; `package` defaults to `pkgs.ekacached`.

## 0.2.0 (2026-12-10)

First release: the Rust rewrite of jig and jigd.

- `ec`: caches C/C++ compiles, configure probes, links, rustc library crates and Go builds.
- `ecd`: per-machine daemon with compiler slots.
- Content-addressed block store: values over 2 KiB are split into zstd-compressed blocks,
  and identical blocks are stored once. Every record is CRC32C-checked.
- Central cache over TCP + TLS 1.3, with identities, namespaces, rate limits and metrics.
- Upstreams: read-through and background uploads to central servers.
- NixOS module (`services.ekacache`).
- Linux and macOS.
- Optimizations:
  - Packaged `ec` is static: a third less time per cc hit.
  - GETs read back-to-back blocks in one `pread` and reuse a zstd context per thread: about
    20% faster.
  - A local PUT is acknowledged once queued: 1 MiB PUT 4.35 → 0.53 ms.
  - Result PUTs are pipelined in one batch, saving 2–3 round trips per miss.
  - The central cache serves stored blocks without recompressing (1 MiB: 2 ms → 71 µs).
  - `ec` allocates a GET's value once: 64 MiB GET 17% faster.
- Not compatible with jig: new names for the environment, socket, store and messages.

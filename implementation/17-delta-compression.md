# 17. Delta compression against a similar value

Status: proposal, 2026-12-09; **parked, 2026-12-10**. Nothing here is adopted or implemented.
Every item marked **needs sign-off** changes something a behaviour doc specifies (the Unix
socket protocol, the network protocol, the pack format) and waits for adoption
(`behaviors/README.md` §Adopted changes). Phase C0 (§Phases) is measurement only and is done
for C and C++ (§C0 results).

**Why it is parked.** ekacache prefers speed to storage. C0 shows that deltas save storage
(B stores 18–33% less than the block store) but never time: a delta GET is slower than a
whole zstd-1 value and, when its base is stored whole, than the blocks (§Time), and a delta
PUT is slower than zstd-1. Against that stand protocol v3, a new record type, eviction that
keeps bases alive and about 160 MiB of memory per large delta GET. The C0 tools stay in the
tree (§C0 results) so that the numbers can be redone if storage becomes the constraint;
Rust through `scripts/store-harness.sh` and real `e/` and `d/` values would come first.

## Goal

The block store ([15](15-block-store.md)) shares bytes between values when they contain the
same runs of at least one block (2–16 KiB). The measurements below show that a rebuild of a
similar project rarely produces such runs. A version bump changes DWARF offsets, relocation
symbol indices and (for Rust) every symbol hash, so the changes are scattered every few
hundred bytes. zstd still matches the bytes between those changes when it is given the
previous version of the same output as a reference, as `zstd --patch-from` does.

The proposal is that ec tells ecd which earlier output a new one resembles (a **family**),
and that ecd stores the new value as a zstd frame compressed against that earlier value (a
**delta**) when this is smaller.

## Prior art: ekapkgs-cli

`../ekapkgs-cli` sends deltas when serving downloads, not when storing
(`crates/ekapkgs-serve/src/api/negotiate.rs`, `compute_deltas`):

- The base is the store path the client already holds with the same `pname`, worked out from
  the store-path name by dropping the version (`extract_pname`).
- The delta is the target NAR compressed by zstd at level 3 with the base NAR as a raw-content
  dictionary (`compress_with_dict`). The client decodes it against `nix-store --dump` of the
  base.
- A delta is offered only if it is under 80% of the NAR. Both NARs must be at most 64 MiB, at
  most 32 deltas are computed per request and 4 at a time server-wide, and finished deltas are
  kept in a 64 MiB in-memory LRU.

It also keeps Bloom filters: one in front of SQLite on the server, and one a client sends to
describe the chunks it already holds. Neither use carries over to ecd (§Bloom filters).

cachix's casita (a content-addressed object store, Rust, pre-release) was considered for
adoption and rejected: it chunks at 256 KiB, has no delta compression, and keeps a
reachability-GC repository model on a pre-release database, where ecd is an LRU cache with a
specified pack format.

## Measurements (2026-12-08)

Method. Each target value is paired with the same output of the previous build, the base a
perfect family hint would find. Columns are what the new build adds to the store:

- zstd-1: the value compressed alone, the cost with no base;
- blocks: B2 as specified (§Cutting blocks, 4 KiB average), the new blocks compressed at
  zstd-1 plus 32 B of recipe per block, with every block of the previous build already stored;
- delta: zstd with the base as a referenced prefix, long-distance matching on and a window
  covering base plus target (what `--patch-from` does).

Values identical to their base count as zero in every column. These numbers came from scratch
tools (Python with the `zstandard` module and a Rust program linked against
`ekacached::store::chunk`); their successors are in the repository (§C0 results).

### C (Lua and zlib, gcc 14 from nixpkgs, `-O2 -fPIC`; KiB)

The objects of [15 §Measurements](15-block-store.md#measurements), from `/tmp/cas-exp`.

| Scenario | zstd-1 | Blocks | **Delta zstd-1** | Delta zstd-19 | Delta against a wrong base |
|---|---|---|---|---|---|
| Lua 5.4.6 → 5.4.7 | 114 | 114 | **20** | 15 | 110 |
| Lua bump, `-g` | 812 | 657 | **391** | 359 | 806 |
| Lua bump, `-g`, debug sections decompressed | 856 | 637 | **218** | 141 | 837 |
| Lua at another path, `-g` | 813 | 145 | **7** | 7 | 806 |
| Lua `-O2` → `-O3` | 208 | 220 | **123** | 96 | 201 |
| zlib at another path, `-g` | 206 | 51 | **3** | 3 | 202 |

The wrong base is another object of the same build. It costs a few percent more than no base
(the frame and the window), never a wrong result. ekapkgs-cli's method (raw-content
dictionary, level 3) was within 5% of the delta at these sizes; for large values it should be
measured separately, since it does not widen the window as `--patch-from` does.

### C++ (re2 and yaml-cpp, g++ from nixpkgs, `-O2 -fPIC`; KiB)

Both versions compiled at the same path, as `/build/source` is in a Nix build; "another path"
is the same version compiled elsewhere.

| Scenario | Changed TUs | zstd-1 | Blocks | **Delta zstd-1** |
|---|---|---|---|---|
| re2 2024-06-01 → 2024-07-02 | 3 of 23 | 82 | 73 | **15** |
| … `-g` | 4 of 23 | 1113 | 1124 | **1024** |
| re2 at another path, `-g` | 23 | 4436 | 279 | **29** |
| re2 `-O2` → `-O3` | 17 | 345 | 388 | **208** |
| yaml-cpp 0.7.0 → 0.8.0 | 9 of 31 | 131 | 120 | **23** |
| … `-g` | 23 of 31 | 3351 | 2179 | **1625** |
| yaml-cpp at another path, `-g` | 31 | 3830 | 361 | **28** |
| yaml-cpp `-O2` → `-O3` | 26 | 314 | 366 | **221** |
| re2 cold build | 23 | 363 | 406 | — |
| yaml-cpp cold build | 31 | 258 | 289 | — |

### Rust (iets rlibs and rmetas, rustc 1.98.0, release profile; MiB)

`cargo build --release --lib` of v0.3.0, v0.4.0 and v0.4.1 in one target directory; each new
artifact paired with the same crate's artifact from the previous release.

| Transition | What | Raw | zstd-1 | Blocks | **Delta zstd-1** | Delta zstd-3 |
|---|---|---|---|---|---|---|
| v0.3.0 → v0.4.0 | 44 dependency crates rebuilt | 87.4 | 32.8 | 20.5 | **14.5** | 13.1 |
| v0.3.0 → v0.4.0 | the `iets` crate | 89.0 | 28.7 | 36.8 | **26.1** | 23.4 |
| v0.4.0 → v0.4.1 | the `iets` crate, nothing else rebuilt | 89.0 | 28.8 | 36.1 | **18.1** | 16.9 |

### Would blocks aware of ELF sections help?

The other way to improve on content-defined chunking is to cut at section boundaries, so that
sections identical across translation units (inline functions and template instantiations in
COMDAT groups) share blocks. Counting every non-empty section whose bytes equal a section
already seen, in a cold build:

| Build | Sections | Identical to an earlier one | Of which `.text` |
|---|---|---|---|
| re2 | 1049 KiB | 30 KiB (3%) | 19 KiB |
| yaml-cpp | 800 KiB | 64 KiB (8%) | 56 KiB |
| re2 / yaml-cpp, `-g` | 11.3 / 11.7 MiB | the same 30 / 64 KiB (under 1%) | |

That is the ceiling for section-aware cutting, before index and recipe costs: about 27–38 KiB
at zstd-1 per build. Their relocations differ in every unit. In `-g` objects 65–75% of the raw
bytes are `.rela.debug_*`, which gcc's `-gz` leaves uncompressed, and the zlib-compressed
`.debug_*` sections change completely when code changes.

### Time and memory

Single thread, best of 3, Ryzen AI 9 HX 370. The delta columns include decoding the base from
a stored zstd-1 frame, which ecd has to do because it stores values compressed.

| Value | zstd-1 put / get | Blocks put / get | **Delta-1 put / get** | Delta-1 compressor | Decompressor |
|---|---|---|---|---|---|
| iets `.rlib`, 80 MiB | 109 / 56 ms | 321 / 106 ms | **289 / 107 ms** | 8.6 MiB (window 2^27) | 120 KiB |
| iets `.rmeta`, 9.2 MiB | 12 / 5.5 ms | 29 / 8.8 ms | **23 / 11 ms** | 1.6 MiB | 120 KiB |
| rustls `.rlib`, 12 MiB | 18 / 7.9 ms | 44 / 13 ms | **36 / 15 ms** | 1.6 MiB | 120 KiB |
| yaml-cpp object, `-g`, 1.3 MiB | 2.2 / 0.95 ms | 4.3 / 1.1 ms | **4.6 / 1.7 ms** | 0.7 MiB | 120 KiB |
| Lua `lapi.o`, 28 KiB | 0.09 / 0.08 ms | 0.14 / 0.04 ms | **0.09 / 0.04 ms** | 0.2 MiB | 120 KiB |

"Blocks put" chunks, hashes and compresses every block; ecd compresses only the blocks it does
not hold, so it is an upper bound. The decompressor stays small because the value is decoded
in one call into a buffer of its full length; a streaming decoder, as a GET would use,
allocates the whole window instead (§C0 results, §Time). zstd references the base rather than copying it, so the memory that matters is the
two buffers: the decoded base and the target (put) or the output (get), about 160 MiB for the
iets rlib.

### What the measurements say

1. **With a base from the same family, a delta beats blocks in every scenario**: 5–20× for
   version bumps without `-g` and for another path, 1.1–2× for flag changes, `-g` bumps and
   rebuilt Rust crates.
2. **Blocks often store more than plain zstd-1**: cold builds, `-O3`, re2's `-g` bump and the
   large rlibs. Blocks compress worse than whole values and find little to share in them.
3. **The base decides everything.** A wrong base gains nothing; ecd cannot find a base by
   itself, because a key (`o/<k2>`) says nothing about what was compiled.
4. **Compressed debug sections are the weak spot.** Decompressing them halved the `-g` bump.
5. **Level 1 is enough.** Level 3 gained 3–8% on the rlibs and objects for up to 35% more
   time.
6. **The cost is comparable to blocks**: a delta put takes 0.6–1.1× as long as a blocks put,
   a get 1.0–1.5× as long, about half of it decoding the base. Both are small next to the
   compile they replace (the iets lib takes 107 s; an average hit takes 31 ms).

## Measurements on nixpkgs builds (2026-12-09)

The pairs above were matched by hand. This run tests the proposal end to end: real nixpkgs
builds, the family computed from each compile's own argv, and the store policies replayed over
the builds in order.

Method. Each build runs its derivation's phases up to buildPhase in `nix-shell --pure`, with a
copy of nixpkgs' cc-wrapper that logs the working directory, `$pname` and the final argv of
every compile before it runs the real compiler (no ec). Every build unpacks into the same
directory, as `/build` is fixed in the sandbox. Each package is built at the release before the
nixpkgs one (its source overridden, the rest of nixpkgs unchanged), then at the nixpkgs one,
with gcc 14.3; the toolchain run builds the nixpkgs release with gcc 13.4, then gcc 14.3. A
simulator replays each build's objects through four policies:

- zstd-1: every distinct value whole;
- blocks: B2 as specified;
- A: a delta against the family's base when it is under 0.8 × zstd-1, else blocks, and the value
  becomes the base;
- B: the same, else whole zstd-1.

Values of at most 2047 bytes are inline in every policy, and a value identical to one already
stored is free in every policy. Only object files are counted (`m/`, `e/` and `d/` values are
small). The table is what the second build of each pair adds, in KiB and as a share of zstd-1;
the first build costs the same in every policy except blocks, which stored 92–121% of zstd-1 on
these cold builds.

| Second build | Objects (identical to the first build's) | zstd-1 | Blocks | A | B | Delta kept (B) |
|---|---|---|---|---|---|---|
| libpng 1.6.55 → 1.6.56 (`-g`) | 31 (0) | 1161 | 1013 (87%) | 629 (54%) | 629 (54%) | 30 of 31 |
| curl 8.18.0 → 8.19.0 (`-ggdb`) | 477 (0) | 10324 | 9426 (91%) | 8504 (82%) | 9169 (89%) | 307 of 467 |
| sqlite 3.50.3 → 3.50.4 (one 9.3 MiB object, `-g`) | 1 (0) | 4051 | 3861 (95%) | 3067 (76%) | 3067 (76%) | 1 of 1 |
| zstd 1.5.6 → 1.5.7 | 77 (46) | 690 | 702 (102%) | 289 (42%) | 286 (41%) | 27 of 28 |
| re2 2025-08-05 → 2025-08-12 | 50 (50) | 0 | 0 | 0 | 0 | — |
| yaml-cpp 0.7.0 → 0.8.0 | 30 (21) | 189 | 193 (102%) | 73 (39%) | 73 (39%) | 9 of 9 |
| fmt 12.0.0 → 12.1.0 | 49 (27) | 2993 | 2557 (85%) | 862 (29%) | 913 (31%) | 20 of 20 |
| **all version bumps** | | 19408 | 17752 (91%) | 13424 (69%) | 14137 (73%) | |
| libpng, gcc 13 → 14 | 31 (0) | 1161 | 1173 (101%) | 1013 (87%) | 1003 (86%) | 24 of 31 |
| curl, gcc 13 → 14 | 477 (0) | 10324 | 9437 (91%) | 7680 (74%) | 7795 (76%) | 444 of 477 |
| re2, gcc 13 → 14 | 50 (0) | 994 | 1094 (110%) | 660 (66%) | 649 (65%) | 49 of 50 |
| **all toolchain changes** | | 12479 | 11704 (94%) | 9353 (75%) | 9447 (76%) | |

With the debug sections decompressed (`objcopy --decompress-debug-sections` on both builds,
which is what C4 would store):

| Second build | zstd-1 | Blocks | A | B | B, debug as built |
|---|---|---|---|---|---|
| libpng bump | 1221 | 992 (81%) | 346 (28%) | 346 (28%) | 629 |
| curl bump | 11224 | 9311 (83%) | 5916 (53%) | 5954 (53%) | 9169 |
| libpng, gcc 13 → 14 | 1221 | 1238 (101%) | 835 (68%) | 816 (67%) | 1003 |
| curl, gcc 13 → 14 | 11224 | 8353 (74%) | 3451 (31%) | 3451 (31%) | 7795 |

What it says:

1. **Across real version bumps, deltas cut what the second build adds to 69–73% of zstd-1,
   against 91% for blocks.** Builds without debug info gain most (29–42%); a toolchain change,
   where every object changes, still gets 75%.
2. **Compressed debug info is the largest single loss.** libpng, curl and sqlite build with
   `-g` or `-ggdb` (autotools' default `CFLAGS`), so their `.debug_*` sections are
   zlib-compressed. curl's objects split in two: those whose code did not change delta to
   0.1–0.5 of zstd-1, those whose code changed barely compress against their base (160 of 467
   were stored whole). Decompressed, the curl bump drops from 9169 to 5954 KiB and the curl
   toolchain change from 7795 to 3451 KiB. C4 is worth more than the first table suggests.
3. **The family found the right base for every object, in 7 of 7 packages, once paths are
   normalised.** With paths as spelled it failed for sqlite, whose amalgamation is compiled by
   a path that includes the versioned source directory (`sqlite-autoconf-3500300/…`); every
   other package spells sources and outputs relative to the build directory.
4. **A beats B only where one build compiles the same source twice under different outputs**
   (curl builds `lib/` into both `libcurl` and `libcurlu`): blocks share those within a build,
   and a family cannot. With debug decompressed the two are within 1%. Elsewhere B is equal or
   better.
5. **Unchanged sources mostly cost nothing already**: re2's bump touched none of its library
   sources (with ec those would be hits), and zstd, yaml-cpp and fmt rebuilt 27–60% of their
   objects byte for byte.

Not covered: real `m/`, `e/` and `d/` values; packages with `-ffunction-sections` or LTO; long
histories (each family here has one base); snappy, whose nixpkgs patches do not apply to the
previous release. Clang, and the tools in the repository, are in §C0 results.

## C0 results (2026-12-10)

The measurement tools are in the repository, and the nixpkgs measurement was repeated with
them, with clang added:

| Tool | What it is |
|---|---|
| `ekacache::family` | `cc_family`, `cc_family_of` and `rustc_family`, as in §Families. Nothing in ec's pipeline calls them. |
| `ekacached::store::delta` | `encode`, `decode` and `worth_keeping`: the delta format, with the size and limit checks a store would make. Nothing in the store calls it. |
| `ekacache` example `families` | the family of every object of a logged build, from ec's own parser (`parse_invocation`) |
| `ekacached` example `delta` | `pairs` (sizes of chosen pairs) and `sim` (the store-policy simulator) |
| `ekacached` example `sections` | the ELF section survey |
| `scripts/delta-harness.sh` | the builds of §Measurements on nixpkgs builds, for gcc or clang, with optional decompressed debug sections |
| `delta/` benchmarks (`benches/store.rs`) | delta encode and decode next to a whole value at zstd-1 and blocks |

The step "family computation in ec, logged only" changed: `EKACACHE_LOG`'s format is normative,
so instead of a new log field the harness logs each compile's argv and the `families` example
runs ec's parser and family function on it. The result is the same digest ec would compute.

### Family definition

The first runs showed that the family should leave out the output path. curl compiles each
`lib/` source twice, into `libcurl` and `libcurlu`, and libtool builds compile some sources as
both PIC and non-PIC objects. These outputs are near-identical, and with the output in the
family they could never be each other's base. Under clang the two curl outputs are close enough
that blocks shared them well (66% of zstd-1 even on the cold build), and B, which cannot share
across families, did no better than blocks over the whole store. Without the output:

| Whole store, B, share of zstd-1 | Source only (proposed) | Source and output | Source as spelled |
|---|---|---|---|
| gcc, version bumps | **77%** | 87% | 79% |
| clang, version bumps | **68%** | 84% | 71% |
| gcc, toolchain change | **77%** | 88% | — |

Leaving the output out never cost more than 1% on any package. §Families now uses the source
alone.

### Results

What the second build of each pair adds, and the whole store (both builds), with the proposed
family; shares of zstd-1:

| Run | zstd-1, second builds (KiB) | Blocks | A | B | Whole store: blocks | A | B |
|---|---|---|---|---|---|---|---|
| gcc, version bumps | 19404 | 91% | 64% | 64% | 100% | 83% | 77% |
| gcc, toolchain change | 12476 | 94% | 75% | 75% | 94% | 77% | 77% |
| clang, version bumps | 16206 | 76% | 54% | 54% | 84% | 72% | 68% |
| gcc, version bumps, debug decompressed | 20587 | 84% | 45% | 45% | 95% | 70% | 64% |
| clang, version bumps, debug decompressed | 17494 | 70% | 45% | 45% | 80% | 66% | 62% |

1. **A and B store the same on second builds; B stores less over the whole store.** Cold
   builds favour B: blocks stored more than zstd-1 on every cold build but curl's, while B's
   cold builds still gain from deltas between a source's two outputs.
2. **Clang's `-g` leaves debug sections uncompressed**, so its libpng bump stores 15% of
   zstd-1 against gcc's 54%, and decompressing changes nothing for clang. With gcc,
   decompressed debug sections take second builds from 64% to 45% (C4).
3. **The family found a base for every object a build compiled again** with both compilers.
   The family as spelled loses 2–3 points, all from sqlite.

### Time

The `delta/` benchmarks (`taskset -c 0-3`, idle machine, Ryzen AI 9 HX 370), for the iets
0.4.0 → 0.4.1 rlib (80 MiB, `EKACACHE_BENCH_DELTA`) and a synthetic 16 MiB bump whose delta is
39% of zstd-1. Every GET streams as ecd's does (`server::CHUNK`): the value is decoded into
one reused 256 KiB buffer (`delta::decode_with`), blocks into one reused block buffer, and a
base stored whole is decoded into a buffer kept from the last GET.

| | zstd-1 | Blocks | Delta, level 1 |
|---|---|---|---|
| rlib: stored size | 25.4 MiB | 36.8 MiB | 15.6 MiB |
| rlib: PUT (compress) | 122 ms | 346 ms | 229 ms |
| rlib: GET, base in memory | 35 ms | 75 ms | 49 ms |
| rlib: GET, base stored whole (decode both) | | | 84 ms |
| 16 MiB: PUT | 27.3 ms | 60.4 ms | 34.7 ms |
| 16 MiB: GET, base stored whole | 8.4 ms | 8.5 ms | 16.9 ms |

A delta PUT costs 1.3–1.9× a zstd-1 PUT and less than blocks. A delta GET with its base stored
whole costs about two zstd-1 decodes, a little more than blocks. A streamed delta decode is
slower per byte than a plain zstd-1 one (49 against 35 ms on the rlib) because zstd allocates
a window buffer as large as the value for each frame (§Time and memory): a store that keeps
one decoder per thread, as `store/read.rs` does for blocks, would save that, but the decoder
borrows its base. The memory a delta GET holds is the base and that window, about 160 MiB for
the rlib, so C1 should limit how many run at once.

The first version of this table decoded each value into a newly allocated buffer of its full
length, which ecd never does; on the rlib the page faults alone cost about 13 ms per GET.

Still open in C0: Rust through `scripts/store-harness.sh`, and real `e/` and `d/` values.

## Proposed design

### Families (ec)

ec computes a 16-byte **family** for each value it PUTs over `inlineMax` bytes: a digest of
the parts of the compile that stay the same across a rebuild of the same output, and none of
the parts that change.

| Key class | Family digest over |
|---|---|
| cc `o/`, `e/`, `d/` | `"cc"`, the key class, the source made absolute against the working directory, normalised lexically, and, when under `$NIX_BUILD_TOP`, with that prefix and the next component (the source root, versioned for tarballs) removed; and `$pname` from the environment (empty when unset). Not the output: two outputs of one source are near-identical (§C0 results) |
| rustc `o/`, `e/` | `"rs"`, the key class, `--crate-name`, the `--crate-type`s, `--target` (empty when unset) |
| `m/` | none: manifests are rarely over `inlineMax` |
| everything else (`go/`, `b/`, verbatim keys) | none |

Rules that make a bad family harmless:

- A family only picks the base. ecd verifies every delta against the base's own digest, so a
  bad family costs space and never correctness.
- Two unrelated outputs in one family (two projects with a `main.c` at the root and no
  `$pname`) take turns being each other's base, which gains nothing. On the nixpkgs builds
  above, this digest found a base for every object a build compiled again, with gcc and
  clang; the source as spelled missed sqlite's.
- The family deliberately leaves out the compiler identity, the flags, the working directory
  and the include paths. Those are what change across the rebuilds the measurements cover
  (another path, a version bump of a dependency, a flag change).

### Wire (needs sign-off)

- **Unix socket, protocol version 3**: version 2 plus an optional family on PUT,
  `PUT <key> <len> <family>\n`, `<family>` as 32 lowercase hex digits. A 4-field PUT is valid
  only on a version 3 connection; on versions 0–2 it is a hang-up, as today. A PUT without a
  family is stored as on version 2. An ec that speaks version 3 sends the family only when the
  daemon answered `OK 3` (the HELLO rule).
- **Network protocol**: the same optional field on PUT, under a new network version, so that a
  builder's write-behind carries the family to the central server. Bodies stay framed whole
  values (B-D8); the server computes deltas itself (B-D3: no namespace learns what another
  holds). Sending deltas over the network, ekapkgs-cli style, would need the builder to say
  what it holds and is out of scope.

### Store (needs sign-off)

- **Family index.** ecd keeps, per family, the key of the most recent value stored whole (the
  family's **base**). It lives in memory, is rebuilt at load from the packs, and costs one
  entry per family, not per block.
- **Delta records.** A new record kind holds the key, the base's key, a digest of the base's
  value and a zstd frame compressed against the base. It sits in a span like the B2 records,
  for the same crash safety (B-D11).
- **Depth 1.** A base is always a value stored whole, never a delta, so a GET decodes at most
  one base. The base stays fixed until a delta stops paying, and the family then moves on by
  itself: if the delta is not smaller than `r × zstd-1(value)` (`r` = 0.8, as in ekapkgs-cli),
  the value is stored whole and becomes the family's new base.
- **Limits.** A value or base over `deltaMax` bytes is stored whole (ekapkgs-cli: 64 MiB; the
  iets rlib, the biggest gain measured, is 80 MiB, so 128 MiB is proposed). Delta work runs
  under a byte budget for base plus target (for example 512 MiB), not a count of slots; a PUT
  that cannot get the budget is stored whole rather than waiting. Every delta decode is one
  call into a buffer of the value's full length.
- **Eviction.** No reference counts, as in B2. A delta whose base is gone (evicted, purged,
  bad) is a miss and is unindexed, like a dangling recipe (B-D13). Reading a delta refreshes
  its base's recency. A base only in a slower tier is copied back up on a delta read, as B-D13
  does for blocks.
- **Namespaces.** On the central server a base must be in the same namespace as the delta, so
  that `PURGE NS` of one namespace cannot turn another namespace's values into misses, and the
  family index is per namespace within a shard.
- **GET on versions 0 and 1 and on the network** builds a framed value: the delta is decoded
  and the result framed, as for a recipe today.

### Deltas and blocks

**Recommended: B, deltas instead of blocks.** A value with a base is a delta; a value without
one, or whose delta is not under r × its zstd-1 size, is a single zstd-1 frame. Every stored
value is then one zstd frame, with or without a reference to a base.

- **It stores the same or less.** Blocks stored more than plain zstd-1 on cold C++ builds, on
  `-O3` builds and on large rlibs, and won clearly only where a delta wins by far more
  (another path). On the nixpkgs builds of §C0 results, with gcc and clang, B and A stored the
  same on second builds (45–75% of zstd-1) and B stored less over the whole store (62–77%
  against 66–83%), because blocks lose to zstd-1 on cold builds.
- **It gives up little.** What only blocks share is identical runs between unrelated values:
  identical sections across translation units were 3–8% of raw bytes without `-g` and under
  1% with it (§Would blocks aware of ELF sections help?).
- **It is simpler.** No block index and its memory (open question 2 of 15), no recipes, no
  per-block records, and one record kind for a delta.
- **Cost:** a second pack-format change within weeks of B2, with the B-D12 treatment of old
  packs (removed at load, one log line).

**Fallback: A, deltas beside blocks.** A value with a base is a delta; a value without one is a
recipe, as today. Least change to B2, and it keeps sharing between unrelated values. Choose it
if blocks earn their keep where these measurements did not look, such as Rust through the
harness. (A family that included the output path made A win on clang's curl build; the
proposed family removed that case.)

## Bloom filters

ekapkgs-cli's two uses do not apply. ecd's key and block indexes are in memory, so a filter
would cost a lookup to save one; and builders never describe their holdings to the server, by
B-D3. A filter would help in two cases, neither part of this proposal:

- If the fallback shape A keeps blocks and their index moves to disk, a filter (about 1.2 B
  per block at 1% false positives, against 64 B per block of index) lets new blocks, 57–88% of
  a release's block bytes in the iets series, skip the disk probe.
- A builder holding a filter of its readable namespaces could answer most true misses without
  the round trip of §Local GET in `ecd-remote.md`. It goes stale as other builders upload,
  costs about 1.2 B per key to fetch, and saves one round trip per miss next to the compile
  that follows. It needs measured round-trip times from real builders first.

## Phases

| Phase | Content | Status |
|---|---|---|
| C0 | Commit the measurement tools (examples, the family function in ec, the delta format in ecd, a harness, benchmarks); measure how often the family finds the right base, and the delta store size against B2, on real builds with gcc and clang; the same for Rust through `scripts/store-harness.sh` | done for C and C++ (§C0 results); Rust and real `e/`/`d/` values open |
| C1 | Normative text: protocol version 3 and the network field, the family index, delta records, limits, eviction; a Quint model of depth-1 deltas with eviction next to `spec/blocks.qnt`; confirming B (or A, if C0 shows blocks earn their keep) | needs sign-off |
| C2 | Implementation and tests: ec families, the wire, the store, the central server | not started |
| C3 | Real-build measurement through the harnesses, as for B2 | not started |
| C4 | Decompressed debug sections before the delta, if C3 shows `-g` builds dominate (§Open questions) | not started |

## Open questions

1. **The family digest.** On seven nixpkgs packages, with gcc and clang, `$pname` was always
   set and the source normalised to the source root found a base for every object compiled
   again; leaving the output out of the family was worth 10–16 points on the whole store.
   Still open: CMake builds outside the source tree, generated sources, Rust.
2. **B or A** (§Deltas and blocks). B is recommended; C0's Rust run can still overturn it.
3. **`deltaMax` and the budget.** 128 MiB and 512 MiB are guesses for builders; the central
   server may want different numbers, and both may belong in the config.
4. **Compressed debug sections.** Storing `.debug_*` decompressed needs a transform back to the
   exact original bytes: the zlib output of the compiler's zlib at its level. A value whose
   recompression does not match would be stored as is. Three of the seven nixpkgs packages
   build with `-g` or `-ggdb` (autotools' default), and for them decompressed debug sections
   halve what a delta stores (§Measurements on nixpkgs builds); whether gcc's zlib output can
   be reproduced byte for byte is not yet measured.
5. **Whether a base should come from the slower tiers at all**, or only from tier 0, to keep a
   delta GET to one tier.
6. **ekapkgs-cli's dictionary method for large values.** It loads the base as a raw-content
   dictionary at level 3 without widening the window; whether that loses matches on bases over
   the default window is worth checking there, independently of this proposal.

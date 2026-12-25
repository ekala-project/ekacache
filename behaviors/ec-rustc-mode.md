# ec rustc caching (`rustcwrap` and launcher mode)

rustc mode (`rustcwrap`, cargo's `RUSTC_WRAPPER` convention, and launcher mode for a program
named `rustc`) caches library crate compilations in ecd with the same two-key scheme as cc
mode. k1 is computed under the `rs/` prefix. The crate root is the primary source, rustc's
dep-info provides the manifest inputs, and every output rustc names in the dep-info is stored
as one packed blob. The Rust port also caches crates that link (adopted Q-RS-15, §Linking
crates). This document specifies which invocations are cacheable, the k1 field
list, dep-info parsing, the blob format, and the lookup/store sequence, so that a Rust
implementation can be a byte-compatible replacement. Hasher framing, `Store::Key`, the
manifest format and k2 are in `behaviors/ec-keys.md`. The socket protocol is in
`behaviors/ec-cache-client.md`.

Sources: `jig/src/rustc_mode.h`, `jig/src/rustc_mode.cc`, `jig/src/main.cc` (dispatch),
`jig/src/launcher.cc`, `jig/src/manifest.cc`, `jig/src/process.cc`, `jig/src/keys.h`,
`jig/src/base.cc` (`ReplaceAll`, `ParseUint`, `WriteFile`), `jig/src/jig_test.cc`
(`TestDepInfo`, `TestRustInvocation`, `TestManifest`).

Key words MUST, MUST NOT, SHOULD and MAY are as in RFC 2119. Current behavior is normative.
Line numbers refer to `jig/src/rustc_mode.cc` unless another file is named.

---

## Invocation

| Entry | `args` given to `RunRustcMode` |
|---|---|
| `rustcwrap <rustc> <rustc args…>` (argv[0] basename `rustcwrap`, or `ec rustcwrap …`) | `[<rustc>, <rustc args…>]` |
| launcher `ec /path/to/rustc <args…>` (basename `rustc` after stripping `-<digits.dots>`) | `[/path/to/rustc, <args…>]` (`launcher.cc:113-117`) |

If `args` is empty, rustc mode prints `rustcwrap: usage: rustcwrap <rustc> args...\n` to stderr
and exits 1 (`:279-282`).

## Argument classification (`ParseRustInvocation`, `:209-236`)

`inv.args` = the rustc arguments, passed to rustc unchanged in every path. For each index,
the first matching rule applies:

1. **`TakeNamedOption`** (`:127-161`). Each flag is accepted as `--flag value` (when a next
   token exists) or `--flag=value`:

   | Flag | Effect | `key_args` entry |
   |---|---|---|
   | `--out-dir` | `out_dir = value` | none |
   | `--sysroot` | `sysroot = value` | `--sysroot=<value>` |
   | `--crate-name` | `crate_name = value` | `--crate-name=<value>` |
   | `--extern` | if `value` contains `=`: append the text after the first `=` to `externs` | `--extern=<value>`. Rust port: `--extern=<name>`, the text before the first `=`, when `value` contains `=` (§Relocatable keys) |
   | `--emit` | `has_dep_info \|= value contains "dep-info"` | `--emit=<value>` |
   | `-L` (only `-L x` or `-L=x`) | dropped. Rust port: `-L=<value>` is appended to `link_key_args` and `value` to `lib_dirs` (adopted Q-RS-15) | none |

2. `--print`, `--print=…`, `-`, `-vV` or `--version` → `query = true`.
3. `-o` → `cacheable = false`. Its value token is then classified on its own.
4. Does not start with `-` and ends with `.rs` → `source = arg`, `++sources`.
5. Anything else → **`TakeCodegenOption`** (`:165-182`):
   - Rust port (adopted Q-RS-15): if `arg` is longer than 2 bytes, starts with `-L` and its
     third byte is not `=`, `arg[2..]` is appended to `lib_dirs`. The rules below still apply
     (the glued `-L` enters `key_args`, Q-RS-6).
   - `full = arg`. If `arg` is one of the two-token options
     `-C --cfg --check-cfg --cap-lints --edition --target --crate-type -Z -W -A -D -F --error-format --json --diagnostic-width --remap-path-prefix -l`
     and a next token exists: `full = arg + "=" + next` (consumed). Else, if `arg` starts with
     `-C` but not `-C=`: insert `=` after `-C` (`-Copt-level=3` → `-C=opt-level=3`).
   - `full` starts with `-C=incremental=` → `cacheable = false`. Not added to the key.
   - `full` starts with `-C=extra-filename=` → `extra_filename` = the rest. Not added to the key.
   - `full` starts with `-C=metadata=` → dropped. Rust port: appended to `link_key_args`
     (adopted Q-RS-15).
   - otherwise (Rust port: per comma-separated element, adopted Q-RS-5): `links |= full ∈ {--crate-type=bin, --crate-type=proc-macro,
     --crate-type=cdylib, --crate-type=dylib}`, `has_crate_type |= full starts with
     "--crate-type="`, and `full` is appended to `key_args`. Rust port (adopted Q-RS-15):
     `full` starting with `-C=linker=` also sets `linker` to the rest, and `full` starting
     with `-C=split-debuginfo=` sets `split_debuginfo` to whether the rest is `packed` or
     `unpacked`. A later option replaces an earlier one's value.

After the scan: `links |= !has_crate_type` (no `--crate-type` means bin). The invocation is
**cacheable** only if all of these hold:

- not `query`;
- not `links`. Rust port (adopted Q-RS-15): a crate that links is cacheable unless the host is
  macOS (`target_vendor = "apple"`) or `split_debuginfo` is set;
- exactly one `.rs` source;
- `--out-dir` given;
- some `--emit` value contains `dep-info`;
- no `-o`;
- no `-C incremental=…`.

So `lib`, `rlib` and `staticlib` crates compiled by cargo are cached. In the C++ jig,
binaries, build scripts, tests (`--test`, no `--crate-type`), proc-macros, cdylibs and dylibs
are not. The Rust port caches them too on Linux, as §Linking crates specifies.

Test vectors: `jig_test.cc` `TestRustInvocation`.

## Uncached runs (`:185-205`)

The invocation runs uncached if it is not cacheable, the source is unreadable, or
`Connect(socket)` fails. ec holds a `Slot(cache, socket)` if `source` is non-empty, runs rustc
with stdio inherited, and logs the first outcome that applies: `query`, then `linked` (if
`links`) or `uncacheable` when not cacheable, then `uncacheable-nosrc`, else `no-daemon`. The
EKACACHE_LOG tool name is `rustc`. `EKACACHE_LOG_ARGS` is **not** written in rustc mode. It returns
rustc's status.

## Request key (k1) (`:297-318`)

Fields, in order (framing in `ec-keys.md`):

| # | Field |
|---|---|
| 1 | `rs-schema=7` (C++). The Rust port MUST use `rs-schema=10` (adopted Q-RS-3, then §Relocatable keys, then Q-RS-12 and Q-RS-13) |
| 2 | `"rustc=" + ToolId(OnPath(rustc))` |
| 3 | `"stdlib=" + StdlibIds(cache, rustc, sysroot)` |
| 4 | `"cwd=" + Key(current_path())` |
| 5 | `"src=" + Key(source)` (as spelled on the command line) |
| 6… | `Key(a)` for each `a` in `key_args`, in argv order |
| … | `"extern:" + (InputId(path) or "?")` for each path in `externs`, in order |
| … | `CARGO_PKG_NAME=<v>`, `CARGO_PKG_VERSION=<v>`, `CARGO_CFG_TARGET_FEATURE=<v>`, `RUSTFLAGS=<v>`, `CARGO_ENCODED_RUSTFLAGS=<v>`: five fields, `<v>` = `Env(var)`, empty when unset. Rust port: `MaskBuildTop(Env(var))` (§Relocatable keys), and a sixth field `NIX_RUSTFLAGS=<v>` in the same form (adopted Q-RS-13) |
| … | Rust port, a crate that links only: the link fields (§Linking crates, adopted Q-RS-15) |
| last | the source file's raw bytes |

k1 text = `"rs/" + hex` (`keys.h`, `TestManifest`). The manifest key is `m/rs/<hex>`. Unlike cc
mode, no field passes through `MaskOut`. For a crate that links, the Rust port passes the
`key_args` fields and the env fields through `MaskOutputs` (§Linking crates).

`StdlibIds` (`:243-273`): `real = canonical(OnPath(rustc))`. If that fails, the result is
`?`. Roots are `real/../..` plus `sysroot` if one was given. For each root, for each entry
`T` of `root/lib/rustlib`, for each entry of `T/lib` whose name starts with `libstd-` or
`libcore-` and ends with `.rlib`, collect `weakly_canonical(entry)`. Sort bytewise (duplicates
are kept), run one `PrefetchIdentities`, and concatenate `(InputId or "?") + ","`.

## Lookup (`:320-330`)

1. `FindResult(cache, k1)`: manifest lookup and validation (`ec-keys.md`).
2. If there is a k2: `GET o/<k2>`. If present and `UnpackFiles(blob, out_dir, extra_filename)`
   succeeds: `GET e/<k2>` (a separate round trip), write its value (or nothing) to stderr
   verbatim, log `cached`, and **return 0**. No slot is taken.

   **Adopted change (2026-11-21):** the Rust port MUST send `GET o/<k2>` and `GET e/<k2>`
   together, pipelined in one send (`GetMany`, `ec-cache-client.md`), and read both replies in
   order before unpacking. The request order and keys are unchanged; the difference on the
   wire is that `GET e/<k2>` is also sent when the blob is missing or fails to unpack, and its
   value is then discarded. The result (hit, `object-gone`, stderr bytes) is the same.
3. Otherwise fall through to the compile. Files written by a partial `UnpackFiles` are left
   in place and overwritten by rustc.

For a crate that links, the Rust port applies `UnmaskOutputs` to the `e/` value and to the body
of every record of the blob (resizing nothing: the placeholders are as wide as the paths)
before the dep-info rewriting of §Relocatable keys and the unpack (§Linking crates).

The miss subject in EKACACHE_LOG is `<label> <why>`. `label` = `crate_name + extra_filename`, or
`source` if there is no crate name. `why` = the FindResult error, or `object-gone` when the
manifest validated but the blob was missing or failed to unpack.

## Compile and store (`:332-357`)

1. Within a scope: `Slot(cache, "")`, using the existing connection. Then
   `Run(rustc, args, kCapture)`. The C++ client releases the slot (**DONE**) before anything is
   stored. The Rust port MUST release it after the PUTs instead (adopted change, cc mode Q-CC-2).
2. Write the captured stderr to stderr verbatim. The Rust port MUST instead forward each chunk
   to stderr as soon as it reads it from the pipe, while rustc runs, and keep the same bytes as
   the captured text (adopted Q-RS-14).
3. **Failure** (`status != 0`): log `failed` and return the status. **Failures are never
   cached** (Q-RS-1).
4. `dep_text = ReadFile(out_dir/<crate_name><extra_filename>.d)`. If unreadable: log
   `compiled-unstored`, return 0.
5. `info = ParseDepInfo(dep_text)`.
6. `manifest = BuildManifest(cache, k1, info.inputs, absolute(source).lexically_normal())`,
   with no absent list.
7. Sequential PUTs, each waiting for `OK`. The Rust port sends them pipelined in one
   `PutMany`, in this order (adopted change 2026-12-08, `ec-cc-mode.md` §Pipelined PUTs):
   1. `m/<k1>` = manifest text
   2. `o/<k2>` = `PackFiles(info.outputs, extra_filename)`
   3. `e/<k2>` = captured stderr, **raw: no `MaskOut`** (Q-RS-2)
8. Log `compiled`, return 0.

For a crate that links, the Rust port (§Linking crates) passes the values of the `$env:`
manifest lines through `MaskOutputs`, applies `MaskOutputs` to the body of every record of the
blob after the dep-info rewriting and to the stored stderr (the stderr written while rustc ran
is unchanged), and stores nothing when a record whose body `MaskOutputs` changed has a GNU
build ID: it then logs `compiled-unstored` with the subject `<label> not-cached:build-id` and
returns 0.

rustc mode never writes `r/` or `d/`.

## Dep-info parsing (`ParseDepInfo`, `:58-78`)

`Split(text, '\n')` drops empty lines. For each line:

- starts with `#` → skipped. This covers `# env-dep:NAME=value` and `# checksum:…`.
  **`env!()`/`option_env!()` dependencies are not tracked** (Q-RS-3; the Rust port tracks them, adopted). The comment at `:350`
  says so. Only the `CARGO_PKG_*`, `CARGO_CFG_TARGET_FEATURE` and `RUSTFLAGS` variables are in
  k1.
- no `": "` (colon followed by a space) in the line → skipped. These are the phony `input:`
  rules.
- otherwise → `outputs += line[0 : first ": "]`, verbatim with no unescaping. If `inputs` is
  still empty, `inputs = [absolute(p).lexically_normal() for p in ParseDepfile(line)]`. Inputs
  therefore come from the **first** rule only.

Vector (`TestDepInfo`):
`out/t.d: src/lib.rs src/m.rs\n\nout/libt.rlib: src/lib.rs src/m.rs\n\nsrc/lib.rs:\nsrc/m.rs:\n# env-dep:X\n`
→ outputs `[out/t.d, out/libt.rlib]`, inputs `[<cwd>/src/lib.rs, <cwd>/src/m.rs]`.

The outputs include the dep-info file itself, because rustc writes a rule for it.

## Output blob (`o/<k2>`)

`PackFiles(paths, stem)` (`:83-96`) concatenates one record per output path, in dep-info
order. Paths are read relative to the cwd. An unreadable path is skipped silently.

| Part | Bytes |
|---|---|
| name | `ReplaceAll(basename(path), stem, "@")`: every occurrence of `extra_filename` replaced by `@`. Unchanged when `stem` is empty |
| `0x20` | |
| mode | `permissions & 0777` in octal, no leading zero, for example `644` |
| `0x20` | |
| size | the byte count in decimal |
| `0x0a` | |
| data | the file's bytes, unmodified (no `MaskOut`) |

Example: `libfoo-abcd.rlib` with stem `-abcd`, mode 0644, 5 bytes is `libfoo@.rlib 644 5\n`
followed by the 5 bytes.

An empty blob (no readable outputs) is still stored (Q-RS-4).

`UnpackFiles(blob, dir, stem)` (`:98-123`): while the blob is non-empty, read up to `\n`
(missing → fail), split the header on single spaces (keeping no empty fields), and require
exactly 3 fields, an octal mode, a decimal size and `size ≤ remaining`. Write
`dir / ReplaceAll(name, "@", stem)` with `WriteFile` (temp + rename), then set its
permissions to `mode` exactly (replace), ignoring errors. Any failure returns false. An empty
blob returns true. Files are always restored into `--out-dir` under their basename, wherever
rustc originally wrote them.

**Adopted change (2026-11-21, Q-RS-11): restore is confined to `--out-dir`.** Before writing a
record, the Rust port MUST compute `ReplaceAll(name, "@", stem)` and treat the record as
malformed (UnpackFiles returns false, exactly like a bad header) when the result is empty,
`.`, `..`, or contains `/` or NUL. Records before it stay written, and the lookup falls
through to the compile with `object-gone` (§Lookup). The permissions set are `mode & 0777`,
not `mode & 07777`: setuid, setgid and sticky bits are dropped. `PackFiles` only ever writes
a basename and `permissions & 0777`, so no blob ec stored is affected; only a blob some other
client planted in `o/<k2>` is.

The restored `.d` file is byte-identical to the stored one. It is not rewritten for the
current `out_dir` or stem.

---

## Relocatable keys

**Adopted change (2026-12-14).** The C++ jig keyed `--extern` by its full `name=path` and spelt
the build directory out, so a crate compiled in `/nix/var/nix/builds/nix-<pid>-<n>` (Nix on
macOS, or any unsandboxed build) never matched the same crate compiled in another such
directory. The Rust port MUST make these keys independent of where the build ran:

1. **`--extern` by name.** For `--extern name=path` the key arg is `--extern=<name>`. The
   rlib's contents are already in the key as its `extern:<InputId>` field, so the path adds
   nothing but the directory. `--extern name` (no `=`) is keyed as before.
2. **`BuildTop`.** `top = lexically_normal($NIX_BUILD_TOP)` with trailing `/` removed, when
   `NIX_BUILD_TOP` is set, absolute, and `top` is neither `/` nor `/build`. Otherwise there is
   no build top and nothing below applies; in a Linux sandbox (`/build`) keys are unchanged
   apart from item 1.
3. **`MaskBuildTop(text)`** replaces each *whole* occurrence of `top` with `/build`. An
   occurrence is whole when it starts a word and ends the text or is followed by one of
   `` /␠\t\n\\:"';,)]}>= ``. It starts a word when it starts the text, follows one of
   `` ␠\t\n=:"',;( ``, or is glued to an option: it follows `-` and one or more ASCII
   letters, and that `-` starts the text or follows one of those bytes (`-I<top>/inc`,
   `-isystem<top>`, `NIX_LDFLAGS=-L<top>/lib`). Scanning resumes after each replacement.
   `UnmaskBuildTop` is the reverse, replacing whole occurrences of `/build` with `top` under
   the same boundaries.
4. **Keys.** In rustc mode `Store::Key(arg)` = `MaskBuildTop(` the `ec-keys.md` `Key(arg)` `)`.
   This covers `cwd=`, `src=`, every `key_args` entry, and the path column of manifest inputs.
   The five env fields use `MaskBuildTop(Env(var))`, and so do the values of tracked
   `$env:NAME` manifest lines (Q-RS-3), both when stored and when compared at lookup.
5. **Resolve.** Validating a manifest maps a stored path `/build` or `/build/…` back to
   `top` or `top/…` before reading it.
6. **Dep-info.** When storing, every packed file whose name ends in `.d` has
   `MaskBuildTop` applied to its body. On a hit, `UnmaskBuildTop` is applied before unpacking,
   so cargo reads paths in its own build directory. Other outputs are stored and restored
   byte for byte.
7. **Proc-macro dylibs.** For an `externs` path that ends in `.dylib` and is readable, the
   `extern:` field holds `MachoDylibId(bytes)` instead of `InputId` when that is defined. This
   applies with or without a build top. On macOS rustc links a proc-macro with its absolute
   output path as its install name. ld64 derives `LC_UUID` from the contents, and the ad-hoc
   signature covers the header, so the same proc-macro relinked in another directory differs
   in those three places only.

   `MachoDylibId(bytes)` is defined when `bytes` starts with the little-endian `MH_MAGIC_64`
   (`cf fa ed fe`) and its `ncmds` load commands fit, each of them at least 8 bytes, within
   `sizeofcmds`. Its value is `"M:" + hex(HashOf(normal))`, where `normal` is the
   concatenation of:
   1. `macho\n`;
   2. the header without `sizeofcmds` (bytes 0–19 and 24–31);
   3. each load command in order, whole, except:
      - `LC_ID_DYLIB`: its `cmd` and bytes 12–23 (timestamp and versions), not `cmdsize` or
        the name;
      - `LC_UUID`: its `cmd` only;
      - `LC_CODE_SIGNATURE`: its `cmd` only;
   4. the file from the lowest non-zero file offset of an `LC_SEGMENT_64` (with a non-zero
      `filesize`) or of one of its sections, to the end, without the `dataoff`/`datasize` range
      of `LC_CODE_SIGNATURE`.

   If that lowest offset lies inside the load commands, the value is undefined. A dylib whose
   other bytes depend on the directory (for example a crate hash over an `include!`d
   `OUT_DIR` file) still gets a new field. rustc's dep-info does not list `--extern` files, so
   manifests are unchanged.
8. **Proc-macro shared objects** (adopted 2026-12-24, Q-RS-12). For an `externs` path that ends
   in `.so` and is readable, the `extern:` field holds `ElfDylibId(bytes, $out)` instead of
   `InputId` when that is defined, where `$out` is ec's `out` environment variable (none when
   unset). This applies with or without a build top. A Nix build links every shared object with
   `-rpath $out/lib` (`NIX_LDFLAGS`, set by stdenv's `_addRpathPrefix`), so the same proc-macro
   linked in two derivations differs in its `DT_RUNPATH` string. When the two `$out` differ in
   length, GNU ld also moves the sections after `.dynstr` within its segment, which changes
   their addresses, the `.dynamic` entries that point at them, `DT_STRSZ` and the segment's
   sizes. Later segments start on a page boundary and do not move.

   `ElfDylibId(bytes, out)` is defined when all of these hold:
   - `bytes` starts with `7f 45 4c 46 02 01` (ELF, 64-bit, little-endian), `e_phentsize` is 56,
     `e_shentsize` is 64, `e_shstrndx < e_shnum`, and both header tables fit in the file;
   - every section that is not `SHT_NOBITS` fits in the file, and every section name is a
     NUL-terminated string of the section-name table;
   - exactly one section is `SHT_DYNAMIC`, its size is a multiple of 16, and its `sh_link` is
     an `SHT_STRTAB` section (`.dynstr`);
   - `.dynamic` has at least one `DT_RPATH` or `DT_RUNPATH` entry, and each names a
     NUL-terminated string in `.dynstr`;
   - a `PT_LOAD` segment's file range holds `.dynstr` (the first such: the *string segment*).

   The *shifted* sections are those that are not `SHT_NOBITS` and whose `sh_offset` is at or
   after the end of `.dynstr` and before the end of the string segment. Its value is
   `"E:" + hex(HashOf(normal))`, where `normal` is the concatenation of:
   1. `elf\n` and the 64-byte ELF header;
   2. each program header in order, whole, except the string segment's without `p_filesz` and
      `p_memsz` (bytes 32–47);
   3. for each section in order: its name and a NUL; `sh_type` and `sh_flags` (header bytes
      4–15); `sh_addr` and `sh_offset` (bytes 16–31) unless it is shifted; `sh_link`,
      `sh_info`, `sh_addralign` and `sh_entsize` (bytes 40–63); the length of its contents
      below as a little-endian u64 (`sh_size` for `SHT_NOBITS`); and the contents:
      - `SHT_NOBITS`: nothing;
      - `.dynstr`: its bytes without those of each run-path string and its NUL;
      - `.dynamic`: for each entry, in order, except `DT_RPATH`, `DT_RUNPATH` and `DT_STRSZ`:
        the tag (u64), then, for an address tag (`DT_PLTGOT`, `DT_HASH`, `DT_STRTAB`,
        `DT_SYMTAB`, `DT_RELA`, `DT_INIT`, `DT_FINI`, `DT_REL`, `DT_JMPREL`, `DT_INIT_ARRAY`,
        `DT_FINI_ARRAY`, `DT_PREINIT_ARRAY`, `DT_RELR`, `DT_GNU_HASH`, `DT_VERSYM`,
        `DT_VERDEF`, `DT_VERNEED`) whose value lies in a shifted section `j`, the byte `01`,
        `j` (u64) and the value minus `j`'s `sh_addr` (u64); otherwise the byte `00` and the
        value (u64);
      - `SHT_SYMTAB` and `SHT_DYNSYM` with a size that is a multiple of 24: the entries, with
        the value of each symbol whose `st_shndx` is a shifted section replaced by the value
        minus that section's `sh_addr` (wrapping);
      - any other section: its bytes;
   4. for each run-path entry of `.dynamic`, in order: `\nrpath=` or `\nrunpath=`, then its
      string split on `:` without the elements that are `out` or start with `out/`, joined
      with `:`. Nothing is removed when `out` is none, relative or `/`.

   Bytes outside the headers and the sections (padding between them) are not part of
   `normal`. Any other difference between two objects, including a move of a later segment,
   changes the value, so the worst case is a miss. The run path's other entries (glibc, the
   compiler's runtime) still count. Without `ElfDylibId`, every crate that names a
   proc-macro with `--extern` (`serde` with `derive`, `tokio` with `macros`, …) misses in each
   new derivation, in content mode too unless the package's name is the same.

**Known risk: build paths compiled in as values.** Masking assumes a path into the build
directory only reaches the output as debug info, panic locations or dep-info. A crate that
compiles such a path in as a value it reads at run time does not fit that assumption, for
example a library that stores `env!("CARGO_MANIFEST_DIR")` or `env!("OUT_DIR")` as a string
and is used by a test or build script later in the same build. Its `$env:` manifest line is
masked (item 4), so a hit from another build directory replays the other directory and the
program looks for files that no longer exist. Linux sandboxes are not affected, because their
build directory is always `/build`, and neither are crates under `/nix/store`, such as
vendored dependencies. The port does not detect this case. Refusing to mask `$env:` values
that name the build directory would avoid it, but it would also stop crates that
`include!(concat!(env!("OUT_DIR"), …))` from hitting, which is the common build-script
pattern. cc mode keeps the build directory in defines for the same reason
(`ec-cc-mode.md` §Relocatable keys, item 2).

Because the key fields changed meaning, field 1 is `rs-schema=9`; entries written under
`rs-schema=8` are not found. Item 8 and Q-RS-13 changed them again: field 1 is
`rs-schema=10` (2026-12-24), and `rs-schema=9` entries are not found. cc mode masks the same
directory (`ec-cc-mode.md` §Relocatable keys).

Test vectors: `crates/ekacache-core/src/build_top.rs`,
`crates/ekacache/src/rustc/key.rs` `relocatable_across_build_directories`,
`crates/ekacache/src/rustc/pack.rs` `rewrite_dep_info_touches_only_dep_info`,
`crates/ekacache/src/rustc/dylib_id.rs` (`out_entries_and_their_layout_shift_do_not_count`,
`real_proc_macro_in_two_derivations`), `key.rs` `proc_macro_dylibs_by_normalised_contents`.

## Linking crates

**Adopted change (2026-12-25, Q-RS-15).** The Rust port caches a crate that links (`links`:
a binary, test, build script, proc-macro, cdylib or dylib) on every host but macOS, unless
`-C split-debuginfo=packed` or `=unpacked` is given (§Argument classification). Everything
above applies to it, with the additions below. A library crate's key and stored values are
unchanged.

### Output paths

A Nix linker wrapper writes the build's own output into every RUNPATH (`-rpath $out/lib` from
`NIX_LDFLAGS`), so every link names an output path that changes with each derivation. The
port replaces each output path with a placeholder of the same width, so that the stored files
stay valid, and puts the paths of the build that hits back in.

- **Outputs.** The names are `out`, then each word of `$outputs` (split on space, tab and
  newline, empty words dropped) not seen before. Output `i` counts from 0 in that order, and
  only the first 32 are considered. Output `i` is masked when the variable named by it is set
  to a store path root: `IsStorePath(p)`, `len(p) > len(STORE) + 34`, `p[len(STORE) + 33] ==
  '-'`, and no `/` after `STORE/`.
- **Placeholder.** `P(i, p)` = `STORE + "/"` + 31 × `e` + (`e` when `i` is 0, otherwise byte `i`
  of `0123456789abcdfghijklmnpqrsvwxyz`) + `-` + `e` × `(len(p) − len(STORE) − 34)`. It is as
  long as `p`. A Nix store hash never contains `e`, so no real path is a placeholder, and output
  0's placeholder hash is the one `MaskOut` uses.
- **`MaskOutputs(bytes)`**: for each masked output in order, every non-overlapping occurrence
  (left to right) of `p` replaced by `P(i, p)`. **`UnmaskOutputs(bytes)`** is the reverse, each
  `P(i, p)` replaced by this build's `p`.

The placeholders are in the key (`outputs=` below), so a hit always comes from a build whose
outputs have the same names, order and widths. A version bump that keeps the width of the
name (`app-1.0` to `app-1.1`) hits; one that does not (`app-1.9` to `app-1.10`) misses.

### Key

After the env fields and before the source bytes, k1 has these fields, in order:

| Field | Value |
|---|---|
| … | `Key(a)` for each `a` in `link_key_args`, in argv order: the separate `-L` values and `-C metadata`, which a library's key drops (Q-RS-6, Q-RS-7). A link's symbols carry `-C metadata`, and its search path decides which native library is linked |
| `linker=` | `ToolId(OnPath(linker))`, where `linker` is the value of the last `-C linker=`, or `cc` (rustc's default for the Linux targets) when there is none |
| `LIBRARY_PATH=` | `MaskBuildTop(Env("LIBRARY_PATH"))`, empty when unset |
| `env=` | `MaskBuildTop(KeyEnvironment(environ, links = true))` (`ec-cc-mode.md` §KeyEnvironment): the variables a nixpkgs cc and bintools wrapper reads, as cc mode keys them for links |
| `outputs=` | `<name>=P(i, p)\n` for each masked output, in order; just `outputs=` when there is none |
| `native=` | one field per directory of `-L native=PATH`, `-L all=PATH` or `-L PATH` in `lib_dirs`, in argv order. A value is `KIND=PATH` when the text before its first `=` is `dependency`, `crate`, `native`, `framework` or `all`, otherwise a `PATH` of kind `all`. The field is `"native=" + Key(PATH) + "\n"`, then for each entry of the directory whose name ends in `.a` or `.so` or contains `.so.`, and which is a regular file once symlinks are followed, in bytewise order of name: `name + "\t" + (InputId(PATH/name) or "?") + "\n"`. A directory that cannot be read lists nothing |

Every field from the `key_args` on, except `outputs=` and the extern ids, passes through
`MaskOutputs` (after `MaskBuildTop` where that applies). rustc's dep-info names neither the
libraries it links nor the static libraries it bundles, so the `native=` fields are what keys
them: a `-sys` crate's build script leaves its static library in its `OUT_DIR`, which cargo
passes to every dependent as `-L native=`.

`linker`, `split_debuginfo` and `lib_dirs` change nothing for a library crate. `rs-schema`
stays 10: a link was never stored before, and its key has fields no library key has.

### Stored values

- `$env:` lines: the value is `MaskOutputs(MaskBuildTop(value))` when stored and when compared.
- `o/<k2>`: `MaskOutputs` over the body of every record, after the dep-info rewriting.
- `e/<k2>`: `MaskOutputs(captured stderr)`.

A hit reverses each (§Lookup). Restored files are byte for byte what the link would have
written in this build, as long as the output path reached them only as bytes of its own:
because the placeholder has the path's width, no length, offset or alignment in the file
changes.

### Build IDs

A GNU build ID is a hash the linker computes over the file, so it would still be the storing
build's after `UnmaskOutputs`. A record has a GNU build ID when its body starts with `\x7fELF`,
`ELFCLASS64` and little-endian data, and one of its `PT_NOTE` program headers covers a note
whose name is `GNU\0` and whose type is 3 (`NT_GNU_BUILD_ID`). Notes are walked from
`p_offset` while 12 header bytes fit in `p_filesz` (and the file); the descriptor and the next
note start at the next multiple of 8 from the file's start when `p_align` is 8, else of 4. A
body that does not parse has no build ID.

When `MaskOutputs` changes a record that has one, nothing is stored (§Compile and store).
nixpkgs' bintools wrapper adds `--build-id` when `NIX_SET_BUILD_ID=1`, which the
`separateDebugInfo` setup hook sets, so such packages' links are compiled every time.

### Known gaps

- **Transitive crates.** cargo passes `--extern` for direct dependencies only; rustc finds the
  rest through `-L dependency=`, and those rlibs are not in the key. A direct dependency's rlib
  records the crate hash (SVH) of each of its own dependencies, and rustc refuses a dependency
  whose hash differs, so the key pins them through it. A dependency whose object code changes
  while its crate hash does not, such as a `-sys` crate whose bundled C library was built by
  another C compiler, is not seen. Library crates have the same gap.
- **Objects named in link arguments.** `-C link-arg=foo.o` and `-C link-args` are keyed as
  text; the files they name are not hashed.
- **Partial hashes of `$out`.** Only whole output paths are masked. nixpkgs'
  `reproducible-builds` setup hook adds `-frandom-seed=<part of $out's hash>` to
  `NIX_CFLAGS_COMPILE`, which is in `env=`, so under nixpkgs' stdenv a link only hits within the
  same derivation.
- **Other inputs of the linker wrapper.** Variables that are not `NIX_*`, `LIBRARY_PATH` or
  one of `KeyEnvironment`'s compiler variables, and files the wrapper reads, are not keyed.

Test vectors: `crates/ekacache/src/rustc/link.rs` (`outputs_are_masked_to_the_same_width`,
`native_search_directories`, `gnu_build_ids`, `real_links_differ_only_in_the_output_path`),
`crates/ekacache/tests/rustc_mode.rs` (`links_are_cached`, `cargo_links_across_outputs`).

## Quirks

### Q-RS-1: rustc failures are never cached

**Current behavior**: any non-zero status returns immediately without storing (`:338-341`).
There is no `r/` slot.

**Impact**: a crate that fails deterministically recompiles on every build. This is the
opposite of cc mode.

**Recommendation**: keep as-is.

### Q-RS-2: No `MaskOut` on the key or on stored bytes

**Current behavior**: neither the k1 fields, nor the packed outputs, nor stderr pass through
`Store::MaskOut`/`UnmaskOut`. cc mode masks all three.

**Impact**: an rlib or diagnostic that embeds the package's own `$out` path caches under, and
replays, the old hash. In practice library crates rarely embed `$out`.

**Recommendation**: keep as-is. Applying masking would change keys (bump `rs-schema`).

### Q-RS-3: `# env-dep` lines are not tracked

**Current behavior**: `env!("FOO")` dependencies recorded by rustc as `# env-dep:FOO=…` are
ignored (`:61`, `:350`).

**Impact**: a crate whose output depends on an environment variable other than the five
hashed ones replays a stale result when that variable changes.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** rustc's `env!`/`option_env!` dependencies MUST be
part of the manifest:

- **Parsing.** A dep-info line starting with `# env-dep:` names a variable: `NAME` is the text
  after the prefix up to the first `=` (or the end of the line). The rest is ignored.
- **Manifest line.** After the input lines and before any `!` lines, emit one line per distinct
  `NAME`, in first-seen order: `$env:<NAME>\t<id>`. `<id>` is `unset` if `NAME` is not in ec's
  environment, and otherwise the lowercase hex digest of `Hasher` over `Field("set")`,
  `Field(<value>)`. ec's environment is the one rustc inherited, so it is the value rustc
  saw. The line goes into k2 like every other line (`Field(line)`).
- **Validation.** In a manifest whose k1 text starts with `rs/`, a piece starting with `$env:`
  is an env entry: `NAME` = text up to the first `\t`. Recompute `<id>` from ec's current
  environment and compare it as a byte string. A mismatch fails with `env-changed:<NAME>`.
  These lines are not interpreted in cc manifests (cc keys are unchanged). rustc inputs are
  absolute paths, so `$env:` cannot collide with one.
- **Schema.** k1 field 1 becomes `rs-schema=8`. Entries written by the C++ jig (`rs-schema=7`)
  are not read by the Rust ec, and the reverse.

### Q-RS-4: An empty output blob is stored and replayed as a hit

**Current behavior**: if no dep-info output was readable (relative paths against a different
cwd, or an unusual `--emit=…=path`), `PackFiles` returns `""`, which is stored. A later
`UnpackFiles("")` succeeds, so the hit writes nothing and returns 0.

**Impact**: cargo then finds no rlib. This is unlikely with cargo, which passes absolute
`--out-dir`.

**Recommendation**: change, needs sign-off. Do not store an empty blob.

### Q-RS-5: A comma-separated `--crate-type` evades the link check

**Current behavior**: `links` compares whole values. `--crate-type=lib,cdylib` sets
`has_crate_type` but not `links`, so the invocation is cached.

**Impact**: a cdylib, which embeds absolute store paths, can be replayed into another closure.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** The value of `--crate-type=<v>` (and of the separate
`--crate-type <v>` form, if it is classified the same way) MUST be split on `,`. `links` is set if
any element is `bin`, `proc-macro`, `cdylib` or `dylib`. `--crate-type=lib,cdylib` is therefore
not cached. Keys of cacheable invocations are unchanged.

### Q-RS-6: Glued `-L` stays in the key

**Current behavior**: only `-L x` and `-L=x` are dropped. `-Ldependency=/b/deps` goes through
`TakeCodegenOption` and enters `key_args`.

**Impact**: extra misses when search paths differ. No unsoundness.

**Recommendation**: keep as-is.

### Q-RS-7: `--out-dir`, `-C metadata` and `-C extra-filename` are not in the key

**Current behavior**: by design. Outputs are renamed through the `@` stem, but restored file
contents, including the `.d` and the rlib's embedded crate metadata, are those of the run that
stored them.

**Impact**: the restored `.d` names the original out-dir and stem. The rlib carries the
original `-C metadata` (StableCrateId/symbol hashes). Two dependency graphs that compile an
identical crate with different metadata share an entry.

**Recommendation**: keep as-is. The maintainer should confirm that the metadata hash can never
differ for identical k1 inputs in a way that matters.

### Q-RS-8: An `@` in an output name is rewritten on restore

**Current behavior**: `UnpackFiles` replaces every `@` with the stem, including an `@` that was
in the original filename. With an empty stem, `@` is removed.

**Impact**: none for cargo's names.

**Recommendation**: keep as-is.

### Q-RS-9: Toolchains behind a rustup proxy share keys

**Current behavior**: with rustup, the `rustc` that ec resolves (`OnPath`, usually
`~/.cargo/bin/rustc`) is a symlink to the `rustup` proxy, which picks the real toolchain at
run time from `RUSTUP_TOOLCHAIN` (`cargo +nightly` sets it), a `rust-toolchain.toml`, a
directory override or the default. k1 sees only the proxy:

- `rustc=` is `ToolId(~/.cargo/bin/rustc)`, a path, so it is the same for every toolchain;
- `stdlib=`: `canonical(rustc)` is `~/.cargo/bin/rustup`, so the root is `~/.cargo`, which has
  no `lib/rustlib`. Without `--sysroot` (cargo passes none) no rlib is found and the field is
  empty;
- `RUSTUP_TOOLCHAIN` is not one of the hashed variables.

So `cargo +stable build` and `cargo +nightly build` of the same crate compute the same k1, and
so does a build before and after `rustup update`.

**Impact**: an rlib built by one toolchain is replayed into a build with another. rustc then
refuses it (E0514, "compiled by an incompatible version of rustc"), and the user has to clear
the cache or `cargo clean`. Builds inside Nix are not affected: there `rustc` is a store path
whose `lib/rustlib` holds the stdlib rlibs.

**Recommendation**: change, needs sign-off. Add two k1 fields after `stdlib=`:
`RUSTUP_TOOLCHAIN=<value>` (empty when unset), and `rustc-vV=` followed by the stdout of
`rustc -vV`, run with the invocation's environment and cwd (it names the release, commit hash,
host and LLVM version). The `-vV` result MAY be memoised by the identity of the real tool, but
not by the proxy path alone, since the proxy's answer depends on the toolchain selection.
Running `rustup which rustc` and using its path for `ToolId` and `StdlibIds` is an
alternative. Compatibility: rustc keys change, so `rs-schema` is bumped and existing rustc
entries start cold. cc keys are unchanged. Costs one extra process per cacheable rustc
invocation, unless memoised.

### Q-RS-10: stdout is not stored, and `@argfile` contents are not keyed

**Current behavior**:

- **stdout.** The cached compile runs rustc with stdout inherited and only stderr captured
  (§Compile and store). Nothing written to stdout is stored, and a hit writes only the `e/`
  value to stderr. Flags that make rustc print results to stdout, such as
  `-Zprint-type-sizes`, `-Zunpretty=…` and `-Zprint-mono-items`, are ordinary `key_args`, so a
  cargo library build that passes them is cacheable.
- **`@argfile`.** rustc reads arguments from `@path` (and `@shell:path`), but `ParseRustInvocation` does not expand
  it. `@path` falls through to `TakeCodegenOption` and enters `key_args` as the text `@path`;
  the file's contents are not hashed. When the argfile holds the source, `--out-dir` or
  `--emit`, the invocation is not cacheable (those are not seen), but when they are on the
  command line and the argfile holds only other flags (`--cfg`, `-C`, `--extern`), it is
  cached with a key that ignores those flags.

**Impact**: on a hit, the `-Z` printing flags produce empty output, where a miss printed the
report. With an argfile, changing its contents (another `--cfg`, other `-C opt-level`) still
hits and replays the output of the old flags. cargo writes an argfile only when the command
line is too long, and then it holds every argument, so this rarely matters with cargo.

**Recommendation**: change, needs sign-off. Make an invocation uncacheable if any argument
starts with `@`, or if it carries a `-Z` flag that prints to stdout (at least
`-Zprint-type-sizes`, `-Zunpretty`, `-Zprint-mono-items`), in either the glued or the
`-Z <opt>` spelling. Expanding
argfiles as cc mode does and classifying the expanded arguments is an alternative, at the
cost of another quoting format to specify. Compatibility: fewer hits; keys of the invocations
that stay cacheable are unchanged.

### Q-RS-11: Restore writes wherever the blob says

**Current behavior**: `UnpackFiles` joins the stored name onto `out_dir` as it is. An absolute
name replaces `out_dir`, and a name with `/` or `..` leaves it. The mode is applied as
`mode & 07777`, setuid included.

**Impact**: any client of the shared ecd can `PUT o/<k2>`. A planted blob can then write any
file the building user can write, with any permission bits, on the next hit.

**Recommendation**: **ADOPTED (signed off 2026-11-21).** A name that is not one path
component after the `@` rewriting is a malformed record, and the mode is masked to `0777`
(§Output blob).

### Q-RS-12: A proc-macro's `$out` run path changes the key of every crate that uses it

**Current behavior**: an `--extern` file other than a Mach-O `.dylib` is keyed by `InputId`,
its whole contents. On Linux a proc-macro is an ELF `.so` whose `DT_RUNPATH` starts with
`$out/lib` in a Nix build (§Relocatable keys item 8).

**Impact**: the crates that name a proc-macro with `--extern` miss in every new derivation.
Measured on this repository's workspace with another `$out`: `serde` twice and `tokio` twice
(about 12 s of CPU each for tokio), with every crate downstream still hitting, because the
recompiled rmeta is the same.

**Recommendation**: **ADOPTED (signed off 2026-12-24).** `ElfDylibId`, §Relocatable keys
item 8. `rs-schema=10`.

### Q-RS-13: `NIX_RUSTFLAGS` is not in the key

**Current behavior**: nixpkgs' rustc wrapper (`pkgs/build-support/rust/rustc-wrapper`) appends
the words of `$NIX_RUSTFLAGS` to rustc's arguments. With ec in front of that wrapper (cargo's
`RUSTC_WRAPPER` pointing at `rustcwrap`, cargo's `rustc` being the wrapper), ec never sees
those flags. nixpkgs sets `NIX_RUSTFLAGS` to `-g -C strip=none` for `separateDebugInfo`
packages and adds `-C opt-level=0` in the keep-debug-info adapter.

**Impact**: a crate built without debug information can be replayed into a
`separateDebugInfo` build, or one built at `opt-level=0` into an optimised build: the outputs
depend on what is in the cache. A package set that runs ec inside the wrapper, after the
flags are added, is not affected.

**Recommendation**: **ADOPTED (signed off 2026-12-24).** `NIX_RUSTFLAGS=<v>` is a sixth env
field after `CARGO_ENCODED_RUSTFLAGS`, masked like the others (§Request key). `rs-schema=10`.

### Q-RS-14: stderr is held back until rustc exits, which turns off cargo's pipelining

**Current behavior**: on a miss rustc runs with stderr captured, and ec writes the captured
text after rustc exits (§Compile and store). cargo passes `--json=artifacts` and starts a
crate's dependents when rustc reports on stderr that the `.rmeta` is written, before codegen.

**Impact**: on every miss cargo learns of the metadata only when the whole compile is done, so
dependents wait for codegen too. Measured with cargo's timings on cold builds of this
repository's workspace: the library time after the metadata was announced fell from 136–188 s
(no wrapper, or ec without a daemon) to about 3 s, and tokio's metadata arrived at about 8.5 s
of 9 s instead of about 5 s of 10 s. Hits and uncached runs are not affected (a hit restores
every output before writing the stored stderr; an uncached run inherits stderr).

**Recommendation**: **ADOPTED (signed off 2026-12-24).** Forward stderr as it is read, keeping
the captured copy for `e/<k2>` (`ec-dispatch.md` §Run, `TeeStderr`). The bytes written and stored
are unchanged; only when they are written changes. cc mode keeps writing after the compile:
make and ninja do not read the compiler's stderr while it runs.

### Q-RS-15: Crates that link are never cached

**Current behavior**: `links` makes an invocation uncacheable (§Argument classification), so
binaries, tests, build scripts, proc-macros, cdylibs and dylibs run uncached, logged `linked`.
cc mode caches links; rustc mode does not, because a link embeds absolute store paths, among
them the build's own `$out` in RUNPATH.

**Impact**: those crates are compiled in every build. Measured on this repository's workspace
(release, all targets, 64 cores): a warm build still took 45.7 s of the cold build's 76.5 s,
spent in its 73 linking crates (1015 s of CPU, against 3.5 s for the 150 hits). Build scripts
and proc-macros are also on the critical path: nothing that depends on them starts before
they are built.

**Recommendation**: **ADOPTED (signed off 2026-12-25).** Cache them, keyed by what the linker
reads, with the build's output paths as same-width placeholders (§Linking crates). Not on
macOS, where links get a `.dSYM` and an ad-hoc signature, or with split debuginfo, whose files
dep-info does not name. Compatibility: library keys unchanged; links log `cached`,
`compiled`, `failed` or `compiled-unstored` instead of `linked`. Measured on the same
workspace: a warm build took 3.4 s with all 224 crates hits, and so did a build under another
`$out` of the same width; under one of another width the 74 linking crates compiled (42 s).
The 367 files of `target/release` restored under the other `$out` were identical to those of
an uncached build under it.

---

## Open questions

1. Is the `.d` path `out_dir/<crate_name><extra_filename>.d` correct for every cargo version,
   including `--emit=dep-info=<path>`?
2. Should `staticlib` be cached? It is today (Q-RS-5 aside).
3. Does any consumer rely on stderr being replayed byte-exactly when cargo uses
   `--error-format=json` (paths inside the JSON are not masked)?

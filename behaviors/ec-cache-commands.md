# ec cache, slot and stats subcommands

`ec cache …` gives fetchers and build scripts direct access to ecd: plain blobs
(`get`/`put`) and whole directory trees stored as content-addressed file blobs plus a listing
(`get-dir`/`put-dir`). `ec slot <program> …` runs a program while holding an ecd job slot.
`ec stats` prints ecd's figures for a person to read (adopted 2026-12-23, §ec stats). This
document specifies the argv grammar, stdin/stdout/stderr bytes, exit codes, the
directory listing and `b/` blob formats, and the behavior of `get-dir` on a miss or a partial
tree, so that a Rust implementation can be a drop-in replacement. Value compression and the
socket protocol are in `behaviors/ec-cache-client.md`. Slot semantics on the daemon side are
in `behaviors/ecd-slots.md`. Store-hash masking (`MaskHashes`, `ResolveAll`) is in
`behaviors/ec-keys.md`.

Sources: `jig/src/main.cc` (`RunCacheMode`, `RunSlotMode`, `main`), `jig/src/dir_mode.h`,
`jig/src/dir_mode.cc`, `jig/src/cache_client.cc` (`Compress`, `HasMany`, `PutMany`,
`GetMany`), `jig/src/process.cc` (`Slot`, `Run`), `jig/src/store.cc` (`MaskHashes`,
`ResolveAll`), `jig/src/base.cc` (`HashOf`, `ReadFile`, `WriteFile`, `SplitWhitespace`,
`ParseUint`), `jigd/main.go` (request parsing).

Key words MUST, MUST NOT, SHOULD and MAY are as in RFC 2119. Current behavior is normative.
Line numbers refer to `jig/src/dir_mode.cc` unless another file is named.

---

## Dispatch (`main.cc:93-133`)

1. `socket_path = Env("EKACACHE_SOCK", <StateDir>/ekacache/socket)`. `StateDir` is the store dir with
   its last component replaced by `var/nix`, so `/nix/store` → `/nix/var/nix`. This is computed
   for every mode.
2. `mode` = basename of argv[0]. `args` = argv[1..].
3. If `mode == "ec"`:
   - no args → usage text (below) to **stderr**, exit **2**;
   - `args[0]` is `--help` or `-h` → usage to **stdout**, exit **0**;
   - otherwise `mode = args[0]`, `args = args[1..]`. If `mode` contains `/` → launcher mode.
4. The first match wins: `nix-store`, `cache`, `slot`, `stats` (adopted 2026-12-23),
   `gocacheprog`, `rustcwrap`, `reloc-fixup`. Anything else → cc mode with `argv0 = mode`.

`cache`, `slot` and `stats` can therefore also be reached through symlinks of those names.

Usage text (exact; each line ends in `\n`):

```
usage: ec <mode> [args...]   or via a symlink named after the mode
       ec /path/to/<compiler> [args...]   launcher for gcc, clang, rustc or go

  cc c++ <args>         compiler driver + compile cache (any other name too)
  rustcwrap <args>      rustc through the cache
  gocacheprog           GOCACHEPROG server on stdin/stdout
  reloc-fixup <dir>     rewrite store references in an output tree
  nix-store <args>      realise paths over the builder RPC socket
  cache get|put <key> <file>, get-dir|put-dir <key> <dir>
  slot <program> <args> run holding an ecd job slot
  stats                 show ecd's lookups, store and slots

  EKACACHE_SOCK  ecd socket (default <store>/../var/nix/ekacache/socket)
  EKACACHE_LOG, EKACACHE_LOG_ARGS  per-invocation log files
```

---

## `ec cache` (`RunCacheMode`, `main.cc:37-62`)

Grammar: `ec cache <verb> <key> <path>`. Exactly three arguments are required.

| Condition, checked in order | stdout | stderr | Exit |
|---|---|---|---|
| exactly one argument, `--help` or `-h` (adopted 2026-12-31) | usage | — | **0** |
| argument count ≠ 3 (adopted 2026-12-31, Q-DISPATCH-3) | — | usage | **2** |
| verb `put-dir` | — | see §put-dir | `PutDir` |
| verb `get-dir` | — | see §get-dir | `GetDir` |
| verb other than `get` and `put` (adopted 2026-12-31, Q-DISPATCH-3) | — | `ec: cache: unknown verb "<verb>"\n`, then the usage | **2** |
| `Connect(socket)` fails | — | — | **2** |
| verb `put`, file readable, PUT acknowledged | — | — | **0** |
| verb `put`, PUT not acknowledged (adopted Q-CLIENT-2) | — | `ec: cache put <key> failed\n` | **1** |
| verb `put`, file unreadable | — | — | **1** |
| verb `get`, hit, file written | — | — | **0** |
| verb `get`, miss, or write fails | — | — | **1** |

The usage text (adopted 2026-12-31), byte for byte, each line ending in `\n`:

```
usage: ec cache get|put <key> <file>
       ec cache get-dir|put-dir <key> <dir>
```

Verbs are compared exactly and case-sensitively. Before the adoption of Q-DISPATCH-3, a wrong
argument count exited 1 with no message, any verb other than `put`, `put-dir` and `get-dir`
was treated as `get`, and `--help` was a wrong argument count.

- `put`: `PUT <key>` with the file's bytes, unmodified (no masking). The daemon's reply is read
  and, since the adoption of Q-CLIENT-2 (`ec-cache-client.md`), checked.
- `get`: `GET <key>`, then `WriteFile(path, value)` (temp `<dir>/.ekacache<pid>.<name>` + rename,
  mode `0666 & ~umask`). `-` is a file name. stdout is never used.
- stdin is never read. Nothing is printed on any path.
- `<key>` is sent verbatim. No prefix is added, so these keys share the namespace with
  `m/`, `o/`, `b/`, `go/…` (Q-DIR-6).

---

## Directory trees

### Storage layout

| Key | Value (see `ec-cache-client.md` §Value encoding for the wire) |
|---|---|
| `<key>` (caller-chosen, verbatim) | the **listing** text (below) |
| `b/<hash>` | one regular file's **stored** content |

`<hash>` = `HashOf(stored).hex()`: 32 lowercase hex characters, the first 16 bytes of BLAKE3
over the stored bytes, **unframed** (`Hasher::Update`, not `Field`, `base.cc:287`).

**Stored content** (`Stored`, `:71-73`): if the file contains no NUL byte ("text"),
`Store::MaskHashes(data)`, so every `<storedir>/<32-char nix hash>-` becomes `<storedir>/*-`.
This happens in **both** identity modes (Q-DIR-1). Otherwise ("binary") the bytes are stored
unchanged.

**Compression**: neither format is compressed by `dir_mode` itself. Like every ec value, the
listing and each blob go on the wire as `ec-cache-client.md` §Value encoding says: raw on
protocol version 2 (the block store, adopted 2026-12-05), and before it as a 4-byte uncompressed length followed by
one zstd frame produced by `ZSTD_compress(…, level 1)` (`cache_client.cc:285-301`). Keys and
hashes are computed over the uncompressed bytes, so the wire encoding does not affect them.

### Listing format

UTF-8/bytes, one line per entry, each terminated by `\n`. Directories are not listed: they are
implied by paths. Empty directories, directory modes, and special files (fifos, sockets,
devices) are not represented.

| Kind | Line |
|---|---|
| regular file | `f` `0x20` `<mode>` `0x20` `<hash>` `0x09` `<relpath>` `0x0a` |
| symlink | `l` `0x20` `0` `0x20` `<target>` `0x09` `<relpath>` `0x0a` |

- `<mode>` = `st_mode & 0777` in octal, no leading zero (`644`, `755`, `0` for mode 000).
  setuid, setgid and sticky bits are dropped.
- `<target>` = `readlink` of the symlink, verbatim. Store hashes are **not** masked.
- `<relpath>` = `path.lexically_relative(root)`, with no leading `./`.
- No escaping of any field.

Example for a tree with `bin/tool` (0755, binary), `share/a.txt` (0644) and
`lib -> /nix/store/…-x/lib`:

```
f 755 0f3c…(32 hex)	bin/tool
f 644 9a1e…(32 hex)	share/a.txt
l 0 /nix/store/abc…-x/lib	lib
```

**Entry order** is the order of `std::filesystem::recursive_directory_iterator(root)`:
pre-order, with each directory's entries in `readdir` order. It is **not sorted** and depends
on the filesystem (Q-DIR-2). Symlinks to directories are listed as `l` and not descended into.

### `put-dir <key> <dir>` (`PutDir`, `:101-139`)

1. `Connect` fails → exit **2**, before the directory is touched.
2. Walk `recursive_directory_iterator(dir)`, using the throwing overloads (Q-DIR-4). For each
   entry:
   - symlink → append an `l` line;
   - not a regular file → skip;
   - `ReadFile` fails → skip silently (not listed);
   - otherwise `stat()` (return value ignored), `hash = HashOf(Stored(data))`, append an `f`
     line, queue `{b/<hash>, path}` and increment `files`.
   - When 256 entries are queued: Upload (below) and clear the queue.
3. Upload the remainder.
4. `PUT <key>` = listing. An empty tree gives an empty listing, which is still PUT.
5. stderr: `ec: put-dir <key>: <files> files, <uploaded> new\n`. Exit **0**, even if PUTs
   failed.

**Filesystem errors (adopted 2026-12-31, Q-DIR-4).** If, in step 2, `<dir>` cannot be opened
as a directory (missing, not a directory, no permission), a subdirectory cannot be opened or
read, an entry's type cannot be determined, or a symlink cannot be read, `put-dir` stops at
that point:

- stderr: `ec: put-dir <key>: cannot read <path>: <strerror(errno)>\n`, where `<path>` is
  `<dir>` as given for the root, and otherwise the walked path (`<dir>/<relpath>`, joined as
  the walk joins it) of the directory or entry that failed;
- no further blobs are uploaded and the listing is **not PUT**. Blobs uploaded by earlier
  batches stay in the store (they are content-addressed and harmless);
- the summary line of step 5 is not printed;
- exit **1**.

Files that cannot be read are still skipped silently (step 2), and other entries that are
neither symlinks nor regular files are still skipped. The connection is made first, so a
missing daemon is still exit 2 before the directory is touched.

**Upload(batch)** (`:79-97`): one pipelined `HAS b/<hash>` per queued entry, and ecd answers
`1` or `0` per line. For each entry whose answer is not `1`, the file is **read again** and
`Stored()` is applied (Q-DIR-3). All of those are sent in one pipelined `PutMany`. Duplicate
hashes within one batch are uploaded twice and counted twice in `new`. Unreadable-on-second-
read files are skipped without affecting the listing.

### `get-dir <key> <dir>` (`GetDir`, `:141-194`)

1. `Connect` fails → exit **2**.
2. `GET <key>` misses → exit **1**. Nothing is printed and nothing is created.
3. **Parse** (`ParseListing`, `:45-61`): split the listing on `\n`, dropping empty lines. For
   each line: `tab` = first `\t`. `head = SplitWhitespace(line[0:tab])` (separators space,
   tab, `\n`). A line with no tab, or with a `head` of other than 3 fields, is **skipped**.
   Otherwise:
   - `kind` = the first byte of field 1;
   - `mode` = `ParseUint(field 2, octal)`, else `0644`;
   - `ref` = field 3;
   - `rel` = everything after the first tab.

   **Listing paths (adopted 2026-12-31, Q-DIR-5).** Before anything is created, the `rel` of
   every `l` and `f` entry is checked, in listing order (entries of other kinds are discarded
   in step 5 and not checked). An entry is **unsafe** if:
   - its `rel`, split on `/`, has a component that is empty, `.` or `..`. This covers an
     empty `rel`, an absolute `rel` (leading `/`), a trailing `/` and `//`; or
   - its `rel` contains a NUL byte; or
   - a proper prefix of its `rel` that ends just before a `/` is the `rel` of an `l` entry
     anywhere in the listing, so writing it would go through a symlink the listing itself
     creates (an `l` entry `x` and an `f` entry `x/passwd`). An `f` entry with the same `rel` as an `l`
     entry is not unsafe: the file replaces the symlink (`WriteFile` renames over it).

   If any entry is unsafe, `get-dir` writes
   `ec: get-dir <key>: unsafe path in listing: <rel>\n` to stderr, with the `rel` of the first
   unsafe entry in listing order, verbatim, and exits **1**. Nothing is created or removed,
   not even `<dir>`, no blob is fetched, and the summary line of step 7 is not printed.
   Symlinks already in `<dir>` before the run (not created by the listing) are followed as
   before.
4. **Symlinks first**: for every `l` entry in listing order: `create_directories(parent)`,
   `remove(dest)` (a file, symlink or empty directory), `create_symlink(ref, dest)`. All errors
   are ignored. `dest` is recorded as written, even if creation failed.
5. Entries whose kind is neither `l` nor `f` are discarded.
6. **Files** in batches of 256, in listing order: one pipelined `GetMany(b/<ref> …)`. For each
   entry: `create_directories(parent)`. If the blob is missing or `WriteFile(dest,
   Restored(blob))` fails, increment `missing`. Otherwise record `dest` and
   `chmod(dest, mode)`, ignoring the result. All 12 low bits are applied as parsed, not masked
   to 0777.
   **Restored** (`:74-76`): a blob with no NUL byte goes through `Store::ResolveAll`. In
   content mode that maps `<storedir>/*-name` back to this build's `$EKACACHE_STORE_ROOTS`/`$out`.
   In path mode nothing is mapped back (Q-DIR-1). Binary blobs are restored unchanged.
7. stderr: `ec: get-dir <key>: <number of f entries> files, <missing> missing\n`. This is
   always printed once the listing was found and passed the path check of step 3.
8. If `missing != 0`: **remove every recorded path** (symlinks and files written by this run),
   then exit **1**. Directories created along the way are left behind. A pre-existing file that
   was overwritten is deleted, not restored. Files in `dir` that are not in the listing are
   never touched.
9. Otherwise exit **0**.

The rollback in step 8 exists because blobs are evicted independently of listings: a partial
tree must not pass for a warm one. A connection failure mid-way makes every remaining
`GetMany` answer a miss, so it also rolls back.

An empty listing creates nothing (not even `dir`), prints `… 0 files, 0 missing` and exits 0.

---

## `ec slot <program> [args…]` (`RunSlotMode`, `main.cc:66-74`)

| Condition | stderr | Exit |
|---|---|---|
| no program | `usage: ec slot <program> [args...]\n` | **2** |
| the program cannot be executed (adopted 2026-12-31, Q-DISPATCH-5) | `ec: cannot execute <program>: <strerror(errno)>\n` | **127** |
| `fork` fails (adopted 2026-12-31, Q-DISPATCH-4) | `ec: fork failed\n` | **127** |
| otherwise | the program's own | the program's status |

1. `Slot(cache, socket_path)`: no-op if `$EKACACHE_SLOT` is non-empty. Otherwise connect (no daemon
   → run without a slot), send `SLOT <$NIX_BUILD_TOP or "-">`, block until `OK`, and set
   `EKACACHE_SLOT=1` for the child.
2. `Run(program, args, kInherit)`: `fork` + `execvp` (PATH search), with stdin, stdout and
   stderr inherited. If exec fails the child exits **127 with no message**. Death by signal N
   gives `128+N`. **Adopted (2026-12-31):** a failed exec prints
   `ec: cannot execute <program>: <strerror(errno)>\n` on stderr, with `<program>` as given,
   and a failed `fork` prints `ec: fork failed\n`; both still exit 127 (`ec-dispatch.md` §Run,
   Q-DISPATCH-4, Q-DISPATCH-5).
3. The Slot destructor sends `DONE <build>`, waits for the reply, and unsets `EKACACHE_SLOT`.

---

## `ec stats [--admin <ip:port>]` (adopted 2026-12-23)

Prints ecd's figures for a person to read. They come from the admin endpoint's `/metrics` page
([ecd-remote.md §Metrics](ecd-remote.md#metrics)) when ec finds an admin address, and from the
socket's `STATS` line ([ecd-protocol.md §STATS](ecd-protocol.md#stats)) otherwise. The socket
needs no `admin_listen`, but it has fewer figures and, on Linux, answers only the peers that
[ecd-daemon.md §Peer authentication](ecd-daemon.md#peer-authentication) accepts. The admin
endpoint answers anyone who can reach it. `ec stats` never stores, fetches or takes a slot,
and it never reads stdin.

### Grammar

| argv after `stats` | Behavior | Exit |
|---|---|---|
| none | §Admin address, then §Reading /metrics or §Reading STATS | 0 or 1 |
| `--admin <addr>` | `<addr>` is the admin address. It must parse as `ip:port`, as `admin_listen` does (an IPv4 address, or an IPv6 address in brackets, then `:` and a port). Otherwise ec prints `ec: stats: bad address "<addr>": want ip:port` on stderr | 2 |
| exactly `--help` or exactly `-h` | the usage text on stdout | 0 |
| anything else | the usage text on stderr | 2 |

The usage text, which ends with one `\n`:

```
usage: ec stats [--admin <ip:port>]
```

### Admin address

Without `--admin`, ec takes the top-level `admin_listen` field of ecd's config file:

1. the file `EKACACHED_CONFIG` names, when the variable is set and non-empty;
2. otherwise, when `EKACACHE_SOCK` is unset, `/etc/ekacache/ecd.json`, where the NixOS module
   links the default daemon's config;
3. otherwise none: `EKACACHE_SOCK` names another daemon, whose config ec does not know, so
   there is no address.

Nothing else in the file is checked.

| The file | Result |
|---|---|
| does not exist, or is a JSON object without `admin_listen`, or with `admin_listen` null | no address; nothing printed |
| cannot be read for another reason, is not a JSON object, or has an `admin_listen` that is not a string that parses as `ip:port` | `ec: stats: <path>: no usable admin_listen` on stderr; no address |
| has a valid `admin_listen` | that address |

An unspecified IP (`0.0.0.0` or `::`, which is what a listener bound to every interface has)
is replaced by the loopback address of the same family (`127.0.0.1` or `::1`), keeping the
port. This applies to `--admin` as well.

### Reading /metrics

1. Connect over TCP, waiting at most 2 s.
2. Send `GET /metrics HTTP/1.1\r\nHost: <ip:port>\r\nConnection: close\r\n\r\n`.
3. Read until the server closes the connection. Each read waits at most 5 s, and at most
   16 MiB are kept.
4. The reply's first line, up to the first `\r\n`, must start with `HTTP/1.`, a digit and
   ` 200 `. The body is everything after the first `\r\n\r\n`, or empty if there is none.
5. Parse each body line as a sample in the format ecd writes: `<name>` or
   `<name>{<label>="<value>",…}`, then a space, then a value made of an optional `-`, digits
   and an optional fractional part, which is dropped. In label values, `\\`, `\"` and `\n` are
   unescaped. `#` lines and lines that do not parse are skipped.
6. The page must have an `ekacache_build_info` sample.

If any step fails, ec prints `ec: stats: http://<ip:port>/metrics: <reason>; asking the
socket` on stderr and continues with §Reading STATS. `<reason>` is the I/O error's text, the
reply's first line (step 4; `empty reply` when nothing came), `reply too large` (step 3) or
`not an ecd metrics page` (step 6).

### Reading STATS

ec connects to the socket and negotiates the protocol version as the cache client does
([ec-cache-client.md §Version negotiation](ec-cache-client.md#version-negotiation-adopted-change-rust-only)),
then sends `STATS\n` and reads one line.

| Case | stderr | Exit |
|---|---|---|
| the connect fails | `ec: stats: cannot connect to <socket>` | 1 |
| ecd closes the connection before sending a whole line, as the peer check does on Linux | `ec: stats: <socket> hung up; on Linux, run as root or as ecd's user` | 1 |
| the line, split on single spaces, lacks one of the ten base fields as `<name>=<integer>` | `ec: stats: <socket>: bad reply` | 1 |

(Adopted 2026-12-27.) The query fields (`<tool>_<outcome>`, [ecd-protocol.md
§STATS](ecd-protocol.md#stats)) are taken when present as `<name>=<integer>`; one that is
missing or not an integer counts as 0. So are the time-saved fields (adopted 2026-12-28,
`cc_*` and `rustc_*` of `timed`, `saved_cpu_us` and `saved_wall_us`). Other fields, such as
the `up_*` ones, are ignored.

### Output

On success ec writes the report to stdout and exits 0, even after a warning about `/metrics`.

- Counts are decimal integers. A byte figure below 1 KiB is `<n> B`. A larger one is given in
  the largest unit, of `KiB`, `MiB`, `GiB` and `TiB`, that does not exceed it, with one decimal
  place, rounded half up (`1.0 KiB`, `8.2 GiB`). A percentage has one decimal place, rounded
  the same way.
- `<rate>` is `100 × min(hits, gets) / gets`; the `min` is needed because STATS is not a
  snapshot (Q-PROTO-10). When `gets` is 0, ` (<rate>%)` is left out.
- `Live` is `<live> of <bytes> (<share>%)`, where `<share>` is `100 × min(live, bytes) / bytes`,
  left out (with its space and parentheses) when bytes is 0. Pack bytes also hold record framing
  and entries since replaced or dropped, which are freed only when their pack is evicted.
- In `<n> <noun>`, the noun takes a plural `s` unless `<n>` is 1: `1 pack`, `2 packs`.
- A section line is two spaces, then the label with its colon padded to 14 columns, then the
  value. A top line is the label with its colon padded to 10 columns, then the value.

From STATS:

```
ecd at <socket>

Lookups:  <gets> gets, <hits> hits (<rate>%), <puts> puts
Slots:    <slots> in use, <waiting> waiting

Queries:
  C/C++:        <queries> quer(y|ies), <hits> hit(s) (<pct>%)
                <misses> miss(es): <n> new-key, <n> inputs-changed, <n> object-gone
                saved <cpu> CPU, <wall> wall over <timed> timed hit(s)
  Rust:         …
  Go:           …

Store:
  Entries:      <keys> in <packs> pack(s)
  On disk:      <bytes>
  Live:         <live> of <bytes> (<share>%)
```

From `/metrics`, for a local ecd with a cold tier:

```
ecd <version> at <ip:port>, up <uptime>

Lookups:  <gets> gets, <hits> hits (<rate>%), <puts> puts
Slots:    <slots> of <limit> in use, <waiting> waiting

Queries:
  …as from STATS

Store:
  Entries:      <keys> in <packs> pack(s)
  Main tier:    <bytes> of <budget> (<pct>%)
  Cold tier:    <bytes>, unbounded
  Live:         <live> of <bytes> (<share>%)
  Write queue:  empty
  Duplicates:   <n> dropped
  Errors:       none
```

- In the header, `<version>` is the `version` label of `ekacache_build_info` and `<ip:port>`
  is the address ec connected to. `<uptime>` is the current unix time minus
  `ekacache_start_time_seconds`, in at most two units: `<d>d <h>h`, `<h>h <m>m`, `<m>m <s>s`
  or `<s>s`. A negative difference is `0s`. The header ends with `, draining` when
  `ekacache_draining` is 1.
- `Lookups` and `Slots` come from the `ekacache_local_*` samples. They are printed, after a
  blank line, only when the page has `ekacache_local_gets_total`, and so is the `Queries`
  section, from the `ekacache_local_queries_total` samples.
- There is one store section for each role among the `role` labels of `ekacache_store_keys`:
  `local` first, titled `Store:`, then `central`, titled `Central store:`. A blank line comes
  before each section.
  - There is one tier line per `ekacache_store_bytes` sample of the role, ordered by tier
    number. Tier 0 is `Main tier`, tier 1 is `Cold tier` and any tier n is `Tier n`. If the
    tier's `ekacache_store_budget_bytes` is above 0, the line is `<bytes> of <budget>
    (<pct>%)`, where `<pct>` is `100 × bytes / budget`. Otherwise it is `<bytes>, unbounded`.
  - `Live` is `ekacache_store_live_bytes` of the sum of the tiers' bytes.
  - `Write queue` appears for `local` only. It is `empty` when `ekacache_store_queue_puts` is
    0, and otherwise `<n> write(s), <queue_bytes> (<queue_memory_bytes> in memory)`.
  - `Duplicates` appears for `local` only: `ekacache_store_puts_dropped_total`.
  - `Errors` is `none`, or the non-zero ones, in this order and joined by `, `, of
    `<n> checksum error(s)` (`ekacache_store_crc_errors_total`), `<n> dangling lookup(s)`
    (`ekacache_store_dangling_total`), `<n> verify error(s)`
    (`ekacache_store_verify_errors_total`) and `<n> failed write(s)`
    (`ekacache_store_queue_failed_total`).
- A sample the page does not have counts as 0.

The `Queries` section (adopted 2026-12-27) comes after a blank line, from the STATS query
fields or the `ekacache_local_queries_total` samples ([ecd-protocol.md §Query
outcomes](ecd-protocol.md#query-outcomes-adopted-2026-12-27)). A negative count counts as 0.

- A tool's queries are the sum of its four counts. The tools are `cc` (`C/C++`), `rustc`
  (`Rust`) and `go` (`Go`), in that order. Only tools with at least one query get a line.
  If no tool has one, the section is the single top line `Queries:  none`.
- Otherwise the section starts with `Queries:`, then each tool's line, whose value is
  `<queries> <noun>, <hits> hit(s) (<pct>%)`. `<noun>` is `query` when there is one and
  `queries` otherwise. `<pct>` is `100 × hits / queries`.
- When `<misses>` (queries minus hits) is above 0, a second line follows: 16 spaces, then
  `<misses> miss` (`misses` unless it is 1), `: `, and the non-zero ones, in this order and
  joined by `, `, of `<n> new-key`, `<n> inputs-changed` and `<n> object-gone`. These are
  the miss reasons as the per-compile log spells them.
- (Adopted 2026-12-28.) For `cc` and `rustc`, when `<timed>` is above 0, a last line
  follows: 16 spaces, then `saved <cpu> CPU, <wall> wall over <timed> timed hit(s)`
  ([ecd-protocol.md §Time saved](ecd-protocol.md#time-saved-adopted-2026-12-28)). From
  STATS, `<timed>` is `<tool>_timed`, and `<cpu>` and `<wall>` are `<tool>_saved_cpu_us`
  and `<tool>_saved_wall_us` in whole seconds (rounded down). From `/metrics` they are
  `ekacache_local_timed_hits_total`, and the whole seconds of
  `ekacache_local_saved_cpu_seconds_total` and `ekacache_local_saved_wall_seconds_total`,
  each with the label `tool`. A duration is written as the uptime is: `<d>d <h>h`,
  `<h>h <m>m`, `<m>m <s>s` or `<s>s`.

---

## Quirks

### Q-DIR-1: Text blobs are always hash-masked, but only resolved in content mode

**Current behavior**: `Stored` calls `MaskHashes` unconditionally. `Restored` calls
`ResolveAll`, whose mapping table is empty unless `EKACACHE_STORE_IDENTITY=content`.

**Impact**: in path mode, `put-dir`/`get-dir` of a text file containing store paths returns
`/nix/store/*-name/…`. The round trip is lossy. In content mode, a masked root the build lacks
also stays `*-name`. Detection of "text" (no NUL) also catches binary formats without NULs.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** See `ec-keys.md` Q-KEY-1: in path mode `put-dir` stores text files unmasked and `get-dir` writes them back unchanged; content mode is unchanged.

### Q-DIR-2: Listing order is filesystem order

**Current behavior**: entries are listed in `readdir` order.

**Impact**: the same tree can produce different listing bytes on different filesystems or
runs. Nothing hashes the listing, so it only affects byte-for-byte comparison of stored
listings.

**Recommendation**: keep as-is for compatibility. A Rust port MAY sort, because listing bytes
are never keyed. That needs sign-off.

### Q-DIR-3: Blobs are read twice (TOCTOU)

**Current behavior**: the hash in the listing comes from the first read. The uploaded blob
comes from a second read in `Upload`.

**Impact**: a file modified during `put-dir` is stored under a hash that does not match its
content.

**Recommendation**: keep as-is. Inputs are expected to be quiescent.

### Q-DIR-4: Filesystem errors during `put-dir` abort the process

**Current behavior**: `recursive_directory_iterator(root)`, `read_symlink`, `is_symlink` and
`is_regular_file` use the throwing overloads in a `-fno-exceptions` build. A missing `<dir>`,
or an unreadable subdirectory, terminates the process (SIGABRT, with the C++ runtime's
"terminate called…" message) after it has connected and possibly uploaded blobs, but before
the listing is PUT.

**Impact**: the exit status is 134 from a shell. There is no ec message.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** `put-dir` prints
`ec: put-dir <key>: cannot read <path>: <strerror(errno)>\n`, exits 1, and never PUTs the
listing (§put-dir, Filesystem errors).

### Q-DIR-5: Listings are trusted, with no path sanitising

**Current behavior**: `rel` may be absolute or contain `..` (`root / rel` with an absolute
`rel` discards `root`). Symlinks are created before files, so an `f` entry under an `l` path
writes through the symlink.

**Impact**: anyone who can write ecd entries can make `get-dir` write anywhere the caller can.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** The whole listing is checked before
anything is written. A `rel` that is absolute, has an empty, `.` or `..` component, contains
a NUL, or lies below another `l` entry's `rel` makes `get-dir` print
`ec: get-dir <key>: unsafe path in listing: <rel>\n` (the first such entry) and exit 1
without creating anything (§get-dir step 3, Listing paths). Listings that `put-dir` writes
never contain such paths.

### Q-DIR-6: `ec cache` corner cases

**Current behavior**:
- a wrong argument count exits 1 with no message (superseded by adopted Q-DISPATCH-3,
  2026-12-31: usage, exit 2);
- any verb other than `put`, `put-dir` and `get-dir` (including typos) behaves as `get`
  (superseded by adopted Q-DISPATCH-3: `ec: cache: unknown verb …`, exit 2);
- `put` exits 0 even if the daemon dropped the PUT (superseded by adopted Q-CLIENT-2: exit 1);
- keys are not prefixed. ecd splits request lines with `strings.Fields`, so a key containing
  whitespace makes ecd hang up, which ec reports as a miss or an ignored put;
- symlink targets containing whitespace produce a listing line that `get-dir` skips.

**Impact**: silent failures, and possible collisions with internal key spaces.

**Recommendation**: keep as-is for the bullets that are not superseded.

### Q-DIR-7: `ec slot` exec failure is silent

**Current behavior**: an unknown program exits 127 with nothing on stderr (`process.cc:522-523`).

**Impact**: confusing diagnostics.

**Recommendation**: superseded by `ec-dispatch.md` Q-DISPATCH-5, **ADOPTED (signed off
2026-12-31)**: the exit status stays 127, and `ec: cannot execute <program>: <strerror>\n` is
printed on stderr (§ec slot).

---

## Open questions

1. Which callers use `put-dir`/`get-dir` (the header mentions `nix/fetch.nix` goModules), and
   in which identity mode? This decides Q-DIR-1.
2. Should empty directories and directory modes be preserved? They are lost today.
3. Is the 2 GiB receive limit (`kMaxObjectSize`) and the 32-bit length header acceptable for
   single files in a tree? Larger files fail to round-trip.

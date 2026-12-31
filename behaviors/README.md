# ec / ecd behaviour specification

These documents specify what ec and ecd do. They were written from the C++ jig (`jig/src`) and
Go jigd (`jigd/`) that ec and ecd were ported from, and the Rust port reproduces that behaviour
except for the adopted changes below. Interleavings and safety arguments are modelled in
[`../spec/`](../spec/README.md) (Quint).

## Compatibility contract

Interoperability with jig deployments is not a goal any more (2026-11-19): the external names
changed (see the first adopted row), and `legacy/` was removed. Within ekacache, unless a change
below is explicitly signed off, the behaviour MUST stay as specified:

- **Wire:** the ec↔ecd line protocol, including value headers and zstd framing, the
  GOCACHEPROG JSON stream, and the builder-rpc-v0 / worker-protocol bytes;
- **Keys:** every k1/k2/blob key bit for bit, so existing caches stay valid;
- **On disk:** ecd pack and hint files, directory layout and file names, so ecd opens an
  existing store;
- **Observable:** stdout/stderr bytes, exit codes and environment variables.

Current behaviour is normative, quirks included. Each doc ends with a **Quirks** section. Every
quirk is `### Q-<AREA>-<n>`, with **Current behavior** / **Impact** / **Recommendation**. A
recommendation of "change, needs sign-off" is a proposal, not part of the contract, until it is
adopted below.

Conventions: MUST/SHOULD/MAY follow RFC 2119; `file:line` cites the C++/Go source at commit
`4cfc796` (`jig/src/x.cc` and `jigd/x.go`; the last commit with them under `legacy/` is
`86ea083`); byte layouts are tables. Where a "Current behavior" names jig or jigd, it describes
that source; ec and ecd behave the same.

## Documents

| Doc | Covers | Quirks |
|---|---|---|
| **ecd** | | |
| [ecd-daemon.md](ecd-daemon.md) | CLI, socket creation, peer authentication, signals, logging, slot limit | Q-DAEMON-1..13 |
| [ecd-protocol.md](ecd-protocol.md) | line protocol: GET HAS PUT IDS SLOT DONE STATS, framing, hang-up rules | Q-PROTO-1..12 |
| [ecd-store.md](ecd-store.md) | bitcask packs and hints, index, tiers, budgets, demotion, eviction, recovery | Q-STORE-1..16 |
| [ecd-identities.md](ecd-identities.md) | IDS: store-file identities and the memo | Q-ID-1..7 |
| [ecd-slots.md](ecd-slots.md) | host-wide compile slots, fairness, hang-up release | Q-SLOT-1..5 |
| [ecd-remote.md](ecd-remote.md) | `EKACACHED_CONFIG`, the TCP+TLS listener, the network protocol, identities and namespaces, the central store, purges, upstream, local sockets and namespaces | Q-REMOTE-1..6 |
| **ec** | | |
| [ec-dispatch.md](ec-dispatch.md) | mode selection (argv[0]/argv[1], launcher), usage, process spawning, exit status | Q-DISPATCH-1..8 |
| [ec-keys.md](ec-keys.md) | Hasher framing, key prefixes, store masking, identities, manifests, test vectors | Q-KEY-1..13 |
| [ec-cache-client.md](ec-cache-client.md) | the client side of the ecd protocol, value encoding, slots | Q-CLIENT-1..9 |
| [ec-cc-mode.md](ec-cc-mode.md) | C/C++ compile and link caching | Q-CC-1..17 |
| [ec-rustc-mode.md](ec-rustc-mode.md) | rustc caching (`rustcwrap`, launcher) | Q-RS-1..14 |
| [ec-gocacheprog.md](ec-gocacheprog.md) | GOCACHEPROG over ecd | Q-GO-1..8 |
| [ec-cache-commands.md](ec-cache-commands.md) | `ec cache put/get/put-dir/get-dir`, `ec slot`, directory blobs | Q-DIR-1..7 |
| [ec-nix-store.md](ec-nix-store.md) | `ec nix-store`: builder-rpc-v0 client, offline store, derivations | Q-NIX-1..17 |
| [ec-driver-policy.md](ec-driver-policy.md) | the compiler driver policy (`ekacache.json`, rpaths, runtimes) | Q-DRV-1..17 |
| [ec-reloc-fixup.md](ec-reloc-fixup.md) | `reloc-fixup`: ELF/Mach-O RUNPATH and install-name rewriting | Q-FIX-1..18 |
| [environment.md](environment.md) | every environment variable read by ec or ecd | Q-ENV-1..8 |
| [ecosystems.md](ecosystems.md) | informative: other toolchains (JVM, Fortran, CUDA, GHC, OCaml, cgo, …) and how they interact with ec | — |

## Adopted changes (signed off 2026-11-17)

The Rust port MUST implement these instead of the current behaviour:

| Change | Specified in | Compatibility |
|---|---|---|
| ekacache names (2026-11-19): `EKACACHE_*`/`EKACACHED_*` for `JIG_*`/`JIGD_*` (`EKACACHE_STORE_DIR` at build time too), socket `/nix/var/nix/ekacache/socket`, packs `$XDG_CACHE_HOME/ekacache/packs`, `etc/ekacache.json`, temp names `.ekacache<pid>…` and `ekacache<pid>.i`, messages and usage `ec: …`/`ec <mode>: …`/`ecd: …`; `ec` is the only self name (no `jig`) | every doc | none with jig: a jig fleet, store, socket or patched clang (`EKACACHE_ABSENT_LOG`) must be moved over |
| Value header is defined as little-endian u32 (Q-CLIENT-1) | ec-cache-client.md | byte-identical on all supported hosts |
| Hint entries sorted by record offset; readers accept any order (Q-STORE-1) | ecd-store.md | none since the 2026-12-01 format change (Q-STORE-6) |
| `HELLO <maxver>` / `OK <ver>` version negotiation; version 0 = today's protocol (new) | ecd-protocol.md §HELLO, ec-cache-client.md §Version negotiation | old clients unaffected; a new client falls back on an old daemon |
| Real JSON parser and serializer, strict base64, for gocacheprog (Q-GO-1, -3, -4) | ec-gocacheprog.md §Adopted: JSON handling | identical for Go's output |
| PUT replies checked; DONE sent after the PUTs, in cc and rustc modes (Q-CLIENT-2, Q-CC-2) | ec-cache-client.md, ec-cc-mode.md | ecd unchanged |
| Path mode hands back unmasked text: replayed depfiles and get-dir files (Q-KEY-1, Q-CC-7, Q-DIR-1) | ec-keys.md | cc keys unchanged; path-mode `b/` blobs with store paths miss once |
| Resource-exhaustion compile failures are not cached (Q-CC-5) | ec-cc-mode.md | keys unchanged |
| rustc tracks `# env-dep` in the manifest, `rs-schema=8` (Q-RS-3) | ec-rustc-mode.md | rustc entries start cold |
| rustc splits `--crate-type` on `,` for the link check (Q-RS-5) | ec-rustc-mode.md | keys unchanged |
| An unreadable input makes the invocation uncached (Q-KEY-3) | ec-keys.md | k2 unchanged for stored entries |
| A queued SLOT waiter whose peer hangs up is dequeued (Q-SLOT-1) | ecd-slots.md; `spec/slots.qnt` `CANCEL_ABANDONED` | wire unchanged |
| Empty packs deleted at open and close; demoter kicked at startup (Q-STORE-2, Q-STORE-5) | ecd-store.md; `spec/store.qnt` `DROP_EMPTY_PACKS`, `KICK_AT_START` | file formats unchanged |
| fsync on seal and on demotion, not per PUT (Q-STORE-7) | ecd-store.md; `spec/store.qnt` `FSYNC_ON_SEAL` | file formats unchanged |
| Uncacheable: side-output flags (`--coverage`, `-gsplit-dwarf`, `-MJ`, …), hidden-input flags (`-fprofile-use`, `-fplugin=`, `-specs=`), C++20 module flags, `.incbin` in assembler sources, other toolchains' temp-dir compiles (Q-CC-12..16) | ec-cc-mode.md §Additional uncacheable cases | fewer hits; no key changes |
| Strict `EKACACHED_SIZE` / `EKACACHED_COLD_SIZE` with M/G/T suffixes; invalid values exit 2; budgets logged (Q-DAEMON-1, Q-ENV-3) | ecd-daemon.md | `+N`, negatives and junk now refused |
| IDS opens with `O_NONBLOCK` (2026-11-21): a FIFO with no writer no longer blocks a worker forever; it gets `""` like other non-regular files (Q-ID-6) | ecd-identities.md §Algorithm, Q-ID-6 | identities unchanged |
| rustc restore confined to `--out-dir` (2026-11-21): a blob record whose name (after `@` rewriting) is empty, `.`, `..` or has `/`/NUL is malformed; mode masked to `0777` (Q-RS-11) | ec-rustc-mode.md §Output blob, Q-RS-11 | none for blobs ec stores; planted blobs miss and recompile |
| rustc hit fetches `o/<k2>` and `e/<k2>` pipelined in one round trip (2026-11-21) | ec-rustc-mode.md §Lookup | ecd unchanged; `GET e/` also sent on a miss |
| gocacheprog: a bad `put` line with integer `BodySize > 0` consumes its body line before the `Err` reply (2026-11-21) | ec-gocacheprog.md §Adopted: JSON handling | identical for Go's output |

## Adopted changes (signed off 2026-11-30)

The networked ecd (decisions D1 to D7 in `implementation/14-ecd-remote.md`). Sections of
R3a (§Upstream) was adopted with the go-ahead for R3 on the same day; R3b (§Read-ahead) and R2
(§Central store) on 2026-12-01; R4 (§Operations) on 2026-12-02.

| Change | Specified in | Compatibility |
|---|---|---|
| `EKACACHED_CONFIG` JSON config; `ecd` with no argument runs the central role only when the config has a listener | ecd-remote.md §Command line and environment, §The config file | without the variable nothing changes; `ecd` with no argument and no config still prints the usage and exits 2 |
| Network listeners: TCP + TLS 1.3 with ALPN `ekacache/1`, the network protocol at version 1 (`HELLO`/`OK 1`, AUTH, `ERR` replies, PING), identities with mTLS or bearer tokens, namespaces, the sharded central store | ecd-remote.md | new; the Unix socket's protocol and its highest version (1) are unchanged |
| Network hardening: handshake, idle and I/O timeouts, connection caps, `max_put_memory` (Q-PROTO-9 for network listeners only) | ecd-remote.md §Limits and timeouts | Unix socket unchanged |
| Accept errors are retried with backoff and logged, on every listener (Q-DAEMON-5) | ecd-remote.md §Accept errors, ecd-daemon.md Q-DAEMON-5 | `EMFILE` no longer stops the daemon; one new log line |
| IDS hashes the file while streaming instead of reading it into memory (Q-ID-2) | ecd-identities.md §Algorithm, Q-ID-2 | identities unchanged |
| SIGHUP reloads the identities when `EKACACHED_CONFIG` is set and has a listener | ecd-remote.md §Signals | without the variable SIGHUP still terminates |
| Upstream (R3a): local misses read through to central servers, local PUTs uploaded in the background, breaker, rendezvous hashing; seven `up_*` STATS fields | ecd-remote.md §Upstream | only with `upstream` configured; ec sees local replies |
| Read-ahead (R3b, 2026-12-01): the GET or HAS misses already pipelined behind a local miss go upstream as one pipelined batch per server; no in-process upstream | ecd-remote.md §Read-ahead, §One host as both | only with `upstream` configured; replies and their order unchanged |
| Record checksums and unlocked writes (R2, 2026-12-01; Q-STORE-6, Q-STORE-16): every record has a CRC32C, write time and writer; PUT bodies written outside the store lock with deferred seals; scans skip torn records; GET checks the CRC while streaming; `crc_errors` in the central STATS | ecd-store.md §Pack file format, §Put, §Integrity; ecd-remote.md §Central store; `spec/store.qnt` | local and central stores alike; packs of the old format are not readable: empty the store directory |
| Admin purge verbs (`PURGE NS`, `PURGE WRITER`, `CUTOFF`) and the `PURGES` file (R2, 2026-12-01) | ecd-remote.md §Purges | central role only |
| Admin HTTP endpoint (`admin_listen`: `/metrics`, `/healthz`, `/readyz`) (R4, 2026-12-02) | ecd-remote.md §Admin endpoint, §Metrics | only with `admin_listen` configured |
| Per-identity rate limits (`requests_per_second`, `bytes_per_second`, `throttle_max_ms`): throttle, then `ERR busy` (R4, 2026-12-02) | ecd-remote.md §Rate limits | only for identities with a rate |
| Graceful drain on SIGINT/SIGTERM (`drain_timeout_ms`), including the upload queue (R4, 2026-12-02) | ecd-remote.md §Drain, ecd-daemon.md §Signals and shutdown | only with `EKACACHED_CONFIG`; without it shutdown is unchanged |
| SIGHUP also reloads TLS files and `limits` (R4, 2026-12-02) | ecd-remote.md §Reload | the "need a restart" log line is reworded |

## Adopted changes (signed off 2026-12-04)

| Change | Specified in | Compatibility |
|---|---|---|
| IDS answers a memoised path under a trusted (root-owned, read-only) store root after one `lstat` per root, without walking or opening it again (Q-ID-7) | ecd-identities.md §Trusted store roots, Q-ID-7 | identities unchanged; Q-ID-3 no longer applies under trusted roots |

## Adopted changes (signed off 2026-12-05)

The content-addressed block store (decisions B-D1 to B-D13 in
`implementation/15-block-store.md`).

| Change | Specified in | Compatibility |
|---|---|---|
| Unix socket protocol version 2: values are sent raw; on versions 0 and 1 ecd decodes framed PUTs and frames GET replies (`bad value` hang-up), and ec frames on a version-1 connection | ecd-protocol.md §HELLO, §GET, §PUT; ec-cache-client.md §Version negotiation, §Value encoding, Q-CLIENT-5 | ec and ecd from either side interoperate; keys unchanged |
| Values over 2 047 bytes stored as recipes over content-addressed blocks (BLAKE3-256, content-defined 4 KiB average, zstd level 1 per block) written in spans; value records `EKV1`; hints with an `EKH2` header; block index, dangling recipes, block recency | ecd-store.md §Cutting blocks, §Pack file format, §Hint file format, §Put, §Get, §Integrity, §load, §moveDown; `spec/blocks.qnt` | packs of the 2026-12-01 format are removed at load (§Old packs) |
| Central shards pool blocks per shard across namespaces; network bodies are framed values decoded by the server and encoded by builders (`ERR badvalue`); block metrics | ecd-remote.md §Central store layout, §Bodies, §Local GET, §Write-behind, §Metrics | network wire unchanged |

## Adopted changes (signed off 2026-12-08)

| Change | Specified in | Compatibility |
|---|---|---|
| The PUTs of a cc or rustc store are pipelined in one `PutMany`, same order, every reply checked (ADOPTED Q-CLIENT-2 unchanged) | ec-cc-mode.md §Pipelined PUTs, ec-rustc-mode.md §Compile and store | ecd unchanged; one round trip per store instead of one per PUT; keys and stored values unchanged |
| A compressed block is checked when it is written: `putBlocks` decodes each new frame and compares it with the block, storing the block raw if it does not match (logged, `verify_errors`), and the record is built from bytes with the checked CRC. Framed GETs send stored frames without decoding them; raw GETs still decode and check the length | ecd-store.md §Put, §In-memory state, §Integrity; ecd-remote.md §Metrics | pack format unchanged. Blocks written before it were not checked at PUT: a framed GET sends them unchecked, and a receiver that cannot decode one treats it as a miss (`bad value`, ec-cache-client.md §GET) |
| The local daemon answers a PUT once its body is read and queued, and worker threads store it afterwards (one key's PUTs in order). GET and HAS of a queued key wait for it, STATS waits for the PUTs queued before it, bodies past 64 MiB in memory are spooled, and a PUT that finds the queue full (1 GiB or 16 384 PUTs) waits, in turn, before its answer. A store that fails after the answer is logged as before but does not hang up; `Close` drains the queue; queue metrics | ecd-store.md §Put queue, §Close, §Durability; ecd-protocol.md §Pipelining and ordering, §PUT, §STATS, H6; ecd-daemon.md §Signals and shutdown; ecd-remote.md §Metrics | wire unchanged; a PUT's `OK` no longer means its value is in a pack: a crash of ecd loses the PUTs still queued. The central store is unchanged |

## Adopted changes (signed off 2026-12-14)

| Change | Specified in | Compatibility |
|---|---|---|
| rustc keys are relocatable: `--extern name=path` is keyed as `--extern=<name>` (the rlib's InputId is already a field), and when `NIX_BUILD_TOP` is a directory other than `/build` it is masked to `/build` in keys, manifest paths and env values, resolved back at validation, and swapped in and out of stored dep-info files | ec-rustc-mode.md §Relocatable keys, §Argument classification, §Request key | `rs-schema=9`: every rustc entry of `rs-schema=8` misses once. go mode unchanged. Known risk outside `/build`: a crate that reads a compiled-in build path at run time can get another build's path (§Relocatable keys) |
| A `--extern` `.dylib` that parses as 64-bit Mach-O (a proc-macro on macOS) is keyed by its contents without the install name, `LC_UUID` and code signature (`extern:M:<hash>`) | ec-rustc-mode.md §Relocatable keys item 7 | rustc only; part of `rs-schema=9` |
| cc keys are relocatable the same way: with a build directory other than `/build`, it is masked to `/build` in `Key` (cwd, src, key args, manifest paths), in the `LIBRARY_PATH=` and `env=` fields and a link's primary, and in stored depfiles (unmasked on replay). Embedded rpath and dynamic-linker args, `-D`/`-U` defines, objects, text outputs and stderr are unchanged. `MaskBuildTop` also counts a directory glued to an option (`-I<dir>`) as whole | ec-cc-mode.md §Relocatable keys; ec-rustc-mode.md §Relocatable keys | no change in `/build` (Linux sandboxes). Elsewhere cc keys change, so earlier entries miss once |
| The local store keeps the first value of a result (`o/ e/ d/ r/`) or content-addressed key (`b/ go/o/`): a PUT of one already stored, or being stored, is dropped and still answered `OK`. Manifests, `go/a/` and other keys are replaced as before | ecd-store.md §Write-once results; ecd-remote.md §Metrics | wire, keys and on-disk format unchanged; ec unchanged. A changed value for a stored result no longer replaces it. The central store is unchanged (Q-REMOTE-2) |

## Adopted changes (signed off 2026-12-23)

| Change | Specified in | Compatibility |
|---|---|---|
| `ec stats [--admin <ip:port>]` prints ecd's figures for a person: lookups and hit rate, slots, and per store the entries, tier bytes against budgets, live bytes as a share of pack bytes, the write queue, dropped duplicates and errors. They are read from the admin endpoint's `/metrics`, found through `--admin` or `admin_listen` in `EKACACHED_CONFIG` or (with `EKACACHE_SOCK` unset) `/etc/ekacache/ecd.json`, or else from the socket's `STATS`, with fewer figures. `stats` becomes an `ec` mode, and the usage text gains a line | ec-cache-commands.md §ec stats; ec-dispatch.md §Mode selection, §Usage text, §stats subcommand; environment.md §ec | ecd, the wire and keys unchanged. `ec stats`, or a symlink named `stats`, no longer reaches cc mode with a compiler named `stats` |
| Local sockets and namespaces: the config's `local` section adds Unix sockets, each with a `read` list and at most one `write` namespace, and local namespaces, each a store of its own (`$XDG_CACHE_HOME/ekacache/namespaces/<name>`). A PUT on a socket with no `write` namespace is read, dropped and answered `OK`; only PUTs into `main` are uploaded; `ekacache_local_puts_denied_total` and `local/<name>` store metrics | ecd-remote.md §Local sockets and namespaces, §Reload, §Logging, §Metrics | only with `local` configured; the command line's socket, its store and ec are unchanged |

## Adopted changes (signed off 2026-12-24)

| Change | Specified in | Compatibility |
|---|---|---|
| A `--extern` `.so` that parses as 64-bit little-endian ELF with a run path (a proc-macro on Linux) is keyed by `ElfDylibId`: its contents without the run-path entries under `$out` and without the layout shift their length causes (`extern:E:<hash>`) (Q-RS-12) | ec-rustc-mode.md §Relocatable keys item 8, Q-RS-12 | `rs-schema=10`: every rustc entry of `rs-schema=9` misses once. Crates that use a proc-macro now hit across derivations |
| rustc keys hash `NIX_RUSTFLAGS`, which nixpkgs' rustc wrapper appends to the arguments, as a sixth env field (Q-RS-13) | ec-rustc-mode.md §Request key, Q-RS-13; environment.md | part of `rs-schema=10` |
| cc mode does not cache a compile or link whose arguments name a path component `rustc` plus six ASCII letters or digits: rustc's per-link directory, whose random name made every such link a miss (Q-CC-17) | ec-cc-mode.md §Additional uncacheable cases rule D, Q-CC-17 | cc keys unchanged; rustc's links run uncached (`linked`) instead of storing entries that never hit |
| On a rustc miss, stderr is forwarded as rustc writes it rather than after it exits, so cargo sees the `.rmeta` artifact line early and pipelining works; the captured copy stored in `e/` is unchanged (Q-RS-14) | ec-rustc-mode.md §Compile and store, Q-RS-14; ec-dispatch.md §Run | keys, stored values and the bytes on stderr unchanged; only their timing |

## Adopted changes (signed off 2026-12-27)

| Change | Specified in | Compatibility |
|---|---|---|
| ecd counts front-end queries per tool (`cc`, `rustc`, `go`) and outcome (hit, new key, inputs changed, object gone). Each connection follows the query a `GET m/…` or `GET go/a/…` opens through the result GET (`o/`, `r/`, `go/o/`) or the request that ends it. STATS ends with twelve `<tool>_<outcome>` fields, `/metrics` gains `ekacache_local_queries_total{tool,outcome}`, and `ec stats` prints a `Queries` section with each tool's hit rate and misses by reason | ecd-protocol.md §STATS, §Query outcomes; ecd-remote.md §Upstream §STATS, §Metrics; ec-cache-commands.md §Reading STATS, §Output | keys, values and every other reply unchanged. A STATS reader that matches the whole line, or expects `up_*` last, must allow the new fields. ec ignores unknown STATS fields, and a missing query field counts as 0 |

## Adopted changes (signed off 2026-12-28)

| Change | Specified in | Compatibility |
|---|---|---|
| Compile cost and time saved: ec waits for the compiler with `wait4` and every cc and rustc store also PUTs `t/<k2>` = `<cpu_us> <wall_us>\n`, the run's CPU time (descendants included) and wall time. Lookups ask for `t/` before the result (cc `r/ t/ o/ d/ e/`, rustc `t/ o/ e/`). ecd gives an open query the cost its found `t/` GET holds and adds it to the tool's time saved when the query settles as a hit: STATS ends with six `cc_*`/`rustc_*` fields (`timed`, `saved_cpu_us`, `saved_wall_us`), `/metrics` gains `ekacache_local_timed_hits_total`, `ekacache_local_saved_cpu_seconds_total` and `ekacache_local_saved_wall_seconds_total{tool}`, and `ec stats` prints a `saved` line per tool | ec-keys.md §Key types and prefixes, §Compile cost; ec-dispatch.md §Run; ec-cc-mode.md §Lookup, §Artifact slots under k2, §Failure, §Success; ec-rustc-mode.md §Lookup, §Compile and store; ecd-protocol.md §STATS, §Time saved; ecd-remote.md §Upstream §STATS, §Metrics; ec-cache-commands.md §Reading STATS, §Output | keys and the other stored values unchanged; one more small entry per store and one more GET per hit. Entries stored before have no `t/` and count as hits with no time. A STATS reader that matches the whole line must allow the new fields |

## Adopted changes (signed off 2026-12-31)

| Change | Specified in | Compatibility |
|---|---|---|
| A failed `execvp` in `Run` prints `ec: cannot execute <program>: <strerror>` where the child's stderr goes, as launcher `Exec` does, and a failed `fork` prints `ec: fork failed` on ec's stderr whenever the child's stderr is not captured; both still exit 127 (Q-DISPATCH-4, Q-DISPATCH-5, Q-DIR-7) | ec-dispatch.md §Run, §slot subcommand; ec-cache-commands.md §ec slot | stderr gains a line where 127 was silent: `ec slot`, uncached compiles, a wrong `EKACACHE_CC`. In cc mode the message is captured compiler stderr, subject to §Failure like any other |
| `ec cache`: a wrong argument count prints the `ec cache` usage on stderr and exits 2; a verb other than `get`, `put`, `put-dir`, `get-dir` prints `ec: cache: unknown verb "<verb>"` and the usage and exits 2, instead of acting as `get`; `ec cache --help`/`-h` prints the usage on stdout (Q-DISPATCH-3, Q-DIR-6) | ec-cache-commands.md §ec cache; ec-dispatch.md §cache subcommands | a wrong argument count exits 2, not 1; a mistyped verb no longer fetches |
| `put-dir`: a `<dir>` or subdirectory that cannot be read, an entry whose type cannot be read, or an unreadable symlink prints `ec: put-dir <key>: cannot read <path>: <strerror>` and exits 1, and the listing is not PUT, instead of aborting (Q-DIR-4) | ec-cache-commands.md §put-dir; ec-dispatch.md §cache subcommands | exit 1 with a message instead of SIGABRT (134); blobs uploaded before the error stay |
| `get-dir` checks the whole listing before writing anything: an `l` or `f` path that is absolute, has an empty, `.` or `..` component, contains a NUL, or lies below a symlink of the same listing prints `ec: get-dir <key>: unsafe path in listing: <rel>` and exits 1, creating nothing (Q-DIR-5) | ec-cache-commands.md §get-dir step 3; ec-dispatch.md §cache subcommands | none for listings `put-dir` writes; crafted listings are refused |
| rustc mode keeps an `extern:` value per `--extern` path in `$TMPDIR/.ekacache-ids-<euid>`, keyed by the file's `stat` and its context, and reuses it while the stat is unchanged and the file is more than two seconds old; `EKACACHE_ID_CACHE=0` turns it off (16-performance.md §E) | ec-rustc-mode.md §Extern id cache; environment.md §ec | keys and values unchanged; a new per-user directory under `$TMPDIR` |
| Replies to pipelined requests are coalesced: no flush while the next request line is already buffered; buffered replies always leave before the daemon waits (for request bytes, a slot, room in the PUT queue, queued PUTs, an upstream) and with a GET header; a hang-up still sends the replies answered before it. Unix socket and network alike (`implementation/16-performance.md` §E) | ecd-protocol.md §Connection lifecycle, §Replies and flushing, §IDS, §Every hang-up; ecd-remote.md §Framing | bytes and order unchanged; fewer writes |
| A GET hit's header and the first chunk of its value leave in one vectored write, on the Unix socket and the network (`implementation/16-performance.md` §A3); Q-PROTO-8 unchanged | ecd-protocol.md §GET, Q-PROTO-8; ecd-remote.md §Requests | bytes and order unchanged; one write and often one client wakeup fewer per hit |
| Unix sockets get a connection cap and timeouts (Q-PROTO-9): `local.max_connections` (8 192, over it a connection is closed at accept with no reply and the daemon keeps running), `local.idle_timeout_ms` (1 h, never while the connection holds or waits for a slot) and `local.io_timeout_ms` (60 s, a read or write inside a request making no progress); `ekacache_local_connections`, `_refused_total`, `_timeouts_total` | ecd-protocol.md §Connection lifecycle, §Limits and timeouts, §Every hang-up (H13, H14), Q-PROTO-9; ecd-remote.md §Local sockets and namespaces §Config, §Metrics; ecd-slots.md §Per-connection bookkeeping | applies without a config too; a client that keeps up sees no change; a stalled reader is closed after 60 s and an idle connection holding no slot after an hour |
| Network protocol version 2: raw PUT and GET bodies, negotiated by HELLO (`OK min(maxver, 2)`; ALPN stays `ekacache/1`); the upstream sends `HELLO 2` and speaks whatever its server answers; integrity from TLS, the header's length and CRC-checked reads on the sending side (`implementation/16-performance.md` §D6, §E) | ecd-remote.md §Network protocol, §Connection opening, §Bodies, §Error codes, §Connections, §Local GET, §Write-behind, §Metrics | old builders (`HELLO 1`) and old servers (`OK 1`) keep version 1 with framed bodies, in both directions; no per-GET zstd on the central server at version 2 |
| STATS `puts` counts the PUTs answered `OK` (queued, dropped as a write-once duplicate or on a socket with no `write` namespace), not every PUT whose length parsed (Q-PROTO-2) | ecd-protocol.md §PUT, §STATS, §Wire examples, Q-PROTO-2; ecd-remote.md §STATS, §Requests on a socket | the STATS line's fields are unchanged; `puts` and `ekacache_local_puts_total` no longer count PUTs that hung up |
| ecd counts the query GETs (`m/`, `go/a/`) that missed on a local socket and that a local namespace the socket does not read holds, as `ekacache_local_unread_hits_total{namespace,tool}`: what trusted builds lose to the separation (phase N3) | ecd-remote.md §Unread answers, §Metrics | replies, STATS and other counters unchanged; one more metric family with local sockets |
| Strict pack names: a pack is only a file named exactly `%06d.pack` of its id, any number of digits, so ids above 999 999 are loaded and counted; other names (`42.pack`, `0000042.pack`, `000042.pack.pack`) are foreign files, never opened, deleted or counted towards the next id (Q-STORE-3, Q-STORE-9) | ecd-store.md §Directory layout and naming, §OpenStore, Q-STORE-3, Q-STORE-9 | file formats unchanged; a stray file no longer deletes a live hint |
| A pack whose load fails leaves nothing registered (not in `packs`, the index or its tier's total; the entries it had replaced come back), and every pack name counts towards the next id, so one unreadable or unwritable pack no longer stops the daemon from starting or blocks demotion (Q-STORE-4) | ecd-store.md §OpenStore, §load, Q-STORE-4 | file formats unchanged; a slower tier's copy of a failed pack is loaded instead of deleted |
| Rotation creates the new pack before the old one is sealed, so a failed create writes no hint and changes nothing (Q-STORE-11); a seal is queued under the store lock and its hint built from the pack's own entries, then the fsyncs, the hint write and the rename run without the lock, and eviction and demotion unlink files after releasing it; a seal error is logged and retried at the next rotation (Q-STORE-12; implementation/16 D1) | ecd-store.md §Hint file format, §Put, §Seal, §Rotate, §moveDown, §Close, Q-STORE-7, Q-STORE-11, Q-STORE-12; `spec/store.qnt` `sealing`, `doSeal` | file formats unchanged; a hint may list an entry dropped while it was being written, which its first GET checks again |

## Proposed changes awaiting sign-off

These quirks recommend a change. Until a change is moved to the table above, the Rust port keeps
the current behaviour.

| Area | Quirks | Change | Compatibility cost |
|---|---|---|---|
| keys | Q-KEY-6, Q-CC-3 | absent tracking inside the store and for GCC | fewer hits, more soundness |
| keys | Q-RS-2, -4 | rustc: MaskOut, empty blobs | rustc keys change |
| keys | Q-CC-6 | narrower build-system depfile detection | cc behaviour change |
| keys | Q-KEY-13 | hash GCC's programs (`cc1`…, `as`, `ld`), clang config and GCC specs files into `toolchain=`; key `CCC_OVERRIDE_OPTIONS`, `SDKROOT`, `*_DEPLOYMENT_TARGET`; `DEPENDENCIES_OUTPUT`/`SUNPRO_DEPENDENCIES` uncacheable | every cc key changes (with `cc-schema=`) |
| keys | Q-RS-9 | rustc: `RUSTUP_TOOLCHAIN` and `rustc -vV` in k1 | rustc keys change (`rs-schema` bump) |
| rustc | Q-RS-10 | uncacheable: `@argfile` arguments and `-Z` flags that print to stdout | fewer hits; no key changes |
| client | Q-CLIENT-9 | cc/rustc: failed PUTs logged to `$EKACACHE_LOG` only, not stderr (narrows adopted Q-CLIENT-2) | stderr bytes change |
| nix | Q-NIX-4..9 | see ec-nix-store.md | per item |
| driver/fixup | Q-DRV-1, -9, -10, Q-FIX-3, -4, -7, -10, -11, -17 | see those docs | per item |

## Known issue outside this spec

`jig_test` (jig/src/jig_test.cc) segfaults when built with GCC 14. This is a bug in the C++ test
build. It is not specified here and the Rust port need not reproduce it.

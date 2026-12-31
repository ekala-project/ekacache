# Implementation status

As of 2026-11-18 (the port was done on branch `rust-port-spec`, since merged). The code for P0–P9 is written, and P10's packaging is
done. The rest of P10 is operational and time-gated, and has not started: rolling out on
builders, 30 days of green difftests, then legacy removal (13 §Rollout order, §Legacy removal).

**2026-11-19:** interoperability with existing jig deployments was dropped. `legacy/`, the
`legacy` attribute, the difftests, the allow-list and `check-legacy-ports.sh` are gone, and the
external names moved to ekacache ([README.md §Legacy removal](README.md#legacy-removal-2026-11-19)).
The mixed-fleet rollout steps of 13 no longer apply. The rows below are the record of each
phase as it was done; the difftests and legacy builds they cite no longer exist.

**2026-12-06:** the content-addressed block store (B2 of
[15-block-store.md](15-block-store.md)) is implemented: values over 2047 bytes are stored as
recipes over shared, zstd-compressed blocks, the Unix socket speaks protocol version 2 with raw
values, and network bodies are framed values. Stores from before it are removed at start.

**2026-12-08 to 2026-12-10:** the performance review
([16-performance.md](16-performance.md)); the items done are listed in its status line. Delta
compression ([17-delta-compression.md](17-delta-compression.md)) is parked after phase C0: its
measurement tools are in the tree (the `families`, `delta` and `sections` examples,
`scripts/delta-harness.sh`, the `delta/` benchmarks), and nothing in ec or ecd uses them.

**2026-12-23:** trusted and untrusted builds on one host, phase N1 of
[18-local-namespaces.md](18-local-namespaces.md): extra Unix sockets with their own `read` and
`write` namespaces, a store per local namespace, the NixOS `trust` options and a VM test of the
trusted `pre-build-hook`, and `spec/remote.qnt` extended with local sockets (`mainTrusted`,
`centralTrusted`, `trustedAnswersTrusted`, `scratchLocal`). N2 (manifest fall-through) is not
started.

**2026-12-31:** the ecd protocol items signed off that day (`behaviors/README.md` §Adopted
changes (signed off 2026-12-31)): `puts` counts PUTs answered `OK` (Q-PROTO-2); the Unix
sockets' connection cap and timeouts (Q-PROTO-9, `local.max_connections`,
`local.idle_timeout_ms`, `local.io_timeout_ms`); replies to pipelined requests coalesced; a GET
header and first chunk in one write (A3); network protocol version 2 with raw bodies. Also A4's
server half, D5 and ecd's D7 items; A5 was not done ([16-performance.md](16-performance.md)
§A5). The models needed no change (`ecd-protocol.md` §Limits and timeouts; `spec/remote.qnt`
does not model bodies).
The same day, the rest of that sign-off and the other open items:
- store: strict pack names and ids above 999 999 (Q-STORE-3, -9), a failed load leaves nothing
  registered (Q-STORE-4), rotation creates the new pack first (Q-STORE-11), and the seal, hint
  write and unlinks run outside the store lock (D1, `spec/store.qnt` `sealing`/`doSeal`); D2's
  batched pwrites, D3, D4, A6 and A4's store half;
- ec: fork and exec diagnostics (Q-DISPATCH-3, -4, -5), `put-dir` errors and `get-dir` path
  checks (Q-DIR-4, -5); B1–B3, B5, C1–C4 and ec's D7; the rustc extern id cache
  (`ec-rustc-mode.md` §Extern id cache);
- N3 of [18](18-local-namespaces.md): `ekacache_local_unread_hits_total`;
- C23 `#embed` confirmed as a depfile input with GCC 15.3 and clang 20.1
  (`cc_mode::embed_is_an_input`).

Each phase lists its exit criterion from [README.md §Phases](README.md#phases), and what met it
or what is still missing.

| Phase | Commits | Exit criterion |
|---|---|---|
| P0 | `64f3e8f` | Vectors pass: every vector section of `behaviors/` is extracted to `tests/vectors/<doc>.toml`, which the tests read (§L1 below). CI (`.github/workflows/ci.yml`) is green on GitHub for check, test, difftest and quint, on x86_64 and aarch64 (§Not built, or not run, for macOS). |
| P1 | `2d4a115` | Met: `store_test.go` ported (`store`, `legacy_store`); each implementation opens the other's store (`difftest_store_compat`); Quint store traces replay, and the model's witnesses are checked (`store_itf`). |
| P2 | `cfdd65d`, `2b9ba3f` | Ported serve/slots/identity tests pass; wire transcripts match the Go jigd (`difftest_wire`); slots traces replay in-process and over ecd's socket (`slots_itf`), and so do `ecd_protocol` traces (`protocol_itf`). The C++ jig's difftests and a compile smoke test pass against the Rust ecd. **No nixpkgs-style package build** was run with the C++ jig. |
| P3 | `35ad914` | Met: dispatch/usage/exit-code difftests (`binary`, `legacy_port`); the client talks to the Go jigd, falling back to v0 (`client_ecd`). |
| P4 | `1ac0fee` | Met: blobs interchangeable with the C++ jig (`cache_cmd` difftests). |
| P5 | `848e3a9`, `a011c74` | Met: `jig_test.cc` parse/key tests ported (`legacy_port`, `8dd27a6`); k1/k2 identical to the C++ jig with real GCC 15.3 and clang 20.1 (`cc_mode`). The corpus is the test corpus, not a package set. |
| P6 | `c7b9153`, `e15f7f5` | Met for a test workspace: `cargo build` twice, every library crate hits (`rustc_mode::cargo_workspace_twice`); env deps tracked. No real-crate corpus. |
| P7 | `496d072` | Met: `go build` twice gives only hits (`gocache_e2e`); entries are shared with the C++ jig (`gocache_difftest`). |
| P8a | `021d07c` | Met: rewritten trees byte-identical to the C++ jig's (`fixup_difftest`). |
| P8b | `9192189` | Met: worker-protocol transcripts identical (`nix_store_rpc`, `nix_store_quint`); vectors pass (`nix_store_offline`). |
| P9 | `3a78547`, `bcee151`, `91d6f09`, `79fd31c`, `df08cd9`, `092348c` | **Met:** the workspace tests pass with ecd on GitHub's `macos-15` (aarch64) and `macos-15-intel` (x86_64) runners. Until the legacy removal they were also compared against the Go jigd there; the C++ jig does not build on macOS, so its difftests never ran on a Mac. Also done: the Mach-O fixup, which is host-independent and was difftested on Linux (`fixup_macho`); every macOS `cfg` branch; and `scripts/check-macos.sh`, which runs clippy with `-D warnings` for both darwin targets. The test fixes from the macOS rounds are listed under §macOS findings. |
| P10 | `cc40b39`, `8fcd88f`, `2b74a1f`, `f1c5650`, `e5bd25d` | Packaging done: `default.nix` builds `ec` and `ecd` (attributes `ekacache`, `ekacached`) and runs the test suites in the sandbox; the `legacy.jig`/`legacy.jigd` attributes it also had were removed on 2026-11-19. Mixed-fleet compatibility was tested locally (§Test results). Legacy removal: done 2026-11-19, without the planned soak. Rollout: not started. |

## Networked ecd (14-ecd-remote.md)

Signed off 2026-11-30 (decisions D1–D7), branch `ecd-remote`.

| Phase | State |
|---|---|
| R1 | **Code and tests done.** `EKACACHED_CONFIG` (`config.rs`), the sharded central store (`central.rs`), the TLS 1.3 listener with the network protocol, identities, namespaces, mTLS and tokens, hardening and SIGHUP reload (`net/`, `daemon.rs`), Q-DAEMON-5 accept retry (`backoff.rs`) and the Q-ID-2 streaming hash test. Tests: `tests/remote.rs`, `tests/accept_retry.rs`, unit tests in `config.rs`, `central.rs`, `net/proto.rs`. `scripts/check-macos.sh` now builds ring's C with an unwrapped clang and stub SDK headers. Book: [A central cache server](../book/src/setup/central-cache.md). Not run yet: a load test (R4) and a macOS run of `tests/remote.rs`. |
| R3a | **Code and tests done.** The `upstream` config section (`config.rs`) and the upstream client (`upstream.rs`): rendezvous hashing, connection pools, deadlines, read-through with backfill and coalescing, HAS forwarding, the write-behind queue, the breaker, and the `up_*` STATS fields (`server/mod.rs`). Tests: `tests/upstream.rs` (two local ecds and a central one in-process), unit tests in `config.rs` and `upstream.rs`. Book: [A central cache server](../book/src/setup/central-cache.md) §Connecting build hosts. |
| R3b | **Code and tests done.** Read-ahead (`server/mod.rs` candidates and memory, `upstream.rs` batches per server, `Store::contains`, `LineReader::peek_lines`). Tests: four more in `tests/upstream.rs`, two of them timing a slow link (each fails with read-ahead off). `spec/remote.qnt` with seven scenario tests, six witnesses and CI simulation. The in-process upstream was dropped (loopback instead). |
| R2 | **Code and tests done.** One record format for every store (`store/record.rs`, `crc32c.rs`): CRC32C, write time, writer; PUT as reserve, unlocked write and publish with deferred seals (`store/write.rs`); torn-record scan (`store/load.rs`); GET CRC check while streaming (`store/read.rs`, `server/mod.rs`, `net/mod.rs`); purge verbs, admin identities and `PURGES` (`central.rs`, `config.rs`). Protocol stays version 1 (ALPN `ekacache/1`). `spec/store.qnt` gained reservations, failed writes and torn records; `tests/store_itf.rs` replays it. Tests: `tests/store.rs`, `tests/legacy_store.rs`, `tests/remote.rs`, `tests/serve.rs`. |
| R4 | **Code and tests done.** The admin endpoint (`admin.rs`) with `/metrics` (`metrics.rs`), `/healthz`, `/readyz`; per-prefix key and live-byte counts in the store (`store/mod.rs` `Prefixes`); per-identity counters and token buckets, throttle then `ERR busy` (`net/mod.rs` `IdentState`); the drain on SIGINT/SIGTERM with a config (`daemon.rs`, `net/mod.rs`, `Upstream::pending`); SIGHUP also reloads TLS files and limits. A load test (`examples/load.rs`) found and the fix landed for a stall: tokio-rustls held the tail of a GET body until the next write (now the TLS stream is flushed after every reply). NixOS module (`nixos/module.nix`) with a VM test (`nixos/test.nix`, `nix-build -A tests.nixos`, CI job `nixos`): a central server and two build hosts under systemd with the unit's hardening; admin endpoint over the network, write-behind then read-through, a sandboxed build reaching the socket, `systemctl reload`, `systemctl stop` draining and exiting 0, and MISS with the server gone all pass. Tests: seven more in `tests/remote.rs`, `tests/daemon.rs` (admin endpoint and drain through the binary), `tests/upstream.rs` (`pending`), unit tests in `admin.rs`, `metrics.rs`, `backoff.rs`, `config.rs`. Book: [Monitoring](../book/src/operating/monitoring.md) §Metrics and health checks, [A central cache server](../book/src/setup/central-cache.md) §Rate limits, §Shutting down, [NixOS](../book/src/setup/nixos.md). No Quint model (decision in 14 §R4 decisions). |
| R5 | not started (optional; needs its own sign-off). |

### R4 load test (2026-12-02)

`cargo run --release -p ekacached --example load -- target/release/ecd <clients> 10 <value> <depth>`:
one release `ecd` (16 shards, central only) and the client threads on the same 24-thread Linux
host over loopback TLS 1.3. Each client pipelines `depth` PUTs, then `depth` GETs of the same
keys. Client and server share the CPUs, so these figures are a lower bound.

| Clients | Value | Depth | Requests/s | Payload | Peak RSS of ecd |
|---|---|---|---|---|---|
| 64 | 4 KiB | 32 | 196 000 | 766 MiB/s | 181 MiB |
| 512 | 4 KiB | 32 | 186 000 | 726 MiB/s | 239 MiB |
| 1024 | 4 KiB | 8 | 178 000 | 695 MiB/s | 191 MiB |
| 256 | 64 KiB | 8 | 31 000 | 1 953 MiB/s | 122 MiB |
| 32 | 1 MiB | 4 | 2 200 | 2 231 MiB/s | 183 MiB |

RSS grows with the index (about 2 million keys written per 4 KiB run), not with the number of
connections or the value size. Before the flush fix, the 1 MiB run stalled within seconds.

## Test results (historical, before legacy removal)

These runs predate the 2026-11-19 removal of `legacy/`; the legacy builds, difftests and check
scripts they name no longer exist. All on Linux x86_64, at `2ae5b2d`. The rename to ekacache
was rerun on the same setup (counts in brackets: one test more, `binary::self_names`). The
legacy jig is the GCC 15 build from `nix-build -A legacy.jig`, the Go jigd is `nix-build -A legacy.jigd`, and the real compilers are GCC 15.2 and
clang 20.1.8 from the pinned nixpkgs (the ones the CI difftest job uses). The ITF traces were
generated with `scripts/gen-itf.sh` and quint 0.33.1.

| Combination | Result |
|---|---|
| ec + ecd, every gate set (`cargo test --workspace`), twice | 462 [463] passed, 0 failed, 1 ignored (the HELLO benchmark, by design) |
| ec + Go jigd (`cargo test -p ekacache`, no `EC_RUST_ECD`) | 313 [314] passed, 0 failed, 1 ignored |
| C++ jig + ecd | difftests and compile smoke pass |
| Go jigd ↔ ecd store files | each opens the other's store (`difftest_store_compat`) |
| Nix sandbox: `nix-build -A ekacache` | 462 [463] passed, 0 failed, 1 ignored; the gated tests skip themselves |
| Nix sandbox: `nix-build -A legacy.jig` | `jig_test` passes (it segfaulted under GCC 14, see below) |
| macOS (`macos-15`, `macos-15-intel`), ec + ecd + Go jigd | all pass on GitHub at `092348c`; the C++-jig difftests skip |
| `cargo deny check` | advisories, bans, licenses, sources: ok |
| `scripts/check-legacy-ports.sh`, `check-allow-list.sh`, `check-vectors.sh` | pass |

Two test-harness races showed up in these runs and are fixed: `ETXTBSY` when a test execs a
binary it has just written while another thread forks (`b09104f`), and
`connections_are_independent` reading STATS before the second SLOT had queued (`0ec664c`).

### L1: spec vectors

| File | Entries | Read by |
|---|---|---|
| `ec-keys.toml` | 59 | `ekacache-core/tests/spec_vectors.rs` |
| `ec-cache-client.toml` | 1 | `ekacache-core/tests/spec_vectors.rs` |
| `ecd-identities.toml` | 2 | `ecd/tests/identity.rs` |
| `ec-driver-policy.toml` | 90 | `ec/tests/driver_vectors.rs`, `cc_mode.rs` (`tv37_end_to_end`) |
| `ec-reloc-fixup.toml` | 41 | `fixup/image.rs`, `fixup/mod.rs`, `fixup_vectors.rs`, `fixup_macho.rs` |
| `ec-nix-store.toml` | 42 | `nix_store/hash.rs`, `nix_store/drv.rs`, `nix_store_offline.rs`, `nix_store_rpc.rs`, and the `nix_store_support` constants |

Entries marked `doc-only` are extracted but not checked from the file: the ec-keys `e670…`
prefix example (no Digest-from-hex constructor), the six ELF end-to-end fixup outputs (they
depend on the host's gcc and glibc, so `elf_end_to_end` builds them), and the nix-store daemon
example (no fixed bytes for its version string). TV-37's "SIGABRT even for `cc --version`" is
checked through `package_flags`, not the binary. The file is read by a TOML-subset reader in
`ekacache-testkit`, so no TOML crate was added.

### L4: Quint replays

| Model | Traces | States | Notes |
|---|---|---|---|
| store | 100 | 6,100 | witnesses: eviction 5,056 and demoted 3,001 states; power-loss fallback and over-budget-after-start never occur (5,276 states have `powerLost`) |
| blocks, long wrapper | 200 | 12,200 | 1,683 publishes, 202 failed spans, 400 crashes (power loss in 4,646 states), 249 GETs of dangling recipes; witnesses: dangling 3,803, recopy 6,874, shared 3,589, torn span block 24 and dead span 106 states; indexing a second tier-0 copy of a block at publish, or skipping the power-loss truncation, makes the replay fail |
| slots, in-process | 200 | 12,200 | 373 states queue two or more waiters; an abandoned waiter is never granted |
| slots, over ecd's socket | 200 | 11,655 | 21 traces stop early where ecd's sorted drain order differs from the model's free choice |
| ecd_protocol | 300 | 1,497 | the model's own traces are short, as most requests end the connection |
| ecd_protocol, long wrapper | 200 | 4,866 | 17 GET hits, 37 misses after eviction, 53 blocked SLOTs, 7 grants |
| twokey | 300 | 9,300 | `witnessReplay` and `witnessCachedFailure` reached; dropping the missed-lookup paths makes the replay fail |

The three wrapper modules (`tests/itf-wrappers/`) are subsets of their model's `step`;
`spec/*.qnt` is unchanged. Both socket replays fail, as they should, with one slot too many.

### L5: fuzzing

`scripts/fuzz.sh`, 12 targets, libFuzzer without a sanitizer (nixpkgs' rustc ships none), the
process targets compared with the C++ jig. 20–30 s per target, all clean at `2ae5b2d`. What
the runs found:

- `elf_fixup`: legacy prints libstdc++'s `terminate` text where both abort with the same bytes.
  That is decision 11, and it is the one difference the fixup targets tolerate.
- `nix_drv_json`: the target called `derivation_to_aterm` in-process, which aborts by design on
  type errors (Q-NIX-4). Both ec processes abort identically; the target now runs it only in the ec
  process (`2aba920`).

## Performance (12 §Performance checks)

| Check | Rust | Legacy |
|---|---|---|
| Hit latency on a trivial `.c`, Rust ecd behind both; **gate: Rust ≤ legacy + 5%** | 1.1 ms | 2.2 ms |
| ecd PUT, 4 KiB, one at a time | 11.5–16.4 µs | 14.2–16.3 µs |
| ecd GET hit, 4 KiB, one at a time | 9.0–9.2 µs | 11.4–14.5 µs |
| ecd GET hit, 4 KiB, pipelined | 3.3–4.1 µs | 5.2–7.1 µs |
| `IDS` for 100 paths, first (hashing) | ~3.5 ms | ~8.5 ms |
| `IDS` for 100 paths, memoised | 0.5–0.6 ms; 0.055 ms under trusted roots (Q-ID-7) | ~1.0 ms |
| Content-mode hit, C++ with 287 store headers (GCC 14, `-O2 -c`, 2.3 s cold) | 2.0 ms (3.9 ms before Q-ID-7) | |

- The HELLO round trip costs about 33 µs per ec process, and is included in the hit latency.
- Before `8fcd88f`, ecd ran its store calls through `spawn_blocking`, as 03 §Runtime shape
  says. That made it about 1.5× slower than Go per GET or PUT (22 µs). See decision 6.

## macOS findings

The first macOS CI runs turned up no product bugs. Every failure was a test that assumed Linux
host behaviour. The fixes (`df08cd9`, `092348c`) cite the doc or quirk where the platforms
differ:

- Abstract sockets are Linux-only (Q-DAEMON-10). On macOS, `@name` is a plain path, so
  `daemon::abstract_socket_fails_at_chmod` runs only on Linux. Its difftest predecessor had hung
  the first run for 6 hours.
- errno values and strerror text differ, macOS adds `__CF_USER_TEXT_ENCODING` to every
  environment, `sun_path` is 104 bytes rather than 108, and APFS refuses non-UTF-8 names
  (`EILSEQ`).
- A peer hang-up is SIGPIPE on Linux and EPIPE (exit 1) on macOS. A close with unread bytes is
  ECONNRESET on Linux and a plain EOF on macOS. `SO_RCVTIMEO` fails with `EINVAL` after the
  peer has hung up.
- Mach-O has no `.rodata` section, so the `.incbin` test fixture uses `.data`.
- With no conf and `EKACACHE_CC` unset, ec on macOS fails with "no etc/ekacache.json"
  (decision 3), and a self path found through PATH is empty (`behaviors/ec-dispatch.md`).
- rustc on macOS defaults to `split-debuginfo=unpacked`, which leaves each crate's object files
  next to its rlib. They are not in dep-info, so a cache hit does not restore them, as in
  legacy (`behaviors/ec-rustc-mode.md` §Output blob). The linked binary is identical.

## Decisions signed off (2026-11-18)

Each was a default chosen during the port. All twelve were confirmed as built:

1. **SIGQUIT** (03 §Runtime shape asks for this before P10). The Rust ecd installs no handler,
   so SIGQUIT terminates it with a core dump. Go dumps its goroutines and exits 2.
2. **fsync on macOS.** The store calls `File::sync_all`, which is `F_FULLFSYNC` on Apple, the
   same as Go's `File.Sync`. Plain `fsync` would be faster but weaker, and is a one-line change.
3. **`etc/ekacache.json` on macOS** is not found: legacy has no current-executable lookup there, and
   the port reproduces that. A conf-less ec on macOS uses Mach-O as its binfmt.
4. **No peer authentication on macOS** (Q-DAEMON-8 kept). Every peer is served, as with Go's
   `peer_other.go`. The Nix build-user lookup exists only on Linux.
5. **reloc-fixup: a page-size shift of 64 or more is an error.** Legacy masks the shift with
   `& 63`, and aborts on a shift of 255.
6. **ecd's store calls use `block_in_place`, not the plan's `spawn_blocking`** (`8fcd88f`).
   A slow call still holds up no other connection, and the thread cap is the same.
7. **`ec cache put-dir` exits 0 when a PUT is refused.** Adopted Q-CLIENT-2 makes `ec cache
   put` exit 1 and says nothing about put-dir, so put-dir keeps legacy's exit 0.
8. **The store loader caps its key allocation** (04 §open_store). This is the loader's one
   deliberate deviation.
9. **The nixbld group lookup goes through `getgrnam_r` (NSS)**, as the cgo-built Go jigd does.
10. **The packaging puts the mode symlinks in `libexec/ekacache/`.** Legacy's symlink farm comes from
    the ekapkgs packaging, not this repository. Checking that ekapkgs points there is a
    cutover step (13 §Packaging).
11. **Aborts with no message are kept from legacy**: Q-DRV-10, Q-FIX-10, and a
    `getcwd` failure in rustc mode. Where libstdc++ printed a `terminate` message, the port
    aborts with no text or a short one.
12. **SIGTERM before the handlers exist** (Q-DAEMON-11). The window is reproduced: a SIGTERM
    that arrives in it kills ecd without sealing.

## Known differences from legacy

### ecd

- It logs extra lines about the tiers at startup.
- While a SLOT waits, request bytes pipelined after it are read from the socket. Go reads
  nothing until the grant.
- `IDS` hashes the path lines already in the buffer before writing their answers. The bytes on
  the wire are the same, but the timing differs.
- `IDS` hashes files as a stream (Q-ID-2). The result is the same, with less memory.
- `IDS` answers memoised paths under trusted (root-owned, read-only) store roots after one
  `lstat` per root (Q-ID-7). The answers are the same; Go walks and opens every path.
- GET reads the first chunk of the value together with the lookup.
- No `SHUT_WR` when a connection ends.
- fsync error texts differ.

These quirks are kept, though they look unreasonable:

- A FIFO in the store blocks `IDS`.
- Any accept error, including EMFILE, shuts the daemon down with exit 0 (Q-DAEMON-5).
- The identity memo is never pruned (Q-ID-1).

### ec

- **Dispatch, client and keys:**
  - The process does not remember a version-0 HELLO result across connections. That is
    allowed, and every mode connects at most once.
  - Children are started with `fork` and `execvp`, not `std::process::Command`. Command
    folds a failed fork and a failed exec into one error, and ec reports the two
    differently (`ec: fork failed` and `ec: cannot execute …`, adopted Q-DISPATCH-4 and
    Q-DISPATCH-5). A failed exec's `errno` comes back to the parent through a close-on-exec
    pipe, so the child never formats text after `fork`.
  - A refused PUT logs `log::put_failed` with the mode's usual subject, in every mode.
- **Driver:** `ekacache.json` and `$PKGS_CC` are read by a hand-written parser. The plan proposed
  `serde_json`, but probing legacy found nlohmann behaviour that `serde_json` cannot match: a
  NUL byte ends the input, nesting is unlimited, and a number that overflows is an error
  (`driver/json.rs`).
- **cc:** when rule C (Q-CC-12) skips the store, the log subject is `<source> incbin`.
- **rustc:**
  - Q-RS-5 needs no case for the separate `--crate-type <v>` form. It is joined into
    `--crate-type=<v>` before the check, in legacy too.
  - The Q-KEY-3 log subject is the crate label.
  - `env-dep` values are recorded while the slot is held, so a recorded `EKACACHE_SLOT` is `1`.
  - `$env:` lines without a tab are ignored.
  - A `getcwd` failure aborts with SIGABRT, as in legacy.
- **gocacheprog:**
  - Duplicate JSON keys get an `Err` reply.
  - A quoted or absent integer `ID` is fatal, and so is a whitespace-only line.
  - A body without `BodySize` is fatal.
  - Negative IDs are echoed back.
  - The `Err` texts are the port's own.
  - A DiskPath failure (Q-GO-5) does not abort: an `EACCES` from `exists` counts as absent.
- **reloc-fixup:**
  - No `terminate` text on aborts.
  - No `ENAMETOOLONG` fallback for canonical paths.
  - glibc's stdout buffering is emulated, and so are legacy's early loop exits.
  - The output follows readdir order.
  - The Mach-O half was written alongside P8a (`3a78547`), because it is host-independent.
- **nix-store:**
  - Q-NIX-1 (a C++-only dangling temporary) is not reproduced.
  - Deep JSON nesting is handled, where legacy overflows its stack.
  - A NUL byte ends the JSON input.
  - `dump()` aborts on a path or `EKACACHE_STORE_DIR` that is not UTF-8.
  - A failed stdout write exits 0.

### Corrections to the behaviour docs

- Q-CC-8: with `TMPDIR=""`, the `-E` temporary is the relative `ekacache<pid>.i`, in legacy as in the
  port, not `/ekacache<pid>.i` as `ec-cc-mode.md` said. The doc is now corrected.
- Mach-O `dataoff` wraps around at 2^32 (a `u32`, reproduced), not at 2^64 as the spec says.

## Not built, or not run

- **CI** ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml)) has these jobs: check (fmt,
  clippy, cargo-deny, `check-vectors.sh`, `check-macos.sh`), test and e2e on `ubuntu-24.04` and
  `ubuntu-24.04-arm` (e2e with the Rust ecd, GCC 15 and clang 20), quint (model tests,
  invariants, trace replay), macOS on `macos-15` and `macos-15-intel` (the workspace tests
  with the Rust ecd), and i686 (`nix-build -A ekacache` for `i686-linux`, which runs the
  workspace tests). The bench and fuzz jobs are nightly only. The difftest job, and the
  macOS jobs' comparison against the Go jigd, went with `legacy/`.
- **Testing infrastructure from 12 that was not built as specified:**
  - The `ekacache-testkit` harness (TOML scenarios, recording proxy, fakes) will not be built
    (decided 2026-11-18; 12 §Harness now says so). `ekacache-testkit` holds the ITF reader,
    the vector reader and the `ETXTBSY` retry. The per-phase difftest harnesses and
    `tests/difftest/allow.toml` with `scripts/check-allow-list.sh` were removed with `legacy/`;
    adopted changes are pinned by their named tests and the `ADOPTED Q-…` lines.

  The ecd peer refusal is tested only in-process.
- **The ekapkgs real-package canary** (13 §TODO) was deferred, as planned.
- **Possible cleanups:**
  - the reloc-fixup byte helpers and `nix_store/hash.rs` overlap with `ekacache-core`;
  - `connect_unix` could return a distinct error for a path that is too long.

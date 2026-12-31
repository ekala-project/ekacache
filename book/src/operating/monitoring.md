# Monitoring

## Daemon statistics

[`ec stats`](../reference/ec-stats.md) gives a readable summary:

```console
$ ec stats
ecd 0.3.0 at 127.0.0.1:9643, up 3d 4h

Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts
Slots:    6 of 16 in use, 0 waiting

Queries:
  C/C++:        3120 queries, 2580 hits (82.7%)
                540 misses: 410 new-key, 110 inputs-changed, 20 object-gone
                saved 12h 34m CPU, 9h 2m wall over 2400 timed hits
  Rust:         610 queries, 402 hits (65.9%)
                208 misses: 150 new-key, 52 inputs-changed, 6 object-gone
                saved 1d 1h CPU, 4h 10m wall over 402 timed hits

Store:
  Entries:      41877 in 37 packs
  Main tier:    8.2 GiB of 50.0 GiB (16.4%)
  Live:         7.8 GiB of 8.2 GiB (95.4%)
  Write queue:  empty
  Duplicates:   120 dropped
  Errors:       none
```

It reads the [admin endpoint](#metrics-and-health-checks) when `admin_listen` is set, and
otherwise the socket's `STATS` line, which has fewer figures and, on Linux, needs `sudo`.

The raw `STATS` line is one request on the socket:

```console
$ printf 'STATS\n' | nc -U -w1 /nix/var/nix/ekacache/socket
gets=18234 hits=15022 puts=3480 ids=9120 slots=6 waiting=0 keys=41877 packs=37 bytes=8811204608 live=8402107392 cc_hits=2580 cc_new=410 cc_changed=110 cc_gone=20 rustc_hits=402 rustc_new=150 rustc_changed=52 rustc_gone=6 go_hits=0 go_new=0 go_changed=0 go_gone=0 cc_timed=2400 cc_saved_cpu_us=45296250000 cc_saved_wall_us=32520000000 rustc_timed=402 rustc_saved_cpu_us=90061500000 rustc_saved_wall_us=15000000000
```

On Linux, the peer check applies, so run this as `ecd`'s user or as root.

| Field | Meaning |
|---|---|
| `gets` | lookups since `ecd` started |
| `hits` | lookups that found their key |
| `puts` | store requests answered `OK`; a request ecd refused (a bad key or size, a body cut short) is not counted |
| `ids` | store-file identities remembered; this only grows |
| `slots` | slots handed out right now |
| `waiting` | slot requests queued right now |
| `keys` | entries in the index |
| `packs` | pack files in all tiers |
| `bytes` | bytes of pack files on disk |
| `live` | bytes of values still referenced |

With an [upstream](../setup/central-cache.md#connecting-build-hosts), seven more fields
follow:

| Field | Meaning |
|---|---|
| `up_gets` | local misses asked upstream |
| `up_hits` | of those, the ones found upstream |
| `up_fails` | upstream requests that failed (connection, TLS, auth, deadline) |
| `up_queued` | keys waiting for upload right now |
| `up_puts` | uploads done |
| `up_dropped` | uploads dropped: queue full, server skipped, denied, the value gone or unreadable |
| `up_open` | servers being skipped right now after repeated failures |

Last come twelve `<tool>_<outcome>` fields: query outcomes for `cc`, `rustc` and `go`.

`hits / gets` is not the share of compiles that hit: every compile makes more than one
lookup (the manifest, then several results), and some of those miss even on a hit. The
query counts are per compile that asked the cache, and they are what the `Queries` section
of `ec stats` shows:

| Outcome | Meaning |
|---|---|
| `hits` | the result was found and replayed (a cached failure counts) |
| `new` | nothing stored for this request yet (`new-key` in the [per-compile log](#per-compile-log)) |
| `changed` | the manifest was found, but a file it lists has changed (`inputs-changed`; also `appeared`, `env-changed` and `incbin`) |
| `gone` | the manifest was found, but its result was evicted (`object-gone`) |

`ecd` counts them, so they cover every build on the machine. Invocations that never ask the
cache (`uncacheable`, `linked`, `query`) are not included; the per-compile log has those.
The counters reset when `ecd` restarts.

Then six fields of time saved, for `cc` and `rustc`:

| Field | Meaning |
|---|---|
| `<tool>_timed` | hits whose entry records what its compile cost |
| `<tool>_saved_cpu_us` | the compiler CPU time of those compiles, in microseconds |
| `<tool>_saved_wall_us` | their wall-clock time, in microseconds |

Every compile that `ec` stores also stores its cost: the compiler's CPU time (its
subprocesses, such as `cc1` and `as`, included) and its wall-clock time, measured where it
ran. On a hit, `ecd` adds that cost to the tool's total. The total is machine time not spent,
not build time saved: hits that run in parallel each count in full, and the time the hit
itself took is not taken off. Entries stored by an earlier version have no cost, so they count in
`<tool>_hits` but not in `<tool>_timed`; compare the two to see how much the total covers.
Costs travel with the entries, so a hit from a [central cache](../setup/central-cache.md)
counts what the compile cost on the host that stored it.

`waiting` above zero with `slots` at the limit means the machine is busy and compiles are
queueing, which is what slots are for. If it persists while nothing is compiling, see
[Troubleshooting](troubleshooting.md#builds-hang).

## Metrics and health checks

With `"admin_listen": "127.0.0.1:9643"` in the
[`EKACACHED_CONFIG` file](../setup/central-cache.md#turning-it-on), `ecd` serves plain HTTP on
that address, for a build host as well as a central server. It has no TLS and no
authentication, so bind it to loopback or a private network.

| Path | Reply |
|---|---|
| `/metrics` | Prometheus text format |
| `/healthz` | `200 ok` while the process is up |
| `/readyz` | `200 ready`, or `503 draining` once a shutdown has started |

A Prometheus scrape job:

```yaml
scrape_configs:
  - job_name: ekacache
    static_configs:
      - targets: ["cache.example:9643"]
```

The metrics carry the `STATS` figures and more, named `ekacache_<area>_<what>`:

| Family | What |
|---|---|
| `ekacache_build_info`, `ekacache_start_time_seconds`, `ekacache_draining` | the process |
| `ekacache_store_*{role}` | per store (`local` or `central`): keys, packs, bytes and budget per `tier`, live bytes, failed checksums, compressed blocks that did not decode back when written (`verify_errors`); writes of a result already stored, dropped (`puts_dropped_total`, local store only); blocks, their stored and raw bytes, and lookups of values whose block was evicted (`dangling`); writes answered but not yet stored, their bytes and the part of them in memory (`queue_puts`, `queue_bytes`, `queue_memory_bytes`), and writes that failed after they were answered (`queue_failed_total`) |
| `ekacache_store_namespace_keys`, `ekacache_store_namespace_live_bytes` | per namespace on a central store, per entry kind (`o`, `r`, `m`, …) on a local one |
| `ekacache_local_*` | the socket's `gets`, `hits`, `puts`, `ids` and slot figures, and the slot limit; connections open on the local sockets (`connections`), closed at accept over `local.max_connections` (`refused_total`) and closed by a timeout (`timeouts_total`) |
| `ekacache_local_queries_total{tool,outcome}` | queries per `tool` (`cc`, `rustc`, `go`) by `outcome` (`hit`, `new_key`, `inputs_changed`, `object_gone`) |
| `ekacache_local_timed_hits_total{tool}`, `ekacache_local_saved_cpu_seconds_total{tool}`, `ekacache_local_saved_wall_seconds_total{tool}` | per `tool` (`cc`, `rustc`): hits with a known cost, and the compiler CPU and wall-clock time they saved |
| `ekacache_local_unread_hits_total{namespace,tool}` | with extra local sockets: query misses that a namespace the socket does not read held ([Trusted and untrusted builds](../setup/trusted-builds.md)) |
| `ekacache_upstream_*` | the `up_*` figures, with an upstream |
| `ekacache_net_*` | connections, refusals, TLS errors, `denied`, `busy`, upload memory |
| `ekacache_net_*{identity}` | per identity: requests by `verb`, hits, bytes received and sent, rate-limit refusals and time spent throttled |

Some useful expressions:

```promql
# share of compiles that hit, per tool
sum by (tool) (rate(ekacache_local_queries_total{outcome="hit"}[1h]))
  / sum by (tool) (rate(ekacache_local_queries_total[1h]))
# why compiles miss
sum by (outcome) (increase(ekacache_local_queries_total{outcome!="hit"}[1d]))
# compiler CPU hours saved per day, per tool
sum by (tool) (increase(ekacache_local_saved_cpu_seconds_total[1d])) / 3600
# central hit rate per identity
rate(ekacache_net_hits_total[5m]) / on(identity) rate(ekacache_net_requests_total{verb="get"}[5m])
# who is being rate limited
rate(ekacache_net_throttled_seconds_total[5m]) > 0
# a disk going bad
increase(ekacache_store_crc_errors_total[1h]) > 0
# ecd falling behind on writes (it slows clients down past 1 GiB)
ekacache_store_queue_bytes{role="local"} > 256 * 1024 * 1024
# writes lost after they were answered, usually a full disk
increase(ekacache_store_queue_failed_total[1h]) > 0
```

## Per-compile log

Set `EKACACHE_LOG` to a file and `ec` appends one line per C, C++, Rust or Go invocation:

```text
<tool>	<outcome>	<subject>	<milliseconds>
```

For example:

```text
cc	cached	src/foo.c	1
cc	compiled	src/bar.c inputs-changed:include/bar.h	312
rustc	compiled	src/lib.rs new-key	2051
cc	uncacheable	conftest.c	40
```

`<tool>` is `cc`, `rustc` or `go`. The outcomes:

| Outcome | Meaning |
|---|---|
| `cached` | hit, result replayed |
| `cached-error` | hit on a stored failure, failure replayed |
| `compiled` | miss, compiled and stored |
| `compiled-error` | miss, the compile failed, failure stored |
| `failed` | miss, the compile failed, failure not stored |
| `compiled-unstored` | miss, compiled, but the result could not be stored |
| `linked` | a link that ran |
| `uncacheable` | the invocation cannot be cached; the compiler ran plainly |
| `uncacheable-nosrc` | a source or input could not be read |
| `query` | a query such as `--version` |
| `no-daemon` | the socket could not be reached |

On a miss, the subject also gives the reason:

| Reason | Meaning |
|---|---|
| `new-key` | nothing stored for this request yet |
| `inputs-changed:<path>` | a file the last compile read has changed |
| `appeared:<path>` | a file the last compile looked for and did not find now exists |
| `object-gone` | the manifest was found but its results were evicted |
| `env-changed:<NAME>` | (Rust) an environment variable the crate reads has changed |
| `not-cached:unreadable:<path>` | an input could not be read, so nothing was stored |
| `incbin` | an assembler source uses `.incbin` |

Inside a Nix sandbox, point `EKACACHE_LOG` at a path the build can write, such as
`$NIX_BUILD_TOP/ekacache.log`, and copy it out in a later phase if you want to keep it.

## Command lines of uncached compiles

`EKACACHE_LOG_ARGS` (C/C++ only) appends the outcome and full argument list of every
invocation that did not hit, excluding queries. It is the quickest way to see which flag
makes something uncacheable.

## Failed stores

When `ecd` refuses or drops a store request, `ec` prints

```text
ec: cache put <key> failed
```

on stderr. The compile still succeeds, but nothing is stored. Look in `ecd`'s log for the
reason.

`ecd` answers a store request before it writes the value, so a write that fails after that,
usually because the disk is full, is not reported by `ec`. It appears only in `ecd`'s log, as
`put <key>: <error>`, and in `ekacache_store_queue_failed_total`.

## The daemon log

`ecd` logs to stderr, one line per event, as `YYYY/MM/DD HH:MM:SS <message>`, in local
time. There is no verbosity setting. It logs startup, store maintenance and errors. It does
**not** log connections, refused peers or slot activity.

| Line | Meaning |
|---|---|
| `tier <i> <dir> budget <bytes>` / `budget unbounded` | a store tier, at startup |
| `listening on <socket>, <n> slots, keys=… packs=… bytes=… live=…` | ready |
| `demoted pack 000012 to <dir> (X MiB, Y MiB live)` | a pack moved to the cold tier |
| `evicted pack 000012 (X MiB, Y MiB live)` | a pack deleted to stay within budget |
| `removed empty pack 000012` | housekeeping |
| `pack 000012: truncating torn tail at N (was M)` | recovery after a crash |
| `pack 000012: skipped N torn records` | recovery after a crash: writes that were cut off |
| `crc <key>: mismatch in pack 000012` | a stored value failed its checksum; it was dropped and served as a miss. Repeated lines point at a failing disk |
| `crc <key>: block <hash> mismatch in pack 000012` | a block of a stored value failed its checksum; the block was dropped and the value served as a miss |
| `pack 000012: old format, removed` | at startup, once per pack written by an `ecd` from before the block store |
| `put <key>: block <hash> does not decode, stored raw` | a compressed block did not decode back to its bytes when written, so it was stored uncompressed; the value is fine. Points at a fault in zstd or the machine's memory |
| `put <key>: <error>` | a write failed, usually a full disk |
| `put <key>: bad value` | a client on protocol version 0 or 1 sent a value that is not a valid framed value; it was disconnected and nothing was stored |
| `upstream <addr>: unreachable (<error>); local only for <d>` | a central server failed repeatedly and is skipped for `<d>` |
| `upstream <addr>: back` | the retry after that period worked |
| `upstream <addr>: uploads denied` | the identity cannot write; uploads to that server stop |
| `upstream fill <key>: <error>` | a value fetched upstream could not be stored locally; `bad value` means it was not a valid framed value |
| `upstream upload <key>: <error>` | a value queued for upload could not be read from the local store, usually a disk error; the upload was dropped |
| `admin listening on http <addr>` | the admin endpoint is up |
| `reload <path>: <n> identities` / `reload <path>: <problem>` | after SIGHUP: the new file is in use, or it was rejected and the old one kept |
| `draining for up to <d>`, then `drained` or `drain timed out: …` | a [shutdown with a config](../setup/central-cache.md#shutting-down) |

## A quick end-to-end check

From a checkout, `scripts/smoke.sh` starts a private `ecd`, compiles a file twice and checks
that the second run is a hit with an identical object:

```console
$ nix-shell --run scripts/smoke.sh
…
ok: miss, then hit with the same object
```

Pass a compiler to test another one: `scripts/smoke.sh "$(command -v clang)"`.

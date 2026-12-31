# ecd

```text
usage: ecd <socket>

The compile cache and job-slot daemon ec talks to. Nix builds reach it through
sandbox-paths /nix/var/nix/ekacache/socket=<socket>.

  NIX_STORE_DIR   the only tree IDS answers for (default /nix/store)
  XDG_CACHE_HOME  packs live in $XDG_CACHE_HOME/ekacache/packs (default ~/.cache)
  EKACACHED_SIZE       cache budget in GiB (default 50)
  EKACACHED_COLD       a second, slower pack directory that takes what EKACACHED_SIZE pushes out
  EKACACHED_COLD_SIZE  its budget in GiB (default 0: unbounded)
  EKACACHED_SLOTS      concurrent compile slots (default: number of CPUs)
  EKACACHED_CONFIG     JSON file with network listeners, the central store and identities
```

## Arguments

| Invocation | Effect |
|---|---|
| `ecd <socket>` | run the daemon on `<socket>` |
| `ecd --help`, `ecd -h` | print usage to stdout, exit 0 |
| `ecd` with no argument, when `EKACACHED_CONFIG` has listeners | run as a [central server](../setup/central-cache.md) only, with no socket |
| `ecd` with no argument otherwise, or more than one | print usage to stderr, exit 2 |

Any single argument other than `--help`/`-h` is the socket path, even if it starts with `-`.
`ecd --version` creates a socket named `--version`. There is no version flag.

The environment variables are described in [Configuring ecd](../setup/configuring-ecd.md).
The size budgets also accept `M`, `G` and `T` suffixes, and `0` means unbounded.

## Exit status

| Status | Cause |
|---|---|
| 0 | `--help`; a clean shutdown after SIGINT or SIGTERM |
| 1 | a fatal startup error, logged on stderr: no `HOME`, the store cannot be opened, the socket cannot be created, a network listener cannot bind |
| 2 | wrong number of arguments; an invalid `EKACACHED_SIZE` or `EKACACHED_COLD_SIZE`; an invalid `EKACACHED_CONFIG` file |

An error accepting a connection, such as running out of file descriptors, does not stop
`ecd`: it logs `accept: <error>; retrying in <delay>` and tries again, waiting from 5ms up to
1s.

## Signals

| Signal | Effect |
|---|---|
| SIGINT, SIGTERM | stop listening, remove the socket, [drain](../setup/central-cache.md#shutting-down) if `EKACACHED_CONFIG` is set, store the writes already answered, finish pending demotions, seal the active pack, exit 0. Repeats are ignored |
| SIGHUP | with an `EKACACHED_CONFIG` that has listeners: reloads the identities, TLS files and limits ([Rotating credentials](../setup/central-cache.md#rotating-credentials)). Otherwise terminates without sealing |
| SIGQUIT | terminates with a core dump |
| SIGKILL | terminates; the next start recovers the active pack |

## Logging

To stderr, as `YYYY/MM/DD HH:MM:SS <message>`. See
[Monitoring](../operating/monitoring.md#the-daemon-log).

## Protocol

`ec` and `ecd` talk a line protocol over the socket. The one request that is useful by hand
is `STATS`; see [Monitoring](../operating/monitoring.md#daemon-statistics). A central server
speaks the network protocol, versions 1 and 2, over TLS (ALPN `ekacache/1`) on its network
listeners.

`ec` opens each connection with `HELLO 2`, and `ecd` answers with the highest version both
speak, at most 2:

| Version | Used by | Values on the socket |
|---|---|---|
| 2 | `ec` and `ecd` from the block store on | raw; `ecd` compresses them itself |
| 1 | an `ec` or `ecd` from before the block store | framed: a 4-byte length and zstd data, which `ec` compresses |
| 0 | a client that sends no `HELLO` | framed |

On versions 0 and 1, `ecd` decodes each stored value and keeps it raw, and frames each value
it returns. A stored value is the same whichever version wrote it, so the cache does not need
wiping when `ec` and `ecd` are upgraded at different times:

- a new `ec` with an older `ecd` falls back to version 1 and frames values itself;
- an older `ec` with a new `ecd` keeps sending framed values, which `ecd` decodes;
- an `ec` that sends a value that is not a valid framed value on version 0 or 1 is
  disconnected, and `ecd` logs `put <key>: bad value`.

The network protocol is negotiated the same way. A build host's `ecd` opens each connection
to a central server with `HELLO 2`, and the server answers with at most 2:

| Version | Used by | Values on the network |
|---|---|---|
| 2 | build hosts and central servers from 2026-12-31 on | raw: no compression on either side |
| 1 | older build hosts or central servers | framed, as on the socket at version 1 |

So build hosts and central servers of any age work together, in both directions, and the
central store is the same whichever version wrote it; see
[A central cache server](../setup/central-cache.md#connecting-build-hosts). Values travel
inside TLS, which detects any change in transit; each side checks a value against its stored
checksum before it sends it, and a value that arrives short is dropped.

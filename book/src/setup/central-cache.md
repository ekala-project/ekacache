# A central cache server

A central `ecd` listens on TCP with TLS 1.3. It holds one store for many hosts and keeps each
writer's entries apart in **namespaces**. Clients prove who they are with a client
certificate, a bearer token, or both.

## Turning it on

Point `EKACACHED_CONFIG` at a JSON file:

```json
{
  "listen": [
    {
      "address": "0.0.0.0:7643",
      "tls": {
        "cert": "/etc/ekacache/server.pem",
        "key": "/etc/ekacache/server.key",
        "client_ca": "/etc/ekacache/clients-ca.pem"
      }
    }
  ],
  "store": { "dir": "/var/lib/ekacache/central", "size": "2T", "shards": 16 },
  "identities": [
    { "name": "ci", "cert_dns": "ci.builders.example", "read": ["ci"], "write": "ci" },
    { "name": "dev", "token_sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "read": ["ci", "dev"], "write": "dev" },
    { "name": "readers", "token_sha256": "…", "read": ["ci"] }
  ]
}
```

With the file set and no socket argument, `ecd` runs as a central server only. Given a socket
path as well, one process serves both the local socket and the network listener.

`ecd` reads the file at startup. If anything in it is wrong, `ecd` prints
`ecd: config <path>: <problem>` and exits with status 2 before it touches any store.

## Namespaces and trust

Every identity has a `read` list and at most one `write` namespace:

- A PUT stores under the identity's `write` namespace. Without one, the identity is
  read-only and gets `ERR denied`.
- GET and HAS search the `read` namespaces in order. The first hit wins.

Two writers never see each other's entries unless one lists the other's namespace in `read`.
A typical setup lets trusted CI write `ci` and lets everyone read it. Developer machines or
pull-request builders write their own namespace and read `ci` first, so an untrusted host
cannot plant an entry that CI or other hosts will replay.

## Credentials

- **Client certificates.** With `client_ca` set, a client may present a certificate signed by
  that CA. It maps to an identity by `cert_dns`, a DNS name in its subjectAltName, or by
  `cert_sha256`, the SHA-256 of the certificate (DER) in lowercase hex. A certificate that
  fails verification fails the handshake. A valid one that maps to no identity still needs a
  token.
- **Tokens.** The config holds only the SHA-256 of each token, never the token itself:

  ```console
  $ printf %s "$TOKEN" | sha256sum
  ```

  A client sends the token once, right after connecting. A wrong token is logged as
  `auth <peer>: denied` and closes the connection.

## Limits

Network connections are hardened by default. Override any of these under `"limits"`:

| Field | Default | Meaning |
|---|---|---|
| `max_connections` | `1024` | open connections, all listeners together |
| `handshake_timeout_ms` | `10000` | from connect until authenticated |
| `idle_timeout_ms` | `300000` | an authenticated connection waiting for a request |
| `io_timeout_ms` | `30000` | a read or write inside a request that makes no progress |
| `max_put_memory` | `"1G"` | upload bodies held in memory at once; over it, a PUT gets `ERR busy` |
| `throttle_max_ms` | `1000` | the longest a request waits for its identity's rate limit before it gets `ERR busy` |
| `drain_timeout_ms` | `10000` | the longest a shutdown waits for connections and uploads to finish |

An identity can also have its own `max_connections`.

## Rate limits

An identity can be limited to a request rate, a byte rate, or both:

```json
{ "name": "pr", "token_sha256": "…", "read": ["ci", "pr"], "write": "pr",
  "requests_per_second": 500, "bytes_per_second": "200M" }
```

`requests_per_second` counts GET, HAS and PUT requests. `bytes_per_second` counts the value
bytes a GET sends and a PUT uploads; it takes a size like `size` does (`<n>[M|G|T]`, plain is
GiB). `0`, the default, means unlimited. All of an identity's connections share its limits.
PING, STATS and purges are free.

The limits are token buckets that hold one second's worth and refill continuously, so short
bursts pass at full speed. A request over the limit first waits, up to `throttle_max_ms`; the
time spent waiting is the `ekacache_net_throttled_seconds_total` metric. If it would have to
wait longer, it gets `ERR busy` and the connection stays open. Build hosts treat a slow or
busy server as a miss and compile locally, so keep `throttle_max_ms` below their
`deadline_ms`.

## Purging entries

An identity with `"admin": true` can drop entries from the central store:

| Request | Drops |
|---|---|
| `PURGE NS <ns>` | everything stored under namespace `<ns>` until now |
| `PURGE WRITER <name>` | everything identity `<name>` wrote until now, in any namespace |
| `CUTOFF <unix-ns>` | everything written before that time (nanoseconds since 1970) |

Each replies `OK <n>`, the number of entries dropped. Other identities get `ERR denied`. A
purge is kept in `store.dir/PURGES` and survives restarts; writes that arrive after it are
kept. Use `PURGE WRITER` when a credential leaked: revoke it with `SIGHUP` first, then purge
what it wrote. Build hosts that already fetched a purged value keep their local copy until
they evict it or their store is wiped.

## Rotating credentials

Edit the file and send `SIGHUP` (`systemctl reload`). `ecd` reads the whole file again and
logs `reload <path>: <n> identities`.

- **Identities.** Connections that are already open keep working under their identity's new
  permissions and rate limits. If the identity was removed, the connection's next request is
  refused and the connection is closed.
- **TLS files.** Every listener's `cert`, `key` and `client_ca` are read again, even if their
  paths did not change, so renewing a certificate in place and sending `SIGHUP` is enough.
  New connections use the new files; open ones keep their session.
- **Limits.** Take effect for new connections and requests. Connections over a lowered
  `max_connections` are not closed.

If the new file is invalid, or a TLS file cannot be read, `ecd` logs why and keeps the whole
old configuration. Changes to the `listen` addresses, `store`, `upstream` or `admin_listen`
need a restart; `ecd` logs that and keeps the old ones.

## Shutting down

With `EKACACHED_CONFIG` set, SIGINT and SIGTERM drain before `ecd` exits:

1. `ecd` logs `draining for up to <d>`, and `/readyz` on the
   [admin endpoint](../operating/monitoring.md#metrics-and-health-checks) answers `503`, so a
   load balancer stops sending new clients.
2. It stops accepting connections. Connections that have not authenticated yet are closed.
   The others finish the requests they have already sent, then close cleanly.
3. A build host's daemon keeps uploading its queue to its upstream.
4. When no network connection is left and nothing is queued, `ecd` logs `drained`, seals its
   stores and exits 0. After `drain_timeout_ms` it gives up, logs
   `drain timed out: <n> connections, <m> uploads left`, and exits 0 anyway.

Give a service manager more time than `drain_timeout_ms` before it sends SIGKILL.

## The store

The central store is split into `shards` independent pack stores under `store.dir`, each with
an equal share of the budget. The shard count is written to `store.dir/SHARDS` when the store
is created and cannot change afterwards: to use a different count, start with an empty
directory.

Each shard keeps its own pool of blocks (see [The store on disk](../operating/store.md#layout)),
shared by every namespace whose keys land in that shard; blocks are not shared across shards.
Purging
a key does not remove its blocks; they go when their pack is evicted.

Each record names the identity that wrote it and carries a checksum, checked on every read.
The network `STATS` line counts failed checks in `crc_errors`; see
[Monitoring](../operating/monitoring.md#the-daemon-log) for the log line.

## Connecting build hosts

On each build host, give the local `ecd` an `upstream` section in its own
`EKACACHED_CONFIG` file and start it with its socket as usual:

```json
{
  "upstream": {
    "servers": ["10.0.0.5:7643", "10.0.0.6:7643"],
    "tls": { "ca": "/etc/ekacache/server-ca.pem" },
    "token_file": "/run/secrets/ekacache-token"
  }
}
```

`ec` keeps talking to the local socket and needs no changes. The local `ecd` then:

- **Reads through.** A local miss asks the central server. A hit is stored locally and
  served from there, so the next lookup for that key stays on the host. HAS misses are
  asked too, but nothing is stored for them.
- **Reads ahead.** `ec` sends the lookups of a compile together (a C or C++ hit looks up
  four entries at once). The misses among them go to the central server as one batch, so a
  remote hit costs one round trip, not one per entry.
- **Shares fetches.** Several compiles missing the same key at once cause one request.
- **Uploads behind.** Each local store request is answered as soon as the local write is
  done; the key is then queued for upload. A full queue drops the upload. Values fetched
  from upstream are not uploaded again. After the first `ERR denied` (a read-only identity),
  the host stops uploading to that server. Set `"upload": false` to never upload.
- **Spreads keys.** With several servers, each key goes to one of them, chosen by
  rendezvous hashing, so adding or removing a server moves only that server's share. The
  servers do not talk to each other; each holds its own part of the cache.
- **Never stalls a build.** Every upstream step has a deadline. Any failure is a miss or a
  dropped upload. After `breaker_failures` failures in a row, a server is skipped for 1 s,
  then 2 s, 4 s and so on up to 60 s, and then tried once again.

| Field | Default | Meaning |
|---|---|---|
| `servers` | required | 1 to 16 central servers, as `ip:port` |
| `tls.ca` | required | CA that signed the servers' certificates |
| `tls.cert`, `tls.key` | none | client certificate, for a server with `client_ca` |
| `tls.server_name` | the IP | name to check the server's certificate against |
| `token_file` | none | file holding the bearer token; one trailing newline is removed |
| `upload` | `true` | upload local writes |
| `queue_entries` | `10000` | most keys waiting for upload |
| `connections` | `4` | most read connections per server (1 to 64) |
| `deadline_ms` | `2000` | time for one upstream step |
| `breaker_failures` | `5` | consecutive failures before a server is skipped |

The `upstream` section needs a local socket: in central-only mode it is a config error.
Changing `upstream` needs a restart.

Between a build host and a central server that are both from 2026-12-31 or later, values
cross the network raw (network protocol version 2): nothing is compressed or decoded on the
way, and each side checks a value against its stored checksum before sending it. When either
side is older, they speak version 1, where values cross as framed values (a 4-byte length and
zstd data): the local `ecd` compresses each upload at zstd level 1 and decodes each fetched
value before storing it, and the central server decodes each upload and frames each value it
sends. Build hosts and central servers of any age therefore work together. On version 1, a
central server answers an upload that is not a valid framed value with `ERR badvalue` and logs
`put <namespace>/<key>: bad value`; the build host drops that upload. A fetched value that
does not decode is a miss, logged as `upstream fill <key>: bad value`.

### One host as both

A build host can also be the team's central server. Give its config both a listener and an
`upstream` that points at that listener over loopback, with a token for an identity that
writes the host's namespace:

```json
{
  "listen": [{ "address": "0.0.0.0:7643",
               "tls": { "cert": "/etc/ekacache/server.pem", "key": "/etc/ekacache/server.key" } }],
  "store": { "dir": "/var/lib/ekacache/central", "size": "2T" },
  "identities": [
    { "name": "self", "token_sha256": "…", "read": ["ci"], "write": "ci" }
  ],
  "upstream": {
    "servers": ["127.0.0.1:7643"],
    "tls": { "ca": "/etc/ekacache/server-ca.pem", "server_name": "cache.example" },
    "token_file": "/run/secrets/ekacache-self-token"
  }
}
```

`server_name` must be a name in the listener's certificate. The local store and the central
store stay separate, so a value this host uses is kept in both.

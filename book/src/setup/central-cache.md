# A central cache server

> **Preview.** This release ships the server side only: an `ecd` can serve a shared, sharded
> store over TLS to authenticated clients. The local `ecd` does not forward to it yet, so
> `ec` on a build host does not use it on its own. Read-through and write-back from the local
> daemon come in a later release.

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

An identity can also have its own `max_connections`.

## Rotating credentials

Edit the file and send `SIGHUP`. `ecd` swaps in the new identities and logs
`reload <path>: <n> identities`. Connections that are already open keep working under their
identity's new permissions. If the identity was removed, the connection's next request is
refused and the connection is closed. If the new file is invalid, `ecd` logs why and keeps
the old identities. Changes to `listen`, `store` or `limits` need a restart.

## The store

The central store is split into `shards` independent pack stores under `store.dir`, each with
an equal share of the budget. The shard count is written to `store.dir/SHARDS` when the store
is created and cannot change afterwards: to use a different count, start with an empty
directory.

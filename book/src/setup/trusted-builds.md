# Trusted and untrusted builds

By default, every build that can reach `ecd`'s socket can write entries that every other build
on the machine will replay (see [Security and trust](security.md)). That is fine when you trust
everyone who can start a build. If one machine also builds code you don't trust, such as pull
requests from forks or users who are not in `trusted-users`, give those builds a socket of
their own that can read the cache but cannot write what trusted builds replay.

## How it works

`ecd` serves a second socket next to the usual one. Each socket has a list of **namespaces**
it reads and at most one it writes. A namespace is a separate store with its own size budget.
The store `ecd` always had is called `main`.

| Socket | Reads | Writes |
|---|---|---|
| trusted (the usual one) | `main` | `main` |
| untrusted, read-only | `main` | nothing: writes are accepted and thrown away |
| untrusted, with scratch | `main`, then `untrusted` | `untrusted` |

A build can't choose its socket. `ec` always connects to `/nix/var/nix/ekacache/socket` inside
the sandbox, and **Nix** decides which host directory is mounted there:

- `extra-sandbox-paths` maps the **untrusted** socket's directory for every build.
- A `pre-build-hook` maps the **trusted** socket's directory instead. Nix only runs a hook from
  `--option pre-build-hook` when a trusted user passes it, and only for the builds that
  command starts.

If the hook is missing or broken, builds fall back to the untrusted socket: they still get
hits, but they can't write anything trusted builds will replay.

Nothing changes for `ec`, for your derivations, or for the cache keys.

## On NixOS

```nix
services.ekacache = {
  enable = true;
  trust = {
    enable = true;
    # optional: let untrusted builds reuse their own earlier compiles
    scratch = "untrusted";
    scratchSize = "20G";
  };
};
nix.settings.sandbox = true;
```

This keeps the trusted socket at `/nix/var/nix/ekacache/socket` and adds an untrusted one at
`/nix/var/nix/ekacache-untrusted/socket`. It maps the untrusted directory into every build and
installs the trusted hook at `/etc/ekacache/trusted-pre-build-hook`.

## By hand

Write the config file named by `EKACACHED_CONFIG`:

```json
{
  "local": {
    "namespaces": { "untrusted": { "size": "20G" } },
    "sockets": [
      { "path": "/nix/var/nix/ekacache-untrusted/socket",
        "read": ["main", "untrusted"], "write": "untrusted" }
    ]
  }
}
```

Leave out `namespaces`, `read` and `write` for a read-only socket: `read` defaults to
`["main"]` and `write` to none. Start `ecd` with the trusted socket as usual
(`ecd /nix/var/nix/ekacache/socket`).

In `nix.conf`, map the **untrusted** directory into every build, in place of the usual
`extra-sandbox-paths = /nix/var/nix/ekacache` line:

```ini
sandbox = true
extra-sandbox-paths = /nix/var/nix/ekacache=/nix/var/nix/ekacache-untrusted
```

Then save the trusted hook somewhere `nix-daemon` can run it, for example
`/etc/ekacache/trusted-pre-build-hook`, mode `0755`:

```bash
#!/bin/sh
# Mount the trusted socket's directory where ec looks for it.
printf 'extra-sandbox-paths\n/nix/var/nix/ekacache=/nix/var/nix/ekacache\n\n'
```

The hook must print exactly these three lines: the word `extra-sandbox-paths`, one
`target=source` line, and an empty line. Its entry replaces the global one for the same target.

## Marking builds as trusted

Pass the hook only on commands that build code you trust:

```console
$ nix build .#foo --option pre-build-hook /etc/ekacache/trusted-pre-build-hook
```

Nix applies the option only if the user running the command is in `trusted-users`. Anyone else
gets a warning and their builds stay untrusted:

```text
warning: ignoring the client-specified setting 'pre-build-hook', because it is a restricted setting and you are not a trusted user
```

### On a shared machine

Users in `trusted-users` add the option when they want their builds to fill the cache. Nix
already treats trusted users as root, so this gives them nothing new. Everyone else's builds
read the cache and never write what others replay.

### In CI

Decide trust from **where the job came from**, not from the code it builds:

- Pass the hook for jobs of branches only maintainers can push to, such as `main`, release
  branches and channel jobs. Use the same rule you use for pushing to your binary cache.
- Never pass it for pull requests, including pull requests from branches in the same
  repository.

Every derivation a trusted job builds is part of the trusted branch, so it needs no further
check. Some things to watch:

- **The CI user must be in `trusted-users`**, or the option is silently ignored with a warning.
  That fails safe: the jobs still run, just without writing.
- **Keep `accept-flake-config = false`.** A trusted user that accepts a flake's `nixConfig`
  would let a pull request set `pre-build-hook` itself.
- **Remote builders don't get the hook.** See [Remote builders](#remote-builders).
- **One build serves every job that wants it.** If a pull request job is already building a
  derivation that a trusted job also needs, that build stays untrusted. Its writes are lost,
  but nothing is poisoned.

### Trusting by derivation instead

If you can't pass options per command, a global hook can decide from the derivation path that
Nix gives it as `$1`. A trusted job writes an allowlist of the derivations it builds, for
example `nix-store -qR $(nix eval --raw .#foo.drvPath)`, and the hook maps the trusted socket
only for paths on the list:

```bash
#!/usr/bin/env bash
# nix.conf: pre-build-hook = /etc/ekacache/allowlist-hook
drv=${1#/nix/store/}
case $drv in */* | .* | '') exit 0 ;; esac
if [ -e "/var/lib/ekacache/trusted-drvs/$drv" ]; then
  printf 'extra-sandbox-paths\n/nix/var/nix/ekacache=/nix/var/nix/ekacache\n\n'
fi
exit 0
```

The allowlist directory then becomes what you trust: only the trusted job may write to it.

## Remote builders

`--option pre-build-hook` is **not** passed on to remote builders. When Nix sends a build to a
machine from `builders` (or `/etc/nix/machines`), that machine's `nix-daemon` runs it with its
own `nix.conf`, and `ec` in the build talks to that machine's `ecd`. The trusted hook only
affects builds that run on the machine where the command was started.

So each remote builder has one trust level, set by its own `nix.conf`:

- A builder whose `extra-sandbox-paths` maps the **untrusted** socket (the NixOS `trust` setup)
  is safe for any job. Trusted jobs built there still only read the cache.
- A builder that maps the **trusted** socket writes `main` for every build it runs. Send it
  trusted jobs only: leave it out of the global `builders` setting and the machines file of
  any host that also runs untrusted builds, and name it with `--builders` on the commands of
  trusted jobs only.

A [derivation allowlist](#trusting-by-derivation-instead) hook set in the builder's own
`nix.conf` does run on the builder, if the allowlist is kept on that builder too.

## The scratch namespace

With `scratch` (or a `write` namespace in the config), untrusted builds store their compiles
in a namespace of their own:

- A retried or re-pushed untrusted build hits on its own earlier compiles.
- Trusted builds never read it, and it has its own budget, so filling it can't evict entries
  from `main`.
- Untrusted builds share it, so one untrusted build can still poison another's results. Leave
  `scratch` unset if untrusted outputs are used for anything that matters.
- Reads try `main` first. A change that edits a header finds `main`'s entry for that file,
  which no longer matches, and does not look at the scratch entry. Those files compile again
  on each push.

Only `main` is uploaded to a [central server](central-cache.md). Misses on either socket still
read through to it and fill `main`, because the central server's namespaces only hold what this
machine's trusted builds may already read.

## Checking it

- The daemon log has a line per socket:

  ```text
  namespace untrusted /var/cache/ekacache/ekacache/namespaces/untrusted budget 21474836480
  listening on /nix/var/nix/ekacache/socket, 16 slots, …
  listening on /nix/var/nix/ekacache-untrusted/socket, read main untrusted, write untrusted
  ```

- [Metrics](../operating/monitoring.md#metrics-and-health-checks) show
  `ekacache_local_puts_denied_total` (writes dropped on a read-only socket) and the scratch
  store as `ekacache_store_keys{role="local/untrusted"}`.
- `ekacache_local_unread_hits_total{namespace="untrusted",tool}` counts the compiles that
  missed for trusted builds although the untrusted namespace had their manifest: what the
  separation costs trusted builds. Compare it with `ekacache_local_queries_total`.
- From inside a build, `/nix/var/nix/ekacache` is the trusted directory only when the hook ran.

## Limits

- **Sandboxed builds only.** The separation comes from what Nix mounts, so it needs
  `sandbox = true`. With `sandbox = relaxed`, a derivation with `__noChroot = true` sees the
  host's file system and can reach the trusted socket.
- **Not on macOS.** Nix's macOS sandbox is off by default. Use separate machines there, each with
  its own [central server identity](central-cache.md#namespaces-and-trust).
- `local` is read at startup only: changing it needs a restart. Its
  [connection limits](configuring-ecd.md#connections) cover the trusted and untrusted sockets
  together.

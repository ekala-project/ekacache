# NixOS

The repository ships a NixOS module, `nixos/module.nix`, also available as
`nixosModules.ekacache` from `default.nix`. It runs `ecd` as a systemd service, maps its socket
into the build sandbox and writes the `EKACACHED_CONFIG` file for you.

The module adds the repository's overlay, `overlay.nix`, to `nixpkgs.overlays`, so the
system's package set has `pkgs.ekacache` (`ec`) and `pkgs.ekacached` (`ecd`), built with the
system's nixpkgs. Importing the module is all it takes; there are no packages to pass in.
Elsewhere, `overlays.default` from `default.nix` adds the same two packages.

## A build host

```nix
{ pkgs, ... }:
{
  imports = [ /path/to/ekacache/nixos/module.nix ];

  services.ekacache = {
    enable = true;
    size = "100G";
    clientPackage = pkgs.ekacache; # puts ec on PATH
  };
}
```

This gives you:

- `ecd /nix/var/nix/ekacache/socket` running as the system user `ekacache`, with its packs in
  `/var/cache/ekacache/ekacache/packs` (`XDG_CACHE_HOME=/var/cache/ekacache`);
- `extra-sandbox-paths = /nix/var/nix/ekacache` in `nix.conf`, so builds see the socket (see
  [Running ecd](running-ecd.md#make-the-socket-visible-to-builds));
- `Restart=always` and a stop timeout long enough for the drain and the store to close.

Compilers still have to go through `ec`; see [Hooking ec into a build](../builds/integration.md).

To use a central server, add an `upstream` section (see
[Connecting build hosts](central-cache.md#connecting-build-hosts)):

```nix
services.ekacache.settings.upstream = {
  servers = [ "10.0.0.5:7643" ];
  tls.ca = "/etc/ekacache/server-ca.pem";
  token_file = "/run/secrets/ekacache-token";
};
```

## A central server

Set `local.enable = false` to run `ecd` with no socket argument, as a central server only:

```nix
services.ekacache = {
  enable = true;
  local.enable = false;
  openFirewall = true; # the listen ports
  settings = {
    listen = [{
      address = "0.0.0.0:7643";
      tls = { cert = "/etc/ekacache/server.pem"; key = "/etc/ekacache/server.key"; };
    }];
    store = { dir = "/var/lib/ekacache/central"; size = "2T"; };
    identities = [
      { name = "ci"; token_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        read = [ "ci" ]; write = "ci"; }
      { name = "dev"; token_sha256 = "…"; read = [ "ci" "dev" ]; write = "dev";
        requests_per_second = 500; }
    ];
    limits = { max_connections = 4096; drain_timeout_ms = 30000; };
    admin_listen = "127.0.0.1:9643";
  };
};
```

`settings` is the config file of [A central cache server](central-cache.md), written as Nix.
The module writes it to the Nix store, which anyone on the host can read. Keep secrets out of
it: give identities as `token_sha256`, and point `token_file` and `tls.key` at files that
only the `ekacache` user can read.

The module creates the directories `ecd` writes (the socket's directory, `cacheDir`,
`coldDir`, `store.dir` and `store.cold_dir`), owned by `ekacache`; the service can write
nowhere else. Leaving `local.enable` on with `listen` set runs both roles in one process.

## Reload and stop

| Command | Signal | Effect |
|---|---|---|
| `systemctl reload ekacache` | SIGHUP | reloads identities, limits and TLS files ([Rotating credentials](central-cache.md#rotating-credentials)) |
| `systemctl stop ekacache` | SIGTERM | with a config, drains for up to `drain_timeout_ms`, then closes the stores and exits |
| `systemctl restart ekacache` | SIGTERM, then start | needed for `listen`, `store`, `upstream` and `admin_listen` |

The module links `settings` at `/etc/ekacache/ecd.json` and sets `EKACACHED_CONFIG` to that
path. With a listener, a rebuild that changes only `identities` or `limits` reloads
`ecd`, so rotating a token needs no restart; a change to `listen`, `store`, `upstream` or
`admin_listen` restarts it. After renewing a certificate in place, run `systemctl reload
ekacache`: a reload reads the TLS files again.

Without a listener SIGHUP terminates `ecd`, so the module defines no reload and any change to
`settings` restarts the service.

The stop timeout is `drain_timeout_ms` (10 s by default) plus 30 s, or plus 10 minutes with a
cold tier, whose pending moves the store waits for. Override it with
`systemd.services.ekacache.serviceConfig.TimeoutStopSec`.

## Metrics

With `admin_listen` set, Prometheus scrapes `http://<admin_listen>/metrics`, and load balancers
can use `/healthz` and `/readyz` (503 during the drain); see
[Monitoring](../operating/monitoring.md). The endpoint is plain HTTP with no authentication,
so `openAdminFirewall` is off by default: open it only on a trusted network.

## Options

All under `services.ekacache`:

| Option | Default | Meaning |
|---|---|---|
| `enable` | `false` | run `ecd` |
| `package` | `pkgs.ekacached` | the package holding `bin/ecd` |
| `clientPackage` | `null` | if set, added to `environment.systemPackages` (`pkgs.ekacache` for `ec`) |
| `local.enable` | `true` | serve the Unix socket and map it into the sandbox; `false` needs `settings.listen` |
| `socket` | `/nix/var/nix/ekacache/socket` | the socket path on the host; builds always see the default path |
| `cacheDir` | `/var/cache/ekacache` | `XDG_CACHE_HOME` |
| `size` | `null` (50 GiB) | `EKACACHED_SIZE`; a string like `"100G"` or an integer number of GiB |
| `coldDir` | `null` | `EKACACHED_COLD` |
| `coldSize` | `null` (unbounded) | `EKACACHED_COLD_SIZE`, as `size` |
| `slots` | `null` (the CPU count) | `EKACACHED_SLOTS` |
| `storeDir` | `builtins.storeDir` | `NIX_STORE_DIR`, the tree `IDS` answers for |
| `trust.enable` | `false` | give builds an untrusted socket by default and install the trusted hook ([Trusted and untrusted builds](trusted-builds.md)) |
| `trust.untrustedSocket` | `/nix/var/nix/ekacache-untrusted/socket` | the untrusted socket's path on the host |
| `trust.scratch` | `null` (read-only) | a local namespace untrusted builds write and read after `main` |
| `trust.scratchSize` | `null` (10 GiB) | its budget, as `size` |
| `trust.trustedHook` | (read-only) | the trusted `pre-build-hook`, also at `/etc/ekacache/trusted-pre-build-hook`; not passed on to remote builders |
| `settings` | `{}` | the `EKACACHED_CONFIG` file; empty means none |
| `openFirewall` | `false` | open the TCP ports of `settings.listen` |
| `openAdminFirewall` | `false` | open the TCP port of `settings.admin_listen` |

The local options (`socket`, `cacheDir`, `size`, `coldDir`, `coldSize`, `slots`, `storeDir`,
`trust`) have no effect with `local.enable = false`.

### `settings`

`settings` follows NixOS [RFC 42](https://github.com/NixOS/rfcs/blob/master/rfcs/0042-config-option.md):
it is the config file itself, and every field of
[the config file](central-cache.md) has a typed option, so a typo in a hash, a namespace, an
address or a budget fails the NixOS build instead of `ecd`'s start. Each section is a list
or set of these, named as in the file:

| Section | Options |
|---|---|
| `listen` (list) | `address`, `tls.cert`, `tls.key`, `tls.client_ca` |
| `store` | `dir`, `size`, `shards`, `cold_dir`, `cold_size` |
| `identities` (list) | `name`, `token_sha256`, `cert_dns`, `cert_sha256`, `read`, `write`, `max_connections`, `admin`, `requests_per_second`, `bytes_per_second` |
| `limits` | `max_connections`, `handshake_timeout_ms`, `idle_timeout_ms`, `io_timeout_ms`, `max_put_memory`, `throttle_max_ms`, `drain_timeout_ms` |
| `upstream` | `servers`, `tls.ca`, `tls.cert`, `tls.key`, `tls.server_name`, `token_file`, `upload`, `queue_entries`, `connections`, `deadline_ms`, `breaker_failures` |
| `local` | `max_connections`, `idle_timeout_ms`, `io_timeout_ms` (the local sockets' [connection limits](configuring-ecd.md#connections)); `trust` adds its sockets and namespaces |
| top level | `admin_listen` |

An option left at `null` is not written, so `ecd` uses its own default. Budgets (`size`,
`cold_size`, `max_put_memory`, `bytes_per_second`) take `"<n>[M|G|T]"` or an integer number
of GiB. A field with no option is written as given, but `ecd` rejects fields it does not know.

Private files (`tls.key`, `token_file`) must be strings, so a Nix path cannot copy a key
into the store by accident. Certificates may be Nix paths. The module also checks the rules
that span fields: `upstream.servers` has 1 to 16 entries, `upstream.tls.cert` and `.key` go
together, every identity has a credential and identity names are unique.

The module warns if `nix.settings.build-users-group` is not `nixbld`: `ecd` serves only build
users whose primary group is `nixbld` (see
[peer authentication](security.md)), so builds would get no cache.

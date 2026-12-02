# NixOS

The repository ships a NixOS module, `nixos/module.nix`, also available as
`nixosModules.ekacache` from `default.nix`. It runs `ecd` as a systemd service, maps its socket
into the build sandbox and writes the `EKACACHED_CONFIG` file for you.

## A build host

```nix
{ pkgs, ... }:
let
  ekacache = import /path/to/ekacache { inherit pkgs; };
in
{
  imports = [ ekacache.nixosModules.ekacache ];

  services.ekacache = {
    enable = true;
    size = "100G";
    clientPackage = ekacache.ekacache; # puts ec on PATH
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
| `package` | this repository's `ekacached` | the package holding `bin/ecd` |
| `clientPackage` | `null` | if set, added to `environment.systemPackages` (use the `ekacache` package for `ec`) |
| `local.enable` | `true` | serve the Unix socket and map it into the sandbox; `false` needs `settings.listen` |
| `socket` | `/nix/var/nix/ekacache/socket` | the socket path on the host; builds always see the default path |
| `cacheDir` | `/var/cache/ekacache` | `XDG_CACHE_HOME` |
| `size` | `null` (ecd's default) | `EKACACHED_SIZE` |
| `coldDir` | `null` | `EKACACHED_COLD` |
| `coldSize` | `null` | `EKACACHED_COLD_SIZE` |
| `slots` | `null` (ecd's default) | `EKACACHED_SLOTS` |
| `settings` | `{}` | the `EKACACHED_CONFIG` file; empty means none |
| `openFirewall` | `false` | open the TCP ports of `settings.listen` |
| `openAdminFirewall` | `false` | open the TCP port of `settings.admin_listen` |

The local options (`socket`, `cacheDir`, `size`, `coldDir`, `coldSize`, `slots`) have no
effect with `local.enable = false`.

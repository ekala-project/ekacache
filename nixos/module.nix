# NixOS module for ecd: the local cache daemon, a central server, or both.
#
# Implements the service side of behaviors/ecd-daemon.md (§Command line, §Environment, §Peer
# authentication, §Signals and shutdown) and behaviors/ecd-remote.md (§Command line and
# environment, §The config file, §Upstream, §Signals, §Reload, §Admin endpoint, §Drain, §Local
# sockets and namespaces). The unit follows book/src/setup/running-ecd.md; `trust` follows
# book/src/setup/trusted-builds.md.
#
# `settings` is the EKACACHED_CONFIG file in the style of NixOS RFC 42: a freeform JSON value
# whose documented fields (ecd-remote.md §The config file, §Upstream §Config) are typed options.
# An option left at null is not written, so ecd applies its own default.
#
# The module applies ../overlay.nix, so `pkgs.ekacache` (ec) and `pkgs.ekacached` (ecd) exist in
# the system's package set and nobody has to pass the packages in.
#
#   imports = [ /path/to/ekacache/nixos/module.nix ];
#   services.ekacache.enable = true;
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    optional
    optionals
    optionalAttrs
    types
    ;

  cfg = config.services.ekacache;
  format = pkgs.formats.json { };
  defaultSocket = "/nix/var/nix/ekacache/socket";

  # --- types for the config file's values (ecd-remote.md §The config file) ---

  # `<n>[M|G|T]`, no suffix = GiB, 0 = unbounded (adopted Q-DAEMON-1); an integer is GiB
  budget = types.coercedTo types.ints.unsigned toString (
    types.strMatching "[0-9]+[MmGgTt]?"
    // {
      description = "budget, <n>[M|G|T] (no suffix = GiB, 0 = unbounded)";
    }
  );
  # an IP literal and a port: names are not resolved (§Listener)
  address =
    types.strMatching "([0-9]{1,3}(\\.[0-9]{1,3}){3}|[[][0-9A-Fa-f:.]+(%[A-Za-z0-9_.-]+)?[]]):[0-9]{1,5}"
    // {
      description = "ip:port or [ipv6]:port";
    };
  hex64 = types.strMatching "[0-9a-f]{64}" // {
    description = "64 lowercase hex digits";
  };
  identityName = types.strMatching "[A-Za-z0-9._-]{1,64}" // {
    description = "identity name (1 to 64 of [A-Za-z0-9._-])";
  };
  namespace = types.strMatching "[a-z0-9][a-z0-9._-]{0,63}" // {
    description = "namespace (1 to 64 of [a-z0-9._-], starting with a letter or digit)";
  };
  # JSON integers in 1 ..= 2^31-1 (§Limits)
  int31 = types.ints.between 1 2147483647;
  int31OrZero = types.ints.between 0 2147483647;
  # a file ecd reads at run time. Private files (keys, tokens) are strings, never Nix paths,
  # so they cannot be copied into the world-readable store by accident.
  publicFile = types.either types.path types.str;
  privateFile = types.str;

  opt =
    type: description:
    mkOption {
      type = types.nullOr type;
      default = null;
      inherit description;
    };

  freeform =
    options:
    types.submodule {
      freeformType = format.type;
      inherit options;
    };

  listenerType = freeform {
    address = mkOption {
      type = address;
      example = "0.0.0.0:7643";
      description = "`ip:port` or `[ipv6]:port` to listen on. Port `0` picks a free port.";
    };
    tls = mkOption {
      description = "The listener's TLS files.";
      type = freeform {
        cert = mkOption {
          type = publicFile;
          description = "PEM file with the server certificate chain.";
        };
        key = mkOption {
          type = privateFile;
          description = "PEM file with the server's private key (PKCS#8, PKCS#1 or SEC1). Must be readable by the `ekacache` user.";
        };
        client_ca = opt publicFile ''
          PEM file of CA certificates that client certificates are verified against. With it,
          a client certificate is optional; without it, clients authenticate with a token only.
        '';
      };
    };
  };

  storeType = freeform {
    dir = mkOption {
      type = types.str;
      example = "/var/lib/ekacache/central";
      description = "Root of the central store. The module creates it, owned by `ekacache`.";
    };
    size = opt budget "Total hot budget. Null keeps ecd's default, 50 GiB.";
    shards = opt (types.ints.between 1 256) "Number of shards, fixed when the store is created. Null keeps ecd's default, 16.";
    cold_dir = opt types.str "Root of a cold tier, sharded the same way. The module creates it.";
    cold_size = opt budget "Cold budget. Null keeps ecd's default, 0 (unbounded).";
  };

  identityType = freeform {
    name = mkOption {
      type = identityName;
      description = "Unique name; appears in logs and the AUTH reply.";
    };
    token_sha256 = opt hex64 "SHA-256 of the bearer token's bytes. Never put the token itself here.";
    cert_dns = opt types.str "A client certificate valid for this DNS name maps to this identity.";
    cert_sha256 = opt hex64 "SHA-256 of the client's end-entity certificate (DER).";
    read = mkOption {
      type = types.listOf namespace;
      default = [ ];
      description = "Namespaces GET and HAS search, in this order.";
    };
    write = opt namespace "The one namespace PUT writes. Null makes the identity read-only.";
    max_connections = opt int31OrZero "At most this many authenticated connections at once. Null or `0`: only the global cap.";
    admin = opt types.bool "Whether the identity may send the purge verbs. Null keeps ecd's default, false.";
    requests_per_second = opt int31OrZero "Rate of GET, HAS and PUT requests. Null or `0`: unlimited.";
    bytes_per_second = opt budget "Rate of value bytes sent and received, as a budget. Null or `\"0\"`: unlimited.";
  };

  limitsType = freeform {
    max_connections = opt int31 "Open network connections, all listeners together. ecd's default: 1024.";
    handshake_timeout_ms = opt int31 "From accept until authentication is complete. ecd's default: 10000.";
    idle_timeout_ms = opt int31 "Waiting for the next request line. ecd's default: 300000.";
    io_timeout_ms = opt int31 "One read or write inside a request making no progress. ecd's default: 30000.";
    max_put_memory = opt budget "PUT bodies held in memory, all connections together (`\"0\"` = unlimited). ecd's default: `\"1G\"`.";
    throttle_max_ms = opt int31 "The longest a request waits for its identity's rate limit before `ERR busy`. ecd's default: 1000.";
    drain_timeout_ms = opt int31 "The longest shutdown waits for connections and uploads. ecd's default: 10000.";
  };

  # the local role's Unix sockets (ecd-remote.md §Local sockets and namespaces; adopted
  # Q-PROTO-9, ecd-protocol.md §Limits and timeouts). `trust` fills `namespaces` and `sockets`.
  localType = freeform {
    max_connections = opt int31 "Open connections on the local role's Unix sockets, all together; one more is closed at once. ecd's default: 8192.";
    idle_timeout_ms = opt int31 "How long a connection that holds no compile slot may wait for its next request. Never applies while a slot is held or waited for. ecd's default: 3600000.";
    io_timeout_ms = opt int31 "One read or write inside a request, or of a reply, making no progress. ecd's default: 60000.";
  };

  upstreamType = freeform {
    servers = mkOption {
      type = types.listOf address;
      example = [ "10.0.0.5:7643" ];
      description = "1 to 16 central servers, each `ip:port` (no name resolution).";
    };
    tls = mkOption {
      description = "How the servers are verified, and the client certificate.";
      type = freeform {
        ca = mkOption {
          type = publicFile;
          description = "PEM file of the CA certificates the servers are verified against.";
        };
        cert = opt publicFile "Client certificate (PEM). Set together with `key`.";
        key = opt privateFile "Client certificate's private key (PEM). Set together with `cert`; must be readable by the `ekacache` user.";
        server_name = opt types.str "DNS name every server's certificate must be valid for. Null: the certificate must be valid for the server's IP address.";
      };
    };
    token_file = opt privateFile "File holding the bearer token sent with AUTH, read once at startup; must be readable by the `ekacache` user.";
    upload = opt types.bool "Whether to upload local PUTs. ecd's default: true.";
    queue_entries = opt int31 "Most keys waiting for upload. ecd's default: 10000.";
    connections = opt (types.ints.between 1 64) "Most read connections per server. ecd's default: 4.";
    deadline_ms = opt int31 "The time budget of one upstream step. ecd's default: 2000.";
    breaker_failures = opt int31 "Consecutive failures that open a server's breaker. ecd's default: 5.";
  };

  settingsType = freeform {
    listen = mkOption {
      type = types.listOf listenerType;
      default = [ ];
      description = "Network listeners (TCP + TLS). At least one runs the central role and needs {option}`services.ekacache.settings.store`.";
    };
    store = opt storeType "The central store; required when `listen` is not empty.";
    identities = mkOption {
      type = types.listOf identityType;
      default = [ ];
      description = "Who may connect to the listeners and what they may do.";
    };
    limits = mkOption {
      type = limitsType;
      default = { };
      description = "Timeouts and caps for every listener, and the drain.";
    };
    upstream = opt upstreamType "The local role's central servers: read-through on misses and write-behind of local PUTs. Needs {option}`services.ekacache.local.enable`.";
    local = opt localType "The local role's Unix sockets: the connection cap and timeouts. The `trust` options add the sockets and namespaces. Needs {option}`services.ekacache.local.enable`.";
    admin_listen = opt address ''
      `ip:port` of the plain HTTP endpoint for `/metrics`, `/healthz` and `/readyz`. It has no
      TLS and no authentication: bind it to loopback or a private network.
    '';
  };

  # drop the nulls (ecd's defaults) and the empty top-level sections, so an unconfigured
  # module writes no file at all
  clean =
    v:
    if builtins.isAttrs v && !lib.isDerivation v then
      lib.mapAttrs (_: clean) (lib.filterAttrs (_: x: x != null) v)
    else if builtins.isList v then
      map clean v
    else
      v;
  userSettings = lib.filterAttrs (
    n: v:
    !(
      lib.elem n [
        "listen"
        "identities"
        "limits"
      ]
      && (v == [ ] || v == { })
    )
  ) (clean cfg.settings);

  # `trust` (book/src/setup/trusted-builds.md): the `local` section with one untrusted socket,
  # read-only or writing its own namespace (ecd-remote.md §Local sockets and namespaces)
  trust = cfg.trust;
  trustLocal = {
    namespaces = optionalAttrs (trust.scratch != null) {
      ${trust.scratch} = optionalAttrs (trust.scratchSize != null) {
        size = toString trust.scratchSize;
      };
    };
    sockets = [
      (
        {
          path = trust.untrustedSocket;
        }
        // optionalAttrs (trust.scratch != null) {
          read = [
            "main"
            trust.scratch
          ];
          write = trust.scratch;
        }
      )
    ];
  };
  settings =
    userSettings
    // optionalAttrs (cfg.local.enable && trust.enable) {
      local = (userSettings.local or { }) // trustLocal;
    };

  listen = settings.listen or [ ];
  hasListen = listen != [ ];
  configFile = format.generate "ecd.json" settings;
  # a stable path, so a changed file can be reloaded without changing the unit
  configPath = "/etc/ekacache/ecd.json";
  # what a reload does not pick up (ecd-remote.md §Reload step 4)
  restartSettings = lib.filterAttrs (
    n: _:
    lib.elem n [
      "listen"
      "store"
      "upstream"
      "admin_listen"
      "local"
    ]
  ) settings;

  # "ip:port" or "[ipv6]:port" -> port (behaviors/ecd-remote.md §Listener)
  portOf = addr: lib.toInt (lib.last (lib.splitString ":" addr));
  listenPorts = lib.filter (p: p != 0) (map (l: portOf l.address) listen);
  adminPorts = optional (settings ? admin_listen) (portOf settings.admin_listen);

  # directories ecd writes, created before it starts (ProtectSystem=strict makes the rest
  # read-only)
  socketDir = dirOf cfg.socket;
  untrustedDir = dirOf trust.untrustedSocket;
  socketDirs = [ socketDir ] ++ optional trust.enable untrustedDir;
  localDirs = optionals cfg.local.enable (
    socketDirs ++ [ cfg.cacheDir ] ++ optional (cfg.coldDir != null) cfg.coldDir
  );
  storeDirs =
    optional (settings ? store.dir) settings.store.dir
    ++ optional (settings ? store.cold_dir) settings.store.cold_dir;
  writableDirs = lib.unique (localDirs ++ storeDirs);

  hasCold = (cfg.local.enable && cfg.coldDir != null) || settings ? store.cold_dir;

  # SIGINT/SIGTERM with a config drain for up to drain_timeout_ms (default 10 s), then the
  # stores close, waiting for pending demotions; a cold tier on another filesystem can take
  # minutes (running-ecd.md §Example: a systemd unit)
  drainSeconds =
    if settings == { } then 0 else ((settings.limits.drain_timeout_ms or 10000) + 999) / 1000;
  stopTimeout = drainSeconds + (if hasCold then 600 else 30);

  # The socket's directory is mapped, so builds still see the socket after ecd restarts
  # (running-ecd.md §Make the socket visible to builds). A socket elsewhere is mapped to the
  # default in-sandbox path.
  sandboxPathFor =
    sock:
    if sock == defaultSocket then
      dirOf defaultSocket
    else if baseNameOf sock == "socket" then
      "${dirOf defaultSocket}=${dirOf sock}"
    else
      "${defaultSocket}=${sock}";
  # with `trust`, every build gets the untrusted socket unless a pre-build-hook says otherwise
  sandboxPath = sandboxPathFor (if trust.enable then trust.untrustedSocket else cfg.socket);

  # the pre-build-hook that gives a build the trusted socket: `nix build --option pre-build-hook
  # /etc/ekacache/trusted-pre-build-hook` (honoured for trusted users only). Its entry replaces
  # the global extra-sandbox-paths entry for the same target.
  trustedHook = pkgs.writeShellScript "ekacache-trusted-pre-build-hook" ''
    printf 'extra-sandbox-paths\n%s=%s\n\n' ${lib.escapeShellArg (dirOf defaultSocket)} ${lib.escapeShellArg socketDir}
  '';

  env = lib.filterAttrs (_: v: v != null) (
    {
      EKACACHED_CONFIG = if settings == { } then null else configPath;
    }
    // optionalAttrs cfg.local.enable {
      XDG_CACHE_HOME = cfg.cacheDir;
      EKACACHED_SIZE = cfg.size;
      EKACACHED_COLD = cfg.coldDir;
      EKACACHED_COLD_SIZE = cfg.coldSize;
      EKACACHED_SLOTS = if cfg.slots == null then null else toString cfg.slots;
      NIX_STORE_DIR = cfg.storeDir;
    }
  );

  upstreamTls = settings.upstream.tls or { };
  buildUsersGroup = config.nix.settings.build-users-group or "nixbld";
in
{
  options.services.ekacache = {
    enable = mkEnableOption "ecd, the ekacache daemon";

    package = mkOption {
      type = types.package;
      default = pkgs.ekacached;
      defaultText = lib.literalExpression "pkgs.ekacached";
      description = "The package holding `bin/ecd`.";
    };

    clientPackage = mkOption {
      type = types.nullOr types.package;
      default = null;
      example = lib.literalExpression "pkgs.ekacache";
      description = "If set, this package (holding `bin/ec`) is added to `environment.systemPackages`.";
    };

    local.enable = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Run the local role: serve `ec` on the Unix socket {option}`services.ekacache.socket` and
        map it into Nix build sandboxes. When false, ecd runs as a central server only and
        {option}`services.ekacache.settings.listen` needs at least one entry.
      '';
    };

    socket = mkOption {
      type = types.str;
      default = defaultSocket;
      description = ''
        Path of the Unix socket. ecd creates its parent directory and replaces whatever is at
        this path. Builds always see it at `${defaultSocket}`.
      '';
    };

    cacheDir = mkOption {
      type = types.str;
      default = "/var/cache/ekacache";
      description = "`XDG_CACHE_HOME` of the daemon; the local packs go in `<cacheDir>/ekacache/packs`.";
    };

    size = mkOption {
      type = types.nullOr budget;
      default = null;
      example = "100G";
      description = "`EKACACHED_SIZE`: the hot tier's budget, `<n>[M|G|T]` (no suffix = GiB, `0` = unbounded). Null keeps ecd's default, 50 GiB.";
    };

    coldDir = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/mnt/slow/ekacache";
      description = "`EKACACHED_COLD`: directory of a second, slower tier that takes what the hot tier pushes out.";
    };

    coldSize = mkOption {
      type = types.nullOr budget;
      default = null;
      example = "1T";
      description = "`EKACACHED_COLD_SIZE`: the cold tier's budget, same syntax as {option}`services.ekacache.size`. Null keeps ecd's default, 0 (unbounded).";
    };

    slots = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      description = "`EKACACHED_SLOTS`: the host-wide limit of concurrent compiles. Null keeps ecd's default, the number of CPUs ecd may run on.";
    };

    trust = {
      enable = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Separate trusted and untrusted builds (the book's "Trusted and untrusted builds").
          Builds get a second, untrusted socket by default: it reads the cache and does not
          write what other builds replay. A build gets {option}`services.ekacache.socket`,
          which reads and writes, only when its `nix` command passes
          `--option pre-build-hook /etc/ekacache/trusted-pre-build-hook` as a trusted user.
          Needs `nix.settings.sandbox = true`, and both sockets named `socket`.
        '';
      };

      untrustedSocket = mkOption {
        type = types.str;
        default = "/nix/var/nix/ekacache-untrusted/socket";
        description = ''
          Path of the untrusted socket. Its directory is mapped to `${dirOf defaultSocket}` in
          every build that the trusted hook does not map.
        '';
      };

      scratch = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "untrusted";
        description = ''
          A local namespace for untrusted builds: their PUTs are stored there and their reads
          search it after the trusted store, so a retried or re-pushed untrusted build hits on
          its own earlier compiles. Trusted builds never read it. Null: untrusted builds only
          read, and their PUTs are dropped.
        '';
      };

      scratchSize = mkOption {
        type = types.nullOr budget;
        default = null;
        example = "20G";
        description = "The scratch namespace's budget, `<n>[M|G|T]`. Null keeps ecd's default, 10 GiB.";
      };

      trustedHook = mkOption {
        type = types.path;
        readOnly = true;
        default = trustedHook;
        defaultText = lib.literalExpression "a script printing the trusted socket's sandbox path";
        description = ''
          The pre-build-hook that maps the trusted socket into a build, also linked at
          `/etc/ekacache/trusted-pre-build-hook`. Passed with `--option pre-build-hook`, it
          covers only builds that run on this machine: Nix does not pass it on to remote
          builders.
        '';
      };
    };

    storeDir = mkOption {
      type = types.str;
      default = builtins.storeDir;
      defaultText = lib.literalExpression "builtins.storeDir";
      description = "`NIX_STORE_DIR`: the only tree the IDS request answers for. Keep it the store `ec` was built for.";
    };

    settings = mkOption {
      type = settingsType;
      default = { };
      example = lib.literalExpression ''
        {
          upstream = {
            servers = [ "10.0.0.5:7643" ];
            tls.ca = "/etc/ekacache/server-ca.pem";
            token_file = "/run/secrets/ekacache-token";
          };
          admin_listen = "127.0.0.1:9643";
        }
      '';
      description = ''
        The `EKACACHED_CONFIG` file (JSON), linked at `/etc/ekacache/ecd.json`: listeners, the
        central store, identities, limits, upstream and `admin_listen`. Options left at null
        are not written and keep ecd's defaults; when nothing is set there is no config file.
        Fields without an option are passed through as given, and ecd rejects unknown ones.

        With a listener, a change to identities or limits alone reloads ecd on a rebuild;
        other changes restart it. The file is in the world-readable Nix store: put secrets in
        files referenced by path (`token_file`, `tls.key`) and give identities as
        `token_sha256`, never a token itself.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Open the TCP ports of {option}`services.ekacache.settings.listen`.";
    };

    openAdminFirewall = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Open the TCP port of {option}`services.ekacache.settings.admin_listen`. The admin
        endpoint is plain HTTP with no authentication: open it only on a trusted network.
      '';
    };
  };

  # unconditional, so pkgs.ekacache is there even with the service off (e.g. for clientPackage)
  config = lib.mkMerge [
    { nixpkgs.overlays = [ (import ../overlay.nix) ]; }
    (mkIf cfg.enable {
      assertions = [
        {
          assertion = cfg.local.enable || hasListen;
          message = "services.ekacache: with local.enable = false, settings.listen needs at least one listener";
        }
        {
          assertion = cfg.local.enable || !(settings ? upstream);
          message = "services.ekacache: settings.upstream needs the local role (local.enable = true)";
        }
        {
          assertion = cfg.local.enable || !(settings ? local);
          message = "services.ekacache: settings.local needs the local role (local.enable = true)";
        }
        {
          # the connection limits (adopted Q-PROTO-9) may sit next to what `trust` writes
          assertion =
            !(
              trust.enable
              && lib.any (n: (userSettings.local or { }) ? ${n}) [
                "namespaces"
                "sockets"
              ]
            );
          message = "services.ekacache: trust.enable writes settings.local.namespaces and settings.local.sockets itself; set one or the other";
        }
        {
          assertion =
            !trust.enable
            || (baseNameOf cfg.socket == "socket" && baseNameOf trust.untrustedSocket == "socket");
          message = "services.ekacache: with trust.enable, socket and trust.untrustedSocket must both be named `socket`";
        }
        {
          assertion = !trust.enable || socketDir != untrustedDir;
          message = "services.ekacache: socket and trust.untrustedSocket need different directories";
        }
        {
          assertion = !trust.enable || cfg.local.enable;
          message = "services.ekacache: trust.enable needs the local role (local.enable = true)";
        }
        {
          assertion = !hasListen || settings ? store;
          message = "services.ekacache: settings.listen needs settings.store";
        }
        {
          assertion =
            !(settings ? upstream)
            || (
              builtins.length settings.upstream.servers >= 1 && builtins.length settings.upstream.servers <= 16
            );
          message = "services.ekacache: settings.upstream.servers needs 1 to 16 entries";
        }
        {
          assertion = (upstreamTls ? cert) == (upstreamTls ? key);
          message = "services.ekacache: settings.upstream.tls.cert and .key go together";
        }
        {
          assertion = lib.all (i: i ? token_sha256 || i ? cert_dns || i ? cert_sha256) (
            settings.identities or [ ]
          );
          message = "services.ekacache: every identity in settings.identities needs token_sha256, cert_dns or cert_sha256";
        }
        {
          assertion =
            let
              names = map (i: i.name) (settings.identities or [ ]);
            in
            lib.length names == lib.length (lib.unique names);
          message = "services.ekacache: the names in settings.identities must be unique";
        }
      ];

      # ecd serves a build only if its primary group is nixbld (ecd-daemon.md §Peer
      # authentication), or its uid is in nix's auto-allocated range
      warnings =
        optional (cfg.local.enable && buildUsersGroup != "nixbld") ''
          services.ekacache: nix.settings.build-users-group is "${buildUsersGroup}", but ecd only
          serves build users whose primary group is "nixbld" (or auto-allocated uids). Builds will
          get no cache.
        ''
        ++ optional (trust.enable && (config.nix.settings.sandbox or true) != true) ''
          services.ekacache: trust.enable separates builds by what Nix mounts into the sandbox,
          but nix.settings.sandbox is not true: an unsandboxed build can reach the trusted socket.
        '';

      users.users.ekacache = {
        isSystemUser = true;
        group = "ekacache";
        description = "ekacache daemon";
      };
      users.groups.ekacache = { };

      systemd.tmpfiles.settings.ekacache = lib.genAttrs writableDirs (dir: {
        d = {
          user = "ekacache";
          group = "ekacache";
          # build users traverse the sockets' directories
          mode = if lib.elem dir socketDirs then "0755" else "0750";
        };
      });

      nix.settings.extra-sandbox-paths = mkIf cfg.local.enable [ sandboxPath ];

      environment.systemPackages = optional (cfg.clientPackage != null) cfg.clientPackage;

      networking.firewall.allowedTCPPorts =
        optionals cfg.openFirewall listenPorts ++ optionals cfg.openAdminFirewall adminPorts;

      environment.etc."ekacache/ecd.json" = mkIf (settings != { }) { source = configFile; };
      environment.etc."ekacache/trusted-pre-build-hook" = mkIf (cfg.local.enable && trust.enable) {
        source = trustedHook;
      };

      systemd.services.ekacache = {
        description = "ekacache daemon (compile cache and job slots)";
        wantedBy = [ "multi-user.target" ];
        after = [ "network.target" ];
        before = optional cfg.local.enable "nix-daemon.service";
        # with a listener, a rebuild that changes only identities or limits reloads;
        # anything else restarts (without a listener SIGHUP would terminate ecd)
        restartTriggers =
          if hasListen then [ (builtins.toJSON restartSettings) ] else optional (settings != { }) configFile;
        reloadTriggers = optional hasListen configFile;
        environment = env;

        serviceConfig = {
          ExecStart =
            "${cfg.package}/bin/ecd" + lib.optionalString cfg.local.enable " ${lib.escapeShellArg cfg.socket}";
          # SIGHUP reloads only with at least one listener; otherwise it terminates ecd
          # (ecd-remote.md §Signals), so there is no reload then
          ExecReload = mkIf hasListen "${pkgs.coreutils}/bin/kill -HUP $MAINPID";
          KillSignal = "SIGTERM";
          # a second SIGTERM is ignored (Q-DAEMON-6); SIGKILL after the timeout is safe
          TimeoutStopSec = lib.mkDefault stopTimeout;
          # whatever the exit status (running-ecd.md §Example: a systemd unit)
          Restart = "always";
          RestartSec = "1s";

          User = "ekacache";
          Group = "ekacache";
          UMask = "0027";
          LimitNOFILE = 1048576;

          ReadWritePaths = writableDirs;
          ProtectSystem = "strict";
          ProtectHome = true;
          PrivateTmp = true;
          PrivateDevices = true;
          NoNewPrivileges = true;
          CapabilityBoundingSet = "";
          AmbientCapabilities = "";
          RestrictAddressFamilies = [
            "AF_UNIX"
            "AF_INET"
            "AF_INET6"
          ];
          RestrictNamespaces = true;
          RestrictRealtime = true;
          RestrictSUIDSGID = true;
          LockPersonality = true;
          MemoryDenyWriteExecute = true;
          ProtectClock = true;
          ProtectControlGroups = true;
          ProtectHostname = true;
          ProtectKernelLogs = true;
          ProtectKernelModules = true;
          ProtectKernelTunables = true;
          SystemCallArchitectures = "native";
          SystemCallFilter = [
            "@system-service"
            "~@privileged"
          ];
        };
      };
    })
  ];
}

# NixOS module for ecd: the local cache daemon, a central server, or both.
#
# Implements the service side of behaviors/ecd-daemon.md (§Command line, §Environment, §Signals
# and shutdown) and behaviors/ecd-remote.md (§Command line and environment, §The config file,
# §Signals, §Reload, §Admin endpoint, §Drain). The unit follows book/src/setup/running-ecd.md.
#
#   imports = [ (import /path/to/ekacache { inherit pkgs; }).nixosModules.ekacache ];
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

  # the ekacache package and its ecd output, built with this system's pkgs
  ekacachePkgs = import ../default.nix { inherit pkgs; };

  settings = cfg.settings;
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
    ]
  ) settings;

  # "ip:port" or "[ipv6]:port" -> port (behaviors/ecd-remote.md §Listener)
  portOf = addr: lib.toInt (lib.last (lib.splitString ":" addr));
  listenPorts = lib.filter (p: p != 0) (map (l: portOf l.address) listen);
  adminPorts = optional (settings ? admin_listen) (portOf settings.admin_listen);

  # directories ecd writes, created before it starts (ProtectSystem=strict makes the rest
  # read-only)
  socketDir = dirOf cfg.socket;
  localDirs = optionals cfg.local.enable (
    [
      socketDir
      cfg.cacheDir
    ]
    ++ optional (cfg.coldDir != null) cfg.coldDir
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
  sandboxPath =
    if cfg.socket == defaultSocket then
      dirOf defaultSocket
    else if baseNameOf cfg.socket == "socket" then
      "${dirOf defaultSocket}=${socketDir}"
    else
      "${defaultSocket}=${cfg.socket}";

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
    }
  );
in
{
  options.services.ekacache = {
    enable = mkEnableOption "ecd, the ekacache daemon";

    package = mkOption {
      type = types.package;
      default = ekacachePkgs.ekacached;
      defaultText = lib.literalExpression "(import <ekacache> { inherit pkgs; }).ekacached";
      description = "The package holding `bin/ecd`.";
    };

    clientPackage = mkOption {
      type = types.nullOr types.package;
      default = null;
      example = lib.literalExpression "(import <ekacache> { inherit pkgs; }).ekacache";
      description = "If set, this package (holding `bin/ec`) is added to `environment.systemPackages`.";
    };

    local.enable = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Run the local role: serve `ec` on the Unix socket {option}`services.ekacache.socket` and
        map it into Nix build sandboxes. When false, ecd runs as a central server only and
        {option}`services.ekacache.settings` must have at least one `listen` entry.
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
      type = types.nullOr types.str;
      default = null;
      example = "100G";
      description = "`EKACACHED_SIZE`: the hot tier's budget, `<n>[M|G|T]` (no suffix = GiB, `0` = unbounded). Null keeps ecd's default.";
    };

    coldDir = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/mnt/slow/ekacache";
      description = "`EKACACHED_COLD`: directory of the cold tier.";
    };

    coldSize = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "1T";
      description = "`EKACACHED_COLD_SIZE`: the cold tier's budget, same syntax as {option}`services.ekacache.size`.";
    };

    slots = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      description = "`EKACACHED_SLOTS`: the job slot limit. Null keeps ecd's default.";
    };

    settings = mkOption {
      type = format.type;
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
        The `EKACACHED_CONFIG` file: listeners, the central store, identities, limits, upstream
        and `admin_listen`, linked at `/etc/ekacache/ecd.json`. Empty means no config file. With a
        listener, a change to identities or limits alone reloads ecd on a rebuild;
        other changes restart it. The file is written to the world-readable Nix store: put secrets in files referenced by path (`token_file`, `tls.key`) and give
        identities as `token_sha256`, never a token itself. Unknown fields are an error to ecd.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Open the TCP ports of the `listen` addresses in {option}`services.ekacache.settings`.";
    };

    openAdminFirewall = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Open the TCP port of `admin_listen`. The admin endpoint is plain HTTP with no
        authentication: open it only on a trusted network.
      '';
    };
  };

  config = mkIf cfg.enable {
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
        assertion = !hasListen || settings ? store;
        message = "services.ekacache: settings.listen needs settings.store";
      }
    ];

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
        # build users traverse the socket's directory
        mode = if dir == socketDir then "0755" else "0750";
      };
    });

    nix.settings.extra-sandbox-paths = mkIf cfg.local.enable [ sandboxPath ];

    environment.systemPackages = optional (cfg.clientPackage != null) cfg.clientPackage;

    networking.firewall.allowedTCPPorts =
      optionals cfg.openFirewall listenPorts ++ optionals cfg.openAdminFirewall adminPorts;

    environment.etc."ekacache/ecd.json" = mkIf (settings != { }) { source = configFile; };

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
  };
}

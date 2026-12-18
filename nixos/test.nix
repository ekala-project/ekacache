# NixOS VM test of nixos/module.nix: one central server and two build hosts, each running the
# module's unit with its hardening. Checks, under systemd:
#
# - both roles start (ProtectSystem, SystemCallFilter and MemoryDenyWriteExecute allow ecd);
# - the admin endpoint over the network (behaviors/ecd-remote.md §Admin endpoint);
# - write-behind from one host and read-through on the other (§Write-behind, §Local GET);
# - a sandboxed Nix build reaches the socket at the default path (book/src/setup/running-ecd.md
#   §Make the socket visible to builds; ecd-daemon.md §Peer authentication);
# - `systemctl reload` reloads (ecd-remote.md §Reload);
# - `systemctl stop` drains and exits 0 before TimeoutStopSec (§Drain);
# - a host whose central server is gone answers MISS (§Breaker);
# - the module's overlay provides pkgs.ekacache, so clientPackage puts ec on PATH.
#
#   nix-build -A tests.nixos
{
  pkgs ? import <nixpkgs> { },
}:
let
  token = "vm-test-token-0123456789";
  tokenSha256 = builtins.hashString "sha256" token;

  # a CA and a server certificate for the DNS name "central"
  certs = pkgs.runCommand "ekacache-test-certs" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir $out
    cd $out
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
      -subj /CN=ekacache-test-ca -keyout ca.key -out ca.pem
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
      -subj /CN=central -keyout server.key -out server.csr
    printf 'subjectAltName=DNS:central\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n' > ext
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
      -extfile ext -out server.pem
    rm ca.key server.csr ext
  '';

  # a build that talks to the socket from inside the sandbox
  # (storePath gives the paths their context, so the sandbox mounts them; system.extraDependencies
  # puts them in the VM's store)
  probe = pkgs.writeText "probe.nix" ''
    let
      bash = builtins.storePath ${pkgs.bash};
      socat = builtins.storePath ${pkgs.socat};
    in
    derivation {
      name = "ekacache-sandbox-probe";
      system = "${pkgs.stdenv.hostPlatform.system}";
      builder = "''${bash}/bin/bash";
      args = [ "-c" "printf 'HELLO 2\\nGET o/vmtest\\n' | ''${socat}/bin/socat -t5 - UNIX-CONNECT:/nix/var/nix/ekacache/socket > $out" ];
    }
  '';

  builder =
    { nodes, pkgs, ... }:
    {
      imports = [ ./module.nix ];
      services.ekacache = {
        enable = true;
        # an integer budget is GiB (the module writes EKACACHED_SIZE=2)
        size = 2;
        # from the module's overlay
        clientPackage = pkgs.ekacache;
        settings = {
          upstream = {
            servers = [ "${nodes.central.networking.primaryIPAddress}:7643" ];
            tls = {
              ca = "${certs}/ca.pem";
              server_name = "central";
            };
            token_file = "/etc/ekacache/token";
          };
          limits.drain_timeout_ms = 5000;
        };
      };
      environment.etc."ekacache/token" = {
        text = token;
        mode = "0400";
        user = "ekacache";
      };
      environment.systemPackages = [ pkgs.socat ];
      system.extraDependencies = [
        pkgs.bash
        pkgs.socat
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
    };
in
pkgs.testers.runNixOSTest {
  name = "ekacache";
  # the module adds its overlay to nixpkgs.overlays
  node.pkgsReadOnly = false;

  nodes = {
    central = {
      imports = [ ./module.nix ];
      services.ekacache = {
        enable = true;
        local.enable = false;
        openFirewall = true;
        openAdminFirewall = true;
        settings = {
          listen = [
            {
              address = "0.0.0.0:7643";
              tls = {
                cert = "${certs}/server.pem";
                key = "${certs}/server.key";
              };
            }
          ];
          store = {
            dir = "/var/lib/ekacache-central";
            size = "1G";
            shards = 4;
          };
          identities = [
            {
              name = "builder";
              token_sha256 = tokenSha256;
              read = [ "ci" ];
              write = "ci";
            }
          ];
          limits.drain_timeout_ms = 5000;
          admin_listen = "0.0.0.0:9643";
        };
      };
    };
    builder1 = builder;
    builder2 = builder;
  };

  testScript = ''
    sock = "/nix/var/nix/ekacache/socket"

    # protocol version 2 (ecd-protocol.md §HELLO): values are raw, as written here
    def ask(machine, request):
        out = machine.succeed(f"printf 'HELLO 2\\n{request}' | socat -t5 - UNIX-CONNECT:{sock}")
        assert out.startswith("OK 2\n"), out
        return out[len("OK 2\n"):]

    def journal(machine):
        return machine.succeed("journalctl -u ekacache.service -o cat")

    start_all()

    with subtest("both roles start under the unit's hardening"):
        central.wait_for_unit("ekacache.service")
        central.wait_for_open_port(7643)
        central.wait_for_open_port(9643)
        for b in (builder1, builder2):
            b.wait_for_unit("ekacache.service")
            b.wait_for_file(sock)
            b.succeed(f"test \"$(stat -c %a {sock})\" = 666")
            b.succeed("ec --help >/dev/null")

    with subtest("admin endpoint over the network"):
        assert builder1.succeed("curl -fsS http://central:9643/healthz") == "ok\n"
        assert builder1.succeed("curl -fsS http://central:9643/readyz") == "ready\n"
        # grep without -q: it reads all of its input, so the writer never meets a closed pipe,
        # which pipefail would turn into a failure once the output outgrows the pipe buffer
        builder1.succeed("curl -fsS http://central:9643/metrics | grep '^ekacache_build_info' >/dev/null")

    with subtest("write-behind on one host, read-through on the other"):
        assert ask(builder1, "PUT o/vmtest 5\\nhello") == "OK\n"
        central.wait_until_succeeds(
            "curl -fsS http://127.0.0.1:9643/metrics"
            " | grep -E '^ekacache_store_namespace_keys\\{.*namespace=\"ci\".*\\} 1$'",
            timeout=30,
        )
        assert ask(builder2, "GET o/vmtest\\n") == "OK 5\nhello"
        builder2.succeed("curl -fsS http://central:9643/metrics | grep 'ekacache_net_hits_total' >/dev/null")

    with subtest("a sandboxed build reaches the socket"):
        builder2.succeed("nix-store --version")
        out = builder2.succeed(
            "nix-build --option sandbox true --option substituters ''' --no-out-link ${probe}"
        ).strip()
        assert builder2.succeed(f"cat {out}") == "OK 2\nOK 5\nhello", "sandbox probe"

    with subtest("systemctl reload re-reads the config"):
        central.succeed("systemctl reload ekacache.service")
        central.wait_until_succeeds(
            "journalctl -u ekacache.service -o cat | grep 'reload /etc/ekacache/ecd.json: 1 identities' >/dev/null"
        )
        central.succeed("systemctl is-active ekacache.service")
        assert builder1.succeed("curl -fsS http://central:9643/readyz") == "ready\n"

    with subtest("systemctl stop drains and exits 0"):
        central.succeed("systemctl stop ekacache.service")
        text = journal(central)
        assert "draining for up to 5s" in text, text
        assert "drained" in text, text
        central.succeed("test \"$(systemctl show -P Result ekacache.service)\" = success")
        central.succeed("test \"$(systemctl show -P ExecMainStatus ekacache.service)\" = 0")

    with subtest("a host without its central server answers MISS"):
        assert ask(builder1, "GET o/absent\\n") == "MISS\n"
        assert ask(builder1, "GET o/vmtest\\n") == "OK 5\nhello"

    with subtest("a build host drains on stop"):
        builder1.succeed("systemctl stop ekacache.service")
        assert "drained" in journal(builder1)
        builder1.succeed("test \"$(systemctl show -P Result ekacache.service)\" = success")
  '';
}

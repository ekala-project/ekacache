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
# - the module's overlay provides pkgs.ekacache, so clientPackage puts ec on PATH;
# - with `trust`, a build gets the untrusted socket and writes only its scratch namespace, the
#   trusted pre-build-hook gives a trusted user's build the trusted socket, and the daemon ignores
#   that hook from a user who is not trusted (book/src/setup/trusted-builds.md; ecd-remote.md
#   §Local sockets and namespaces).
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

  # a build that sends `requests` to the socket from inside the sandbox and keeps the replies;
  # each name is a different derivation, so it is built again. A PUT body is followed directly
  # by the next request: an empty line would be a malformed request, and ecd would hang up.
  socketProbe =
    name: requests:
    pkgs.writeText "${name}.nix" ''
      let
        bash = builtins.storePath ${pkgs.bash};
        socat = builtins.storePath ${pkgs.socat};
      in
      derivation {
        name = "${name}";
        system = "${pkgs.stdenv.hostPlatform.system}";
        requests = ${builtins.toJSON requests};
        builder = "''${bash}/bin/bash";
        args = [ "-c" "printf %s \"$requests\" | ''${socat}/bin/socat -t5 - UNIX-CONNECT:/nix/var/nix/ekacache/socket > $out" ];
      }
    '';
  untrustedProbe = socketProbe "ekacache-untrusted-probe" "HELLO 2\nGET o/trusted\nPUT o/untrusted 1\nuGET o/untrusted\n";
  trustedProbe = socketProbe "ekacache-trusted-probe" "HELLO 2\nPUT o/fromtrusted 1\nt";
  userProbe = socketProbe "ekacache-user-probe" "HELLO 2\nPUT o/fromuser 1\nx";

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
    # one host running trusted and untrusted builds (book/src/setup/trusted-builds.md)
    shared = {
      imports = [ ./module.nix ];
      services.ekacache = {
        enable = true;
        size = 1;
        trust = {
          enable = true;
          scratch = "untrusted";
          scratchSize = "1G";
        };
        # adopted Q-PROTO-9: merged with the sockets and namespaces `trust` writes
        settings.local.max_connections = 512;
      };
      users.users.alice.isNormalUser = true;
      environment.systemPackages = [ pkgs.socat ];
      system.extraDependencies = [
        pkgs.bash
        pkgs.socat
      ];
      nix.settings.substituters = pkgs.lib.mkForce [ ];
    };
  };

  testScript = ''
    sock = "/nix/var/nix/ekacache/socket"

    # protocol version 2 (ecd-protocol.md §HELLO): values are raw, as written here
    def ask(machine, request, path=sock):
        out = machine.succeed(f"printf 'HELLO 2\\n{request}' | socat -t5 - UNIX-CONNECT:{path}")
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

    with subtest("trust: builds get the untrusted socket unless the trusted hook maps the other"):
        shared.wait_for_unit("ekacache.service")
        shared.wait_for_file(sock)
        shared.wait_for_file("/nix/var/nix/ekacache-untrusted/socket")
        shared.succeed(
            "journalctl -u ekacache.service -o cat"
            " | grep 'ekacache-untrusted/socket, read main untrusted, write untrusted' >/dev/null"
        )
        shared.succeed("grep -E '\"max_connections\": ?512' /etc/ekacache/ecd.json")
        assert ask(shared, "PUT o/trusted 5\\nhello") == "OK\n"
        build = "nix-build --option sandbox true --option substituters ''' --no-out-link"
        # no hook: reads main, writes scratch, and main does not see it
        out = shared.succeed(f"{build} ${untrustedProbe}").strip()
        got = shared.succeed(f"cat {out}")
        assert got == "OK 2\nOK 5\nhelloOK\nOK 1\nu", f"untrusted probe: {got!r}"
        assert ask(shared, "GET o/untrusted\\n") == "MISS\n"
        # root is a trusted user: its hook maps the trusted socket
        hook = "--option pre-build-hook /etc/ekacache/trusted-pre-build-hook"
        out = shared.succeed(f"{build} {hook} ${trustedProbe}").strip()
        got = shared.succeed(f"cat {out}")
        assert got == "OK 2\nOK\n", f"trusted probe: {got!r}"
        assert ask(shared, "GET o/fromtrusted\\n") == "OK 1\nt"
        # alice is not: the daemon drops her hook and the build stays untrusted
        out = shared.succeed(f"su - alice -c \"{build} {hook} ${userProbe}\" 2>&1")
        assert "ignoring the client-specified setting 'pre-build-hook'" in out, out
        assert ask(shared, "GET o/fromuser\\n") == "MISS\n"
        # it went to scratch, which the untrusted socket reads
        assert ask(shared, "GET o/fromuser\\n", "/nix/var/nix/ekacache-untrusted/socket") == "OK 1\nx"

    with subtest("a build host drains on stop"):
        builder1.succeed("systemctl stop ekacache.service")
        assert "drained" in journal(builder1)
        builder1.succeed("test \"$(systemctl show -P Result ekacache.service)\" = success")
  '';
}

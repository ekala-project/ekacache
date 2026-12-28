//! `ec stats` end to end (`behaviors/ec-cache-commands.md §ec stats`, adopted 2026-12-23).
//!
//! A fake ecd socket and a fake admin endpoint pin the exact bytes; the last test runs against
//! the real ecd of `$EC_RUST_ECD` and is skipped without it.
#![allow(clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ekacache_testkit::busy::CommandBusyExt as _;

use common::EC;

const STATS: &str = "gets=18234 hits=15022 puts=3480 ids=9120 slots=6 waiting=0 keys=41877 \
                     packs=37 bytes=8811204608 live=8402107392 up_gets=4 up_hits=1 \
                     cc_hits=2580 cc_new=410 cc_changed=110 cc_gone=20 rustc_hits=0 rustc_new=0 \
                     rustc_changed=0 rustc_gone=0 go_hits=0 go_new=0 go_changed=0 go_gone=0 \
                     cc_timed=2000 cc_saved_cpu_us=3723000000 cc_saved_wall_us=61000000 \
                     rustc_timed=0 rustc_saved_cpu_us=0 rustc_saved_wall_us=0";

/// What `STATS` above renders as, after the header line.
const STATS_REPORT: &str = "\n\
    Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts\n\
    Slots:    6 in use, 0 waiting\n\
    \n\
    Queries:\n\
    \x20 C/C++:        3120 queries, 2580 hits (82.7%)\n\
    \x20               540 misses: 410 new-key, 110 inputs-changed, 20 object-gone\n\
    \x20               saved 1h 2m CPU, 1m 1s wall over 2000 timed hits\n\
    \n\
    Store:\n\
    \x20 Entries:      41877 in 37 packs\n\
    \x20 On disk:      8.2 GiB\n\
    \x20 Live:         7.8 GiB of 8.2 GiB (95.4%)\n";

/// A `/metrics` page; `{start}` is replaced by the start time.
const PAGE: &str = "# HELP ekacache_build_info 1\n\
    # TYPE ekacache_build_info gauge\n\
    ekacache_build_info{version=\"0.2.0\"} 1\n\
    ekacache_start_time_seconds {start}.250\n\
    ekacache_draining 0\n\
    ekacache_store_keys{role=\"local\"} 41877\n\
    ekacache_store_packs{role=\"local\"} 37\n\
    ekacache_store_bytes{role=\"local\",tier=\"0\"} 8811204608\n\
    ekacache_store_budget_bytes{role=\"local\",tier=\"0\"} 53687091200\n\
    ekacache_store_live_bytes{role=\"local\"} 8402107392\n\
    ekacache_store_crc_errors_total{role=\"local\"} 2\n\
    ekacache_store_puts_dropped_total{role=\"local\"} 120\n\
    ekacache_store_queue_puts{role=\"local\"} 0\n\
    ekacache_local_gets_total 18234\n\
    ekacache_local_hits_total 15022\n\
    ekacache_local_puts_total 3480\n\
    ekacache_local_slots 6\n\
    ekacache_local_slots_waiting 0\n\
    ekacache_local_slots_limit 16\n\
    ekacache_local_queries_total{tool=\"rustc\",outcome=\"hit\"} 402\n\
    ekacache_local_queries_total{tool=\"rustc\",outcome=\"new_key\"} 150\n\
    ekacache_local_timed_hits_total{tool=\"rustc\"} 400\n\
    ekacache_local_saved_cpu_seconds_total{tool=\"rustc\"} 90061.500000\n\
    ekacache_local_saved_wall_seconds_total{tool=\"rustc\"} 7200.000000\n";

/// What `PAGE` renders as, after the header line.
const PAGE_REPORT: &str = "\n\
    Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts\n\
    Slots:    6 of 16 in use, 0 waiting\n\
    \n\
    Queries:\n\
    \x20 Rust:         552 queries, 402 hits (72.8%)\n\
    \x20               150 misses: 150 new-key\n\
    \x20               saved 1d 1h CPU, 2h 0m wall over 400 timed hits\n\
    \n\
    Store:\n\
    \x20 Entries:      41877 in 37 packs\n\
    \x20 Main tier:    8.2 GiB of 50.0 GiB (16.4%)\n\
    \x20 Live:         7.8 GiB of 8.2 GiB (95.4%)\n\
    \x20 Write queue:  empty\n\
    \x20 Duplicates:   120 dropped\n\
    \x20 Errors:       2 checksum errors\n";

/// A short directory for sockets (`sun_path` is 108 bytes).
fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("es")
        .tempdir_in("/tmp")
        .unwrap()
}

/// `ec stats <args>` with only `PATH`, `EKACACHE_SOCK` and `EKACACHED_CONFIG` set. A config
/// path is always given, so the host's `/etc/ekacache/ecd.json` is never read.
fn ec_stats(sock: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(EC)
        .arg("stats")
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("EKACACHE_SOCK", sock)
        .env("EKACACHED_CONFIG", config)
        .output_busy()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A fake ecd at `<dir>/s`: `OK 2` to `HELLO 2`, `reply` to `STATS`; `None` hangs up at once.
fn fake_daemon(dir: &Path, reply: Option<&'static str>) -> PathBuf {
    let sock = dir.join("s");
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut w) = conn else { return };
            let Some(reply) = reply else { continue };
            let mut r = BufReader::new(w.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = match line.as_str() {
                    "HELLO 2\n" => w.write_all(b"OK 2\n"),
                    "STATS\n" => w.write_all(format!("{reply}\n").as_bytes()),
                    _ => break,
                };
                line.clear();
            }
        }
    });
    sock
}

/// A fake admin endpoint on 127.0.0.1 that answers every request with `reply` and records each
/// request head.
fn fake_admin(reply: String) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { return };
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) == 1 {
                head.push(b[0]);
            }
            seen.lock().unwrap().push(text(&head));
            let _ = c.write_all(reply.as_bytes());
        }
    });
    (addr, heads)
}

fn http_200(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// `PAGE` served by a fake admin endpoint, started 3 days, 4 hours and 5 minutes ago.
fn page_admin() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let start = now() - (3 * 86_400 + 4 * 3600 + 300);
    fake_admin(http_200(&PAGE.replace("{start}", &start.to_string())))
}

#[test]
fn usage_and_bad_addresses() {
    let dir = short_dir();
    let (sock, cfg) = (dir.path().join("none"), dir.path().join("none.json"));
    let usage = "usage: ec stats [--admin <ip:port>]\n";
    for help in ["--help", "-h"] {
        let o = ec_stats(&sock, &cfg, &[help]);
        assert_eq!((o.status.code(), text(&o.stdout)), (Some(0), usage.into()));
        assert_eq!(text(&o.stderr), "");
    }
    for args in [
        &["x"][..],
        &["--admin"],
        &["--help", "x"],
        &["--admin", "1.2.3.4:5", "x"],
    ] {
        let o = ec_stats(&sock, &cfg, args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert_eq!(text(&o.stderr), usage, "{args:?}");
        assert_eq!(text(&o.stdout), "");
    }
    for bad in ["localhost:1", "127.0.0.1", "::1:80", ""] {
        let o = ec_stats(&sock, &cfg, &["--admin", bad]);
        assert_eq!(o.status.code(), Some(2), "{bad}");
        assert_eq!(
            text(&o.stderr),
            format!("ec: stats: bad address \"{bad}\": want ip:port\n")
        );
    }
}

#[test]
fn no_daemon() {
    let dir = short_dir();
    let sock = dir.path().join("none");
    // the config file does not exist: no address, and nothing said about it
    let o = ec_stats(&sock, &dir.path().join("none.json"), &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stdout), "");
    assert_eq!(
        text(&o.stderr),
        format!("ec: stats: cannot connect to {}\n", sock.display())
    );
}

#[test]
fn from_the_socket() {
    let dir = short_dir();
    let sock = fake_daemon(dir.path(), Some(STATS));
    let o = ec_stats(&sock, &dir.path().join("none.json"), &[]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    assert_eq!(
        text(&o.stdout),
        format!("ecd at {}\n{STATS_REPORT}", sock.display())
    );
}

#[test]
fn socket_failures() {
    // the peer check closes the connection before anything is read
    let dir = short_dir();
    let sock = fake_daemon(dir.path(), None);
    let o = ec_stats(&sock, &dir.path().join("none.json"), &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stdout), "");
    assert_eq!(
        text(&o.stderr),
        format!(
            "ec: stats: {} hung up; on Linux, run as root or as ecd's user\n",
            sock.display()
        )
    );

    let dir = short_dir();
    let sock = fake_daemon(dir.path(), Some("gets=1 hits=1 puts=1"));
    let o = ec_stats(&sock, &dir.path().join("none.json"), &[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr),
        format!("ec: stats: {}: bad reply\n", sock.display())
    );
}

#[test]
fn from_metrics_with_admin_flag() {
    let dir = short_dir();
    let (addr, heads) = page_admin();
    let o = ec_stats(
        &dir.path().join("none"),
        &dir.path().join("none.json"),
        &["--admin", &addr.to_string()],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    let out = text(&o.stdout);
    let (header, rest) = out.split_once('\n').unwrap();
    // the start time was 3d 4h 5m ago when the page was made; allow for a slow run
    assert_eq!(header, format!("ecd 0.2.0 at {addr}, up 3d 4h"));
    assert_eq!(rest, PAGE_REPORT);
    assert_eq!(
        *heads.lock().unwrap(),
        [format!(
            "GET /metrics HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )]
    );
}

#[test]
fn admin_listen_from_the_config_file() {
    let dir = short_dir();
    let (addr, _) = page_admin();
    let cfg = dir.path().join("ecd.json");
    // an unspecified IP is reached on loopback
    std::fs::write(
        &cfg,
        format!(
            r#"{{"admin_listen": "0.0.0.0:{}", "listen": []}}"#,
            addr.port()
        ),
    )
    .unwrap();
    let o = ec_stats(&dir.path().join("none"), &cfg, &[]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    assert!(
        text(&o.stdout).starts_with(&format!("ecd 0.2.0 at {addr}, up 3d 4h\n")),
        "{}",
        text(&o.stdout)
    );
}

#[test]
fn a_chosen_socket_skips_the_default_config() {
    // EKACACHED_CONFIG unset and EKACACHE_SOCK set: /etc/ekacache/ecd.json, which describes the
    // default daemon, is not read, even on a host where it names an admin endpoint
    let dir = short_dir();
    let sock = fake_daemon(dir.path(), Some(STATS));
    let o = Command::new(EC)
        .arg("stats")
        .env_clear()
        .env("EKACACHE_SOCK", &sock)
        .output_busy()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    assert_eq!(
        text(&o.stdout),
        format!("ecd at {}\n{STATS_REPORT}", sock.display())
    );
}

#[test]
fn unusable_config_files_are_reported() {
    let dir = short_dir();
    let sock = fake_daemon(dir.path(), Some(STATS));
    for body in [
        "{",
        "[]",
        r#"{"admin_listen": "localhost:9643"}"#,
        r#"{"admin_listen": 9643}"#,
    ] {
        let cfg = dir.path().join("bad.json");
        std::fs::write(&cfg, body).unwrap();
        let o = ec_stats(&sock, &cfg, &[]);
        assert_eq!(o.status.code(), Some(0), "{body}");
        assert_eq!(
            text(&o.stderr),
            format!("ec: stats: {}: no usable admin_listen\n", cfg.display()),
            "{body}"
        );
        assert!(text(&o.stdout).starts_with("ecd at "), "{body}");
    }
    // no admin_listen, or null: the socket, silently
    for body in [r#"{"listen": []}"#, r#"{"admin_listen": null}"#] {
        let cfg = dir.path().join("plain.json");
        std::fs::write(&cfg, body).unwrap();
        let o = ec_stats(&sock, &cfg, &[]);
        assert_eq!(o.status.code(), Some(0), "{body}");
        assert_eq!(text(&o.stderr), "", "{body}");
    }
}

#[test]
fn metrics_failures_fall_back_to_the_socket() {
    let dir = short_dir();
    let sock = fake_daemon(dir.path(), Some(STATS));
    let cfg = dir.path().join("none.json");
    let report = format!("ecd at {}\n{STATS_REPORT}", sock.display());

    // nothing listening: the connect error
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let o = ec_stats(&sock, &cfg, &["--admin", &closed.to_string()]);
    assert_eq!(
        (o.status.code(), text(&o.stdout)),
        (Some(0), report.clone())
    );
    let err = text(&o.stderr);
    assert!(
        err.starts_with(&format!("ec: stats: http://{closed}/metrics: "))
            && err.ends_with("; asking the socket\n"),
        "{err}"
    );

    for (reply, reason) in [
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 10\r\n\r\nnot found\n".to_owned(),
            "HTTP/1.1 404 Not Found",
        ),
        (String::new(), "empty reply"),
        (http_200("some_other_metric 1\n"), "not an ecd metrics page"),
    ] {
        let (addr, _) = fake_admin(reply);
        let o = ec_stats(&sock, &cfg, &["--admin", &addr.to_string()]);
        assert_eq!(
            (o.status.code(), text(&o.stdout)),
            (Some(0), report.clone())
        );
        assert_eq!(
            text(&o.stderr),
            format!("ec: stats: http://{addr}/metrics: {reason}; asking the socket\n")
        );
    }
}

/// A real ecd with `admin_listen` on a free port, killed on drop. `cfg` is a config file
/// naming the port it bound, for ec to read.
struct Ecd {
    child: Child,
    sock: PathBuf,
    admin: SocketAddr,
    cfg: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Ecd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_ecd(bin: &Path) -> Ecd {
    let dir = short_dir();
    let (sock, cfg, log) = (
        dir.path().join("s"),
        dir.path().join("ecd.json"),
        dir.path().join("log"),
    );
    // port 0, read back from the log: a port found free here could be taken first
    std::fs::write(&cfg, r#"{"admin_listen": "127.0.0.1:0"}"#).unwrap();
    let child = Command::new(bin)
        .arg(&sock)
        .env("XDG_CACHE_HOME", dir.path().join("cache"))
        .env("EKACACHED_SLOTS", "2")
        .env("EKACACHED_CONFIG", &cfg)
        .stderr(std::fs::File::create(&log).unwrap())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let t = Instant::now();
    let want = "admin listening on http ";
    let admin = loop {
        let l = std::fs::read_to_string(&log).unwrap_or_default();
        if let Some(i) = l.find(want) {
            let rest = &l[i + want.len()..];
            if let Some(end) = rest.find('\n') {
                break rest[..end].parse().unwrap();
            }
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "ecd did not start: {l}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let cfg = dir.path().join("bound.json");
    std::fs::write(&cfg, format!(r#"{{"admin_listen": "{admin}"}}"#)).unwrap();
    Ecd {
        child,
        sock,
        admin,
        cfg,
        _dir: dir,
    }
}

#[test]
fn against_ecd() {
    let Some(bin) = std::env::var_os("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD not set: skipped");
        return;
    };
    let d = start_ecd(Path::new(&bin));
    let value = d.sock.with_file_name("value");
    std::fs::write(&value, b"hello").unwrap();
    let put = Command::new(EC)
        .args(["cache", "put", "o/k"])
        .arg(&value)
        .env_clear()
        .env("EKACACHE_SOCK", &d.sock)
        .output_busy()
        .unwrap();
    assert_eq!(put.status.code(), Some(0));
    // a manifest that is not there: one cc query, a new key (ecd-protocol.md §Query outcomes)
    let get = Command::new(EC)
        .args(["cache", "get", "m/nope"])
        .arg(d.sock.with_file_name("got"))
        .env_clear()
        .env("EKACACHE_SOCK", &d.sock)
        .output_busy()
        .unwrap();
    assert_eq!(get.status.code(), Some(1), "{}", text(&get.stderr));

    // STATS first: it waits for the queued PUT (ecd-protocol.md §STATS), the scrape does not
    let none = d.sock.with_file_name("none.json");
    let o = ec_stats(&d.sock, &none, &[]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    for want in [
        format!("ecd at {}\n\n", d.sock.display()),
        "Lookups:  1 gets, 0 hits (0.0%), 1 puts\n".into(),
        "Slots:    0 in use, 0 waiting\n".into(),
        "\nQueries:\n  C/C++:        1 query, 0 hits (0.0%)\n                1 miss: 1 new-key\n"
            .into(),
        "  Entries:      1 in 1 pack\n".into(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in\n{out}");
    }

    let o = ec_stats(&d.sock, &d.cfg, &[]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    let out = text(&o.stdout);
    let version = env!("CARGO_PKG_VERSION");
    for want in [
        format!("ecd {version} at {}, up ", d.admin),
        "Lookups:  1 gets, 0 hits (0.0%), 1 puts\n".into(),
        "Slots:    0 of 2 in use, 0 waiting\n".into(),
        "\nQueries:\n  C/C++:        1 query, 0 hits (0.0%)\n                1 miss: 1 new-key\n"
            .into(),
        "\nStore:\n  Entries:      1 in 1 pack\n".into(),
        "  Main tier:    ".into(),
        " of 50.0 GiB (0.0%)\n".into(),
        "  Write queue:  empty\n".into(),
        "  Duplicates:   0 dropped\n".into(),
        "  Errors:       none\n".into(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in\n{out}");
    }
    assert!(!out.contains("Central store:"), "{out}");
}

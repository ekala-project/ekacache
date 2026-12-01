//! The local role with an upstream (`behaviors/ecd-remote.md` §Upstream, R3a): local ecds on
//! Unix sockets in this process, talking TLS to an in-process central server. Read-through
//! and backfill, HAS forwarding, write-behind, coalescing, the breaker, uploads denied, and the
//! STATS fields.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{InProc, PATIENCE, eventually};
use ekacached::central::CentralStore;
use ekacached::config::{Config, UpstreamCfg};
use ekacached::log::{LogCapture, Logger};
use ekacached::net::{self, NetCtx};
use ekacached::upstream::Upstream;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SanType};
use tokio::sync::Notify;

const CI: &str = "ci-token-0123456789abcdef";
const RO: &str = "ro-token-0123456789abcdef";

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;
    sha2::Sha256::digest(b)
        .iter()
        .fold(String::new(), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// A CA and a server certificate for 127.0.0.1, written to `dir`.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Files {
        let dir = tempfile::tempdir().unwrap();
        let ca_key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.distinguished_name.push(DnType::CommonName, "test ca");
        let ca = p.self_signed(&ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["cache.example".to_owned()]).unwrap();
        p.subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
        let cert = p.signed_by(&key, &ca, &ca_key).unwrap();
        std::fs::write(dir.path().join("ca.pem"), ca.pem()).unwrap();
        std::fs::write(dir.path().join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
        std::fs::write(dir.path().join("ci.token"), format!("{CI}\n")).unwrap();
        std::fs::write(dir.path().join("ro.token"), format!("{RO}\r\n")).unwrap();
        Files { dir }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_owned()
    }
}

/// The central server, on its own runtime so that stopping it drops every connection.
struct Central {
    rt: Option<tokio::runtime::Runtime>,
    addr: SocketAddr,
    ctx: Arc<NetCtx>,
    stop: Arc<Notify>,
}

impl Central {
    fn start(files: &Files, addr: &str) -> Central {
        let json = format!(
            r#"{{"listen": [{{"address": "{addr}",
                 "tls": {{"cert": "{}", "key": "{}"}}}}],
                "store": {{"dir": "{}", "shards": 2}},
                "identities": [
                  {{"name": "ci", "token_sha256": "{}", "read": ["ci"], "write": "ci"}},
                  {{"name": "ro", "token_sha256": "{}", "read": ["ci"]}}
                ]}}"#,
            files.path("cert.pem"),
            files.path("key.pem"),
            files.path("central"),
            sha256_hex(CI.as_bytes()),
            sha256_hex(RO.as_bytes()),
        );
        let cfg = Config::parse(json.as_bytes()).unwrap();
        let (log, _) = Logger::capture();
        let tls = net::tls::server_config(&cfg.listen[0].tls).unwrap();
        let store = CentralStore::open(cfg.store.as_ref().unwrap(), &log).unwrap();
        let tcp = ekacached::daemon::listen_tcp(cfg.listen[0].address).unwrap();
        let addr = tcp.local_addr().unwrap();
        let ctx = Arc::new(NetCtx::new(store, cfg.identities, cfg.limits, log));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _g = rt.enter();
            tokio::net::TcpListener::from_std(tcp).unwrap()
        };
        let stop = Arc::new(Notify::new());
        let (c, s) = (Arc::clone(&ctx), Arc::clone(&stop));
        rt.spawn(async move { net::accept_loop(&listener, tls, &c, &s).await });
        Central {
            rt: Some(rt),
            addr,
            ctx,
            stop,
        }
    }

    fn stats(&self) -> String {
        String::from_utf8(self.ctx.stats_line()).unwrap()
    }

    fn stop(mut self) {
        self.stop.notify_one();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
        let _ = self.ctx.store.close();
    }
}

impl Drop for Central {
    fn drop(&mut self) {
        self.stop.notify_one();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

/// An upstream config: `extra` is JSON fields after `servers`, `tls` and `token_file`.
fn upstream_cfg(files: &Files, addr: SocketAddr, token: &str, extra: &str) -> UpstreamCfg {
    let json = format!(
        r#"{{"upstream": {{"servers": ["{addr}"], "tls": {{"ca": "{}"}},
             "token_file": "{}"{}{extra}}}}}"#,
        files.path("ca.pem"),
        files.path(token),
        if extra.is_empty() { "" } else { ", " },
    );
    Config::parse(json.as_bytes()).unwrap().upstream.unwrap()
}

fn local(cfg: UpstreamCfg) -> InProc {
    InProc::with_upstream(move |log| Upstream::new(&cfg, log).unwrap())
}

/// One `name=value` field of a STATS line.
fn field(stats: &str, name: &str) -> i64 {
    stats
        .split_whitespace()
        .find_map(|f| f.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("{name} in {stats:?}"))
        .parse()
        .unwrap()
}

fn logs(l: &LogCapture) -> Vec<String> {
    l.lines()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect()
}

#[test]
fn a_put_on_one_host_is_a_hit_on_another() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let b = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let mut ca = a.connect();
    ca.put(b"o/k", b"value-from-a");
    ca.put(b"o/big", &vec![9u8; 5 << 20]);
    assert!(
        eventually(|| field(&ca.stats(), "up_puts") == 2),
        "{}",
        ca.stats()
    );
    assert_eq!(field(&central.stats(), "keys"), 2);

    let mut cb = b.connect();
    assert_eq!(cb.get(b"o/k").unwrap(), b"value-from-a");
    // spooled on the way in
    assert!(cb.get(b"o/big").unwrap() == vec![9u8; 5 << 20]);
    assert_eq!(cb.get(b"o/none"), None);
    // backfilled: the second GET is local
    assert_eq!(cb.get(b"o/k").unwrap(), b"value-from-a");
    let s = cb.stats();
    assert_eq!(
        (
            field(&s, "gets"),
            field(&s, "hits"),
            field(&s, "up_gets"),
            field(&s, "up_hits")
        ),
        (4, 3, 3, 2),
        "{s}"
    );
    assert_eq!(field(&s, "keys"), 2);
    // backfilled values are not uploaded again
    assert_eq!(
        (field(&s, "up_puts"), field(&s, "up_queued")),
        (0, 0),
        "{s}"
    );
    assert!(s.ends_with("up_dropped=0 up_open=0"), "{s}");

    // HAS asks upstream on a local miss and stores nothing
    ca.put(b"o/h", b"h");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 3));
    cb.send(b"HAS o/h\nHAS o/nope\n");
    assert_eq!(cb.line_str(), "1\n");
    assert_eq!(cb.line_str(), "0\n");
    assert_eq!(field(&cb.stats(), "keys"), 2);
}

#[test]
fn stats_line_is_unchanged_without_an_upstream() {
    let plain = InProc::start(2);
    assert!(!plain.connect().stats().contains("up_"));
}

#[test]
fn identical_misses_share_one_fetch() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let mut ca = a.connect();
    ca.put(b"o/shared", &vec![1u8; 1 << 20]);
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 1));
    let gets_before = field(&central.stats(), "gets");
    let b = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let mut c = b.connect();
            std::thread::spawn(move || c.get(b"o/shared").map(|v| v.len()))
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), Some(1 << 20));
    }
    assert_eq!(field(&central.stats(), "gets") - gets_before, 1);
}

#[test]
fn a_dead_server_opens_the_breaker_and_a_probe_closes_it() {
    let files = Files::new();
    // a free port with nothing listening
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let a = local(upstream_cfg(
        &files,
        addr,
        "ci.token",
        r#""deadline_ms": 500, "breaker_failures": 2"#,
    ));
    let mut c = a.connect();
    let t = Instant::now();
    for i in 0..4 {
        assert_eq!(c.get(format!("o/{i}").as_bytes()), None);
    }
    assert!(t.elapsed() < PATIENCE);
    let s = c.stats();
    // two failures opened it; the next GETs did not go upstream
    assert_eq!(
        (
            field(&s, "up_gets"),
            field(&s, "up_fails"),
            field(&s, "up_open")
        ),
        (2, 2, 1),
        "{s}"
    );
    let label = addr.to_string();
    assert!(
        logs(&a.logs).iter().any(
            |l| l.starts_with(&format!("upstream {label}: unreachable ("))
                && l.ends_with("); local only for 1s")
        ),
        "{:?}",
        logs(&a.logs)
    );
    // a PUT while the breaker is open: queued, then dropped
    c.put(b"o/p", b"x");
    assert!(eventually(|| field(&c.stats(), "up_dropped") == 1));

    // the server comes up on that port; after the period a probe closes the breaker
    let central = Central::start(&files, &label);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(c.get(b"o/after"), None);
    let s = c.stats();
    assert_eq!((field(&s, "up_gets"), field(&s, "up_open")), (3, 0), "{s}");
    assert!(logs(&a.logs).contains(&format!("upstream {label}: back")));

    // and a server that goes away later is a miss, not an error
    central.stop();
    assert_eq!(c.get(b"o/gone"), None);
    c.send(b"PING\n");
}

#[test]
fn a_read_only_identity_stops_uploading_after_denied() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ro.token", ""));
    let mut c = a.connect();
    c.put(b"o/1", b"a");
    assert!(eventually(|| field(&c.stats(), "up_dropped") == 1));
    let line = format!("upstream {}: uploads denied", central.addr);
    assert!(logs(&a.logs).contains(&line), "{:?}", logs(&a.logs));
    // no longer queued, so not counted again; reads still work
    c.put(b"o/2", b"b");
    std::thread::sleep(Duration::from_millis(100));
    let s = c.stats();
    assert_eq!(
        (
            field(&s, "up_dropped"),
            field(&s, "up_queued"),
            field(&s, "up_puts")
        ),
        (1, 0, 0),
        "{s}"
    );
    assert_eq!(logs(&a.logs).iter().filter(|l| **l == line).count(), 1);
    assert_eq!(c.get(b"o/none"), None);
    assert_eq!(field(&c.stats(), "up_fails"), 0);
}

#[test]
fn a_full_queue_drops_uploads() {
    let files = Files::new();
    // nothing listens: the uploader fails slowly while PUTs pile up
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let a = local(upstream_cfg(
        &files,
        addr,
        "ci.token",
        r#""queue_entries": 2, "upload": true"#,
    ));
    let mut c = a.connect();
    for i in 0..20 {
        c.put(format!("o/{i}").as_bytes(), b"v");
    }
    // the same key twice is queued once
    assert!(eventually(|| {
        let s = c.stats();
        field(&s, "up_queued") == 0 && field(&s, "up_dropped") == 20
    }));
}

#[test]
fn upload_false_queues_nothing() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(
        &files,
        central.addr,
        "ci.token",
        r#""upload": false"#,
    ));
    let mut c = a.connect();
    c.put(b"o/1", b"a");
    std::thread::sleep(Duration::from_millis(100));
    let s = c.stats();
    assert_eq!(
        (
            field(&s, "up_queued"),
            field(&s, "up_dropped"),
            field(&s, "up_puts")
        ),
        (0, 0, 0)
    );
    assert_eq!(field(&central.stats(), "keys"), 0);
}

#[test]
fn bad_files_are_config_errors() {
    let files = Files::new();
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let mut cfg = upstream_cfg(&files, addr, "ci.token", "");
    std::fs::write(files.path("empty.token"), "\n").unwrap();
    cfg.token_file = Some(files.path("empty.token"));
    let e = Upstream::new(&cfg, Logger::capture().0).err().unwrap();
    assert_eq!(
        e,
        format!(
            "upstream token_file {}: bad token",
            files.path("empty.token")
        )
    );
    cfg.token_file = Some(files.path("none.token"));
    let e = Upstream::new(&cfg, Logger::capture().0).err().unwrap();
    assert_eq!(
        e,
        format!(
            "upstream token_file {0}: open {0}: no such file or directory",
            files.path("none.token")
        )
    );
    cfg.token_file = None;
    cfg.ca = files.path("key.pem");
    let e = Upstream::new(&cfg, Logger::capture().0).err().unwrap();
    assert!(
        e.starts_with(&format!("upstream tls ca {}: ", files.path("key.pem"))),
        "{e}"
    );
}

#[test]
fn rendezvous_spreads_keys_and_is_stable() {
    let files = Files::new();
    let json = format!(
        r#"{{"upstream": {{"servers": ["10.0.0.1:1", "10.0.0.2:1", "10.0.0.3:1"],
             "tls": {{"ca": "{}"}}}}}}"#,
        files.path("ca.pem")
    );
    let cfg = Config::parse(json.as_bytes()).unwrap().upstream.unwrap();
    let up = Upstream::new(&cfg, Logger::capture().0).unwrap();
    let mut counts = [0usize; 3];
    for i in 0..3000 {
        counts[up.server_for(format!("o/{i}").as_bytes())] += 1;
    }
    assert!(counts.iter().all(|&n| n > 800), "{counts:?}");
    // removing a server only moves the keys it had
    let json2 = json.replace(r#", "10.0.0.3:1""#, "");
    let cfg2 = Config::parse(json2.as_bytes()).unwrap().upstream.unwrap();
    let up2 = Upstream::new(&cfg2, Logger::capture().0).unwrap();
    for i in 0..3000 {
        let k = format!("o/{i}");
        let before = up.server_for(k.as_bytes());
        if before != 2 {
            assert_eq!(up2.server_for(k.as_bytes()), before, "{k}");
        }
    }
}

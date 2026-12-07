//! Load test for the central server (`implementation/14-ecd-remote.md` §Phases, R4): N client
//! connections pipelining PUTs and GETs at a real `ecd` over TLS, reporting throughput and the
//! server's peak RSS.
//!
//! ```console
//! $ cargo build --release -p ekacached
//! $ cargo run --release -p ekacached --example load -- target/release/ecd [clients] [secs] [value-bytes] [depth]
//! ```
//!
//! Defaults: 64 clients, 10 s, 4096-byte values, 32 requests in flight per connection. Each
//! client writes `depth` PUTs of distinct keys, then reads them back with `depth` pipelined
//! GETs, and repeats. Linux only (the RSS comes from `/proc/<pid>/status`).
//!
//! Bodies are framed values (`behaviors/ecd-remote.md` §Bodies): each value is pseudo-random
//! bytes, framed once with `ekacache_core::frame`, so the server decodes every PUT and frames
//! every GET at close to `value-bytes` on the wire.

// a benchmark harness: a panic is the failure report
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::format_collect
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rcgen::{CertificateParams, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, ServerName};

const TOKEN: &str = "load-test-token-0123456789";

fn arg<T: std::str::FromStr>(args: &[String], i: usize, default: T) -> T {
    args.get(i).and_then(|a| a.parse().ok()).unwrap_or(default)
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// `VmHWM` and `VmRSS` of a process, in KiB.
fn rss(pid: u32) -> (u64, u64) {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| {
        s.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (field("VmHWM:"), field("VmRSS:"))
}

struct Stream {
    s: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
}

impl Stream {
    fn connect(addr: &str, cfg: &Arc<rustls::ClientConfig>) -> BufReader<Stream> {
        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(300)))
            .unwrap();
        let conn = rustls::ClientConnection::new(
            Arc::clone(cfg),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        BufReader::with_capacity(
            256 << 10,
            Stream {
                s: rustls::StreamOwned::new(conn, tcp),
            },
        )
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.s.read(buf)
    }
}

fn line(r: &mut BufReader<Stream>) -> String {
    let mut l = String::new();
    r.read_line(&mut l).unwrap();
    assert!(!l.is_empty(), "server closed the connection");
    l
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bin = PathBuf::from(
        args.first()
            .expect("usage: load <ecd> [clients] [secs] [value-bytes] [depth]"),
    );
    let clients: usize = arg(&args, 1, 64);
    let secs: u64 = arg(&args, 2, 10);
    let vsize: usize = arg(&args, 3, 4096);
    let depth: usize = arg(&args, 4, 32);

    let dir = tempfile::tempdir().unwrap();
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    p.subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let cert = p.self_signed(&key).unwrap();
    let path = |n: &str| dir.path().join(n).to_str().unwrap().to_owned();
    std::fs::write(path("cert.pem"), cert.pem()).unwrap();
    std::fs::write(path("key.pem"), key.serialize_pem()).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let config = format!(
        r#"{{"listen": [{{"address": "{addr}", "tls": {{"cert": "{}", "key": "{}"}}}}],
            "store": {{"dir": "{}", "size": "8G", "shards": 16}},
            "identities": [{{"name": "load", "token_sha256": "{}", "read": ["load"], "write": "load"}}],
            "limits": {{"max_connections": 4096}}}}"#,
        path("cert.pem"),
        path("key.pem"),
        path("central"),
        sha256_hex(TOKEN.as_bytes()),
    );
    std::fs::write(path("ekacache.json"), config).unwrap();
    let mut child = Command::new(&bin)
        .env_clear()
        .env("EKACACHED_CONFIG", path("ekacache.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start ecd");
    let pid = child.id();
    let start = Instant::now();
    while TcpStream::connect(&addr).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "ecd did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (idle_hwm, _) = rss(pid);

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(cert.der().to_vec()))
        .unwrap();
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"ekacache/1".to_vec()];
    let cfg = Arc::new(cfg);

    let stop = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..clients)
        .map(|c| {
            let (cfg, addr, stop, ops, bytes) = (
                Arc::clone(&cfg),
                addr.clone(),
                Arc::clone(&stop),
                Arc::clone(&ops),
                Arc::clone(&bytes),
            );
            std::thread::spawn(move || {
                let mut r = Stream::connect(&addr, &cfg);
                r.get_mut()
                    .s
                    .write_all(format!("HELLO 1\nAUTH {TOKEN}\n").as_bytes())
                    .unwrap();
                assert_eq!(line(&mut r), "OK 1\n");
                assert_eq!(line(&mut r), "OK load\n");
                let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ c as u64;
                let raw: Vec<u8> = (0..vsize)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state as u8
                    })
                    .collect();
                let value = ekacache_core::frame::encode(&raw).unwrap();
                let wire = value.len();
                let mut round = 0u64;
                let mut body = vec![0u8; wire];
                while !stop.load(Ordering::Relaxed) {
                    let keys: Vec<String> =
                        (0..depth).map(|i| format!("o/{c}/{round}/{i}")).collect();
                    let mut req = Vec::with_capacity(depth * (vsize + 64));
                    for k in &keys {
                        req.extend_from_slice(format!("PUT {k} {wire}\n").as_bytes());
                        req.extend_from_slice(&value);
                    }
                    r.get_mut().s.write_all(&req).unwrap();
                    for _ in &keys {
                        assert_eq!(line(&mut r), "OK\n");
                    }
                    req.clear();
                    for k in &keys {
                        req.extend_from_slice(format!("GET {k}\n").as_bytes());
                    }
                    r.get_mut().s.write_all(&req).unwrap();
                    for _ in &keys {
                        let l = line(&mut r);
                        // the server's framing need not match ours byte for byte
                        let n: usize = l
                            .strip_prefix("OK ")
                            .and_then(|n| n.trim_end().parse().ok())
                            .unwrap_or_else(|| panic!("GET reply {l:?}"));
                        body.resize(n, 0);
                        r.read_exact(&mut body).unwrap();
                    }
                    ops.fetch_add(2 * depth as u64, Ordering::Relaxed);
                    bytes.fetch_add(2 * (depth * vsize) as u64, Ordering::Relaxed);
                    round += 1;
                }
            })
        })
        .collect();

    let t0 = Instant::now();
    let mut peak_rss = 0;
    while t0.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(200));
        peak_rss = peak_rss.max(rss(pid).1);
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let (hwm, _) = rss(pid);
    let n = ops.load(Ordering::Relaxed);
    let b = bytes.load(Ordering::Relaxed);
    println!(
        "clients={clients} depth={depth} value={vsize}B secs={elapsed:.1}\n\
         ops={n} ({:.0}/s)  payload={:.1} MiB/s\n\
         ecd peak RSS {} MiB (idle {} MiB)",
        n as f64 / elapsed,
        b as f64 / elapsed / f64::from(1 << 20),
        hwm.max(peak_rss) / 1024,
        idle_hwm / 1024,
    );
    let _ = Command::new("kill").arg(pid.to_string()).status();
    let _ = child.wait();
}

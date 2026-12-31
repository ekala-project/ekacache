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

use common::{InProc, PATIENCE, eventually, eventually_within};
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
        let ctx = Arc::new(NetCtx::new(
            store,
            cfg.identities,
            cfg.limits,
            vec![tls],
            log,
        ));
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
        rt.spawn(async move { net::accept_loop(&listener, 0, &c, &s).await });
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

/// An upstream config: `extra` is JSON fields after `servers`, `tls` and `token_file`. Unless
/// it sets one, the deadline is `PATIENCE`, not the default 2 s: tests that are not about
/// deadlines should not fail an upload because a loaded runner was slow.
fn upstream_cfg(files: &Files, addr: SocketAddr, token: &str, extra: &str) -> UpstreamCfg {
    let patience = format!(r#""deadline_ms": {}"#, PATIENCE.as_millis());
    let extra = if extra.contains("deadline_ms") {
        extra.to_owned()
    } else if extra.is_empty() {
        patience
    } else {
        format!("{patience}, {extra}")
    };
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

/// The value the central server holds for `key` in namespace `ci`.
fn central_value(central: &Central, key: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut v = central.ctx.store.get(&["ci".to_owned()], key)?;
    let mut out = Vec::new();
    v.read_to_end(&mut out).unwrap();
    Some(out)
}

/// A one-connection-at-a-time fake central server over TLS: `OK 1` to HELLO, `OK ci` to AUTH,
/// and for each other request line the bytes `answer` gives (`None`: hang up). The request
/// lines seen are sent to the returned channel, PUT bodies included as read by `answer`.
fn fake_central(
    files: &Files,
    answer: impl Fn(&[u8], &mut dyn std::io::BufRead) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> SocketAddr {
    fake_central_at(files, b"OK 1\n", false, answer)
}

/// [`fake_central`] answering HELLO with `hello` (`OK 2\n`: raw bodies, `ecd-remote.md`
/// §Bodies, adopted 2026-12-31), serving its connections one after another or, `concurrent`,
/// each on its own thread (a read connection and the upload connection at once).
fn fake_central_at(
    files: &Files,
    hello: &'static [u8],
    concurrent: bool,
    answer: impl Fn(&[u8], &mut dyn std::io::BufRead) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> SocketAddr {
    use std::io::{BufRead, Write};
    let cfg = net::tls::server_config(&ekacached::config::TlsFiles {
        cert: files.path("cert.pem"),
        key: files.path("key.pem"),
        client_ca: None,
    })
    .unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { return };
            let (cfg, answer) = (Arc::clone(&cfg), Arc::clone(&answer));
            let serve = move || {
                let conn = rustls::ServerConnection::new(cfg).unwrap();
                let mut s = std::io::BufReader::new(rustls::StreamOwned::new(conn, tcp));
                loop {
                    let mut line = Vec::new();
                    if s.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let reply = if line.starts_with(b"HELLO ") {
                        Some(hello.to_vec())
                    } else if line.starts_with(b"AUTH ") {
                        Some(b"OK ci\n".to_vec())
                    } else {
                        answer(&line, &mut s)
                    };
                    let Some(reply) = reply else { break };
                    if s.get_mut().write_all(&reply).is_err() || s.get_mut().flush().is_err() {
                        break;
                    }
                }
            };
            if concurrent {
                std::thread::spawn(serve);
            } else {
                serve();
            }
        }
    });
    addr
}

fn logs(l: &LogCapture) -> Vec<String> {
    l.lines()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect()
}

/// §Bodies, version 2 (adopted 2026-12-31): hosts and servers of either age work together.
/// Against a current server, uploads and fills are raw on the wire; against one that answers
/// `OK 1`, as servers before version 2 do, they are framed values, as before.
#[test]
fn hosts_and_servers_of_either_version_work_together() {
    for ver in [2u64, 1] {
        let files = Files::new();
        let central = Central::start(&files, "127.0.0.1:0");
        central.ctx.limit_version(ver);
        let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
        let b = local(upstream_cfg(&files, central.addr, "ci.token", ""));
        // compressible, so that a framed body is shorter than the value
        let big: Vec<u8> = (0..5u32 << 20).map(|i| (i % 7) as u8).collect();
        let mut ca = a.connect();
        ca.put(b"o/k", b"value-from-a");
        ca.put(b"o/big", &big);
        assert!(
            eventually_within(3 * PATIENCE, || field(&ca.stats(), "up_puts") == 2),
            "{}",
            ca.stats()
        );
        assert!(central_value(&central, b"o/big").unwrap() == big);
        let mut cb = b.connect();
        assert_eq!(cb.get(b"o/k").unwrap(), b"value-from-a");
        assert!(cb.get(b"o/big").unwrap() == big);
        let figures = central.ctx.figures();
        let ci = figures.identities.iter().find(|i| i.name == "ci").unwrap();
        let raw = (12 + big.len()) as i64;
        if ver == 2 {
            assert_eq!((ci.received, ci.sent), (raw, raw), "version {ver}");
        } else {
            assert!(ci.received < raw && ci.sent < raw, "version {ver}: {ci:?}");
        }
        assert!(logs(&a.logs).is_empty() && logs(&b.logs).is_empty());
    }
}

/// §Bodies, version 2: from a server that answers `OK 2`, a fill is stored as it comes (bytes
/// that are not a framed value included) and an upload is the value itself.
#[test]
fn version_2_fills_and_uploads_are_raw() {
    let files = Files::new();
    let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, Vec<u8>)>();
    let tx = std::sync::Mutex::new(tx);
    let addr = fake_central_at(&files, b"OK 2\n", true, move |line, r| {
        if line == b"GET o/raw\n" {
            return Some(b"OK 6\nfilled".to_vec());
        }
        let text = std::str::from_utf8(line).unwrap().trim_end();
        let f: Vec<&str> = text.split(' ').collect();
        if f[0] != "PUT" {
            return Some(b"MISS\n".to_vec());
        }
        let mut body = vec![0u8; f[2].parse().unwrap()];
        r.read_exact(&mut body).unwrap();
        tx.lock()
            .unwrap()
            .send((f[1].as_bytes().to_vec(), body))
            .unwrap();
        Some(b"OK\n".to_vec())
    });
    let a = local(upstream_cfg(&files, addr, "ci.token", ""));
    let mut c = a.connect();
    assert_eq!(c.get(b"o/raw").unwrap(), b"filled");
    c.put(b"o/k", b"value");
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 253) as u8).collect();
    c.put(b"o/big", &big);
    assert_eq!(
        rx.recv_timeout(PATIENCE).unwrap(),
        (b"o/k".to_vec(), b"value".to_vec())
    );
    let (k, body) = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(k, b"o/big");
    assert!(body == big, "the spooled value, raw");
    assert!(eventually(|| field(&c.stats(), "up_puts") == 2));
    assert!(logs(&a.logs).is_empty());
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
    // framing 5 MiB here and storing it there (an fsync) can take seconds each on a busy runner
    assert!(
        eventually_within(3 * PATIENCE, || field(&ca.stats(), "up_puts") == 2),
        "{}",
        ca.stats()
    );
    // §Drain: nothing queued and nothing in flight once both are uploaded
    let up = a.ctx.upstream.as_ref().unwrap();
    assert!(eventually(|| up.pending() == 0));
    assert_eq!(field(&central.stats(), "keys"), 2);
    // §Bodies (B2): the uploads were framed, and the server stored them decoded
    assert_eq!(
        central_value(&central, b"o/k").as_deref(),
        Some(&b"value-from-a"[..])
    );
    assert!(central_value(&central, b"o/big").unwrap() == vec![9u8; 5 << 20]);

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
    assert!(s.contains(" up_dropped=0 up_open=0 cc_hits="), "{s}");

    // §Time saved (2026-12-28): a hit served from the central store counts the cost it got
    // from there; t/ is uploaded and read through like any key
    ca.put(b"m/ts", b"manifest");
    ca.put(b"t/k2ts", b"300 400\n");
    ca.put(b"o/k2ts", b"object");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 5));
    for k in [&b"m/ts"[..], b"r/k2ts", b"t/k2ts", b"o/k2ts"] {
        cb.get(k);
    }
    let s = cb.stats();
    assert_eq!(
        (
            field(&s, "cc_hits"),
            field(&s, "cc_timed"),
            field(&s, "cc_saved_cpu_us"),
            field(&s, "cc_saved_wall_us")
        ),
        (1, 1, 300, 400),
        "{s}"
    );

    // HAS asks upstream on a local miss and stores nothing
    ca.put(b"o/h", b"h");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 6));
    cb.send(b"HAS o/h\nHAS o/nope\n");
    assert_eq!(cb.line_str(), "1\n");
    assert_eq!(cb.line_str(), "0\n");
    // o/k, o/big and the three keys of the timed hit; HAS stored nothing
    assert_eq!(field(&cb.stats(), "keys"), 5);
}

/// §Local sockets and namespaces: a read-only socket's miss reads through and fills `main`;
/// PUTs on it and on a scratch socket are never uploaded, and only `main`'s PUTs are.
#[test]
fn only_main_is_uploaded_and_read_only_sockets_read_through() {
    use ekacached::server::{Access, Ns};
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let cfg = upstream_cfg(&files, central.addr, "ci.token", "");
    let b = InProc::with_upstream_and_namespaces(
        move |log| Upstream::new(&cfg, log).unwrap(),
        &["scratch"],
    );
    let ro = b.listen_with(
        "ro",
        Access {
            read: vec![Ns::Main],
            write: None,
        },
    );
    let pr = b.listen_with(
        "pr",
        Access {
            read: vec![Ns::Main, Ns::Extra(0)],
            write: Some(Ns::Extra(0)),
        },
    );
    let mut ca = a.connect();
    ca.put(b"o/ci", b"from ci");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 1));

    let mut cro = common::Client::connect_raw(&ro);
    assert_eq!(cro.get(b"o/ci").unwrap(), b"from ci");
    cro.put(b"o/planted", b"x");
    let mut cpr = common::Client::connect_raw(&pr);
    cpr.put(b"o/scratch", b"y");
    assert_eq!(cpr.get(b"o/scratch").unwrap(), b"y");
    let mut cb = b.connect();
    // the read-only socket's fill went into main
    let s = cb.stats();
    assert_eq!((field(&s, "keys"), field(&s, "up_hits")), (1, 1), "{s}");
    assert_eq!(cb.get(b"o/ci").unwrap(), b"from ci");
    // a PUT on b's own socket is uploaded; the others never were
    cb.put(b"o/b", b"z");
    assert!(eventually(|| field(&cb.stats(), "up_puts") == 1));
    let s = cb.stats();
    assert_eq!(
        (field(&s, "up_queued"), field(&s, "up_dropped")),
        (0, 0),
        "{s}"
    );
    assert_eq!(central_value(&central, b"o/planted"), None);
    assert_eq!(central_value(&central, b"o/scratch"), None);
    assert_eq!(central_value(&central, b"o/b").as_deref(), Some(&b"z"[..]));
    assert_eq!(b.ctx.puts_denied(), 1);
}

/// §Local GET step 3 (B2): a fill is decoded before the local PUT; a body that does not decode
/// is logged as `upstream fill <key>: bad value` and is `MISS`, and the server is not failed.
#[test]
fn fills_are_decoded() {
    let files = Files::new();
    let good = ekacache_core::frame::encode(b"filled").unwrap();
    let addr = fake_central(&files, move |line, _| {
        Some(match line {
            b"GET o/good\n" => {
                let mut r = format!("OK {}\n", good.len()).into_bytes();
                r.extend_from_slice(&good);
                r
            }
            b"GET o/raw\n" => b"OK 6\nfilled".to_vec(),
            b"GET o/short\n" => b"OK 3\nabc".to_vec(),
            _ => b"MISS\n".to_vec(),
        })
    });
    let a = local(upstream_cfg(&files, addr, "ci.token", ""));
    let mut c = a.connect();
    assert_eq!(c.get(b"o/good").unwrap(), b"filled");
    assert_eq!(c.get(b"o/raw"), None);
    assert_eq!(c.get(b"o/short"), None);
    assert_eq!(c.get(b"o/none"), None);
    let s = c.stats();
    assert_eq!(field(&s, "keys"), 1, "{s}");
    assert_eq!(field(&s, "up_open"), 0, "{s}");
    assert_eq!(
        logs(&a.logs),
        [
            "upstream fill o/raw: bad value",
            "upstream fill o/short: bad value"
        ]
    );
    // stored decoded: a framed local GET frames it again
    let mut v0 = a.connect_v0();
    let wire = v0.get(b"o/good").unwrap();
    assert_eq!(ekacache_core::frame::decode(&wire).unwrap(), b"filled");
}

/// §Write-behind (B2): an upload is the framed value, `<n>` its framed length; `ERR badvalue`
/// drops the key like `ERR internal`, keeps the connection and is not a failure.
#[test]
fn uploads_are_framed_and_badvalue_drops_the_key() {
    let files = Files::new();
    let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, Vec<u8>)>();
    let tx = std::sync::Mutex::new(tx);
    let addr = fake_central(&files, move |line, r| {
        let text = std::str::from_utf8(line).unwrap().trim_end();
        let mut f = text.split(' ');
        if f.next() != Some("PUT") {
            return Some(b"ERR badreq\n".to_vec());
        }
        let key = f.next().unwrap().as_bytes().to_vec();
        let n: usize = f.next().unwrap().parse().unwrap();
        let mut body = vec![0u8; n];
        r.read_exact(&mut body).unwrap();
        let reply = if key == b"o/refused" {
            b"ERR badvalue\n".to_vec()
        } else {
            b"OK\n".to_vec()
        };
        tx.lock().unwrap().send((key, body)).unwrap();
        Some(reply)
    });
    let a = local(upstream_cfg(&files, addr, "ci.token", ""));
    let mut c = a.connect();
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 253) as u8).collect();
    c.put(b"o/refused", b"no");
    c.put(b"o/k", b"value");
    c.put(b"o/big", &big);
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(rx.recv_timeout(PATIENCE).unwrap());
    }
    assert_eq!(got[0].0, b"o/refused");
    assert_eq!(got[1].0, b"o/k");
    assert_eq!(
        ekacache_core::frame::decode(&got[1].1).as_deref(),
        Some(&b"value"[..])
    );
    assert_eq!(got[2].0, b"o/big");
    assert!(ekacache_core::frame::decode(&got[2].1).unwrap() == big);
    // a spooled framed value is the stored blocks, one frame each (§Bodies, B2); every frame
    // carries its content size, like `ZSTD_compress`, and they add up to the value
    let mut rest = &got[2].1[4..];
    let (mut frames, mut total) = (0, 0u64);
    while !rest.is_empty() {
        let n = zstd::zstd_safe::find_frame_compressed_size(rest).unwrap();
        let size = zstd::zstd_safe::get_frame_content_size(&rest[..n]).ok();
        let Some(Some(size)) = size else {
            panic!("frame {frames} has no content size")
        };
        total += size;
        frames += 1;
        rest = &rest[n..];
    }
    assert_eq!(total, big.len() as u64);
    assert!(frames > 1, "{frames} frames");
    assert!(eventually(|| field(&c.stats(), "up_puts") == 2));
    let s = c.stats();
    assert_eq!(field(&s, "up_dropped"), 1, "{s}");
    assert_eq!(field(&s, "up_open"), 0, "{s}");
    assert!(logs(&a.logs).is_empty());
}

/// §Write-behind (B2): a key whose local record is bad is dropped without touching the breaker.
/// The first upload is held until the test releases it, then hung up (failure 1); meanwhile the next key's record is
/// corrupted on disk, so the uploader finds it bad; the third upload is hung up too (failure 2),
/// which opens the breaker only if the bad record did not reset the count.
#[test]
fn a_bad_local_record_drops_the_upload_without_touching_the_breaker() {
    let files = Files::new();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let tx = std::sync::Mutex::new(tx);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let addr = fake_central(&files, move |line, r| {
        let text = std::str::from_utf8(line).unwrap().trim_end();
        let f: Vec<&str> = text.split(' ').collect();
        let mut body = vec![0u8; f[2].parse().unwrap()];
        r.read_exact(&mut body).unwrap();
        tx.lock().unwrap().send(f[1].as_bytes().to_vec()).unwrap();
        if f[1] == "o/held" {
            let _ = held.lock().unwrap().recv_timeout(PATIENCE);
        }
        None
    });
    let a = local(upstream_cfg(
        &files,
        addr,
        "ci.token",
        r#""deadline_ms": 5000, "breaker_failures": 2"#,
    ));
    let mut c = a.connect();
    c.put(b"o/held", b"first");
    assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), b"o/held");
    // the uploader is waiting on o/held; o/bad and o/last queue behind it
    c.put(b"o/bad", b"value");
    // the PUT is stored after its answer (ecd-store.md §Put queue)
    a.ctx.store.settle();
    let packs = a.root().join("packs");
    let pack = std::fs::read_dir(&packs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "pack"))
        .max()
        .unwrap();
    // o/bad is the last record: flip its value's last byte
    let mut bytes = std::fs::read(&pack).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&pack, &bytes).unwrap();
    c.put(b"o/last", b"third");
    release.send(()).unwrap();
    assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), b"o/last");
    assert!(
        eventually(|| field(&c.stats(), "up_open") == 1),
        "{}",
        c.stats()
    );
    let s = c.stats();
    // o/bad never reached the server; o/held and o/last were failures, o/bad a drop
    assert_eq!(field(&s, "up_dropped"), 3, "{s}");
    assert!(rx.try_recv().is_err());
    let l = logs(&a.logs);
    assert!(
        l.iter()
            .any(|x| x.starts_with("crc o/bad: mismatch in pack ")),
        "{l:?}"
    );
    assert!(
        !l.iter().any(|x| x.starts_with("upstream upload ")),
        "{l:?}"
    );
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
    // a port with nothing listening, held so no other test takes it meanwhile
    let (held, addr) = refusing_port();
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
    drop(held);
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
    // a listener that never accepts: the kernel completes the TCP handshake, the TLS one never
    // starts, so each upload waits out its deadline while PUTs pile up (a closed port would be
    // refused at once and the queue could empty before the check below)
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let a = local(upstream_cfg(
        &files,
        addr,
        "ci.token",
        r#""queue_entries": 2, "upload": true, "deadline_ms": 500"#,
    ));
    let mut c = a.connect();
    for i in 0..20 {
        c.put(format!("o/{i}").as_bytes(), b"v");
    }
    // the drain would wait for these: queued or being uploaded
    assert!(a.ctx.upstream.as_ref().unwrap().pending() > 0);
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

/// A port that refuses connections: a socket is bound to it but not listening, so no other
/// test can bind it (or connect from it) until the socket is dropped. A port found free and
/// let go could be taken before it is used.
fn refusing_port() -> (rustix::fd::OwnedFd, SocketAddr) {
    use rustix::net::{AddressFamily, SocketAddrV4, SocketType, bind, getsockname, socket};
    let fd = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
    bind(&fd, &SocketAddrV4::new([127, 0, 0, 1].into(), 0)).unwrap();
    let addr = SocketAddr::try_from(getsockname(&fd).unwrap()).unwrap();
    (fd, addr)
}

/// A TCP relay to `to` that delays each direction by `delay`, and counts round trips.
struct SlowLink {
    addr: SocketAddr,
    turns: Arc<std::sync::atomic::AtomicUsize>,
}

impl SlowLink {
    /// Round trips so far, over all connections: times the client sent after the server had
    /// (or for the first time on a connection). TLS hides the requests, but not whose turn it
    /// is, and unlike a stopwatch this does not depend on how loaded the machine is.
    fn turns(&self) -> usize {
        self.turns.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn slow_link(to: SocketAddr, delay: Duration) -> SlowLink {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    /// `server_spoke`: the last data on this connection came from the server (or none yet);
    /// `turns` is counted from the client's side only
    fn pump(
        mut from: TcpStream,
        mut to: TcpStream,
        delay: Duration,
        server_spoke: Arc<AtomicBool>,
        turns: Option<Arc<AtomicUsize>>,
    ) {
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 << 10];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        match &turns {
                            Some(t) if server_spoke.swap(false, Ordering::SeqCst) => {
                                t.fetch_add(1, Ordering::SeqCst);
                            }
                            Some(_) => {}
                            None => server_spoke.store(true, Ordering::SeqCst),
                        }
                        if tx.send((Instant::now(), buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        std::thread::spawn(move || {
            for (at, b) in rx {
                std::thread::sleep((at + delay).saturating_duration_since(Instant::now()));
                if to.write_all(&b).is_err() {
                    return;
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
    }
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let turns = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&turns);
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { return };
            let Ok(s) = TcpStream::connect(to) else {
                continue;
            };
            let server_spoke = Arc::new(AtomicBool::new(true));
            pump(
                c.try_clone().unwrap(),
                s.try_clone().unwrap(),
                delay,
                Arc::clone(&server_spoke),
                Some(Arc::clone(&counter)),
            );
            pump(s, c, delay, server_spoke, None);
        }
    });
    SlowLink { addr, turns }
}

/// Send `keys` as pipelined GETs and read the replies in order.
fn get_pipelined(c: &mut common::Client, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
    let mut req = Vec::new();
    for k in keys {
        req.extend_from_slice(b"GET ");
        req.extend_from_slice(k);
        req.push(b'\n');
    }
    c.send(&req);
    keys.iter()
        .map(|_| {
            let line = c.line_str();
            if line == "MISS\n" {
                return None;
            }
            let n: usize = line
                .strip_prefix("OK ")
                .unwrap()
                .trim_end()
                .parse()
                .unwrap();
            Some(c.exact(n))
        })
        .collect()
}

#[test]
fn pipelined_misses_cost_one_round_trip() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let mut ca = a.connect();
    for k in ["r/1", "o/1", "d/1", "e/1", "o/big"] {
        ca.put(k.as_bytes(), format!("value of {k}").as_bytes());
    }
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 5));

    // 200 ms each way, so a batch's writes are long done before its replies come back
    let slow = slow_link(central.addr, Duration::from_millis(200));
    let b = local(upstream_cfg(
        &files,
        slow.addr,
        "ci.token",
        r#""deadline_ms": 5000"#,
    ));
    let mut cb = b.connect();
    // open the pooled connection first (TLS and HELLO take round trips of their own)
    assert_eq!(cb.get(b"o/warm"), None);

    let before = slow.turns();
    let got = get_pipelined(
        &mut cb,
        &[b"r/1", b"o/1", b"d/1", b"e/1", b"o/none", b"x/1"],
    );
    let trips = slow.turns() - before;
    let want: Vec<Option<Vec<u8>>> = ["r/1", "o/1", "d/1", "e/1"]
        .iter()
        .map(|k| Some(format!("value of {k}").into_bytes()))
        .chain([None, None])
        .collect();
    assert_eq!(got, want);
    // one at a time, the six requests would take six
    assert_eq!(trips, 1, "round trips");
    let s = cb.stats();
    // o/none and x/1 were asked once, in the batch, not again by their own GETs
    assert_eq!(
        (
            field(&s, "gets"),
            field(&s, "hits"),
            field(&s, "up_gets"),
            field(&s, "up_hits")
        ),
        (7, 4, 7, 4),
        "{s}"
    );
}

#[test]
fn read_ahead_skips_local_keys_and_stops_at_another_verb() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let mut ca = a.connect();
    for k in ["o/1", "o/2", "o/3", "o/4"] {
        ca.put(k.as_bytes(), k.as_bytes());
    }
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 4));
    let b = local(upstream_cfg(
        &files,
        central.addr,
        "ci.token",
        r#""upload": false"#,
    ));
    let mut cb = b.connect();
    cb.put(b"o/2", b"local copy");
    // o/2 is local, so it is not asked; the HAS ends the GET run, so o/4 is asked on its own
    cb.send(b"GET o/1\nGET o/2\nHAS o/3\nGET o/4\n");
    assert_eq!(cb.line_str(), "OK 3\n");
    assert_eq!(cb.exact(3), b"o/1");
    assert_eq!(cb.line_str(), "OK 10\n");
    assert_eq!(cb.exact(10), b"local copy");
    assert_eq!(cb.line_str(), "1\n");
    assert_eq!(cb.line_str(), "OK 3\n");
    assert_eq!(cb.exact(3), b"o/4");
    let s = cb.stats();
    assert_eq!((field(&s, "up_gets"), field(&s, "up_hits")), (2, 2), "{s}");
    // a key read-ahead found missing is asked again once the run is over
    cb.send(b"GET o/1\nGET o/5\n");
    assert_eq!(cb.line_str(), "OK 3\n");
    assert_eq!(cb.exact(3), b"o/1");
    assert_eq!(cb.line_str(), "MISS\n");
    assert_eq!(field(&cb.stats(), "up_gets"), 3);
    ca.put(b"o/5", b"late");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 5));
    assert_eq!(cb.get(b"o/5").unwrap(), b"late");
}

#[test]
fn pipelined_has_misses_go_up_together() {
    let files = Files::new();
    let central = Central::start(&files, "127.0.0.1:0");
    let a = local(upstream_cfg(&files, central.addr, "ci.token", ""));
    let mut ca = a.connect();
    ca.put(b"o/1", b"1");
    ca.put(b"o/3", b"3");
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 2));
    // Read-ahead takes two round trips: the batch, then the repeated o/1 (a trigger's own
    // answer is not remembered). One at a time, the five requests would take five. 200 ms each
    // way, so a batch's writes are long done before its replies come back.
    let slow = slow_link(central.addr, Duration::from_millis(200));
    let b = local(upstream_cfg(
        &files,
        slow.addr,
        "ci.token",
        r#""deadline_ms": 5000"#,
    ));
    let mut cb = b.connect();
    cb.send(b"HAS o/warm\n");
    assert_eq!(cb.line_str(), "0\n");
    let before = slow.turns();
    cb.send(b"HAS o/1\nHAS o/2\nHAS o/3\nHAS o/1\nHAS o/4\n");
    let answers: Vec<String> = (0..5).map(|_| cb.line_str()).collect();
    assert_eq!(answers, ["1\n", "0\n", "1\n", "1\n", "0\n"]);
    assert_eq!(slow.turns() - before, 2, "round trips");
    // nothing was stored
    assert_eq!(field(&cb.stats(), "keys"), 0);
}

#[test]
fn read_ahead_spreads_over_servers_in_order() {
    let files = Files::new();
    let c1 = Central::start(&files, "127.0.0.1:0");
    let files2 = Files::new();
    // the second server uses the same CA and tokens
    for f in ["ca.pem", "cert.pem", "key.pem"] {
        std::fs::copy(files.path(f), files2.path(f)).unwrap();
    }
    let c2 = Central::start(&files2, "127.0.0.1:0");
    let json = format!(
        r#"{{"upstream": {{"servers": ["{}", "{}"], "tls": {{"ca": "{}"}},
             "token_file": "{}"}}}}"#,
        c1.addr,
        c2.addr,
        files.path("ca.pem"),
        files.path("ci.token"),
    );
    let cfg = Config::parse(json.as_bytes()).unwrap().upstream.unwrap();
    let a = local(cfg.clone());
    let mut ca = a.connect();
    let keys: Vec<String> = (0..20).map(|i| format!("o/{i}")).collect();
    for k in &keys {
        ca.put(k.as_bytes(), k.as_bytes());
    }
    assert!(eventually(|| field(&ca.stats(), "up_puts") == 20));
    // both servers hold some
    assert!(field(&c1.stats(), "keys") > 0 && field(&c2.stats(), "keys") > 0);
    let b = local(cfg);
    let mut cb = b.connect();
    let refs: Vec<&[u8]> = keys.iter().map(String::as_bytes).collect();
    let got = get_pipelined(&mut cb, &refs);
    for (k, v) in keys.iter().zip(got) {
        assert_eq!(v.as_deref(), Some(k.as_bytes()));
    }
    assert_eq!(field(&cb.stats(), "up_gets"), 20);
}

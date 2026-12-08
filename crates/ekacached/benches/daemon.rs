//! Protocol benchmarks against a real `ecd` process on a Unix socket (`doc/benchmarks.md`):
//! the per-compile connection, GET/HAS/PUT by size, one at a time and pipelined, IDS, and GETs
//! from many connections at once. This replaces `scripts/ecd_bench.py`.
//!
//! The daemon is `$EC_RUST_ECD` if set, else the `ecd` cargo built for this bench (release).
//!
//! `cargo bench -p ekacached --bench daemon -- [FILTER…] [--quick] [--save F] [--baseline F]`

// single-letter names for the harness, the store and the value read like the docs' examples
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::many_single_char_names
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ekacache_testkit::bench::{Bench, object_like_bytes};

struct Daemon {
    child: Child,
    sock: PathBuf,
    store: PathBuf,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Daemon {
        let exe = std::env::var_os("EC_RUST_ECD")
            .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ecd")), PathBuf::from);
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let sock = dir.path().join("sock");
        let child = Command::new(&exe)
            .arg(&sock)
            .env("NIX_STORE_DIR", &store)
            .env("XDG_CACHE_HOME", &cache)
            .env_remove("EKACACHED_CONFIG")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("bench: start {}: {e}", exe.display()));
        let t = Instant::now();
        while UnixStream::connect(&sock).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "ecd did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon {
            child,
            sock,
            store,
            _dir: dir,
        }
    }

    fn connect(&self) -> Conn {
        Conn::new(&self.sock)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Conn {
    w: UnixStream,
    r: BufReader<UnixStream>,
    line: Vec<u8>,
}

impl Conn {
    /// Connect and say `HELLO 2` (raw values), as ec does.
    fn new(sock: &Path) -> Conn {
        let w = UnixStream::connect(sock).unwrap();
        let r = BufReader::with_capacity(256 << 10, w.try_clone().unwrap());
        let mut c = Conn {
            w,
            r,
            line: Vec::new(),
        };
        c.send(b"HELLO 2\n");
        assert_eq!(c.line(), b"OK 2");
        c
    }

    fn send(&mut self, b: &[u8]) {
        self.w.write_all(b).unwrap();
    }

    fn line(&mut self) -> &[u8] {
        self.line.clear();
        self.r.read_until(b'\n', &mut self.line).unwrap();
        self.line.pop();
        &self.line
    }

    /// Read a GET reply, returning the value length (0 for MISS).
    fn get_reply(&mut self, body: &mut Vec<u8>) -> usize {
        let head = self.line().to_vec();
        if head == b"MISS" {
            return 0;
        }
        let n: usize = std::str::from_utf8(&head[3..]).unwrap().parse().unwrap();
        body.resize(n, 0);
        self.r.read_exact(body).unwrap();
        n
    }

    fn put(&mut self, key: &[u8], v: &[u8]) {
        let mut req = format!("PUT {} {}\n", String::from_utf8_lossy(key), v.len()).into_bytes();
        req.extend_from_slice(v);
        self.send(&req);
        assert_eq!(self.line(), b"OK");
    }
}

const SIZES: &[(&str, usize)] = &[
    ("64B", 64),
    ("4K", 4 << 10),
    ("64K", 64 << 10),
    ("1M", 1 << 20),
    ("16M", 16 << 20),
];

fn main() {
    let mut b = Bench::from_args();
    if !b.wants_group("daemon/") {
        b.finish();
        return;
    }
    let d = Daemon::start();
    let mut c = d.connect();
    let mut body = Vec::new();

    // what every ec process pays before its first request
    b.run("daemon/connect+hello", 0, || d.connect());
    {
        let v = object_like_bytes(4 << 10, 1);
        c.put(b"bench/conn/4K", &v);
        b.run("daemon/connect+hello+get-4K", 4 << 10, || {
            let mut c = d.connect();
            c.send(b"GET bench/conn/4K\n");
            c.get_reply(&mut body)
        });
    }

    for &(label, n) in SIZES {
        let v = object_like_bytes(n, n as u64);
        let k = format!("bench/get/{label}");
        c.put(k.as_bytes(), &v);
        let req = format!("GET {k}\n").into_bytes();
        b.run(&format!("daemon/get/{label}"), n as u64, || {
            c.send(&req);
            c.get_reply(&mut body)
        });
    }
    b.run("daemon/get/miss", 0, || {
        c.send(b"GET r/ffffffffffffffffffffffffffffffff/o\n");
        c.get_reply(&mut body)
    });
    b.run("daemon/has/hit", 0, || {
        c.send(b"HAS bench/get/4K\n");
        c.line().len()
    });

    // 64 GETs in one write, replies read back in order: the server's per-reply cost
    for (label, k) in [("4K", "bench/get/4K"), ("64B", "bench/get/64B")] {
        let name = format!("daemon/get/{label}-pipelined-x64");
        if !b.wants(&name) {
            continue;
        }
        let batch = format!("GET {k}\n").repeat(64).into_bytes();
        let mut per_op = Vec::new();
        let deadline = Instant::now() + b.sample_time * 25;
        while per_op.len() < 25 || Instant::now() < deadline {
            let t = Instant::now();
            c.send(&batch);
            for _ in 0..64 {
                c.get_reply(&mut body);
            }
            per_op.push(t.elapsed().as_nanos() as f64 / 64.0);
            if per_op.len() >= 10_000 {
                break;
            }
        }
        b.record(&name, 0, per_op);
    }

    let mut seq = 0u64;
    for &(label, n) in SIZES {
        if n > 1 << 20 {
            continue;
        }
        let name = format!("daemon/put/{label}");
        if !b.wants(&name) {
            continue;
        }
        let mut req = Vec::new();
        b.run_with_setup(
            &name,
            n as u64,
            || {
                seq += 1;
                let v = object_like_bytes(n, seq << 8 | n as u64);
                req.clear();
                req.extend_from_slice(format!("PUT bench/put/{seq} {n}\n").as_bytes());
                req.extend_from_slice(&v);
                req.clone()
            },
            |req| {
                c.send(&req);
                c.line().len()
            },
        );
    }

    // IDS for 100 store files: hashed the first time, memoised after
    if b.wants_group("daemon/ids") {
        let mut round = 0;
        let make = |round: usize| {
            let mut req = b"IDS 100\n".to_vec();
            for i in 0..100 {
                let dir = d.store.join(format!("{round:016}{i:016}-pkg"));
                std::fs::create_dir_all(&dir).unwrap();
                let f = dir.join("h.h");
                std::fs::write(&f, object_like_bytes(16 << 10, (round * 100 + i) as u64)).unwrap();
                req.extend_from_slice(f.as_os_str().as_encoded_bytes());
                req.push(b'\n');
            }
            req
        };
        b.run_with_setup(
            "daemon/ids/100-cold",
            100 * (16 << 10),
            || {
                round += 1;
                make(round)
            },
            |req| {
                c.send(&req);
                for _ in 0..100 {
                    assert!(c.line().starts_with(b"C:"));
                }
            },
        );
        let req = make(0);
        c.send(&req);
        for _ in 0..100 {
            c.line();
        }
        b.run("daemon/ids/100-memo", 0, || {
            c.send(&req);
            for _ in 0..100 {
                c.line();
            }
        });
    }

    // N connections GETting 4 KiB at once: per-op latency under contention
    for threads in [4usize, 16] {
        let name = format!("daemon/get/4K-concurrent-x{threads}");
        if !b.wants(&name) {
            continue;
        }
        let per_thread = 4000;
        let mut samples = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| {
                        let mut c = d.connect();
                        let mut body = Vec::new();
                        for _ in 0..per_thread {
                            c.send(b"GET bench/get/4K\n");
                            c.get_reply(&mut body);
                        }
                    });
                }
            });
            // wall time per op across all connections: the daemon's throughput
            samples.push(t.elapsed().as_nanos() as f64 / (threads * per_thread) as f64);
        }
        b.record(&name, 4 << 10, samples);
    }

    drop(c);
    b.finish();
}

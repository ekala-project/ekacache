//! Micro-benchmarks of ecd's storage and identity code, in process (`doc/benchmarks.md`):
//! store GET/HAS/PUT by value size, restart load, rotation, IDS identities, record checksums,
//! block cutting, network framing, and zstd deltas against what a PUT and GET do today.
//!
//! `cargo bench -p ekacached --bench store -- [FILTER…] [--quick] [--save F] [--baseline F]`

// single-letter names for the harness, the store and the value read like the docs' examples
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::many_single_char_names
)]

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ekacache_testkit::bench::{Bench, object_like_bytes, random_bytes};
use ekacached::crc32c::{Crc, crc32c};
use ekacached::identity::Identities;
use ekacached::log::Logger;
use ekacached::store::chunk::{self, Params};
use ekacached::store::delta;
use ekacached::store::{Body, DemoterMode, Store, StoreConfig, Tier};
use ekacached::{framing, store};

const VALUE_SIZES: &[(&str, usize)] = &[
    ("64B", 64),
    ("2047B", 2047),
    ("4K", 4 << 10),
    ("64K", 64 << 10),
    ("1M", 1 << 20),
    ("16M", 16 << 20),
];

fn bytes(p: &Path) -> Vec<u8> {
    p.as_os_str().as_encoded_bytes().to_vec()
}

fn config(dir: &Path) -> StoreConfig {
    let mut c = StoreConfig::new(vec![Tier {
        dir: bytes(dir),
        budget: 0,
    }]);
    c.demoter = DemoterMode::Manual;
    c.logger = Logger::capture().0;
    c
}

fn key(i: usize) -> Vec<u8> {
    // the shape of a cc result key: r/<32 hex>/o
    format!(
        "r/{:032x}/o",
        (i as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c834)
    )
    .into_bytes()
}

fn put(s: &Store, k: &[u8], v: &[u8]) {
    s.put(k, v.len() as i64, Body::Mem(v.to_vec())).unwrap();
}

/// A GET as the server does it: look up, then read the value in 256 KiB chunks.
fn get_into(s: &Store, k: &[u8], buf: &mut [u8]) -> usize {
    let mut r = s.get(k).unwrap();
    let mut total = 0;
    loop {
        let n = r.read(buf).unwrap();
        if n == 0 {
            return total;
        }
        total += n;
    }
}

fn main() {
    let mut b = Bench::from_args();
    store_ops(&mut b);
    load_and_rotate(&mut b);
    identities(&mut b);
    primitives(&mut b);
    deltas(&mut b);
    b.finish();
}

fn store_ops(b: &mut Bench) {
    if !b.wants_group("store/") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(config(dir.path())).unwrap();
    // background population, so lookups are not into a near-empty map
    let filler = random_bytes(512, 11);
    for i in 0..50_000 {
        put(&s, &key(1_000_000 + i), &filler[..64 + i % 400]);
    }
    let mut buf = vec![0u8; 256 << 10];
    for &(label, n) in VALUE_SIZES {
        let v = object_like_bytes(n, n as u64);
        let k = format!("bench/get/{label}").into_bytes();
        put(&s, &k, &v);
        assert_eq!(get_into(&s, &k, &mut buf), n);
        b.run(&format!("store/get/{label}"), n as u64, || {
            get_into(&s, &k, &mut buf)
        });
    }
    // incompressible large values take the raw-block path
    let v = random_bytes(1 << 20, 12);
    put(&s, b"bench/get/1M-random", &v);
    b.run("store/get/1M-random", 1 << 20, || {
        get_into(&s, b"bench/get/1M-random", &mut buf)
    });
    b.run("store/get/miss", 0, || {
        s.get(b"r/ffffffffffffffffffffffffffffffff/o").is_none()
    });
    // values up to 2047 B are one record; a recipe is read and its blocks looked up (§Get)
    b.run("store/contains/inline", 0, || {
        s.contains(b"bench/get/2047B")
    });
    b.run("store/contains/recipe-4K", 0, || {
        s.contains(b"bench/get/4K")
    });
    b.run("store/contains/recipe-1M", 0, || {
        s.contains(b"bench/get/1M")
    });

    let mut n = 0usize;
    for &(label, size) in VALUE_SIZES {
        if size > 1 << 20 {
            continue;
        }
        // fresh content every time, so the block store writes every block
        let mut seed = 0u64;
        let name = format!("store/put/{label}");
        if !b.wants(&name) {
            continue;
        }
        b.run_with_setup(
            &name,
            size as u64,
            || {
                seed += 1;
                n += 1;
                (key(n), object_like_bytes(size, seed ^ (size as u64) << 20))
            },
            |(k, v)| s.put(&k, v.len() as i64, Body::Mem(v)).unwrap(),
        );
    }
    // the same content under new keys: every block deduplicates
    let same = object_like_bytes(1 << 20, 99);
    b.run_with_setup(
        "store/put/1M-duplicate",
        1 << 20,
        || {
            n += 1;
            (key(n), same.clone())
        },
        |(k, v)| s.put(&k, v.len() as i64, Body::Mem(v)).unwrap(),
    );

    // GET latency while another thread writes: lock contention with the writer
    if b.wants("store/get/4K-under-put-load") {
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::scope(|sc| {
            let st = stop.clone();
            let s = &s;
            sc.spawn(move || {
                let v = object_like_bytes(64 << 10, 5);
                let mut i = 0;
                while !st.load(Ordering::Relaxed) {
                    i += 1;
                    put(s, &key(10_000_000 + i), &v);
                }
            });
            b.run("store/get/4K-under-put-load", 4 << 10, || {
                get_into(s, b"bench/get/4K", &mut buf)
            });
            stop.store(true, Ordering::Relaxed);
        });
    }
    s.close().unwrap();
}

/// Keys in the store that `load_and_rotate` reopens and seals.
const KEYS: usize = 200_000;

fn load_and_rotate(b: &mut Bench) {
    if !b.wants_group("store/load") && !b.wants_group("store/rotate") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    {
        let mut c = config(dir.path());
        c.pack_limit = 8 << 20; // many sealed packs with hints
        let s = Store::open(c).unwrap();
        let v = random_bytes(512, 21);
        for i in 0..KEYS {
            put(&s, &key(i), &v[..32 + i % 256]);
        }
        s.close().unwrap();
    }
    b.run_with_setup(
        &format!("store/load/{}k-keys", KEYS / 1000),
        0,
        || (),
        |()| {
            let s = Store::open(config(dir.path())).unwrap();
            assert!(s.contains(&key(7)));
            s.close().unwrap();
        },
    );

    // rotation queues the old pack's seal, which runs after the write lock; time it, and the worst GET that
    // overlaps it
    if b.wants("store/rotate") {
        let s = Store::open(config(dir.path())).unwrap();
        let v = random_bytes(4096, 3);
        let mut seq = KEYS;
        let mut seal = Vec::new();
        let mut worst = Vec::new();
        for _ in 0..10 {
            for _ in 0..2000 {
                seq += 1;
                put(&s, &key(seq), &v);
            }
            let stop = AtomicBool::new(false);
            let w = std::thread::scope(|sc| {
                let h = sc.spawn(|| {
                    let mut worst = 0f64;
                    let mut buf = vec![0u8; 4096];
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        get_into(&s, &key(7), &mut buf);
                        worst = worst.max(t.elapsed().as_nanos() as f64);
                    }
                    worst
                });
                std::thread::sleep(std::time::Duration::from_millis(2));
                let t = Instant::now();
                s.rotate_now().unwrap();
                seal.push(t.elapsed().as_nanos() as f64);
                std::thread::sleep(std::time::Duration::from_millis(2));
                stop.store(true, Ordering::Relaxed);
                h.join().unwrap()
            });
            worst.push(w);
        }
        b.record(&format!("store/rotate/seal-{}k-keys", KEYS / 1000), 0, seal);
        b.record("store/rotate/worst-concurrent-get", 0, worst);
        s.close().unwrap();
    }
}

fn identities(b: &mut Bench) {
    if !b.wants_group("ids/") {
        return;
    }
    // a store tree of 100 headers, 16 KiB each, under 100 roots
    let root = tempfile::tempdir().unwrap();
    let st = root.path().join("store");
    let mut paths = Vec::new();
    for i in 0..100 {
        let d = st.join(format!("{i:032}-pkg/include"));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("h.h");
        std::fs::write(&f, object_like_bytes(16 << 10, i)).unwrap();
        paths.push(bytes(&f));
    }
    let store_dir = bytes(&st);
    b.run_with_setup(
        "ids/of/100-cold",
        100 * (16 << 10),
        || Identities::with_trusted_owner(&store_dir, None),
        |ids| {
            for p in &paths {
                assert!(!ids.of(p).is_empty());
            }
        },
    );
    let ids = Identities::with_trusted_owner(&store_dir, None);
    for p in &paths {
        ids.of(p);
    }
    b.run("ids/of/100-memo-untrusted", 0, || {
        for p in &paths {
            ids.of(p);
        }
    });
    // Q-ID-7: read-only roots owned by the trusted owner (here, us) take the lstat fast path
    for i in 0..100 {
        let r = st.join(format!("{i:032}-pkg"));
        for d in [r.join("include/h.h"), r.join("include"), r.clone()] {
            let mode = if d.is_dir() { 0o555 } else { 0o444 };
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }
    let uid = rustix::process::getuid().as_raw();
    let trusted = Identities::with_trusted_owner(&store_dir, Some(uid));
    for p in &paths {
        trusted.of(p);
    }
    b.run("ids/of/100-memo-trusted", 0, || {
        for p in &paths {
            trusted.of(p);
        }
    });
    // make the tree removable again
    for i in 0..100 {
        let r = st.join(format!("{i:032}-pkg"));
        for d in [r.clone(), r.join("include")] {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

fn primitives(b: &mut Bench) {
    if b.wants_group("crc32c/") {
        for (label, n) in [("64B", 64), ("4K", 4 << 10), ("1M", 1 << 20)] {
            let d = random_bytes(n, 31);
            b.run(&format!("crc32c/{label}"), n as u64, || crc32c(&d));
        }
        let d = random_bytes(1 << 20, 32);
        b.run("crc32c/streamed-4K-pieces/1M", 1 << 20, || {
            d.chunks(4096)
                .fold(Crc::new(), ekacached::crc32c::Crc::update)
                .finish()
        });
    }
    if b.wants_group("chunk/") {
        let p = Params::with_average(4096);
        for (label, d) in [
            ("1M-object", object_like_bytes(1 << 20, 41)),
            ("1M-random", random_bytes(1 << 20, 42)),
        ] {
            b.run(&format!("chunk/blocks/{label}"), d.len() as u64, || {
                chunk::blocks(&d, p).count()
            });
        }
    }
    if b.wants_group("framing/") {
        // the central server frames every GET hit and decodes every PUT (network protocol 1)
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(config(dir.path())).unwrap();
        for (label, n) in [("4K", 4 << 10), ("1M", 1 << 20)] {
            let v = object_like_bytes(n, 51);
            let k = format!("frame/{label}").into_bytes();
            put(&s, &k, &v);
            b.run(&format!("framing/frame_value/{label}"), n as u64, || {
                framing::frame_value(s.get(&k).unwrap(), || s.create_spool()).unwrap()
            });
            let wire = ekacache_core::frame::encode(&v).unwrap();
            b.run(&format!("framing/decode_body/{label}"), n as u64, || {
                let body = store::Body::Mem(wire.clone());
                framing::decode_body(body, wire.len() as i64, || s.create_spool())
                    .ok()
                    .unwrap()
            });
        }
        s.close().unwrap();
    }
}

/// `base` after a version bump, roughly: KEEP_NEW fresh bytes in every KiB (changed code,
/// offsets and relocations), a run inserted and a run removed (a function grown and one
/// shrunk). Tuned so a delta is about 40% of the target's zstd-1 size, within the version
/// bumps of 17 §Measurements on nixpkgs builds.
fn bumped(base: &[u8]) -> Vec<u8> {
    const KEEP_NEW: usize = 320;
    let mut t = base.to_vec();
    let n = t.len();
    let fresh = object_like_bytes(n / 1024 * KEEP_NEW + KEEP_NEW, 78);
    for (i, at) in (0..n.saturating_sub(KEEP_NEW)).step_by(1024).enumerate() {
        t[at..at + KEEP_NEW].copy_from_slice(&fresh[i * KEEP_NEW..(i + 1) * KEEP_NEW]);
    }
    t.splice(n / 3..n / 3, object_like_bytes(n / 64, 77));
    t.drain(2 * n / 3..2 * n / 3 + n / 128);
    t
}

/// zstd deltas (`implementation/17-delta-compression.md`), each next to what the store does
/// today for the same value: a whole value at zstd-1 (`zstd1-*`, the inline path and B-D8's
/// upload) and blocks (`blocks-*`: cut, hash and compress each block; read back and join).
/// The target is a synthetic bump of the base, or, with `EKACACHE_BENCH_DELTA=<target>:<base>`,
/// a real pair (`real`). Prints the stored sizes of each form once, to stderr.
fn deltas(b: &mut Bench) {
    if !b.wants_group("delta/") {
        return;
    }
    let mut cases: Vec<(String, Vec<u8>, Vec<u8>)> =
        [("64K", 64 << 10), ("1M", 1 << 20), ("16M", 16 << 20)]
            .into_iter()
            .map(|(label, n)| {
                let base = object_like_bytes(n, 61);
                (label.to_owned(), bumped(&base), base)
            })
            .collect();
    if let Some(pair) = std::env::var_os("EKACACHE_BENCH_DELTA") {
        let pair = pair.to_string_lossy().into_owned();
        if let Some((t, base)) = pair.split_once(':') {
            cases.push((
                "real".to_owned(),
                std::fs::read(t).unwrap(),
                std::fs::read(base).unwrap(),
            ));
        }
    }
    let p = Params::with_average(4096);
    for (label, target, base) in &cases {
        let n = target.len() as u64;
        let whole = zstd::bulk::compress(target, 1).unwrap();
        let blocks: Vec<Vec<u8>> = chunk::blocks(target, p)
            .map(|x| zstd::bulk::compress(x, 1).unwrap())
            .collect();
        let d1 = delta::encode(target, base, 1).unwrap();
        let d3 = delta::encode(target, base, 3).unwrap();
        if !b.listing() {
            let kib = |x: usize| x as f64 / 1024.0;
            eprintln!(
                "delta/{label}: {:.0} KiB raw; zstd-1 {:.0}, blocks {:.0} (all new), delta-1 {:.0}, delta-3 {:.0} KiB",
                kib(target.len()),
                kib(whole.len()),
                kib(blocks.iter().map(|x| x.len() + 32).sum()),
                kib(d1.len()),
                kib(d3.len()),
            );
        }
        b.run(&format!("delta/zstd1-encode/{label}"), n, || {
            zstd::bulk::compress(target, 1).unwrap().len()
        });
        b.run(&format!("delta/blocks-encode/{label}"), n, || {
            chunk::blocks(target, p)
                .map(|x| {
                    blake3::hash(x);
                    zstd::bulk::compress(x, 1).unwrap().len()
                })
                .sum::<usize>()
        });
        b.run(&format!("delta/encode-1/{label}"), n, || {
            delta::encode(target, base, 1).unwrap().len()
        });
        b.run(&format!("delta/encode-3/{label}"), n, || {
            delta::encode(target, base, 3).unwrap().len()
        });
        // Decodes stream as a GET does (server::CHUNK): into one reused buffer, handed on
        // a piece at a time, never the whole value at once.
        let mut buf = Vec::new();
        b.run(&format!("delta/zstd1-decode/{label}"), n, || {
            let mut got = 0;
            delta::decode_with(&whole, b"", target.len(), &mut buf, |p| {
                got += std::hint::black_box(p).len();
                Ok::<_, delta::Error>(())
            })
            .unwrap();
            got
        });
        let mut d = zstd::bulk::Decompressor::new().unwrap();
        let mut out = vec![0u8; 1 << 17];
        b.run(&format!("delta/blocks-decode/{label}"), n, || {
            let mut got = 0;
            for z in &blocks {
                got += std::hint::black_box(d.decompress_to_buffer(z, &mut out[..]).unwrap());
            }
            got
        });
        b.run(&format!("delta/decode/{label}"), n, || {
            let mut got = 0;
            delta::decode_with(&d1, base, target.len(), &mut buf, |p| {
                got += std::hint::black_box(p).len();
                Ok::<_, delta::Error>(())
            })
            .unwrap();
            got
        });
        // A GET of a delta whose base is itself stored whole: the base decoded whole (zstd needs
        // all of it), into a buffer kept from the last GET, then the delta streamed.
        let base_z = zstd::bulk::compress(base, 1).unwrap();
        let mut base_buf = vec![0u8; base.len()];
        b.run(&format!("delta/decode-with-base/{label}"), n, || {
            let k = d.decompress_to_buffer(&base_z, &mut base_buf[..]).unwrap();
            let mut got = 0;
            delta::decode_with(&d1, &base_buf[..k], target.len(), &mut buf, |p| {
                got += std::hint::black_box(p).len();
                Ok::<_, delta::Error>(())
            })
            .unwrap();
            got
        });
    }
}

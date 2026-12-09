//! The PUT queue (adopted 2026-12-08: `ecd-store.md` §Put queue, `ecd-protocol.md` §PUT, §STATS,
//! `ecd-remote.md` §Metrics): a PUT is answered before it is stored; a lookup of the key and a
//! STATS wait for it; a body with no room in memory is spooled; a full queue waits for room;
//! the PUTs of one key are stored in order; a store that fails after the answer is logged and
//! counted; `Close` drains the queue and a crash loses it.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::InProc;
use ekacached::log::{LogCapture, Logger};
use ekacached::store::{Body, QueueLimits, QueuedPut, SPOOL_MIN, Store, StoreConfig, Tier};

fn open(dir: &Path, queue: QueueLimits, pack_limit: Option<i64>) -> (Store, LogCapture) {
    let (logger, cap) = Logger::capture();
    let mut cfg = StoreConfig::new(vec![Tier {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        budget: 0,
    }]);
    cfg.logger = logger;
    cfg.queue = queue;
    if let Some(l) = pack_limit {
        cfg.pack_limit = l;
    }
    (Store::open(cfg).unwrap(), cap)
}

fn limits() -> QueueLimits {
    QueueLimits {
        workers: 4,
        ..QueueLimits::default()
    }
}

/// `n` bytes that compress a little, different for each `seed`.
fn value(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if i % 4 == 0 { b'.' } else { (x >> 56) as u8 }
        })
        .collect()
}

/// Queue `v` under `key`, with room claimed in memory as the server does.
fn queue(s: &Store, key: &[u8], v: &[u8]) {
    let size = v.len() as i64;
    let p = QueuedPut::new(key, size, Body::Mem(v.to_vec()), s.claim_memory(size));
    assert!(s.queue_put(p).unwrap().is_none(), "queue full");
}

fn read(s: &Store, key: &[u8]) -> Option<Vec<u8>> {
    let mut r = s.get(key)?;
    let mut b = Vec::new();
    r.read_to_end(&mut b).unwrap();
    Some(b)
}

#[test]
fn a_lookup_of_a_queued_key_waits_until_it_is_stored() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(open(d.path(), limits(), None).0);
    s.pause_queue(true);
    let v = value(10_000, 1);
    queue(&s, b"o/k", &v);
    assert_eq!(s.stats().keys, 0);
    assert_eq!(s.queued(), 1);
    let f = s.figures().queue;
    assert_eq!((f.puts, f.bytes, f.mem, f.failed), (1, 10_000, 10_000, 0));
    // read-ahead's check does not wait: the key is there
    assert!(s.contains(b"o/k"));
    assert!(!s.contains(b"o/other"));
    let s2 = Arc::clone(&s);
    let get = std::thread::spawn(move || read(&s2, b"o/k"));
    let s3 = Arc::clone(&s);
    let settle = std::thread::spawn(move || s3.settle());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!get.is_finished() && !settle.is_finished());
    // a key with nothing queued does not wait
    assert_eq!(read(&s, b"o/other"), None);
    s.pause_queue(false);
    assert_eq!(get.join().unwrap(), Some(v));
    settle.join().unwrap();
    assert_eq!(s.queued(), 0);
    assert_eq!(s.stats().keys, 1);
    let f = s.figures().queue;
    assert_eq!((f.puts, f.bytes, f.mem, f.failed), (0, 0, 0, 0));
}

#[test]
fn the_puts_of_one_key_are_stored_in_order() {
    let d = tempfile::tempdir().unwrap();
    let (s, _) = open(d.path(), limits(), None);
    for round in 0..20u64 {
        s.pause_queue(true);
        // the first is slow to store, the last fast: without the order the first would win,
        // having reserved its range last (ecd-store.md §Put)
        queue(&s, b"o/k", &value(200_000, round));
        for i in 0..6u64 {
            queue(
                &s,
                format!("o/x{i}").as_bytes(),
                &value(3000, round * 10 + i),
            );
        }
        let last = value(100, round + 1000);
        queue(&s, b"o/k", &last);
        s.pause_queue(false);
        s.settle();
        assert_eq!(read(&s, b"o/k"), Some(last), "round {round}");
    }
}

#[test]
fn a_body_with_no_room_in_memory_is_spooled() {
    let d = tempfile::tempdir().unwrap();
    let mem = QueueLimits {
        mem: 10_000,
        ..limits()
    };
    let (s, _) = open(d.path(), mem, None);
    let a = s.claim_memory(6000).unwrap();
    assert!(s.claim_memory(6000).is_none());
    // an empty body always fits; a body of SPOOL_MIN never does
    assert!(s.claim_memory(0).is_some());
    drop(a);
    assert!(s.claim_memory(SPOOL_MIN).is_none());
    assert_eq!(s.figures().queue.mem, 0);
    // the room is held until the PUT is stored
    s.pause_queue(true);
    queue(&s, b"o/k", &value(6000, 1));
    assert_eq!(s.figures().queue.mem, 6000);
    assert!(s.claim_memory(6000).is_none());
    s.pause_queue(false);
    s.settle();
    assert_eq!(s.figures().queue.mem, 0);
    assert!(s.claim_memory(6000).is_some());
}

#[test]
fn a_full_queue_waits_for_room() {
    // by bytes
    let d = tempfile::tempdir().unwrap();
    let bytes = QueueLimits {
        bytes: 10_000,
        ..limits()
    };
    let s = Arc::new(open(d.path(), bytes, None).0);
    s.pause_queue(true);
    let (va, vb) = (value(8000, 1), value(8000, 2));
    queue(&s, b"o/a", &va);
    let p = QueuedPut::new(b"o/b", 8000, Body::Mem(vb.clone()), None);
    let p = s.queue_put(p).unwrap().expect("handed back");
    let s2 = Arc::clone(&s);
    let wait = std::thread::spawn(move || s2.queue_put_wait(p));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!wait.is_finished());
    s.pause_queue(false);
    wait.join().unwrap().unwrap();
    s.settle();
    assert_eq!(read(&s, b"o/a"), Some(va));
    assert_eq!(read(&s, b"o/b"), Some(vb));

    // by count
    let d = tempfile::tempdir().unwrap();
    let one = QueueLimits {
        puts: 1,
        ..limits()
    };
    let (s, _) = open(d.path(), one, None);
    s.pause_queue(true);
    queue(&s, b"o/a", b"a");
    let p = QueuedPut::new(b"o/b", 1, Body::Mem(b"b".to_vec()), None);
    assert!(s.queue_put(p).unwrap().is_some());

    // an empty queue takes a PUT larger than the limit
    let d = tempfile::tempdir().unwrap();
    let tiny = QueueLimits {
        bytes: 100,
        ..limits()
    };
    let (s, _) = open(d.path(), tiny, None);
    s.pause_queue(true);
    queue(&s, b"o/a", &value(8000, 3));
}

#[test]
fn a_put_waiting_for_room_is_not_passed_by_smaller_ones() {
    let d = tempfile::tempdir().unwrap();
    let bytes = QueueLimits {
        bytes: 10_000,
        ..limits()
    };
    let s = Arc::new(open(d.path(), bytes, None).0);
    s.pause_queue(true);
    queue(&s, b"o/a", &value(6000, 1));
    let big = value(8000, 2);
    let p = QueuedPut::new(b"o/big", 8000, Body::Mem(big.clone()), None);
    let p = s.queue_put(p).unwrap().expect("no room for it");
    let s2 = Arc::clone(&s);
    let wait = std::thread::spawn(move || s2.queue_put_wait(p));
    std::thread::sleep(Duration::from_millis(100));
    // there is room for a small one, but the big one waits ahead of it
    let small = QueuedPut::new(b"o/small", 1, Body::Mem(b"s".to_vec()), None);
    let small = s.queue_put(small).unwrap().expect("behind the waiting PUT");
    s.pause_queue(false);
    wait.join().unwrap().unwrap();
    s.queue_put_wait(small).unwrap();
    s.settle();
    assert_eq!(read(&s, b"o/big"), Some(big));
    assert_eq!(read(&s, b"o/small").as_deref(), Some(&b"s"[..]));
}

#[test]
fn close_stores_the_queued_puts_then_refuses_more() {
    let d = tempfile::tempdir().unwrap();
    let (s, _) = open(d.path(), limits(), None);
    s.pause_queue(true);
    let vals: Vec<Vec<u8>> = (0..10).map(|i| value(1000 * (i + 1), i as u64)).collect();
    for (i, v) in vals.iter().enumerate() {
        queue(&s, format!("o/{i}").as_bytes(), v);
    }
    s.close().unwrap();
    assert_eq!(s.queued(), 0);
    let p = QueuedPut::new(b"o/z", 1, Body::Mem(b"z".to_vec()), None);
    let e = s.queue_put(p).unwrap_err();
    assert_eq!(String::from_utf8_lossy(&e.text()), "store closed");
    drop(s);
    let (s, _) = open(d.path(), limits(), None);
    for (i, v) in vals.iter().enumerate() {
        assert_eq!(
            read(&s, format!("o/{i}").as_bytes()).as_ref(),
            Some(v),
            "o/{i}"
        );
    }
}

#[test]
fn a_crash_loses_the_queued_puts() {
    let d = tempfile::tempdir().unwrap();
    let (s, _) = open(d.path(), limits(), None);
    s.put(b"o/kept", 4, Body::Mem(b"kept".to_vec())).unwrap();
    s.pause_queue(true);
    queue(&s, b"o/lost", &value(5000, 1));
    // dropped without Close
    drop(s);
    let (s, _) = open(d.path(), limits(), None);
    assert_eq!(read(&s, b"o/kept").as_deref(), Some(&b"kept"[..]));
    assert_eq!(read(&s, b"o/lost"), None);
}

#[test]
fn a_store_that_fails_after_the_answer_is_logged_and_counted() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("packs");
    std::fs::create_dir(&dir).unwrap();
    let (s, logs) = open(&dir, limits(), Some(4096));
    s.put(b"o/a", 3000, Body::Mem(value(3000, 1))).unwrap();
    // the next value does not fit: the rotate's new pack cannot be made
    std::fs::rename(&dir, d.path().join("moved")).unwrap();
    queue(&s, b"o/b", &value(3000, 2));
    s.settle();
    assert_eq!(read(&s, b"o/b"), None);
    assert_eq!(s.figures().queue.failed, 1);
    let lines = logs.strings();
    assert!(
        lines.iter().any(|l| l.starts_with("put o/b: ")),
        "{lines:?}"
    );
}

// ---- through the socket ----

#[test]
fn a_put_is_answered_before_it_is_stored() {
    let srv = InProc::start(2);
    srv.ctx.store.pause_queue(true);
    let v = value(50_000, 7);
    let mut a = srv.connect();
    a.put(b"o/k", &v);
    assert_eq!(srv.ctx.store.stats().keys, 0);
    assert_eq!(srv.ctx.store.queued(), 1);
    // GET, HAS and STATS wait for it
    let mut g = srv.connect();
    g.send(b"GET o/k\n");
    let mut h = srv.connect();
    h.send(b"HAS o/k\n");
    let mut st = srv.connect();
    st.send(b"STATS\n");
    assert!(g.quiet() && h.quiet() && st.quiet());
    // the metrics do not
    let src = ekacached::metrics::Sources {
        start_ms: 0,
        draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        local: Some(Arc::clone(&srv.ctx)),
        net: None,
    };
    let page = String::from_utf8(ekacached::metrics::render(&src)).unwrap();
    for line in [
        "ekacache_store_queue_puts{role=\"local\"} 1",
        "ekacache_store_queue_bytes{role=\"local\"} 50000",
        "ekacache_store_queue_memory_bytes{role=\"local\"} 50000",
        "ekacache_store_queue_failed_total{role=\"local\"} 0",
    ] {
        assert!(page.lines().any(|l| l == line), "{line} in\n{page}");
    }
    srv.ctx.store.pause_queue(false);
    assert_eq!(g.line(), format!("OK {}\n", v.len()).into_bytes());
    assert_eq!(g.exact(v.len()), v);
    assert_eq!(h.line(), b"1\n");
    let stats = st.line_str();
    assert!(
        stats.contains(" puts=1 ") && stats.contains(" keys=1 "),
        "{stats}"
    );
    assert!(srv.logs.lines().is_empty());
}

#[test]
fn a_body_with_no_room_in_memory_is_spooled_through_the_socket() {
    let srv = InProc::with_queue(QueueLimits {
        mem: 0,
        ..QueueLimits::default()
    });
    srv.ctx.store.pause_queue(true);
    let (small, big) = (value(100, 1), value(50_000, 2));
    let mut c = srv.connect();
    c.put(b"o/s", &small);
    c.put(b"o/b", &big);
    c.put(b"o/e", b"");
    let f = srv.ctx.store.figures().queue;
    assert_eq!((f.puts, f.bytes, f.mem), (3, 50_100, 0));
    srv.ctx.store.pause_queue(false);
    assert_eq!(c.get(b"o/s"), Some(small));
    assert_eq!(c.get(b"o/b"), Some(big));
    assert_eq!(c.get(b"o/e"), Some(Vec::new()));
}

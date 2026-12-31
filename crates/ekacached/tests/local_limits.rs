//! Adopted Q-PROTO-9 (2026-12-31, `ecd-protocol.md` §Limits and timeouts): the Unix sockets'
//! connection cap, the idle timeout that never touches a connection holding or waiting for a
//! slot, and the I/O timeout that bounds a client that stops reading or writing mid-request.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{Client, End, InProc, eventually, show};
use ekacached::config::LocalLimits;

fn limits(max_connections: u32, idle_ms: u64, io_ms: u64) -> LocalLimits {
    LocalLimits {
        max_connections,
        idle_timeout: Duration::from_millis(idle_ms),
        io_timeout: Duration::from_millis(io_ms),
    }
}

/// Over the cap a connection is accepted and closed at once, with nothing sent; the daemon
/// keeps serving the others and accepts again once one closes.
#[test]
fn connections_over_the_cap_are_closed_at_accept() {
    let srv = InProc::with_limits(1, limits(2, 60_000, 60_000));
    let a = srv.connect();
    let mut b = srv.connect();
    let mut over = Client::connect(&srv.sock);
    over.send(b"HELLO 2\n");
    let (got, end) = over.rest();
    assert!(got.is_empty(), "{}", show(&got));
    assert_ne!(end, End::Open);
    let f = srv.ctx.conn_figures();
    assert_eq!((f.open, f.refused), (2, 1));
    assert!(b.stats().starts_with("gets=0 "));
    drop(a);
    assert!(eventually(|| srv.ctx.conn_figures().open == 1));
    let mut c = srv.connect();
    c.put(b"k", b"v");
    assert_eq!(c.get(b"k"), Some(b"v".to_vec()));
    assert_eq!(srv.ctx.conn_figures().refused, 1);
    assert!(srv.logs.lines().is_empty());
    // ecd-remote.md §Metrics
    let src = ekacached::metrics::Sources {
        start_ms: 0,
        draining: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        local: Some(std::sync::Arc::clone(&srv.ctx)),
        net: None,
    };
    let page = String::from_utf8(ekacached::metrics::render(&src)).unwrap();
    for line in [
        "ekacache_local_connections 2",
        "ekacache_local_refused_total 1",
        "ekacache_local_timeouts_total 0",
    ] {
        assert!(page.lines().any(|l| l == line), "{line} in\n{page}");
    }
}

/// The idle timeout closes a connection that holds no slot token, but neither one that holds
/// a token nor one whose SLOT waits in the queue, however long they are idle.
#[test]
fn the_idle_timeout_spares_slots() {
    let srv = InProc::with_limits(1, limits(100, 300, 60_000));
    let mut idle = srv.connect();
    let mut holder = srv.connect();
    holder.send(b"SLOT b\n");
    assert_eq!(holder.line(), b"OK\n");
    let mut waiter = srv.connect();
    waiter.send(b"SLOT b2\n");
    assert!(eventually(|| srv.slots() == (1, 1)));

    // the idle connection is closed with nothing sent
    let (got, end) = idle.rest();
    assert!(got.is_empty() && end != End::Open, "{}", show(&got));
    assert!(eventually(|| srv.ctx.conn_figures().timeouts == 1));

    // three idle timeouts later, the holder and the waiter are still there
    std::thread::sleep(Duration::from_millis(900));
    assert!(holder.quiet() && waiter.quiet());
    holder.send(b"DONE b\n");
    assert_eq!(holder.line(), b"OK\n");
    assert_eq!(waiter.line(), b"OK\n");
    // the holder holds nothing now: the idle timeout applies again
    let (got, end) = holder.rest();
    assert!(got.is_empty() && end != End::Open, "{}", show(&got));
    // the waiter holds its token: still open
    assert!(waiter.quiet());
    assert_eq!(srv.ctx.conn_figures().timeouts, 2);
}

/// The I/O timeout: a GET whose reader stops reading, and a PUT whose body stops coming, are
/// closed; the PUT is logged as a failed PUT.
#[test]
fn the_io_timeout_bounds_a_stalled_client() {
    let srv = InProc::with_limits(1, limits(100, 60_000, 300));
    let big: Vec<u8> = (0..16u32 << 20).map(|i| (i % 251) as u8).collect();
    let mut w = srv.connect();
    w.put(b"big", &big);

    // a reader that asks for 16 MiB and reads nothing: the daemon's writes stop moving
    let mut r = srv.connect();
    r.send(b"GET big\n");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(eventually(|| srv.ctx.conn_figures().timeouts == 1));
    let (got, end) = r.rest();
    assert!(got.len() < big.len() + 20, "the whole value arrived");
    assert_ne!(end, End::Open);

    // a PUT whose body stops after 3 of 10 bytes
    let mut p = srv.connect();
    p.send(b"PUT k 10\nabc");
    let (got, end) = p.rest();
    assert!(got.is_empty() && end != End::Open, "{}", show(&got));
    assert_eq!(srv.ctx.conn_figures().timeouts, 2);
    let logs = srv.logs.strings();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(
        logs[0].starts_with("put k: read unix ") && logs[0].ends_with(": i/o timeout"),
        "{logs:?}"
    );
    // the writer is still served
    assert_eq!(w.get(b"k"), None);
}

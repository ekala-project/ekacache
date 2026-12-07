//! The client against a real daemon (`implementation/05-ec-foundation.md §Tests`): the Rust
//! ecd (`$EC_RUST_ECD`, HELLO negotiates version 2, raw values). Each test is skipped when the daemon binary
//! is not given.
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::items_after_statements
)]

use std::time::Instant;

use ekacache::client::Client;

mod common;
use common::{Daemon, daemon};

fn round_trips(d: &Daemon, version: u32) {
    let sock = d.sock_bytes();
    let mut c = Client::connected_to(sock).expect("connect");
    assert_eq!(c.version(), version);
    assert_eq!(c.get(b"o/none"), None);
    assert!(c.connected());
    assert!(c.put(b"k1", b"hello"));
    assert_eq!(c.get(b"k1").as_deref(), Some(&b"hello"[..]));
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(c.put_many(&[(&b"k2"[..], &big[..]), (b"k3", b"")]), 2);
    assert_eq!(
        c.get_many(&[&b"k2"[..], b"nope", b"k3"]),
        vec![Some(big.clone()), None, Some(Vec::new())]
    );
    assert_eq!(c.has_many(&[&b"k1"[..], b"nope"]), vec![true, false]);
    // not a store path: no answer
    assert_eq!(c.identities(&[b"/etc/hostname"]), vec![Vec::<u8>::new()]);
    assert!(c.acquire_slot(b"/build"));
    c.release_slot(b"/build");
    assert!(c.connected());
    // a key the daemon refuses (over 4096 bytes): the daemon hangs up, the client notices
    // (ADOPTED Q-CLIENT-2) and is disconnected
    assert!(!c.put(&[b'k'; 5000], b"v"));
    assert!(!c.connected());
    // a second client still works
    let mut c2 = Client::connected_to(sock).expect("connect");
    assert_eq!(c2.get(b"k1").as_deref(), Some(&b"hello"[..]));
}

#[test]
fn rust_ecd() {
    let Some(d) = daemon("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD not set: skipped");
        return;
    };
    round_trips(&d, 2);
}

/// Mixed versions (B2): a client without HELLO (version 0, like the C++ ec) frames its values,
/// the daemon stores them raw and frames them again for it, and a version-2 client reads the
/// same values raw.
#[test]
fn rust_ecd_mixed_versions() {
    let Some(d) = daemon("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD not set: skipped");
        return;
    };
    let sock = d.sock_bytes();
    let stream = std::os::unix::net::UnixStream::connect(ekacache_core::bytes::os_path(sock))
        .expect("connect");
    let mut v0 = Client::from_fd(std::os::fd::OwnedFd::from(stream), 0);
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    assert!(v0.put(b"m1", b"from v0"));
    assert!(v0.put(b"m2", &big));
    let mut v2 = Client::connected_to(sock).expect("connect");
    assert_eq!(v2.version(), 2);
    assert_eq!(v2.get(b"m1").as_deref(), Some(&b"from v0"[..]));
    assert!(v2.get(b"m2") == Some(big.clone()));
    assert!(v2.put(b"m3", b"from v2"));
    assert_eq!(v0.get(b"m3").as_deref(), Some(&b"from v2"[..]));
    assert!(v0.get(b"m2") == Some(big));
    assert!(v0.connected() && v2.connected());
}

/// The HELLO cost (`§HELLO ... Benchmark it in P3`): connect + one GET, many times.
#[test]
#[ignore = "benchmark; run with --ignored --nocapture"]
fn hello_cost() {
    let Some(d) = daemon("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD not set: skipped");
        return;
    };
    let sock = d.sock_bytes();
    let n = 2000;
    let t = Instant::now();
    for _ in 0..n {
        let mut c = Client::connected_to(sock).unwrap();
        let _ = c.get(b"o/none");
    }
    let per = t.elapsed() / n;
    eprintln!("connect (with HELLO negotiation) + GET: {per:?}");
    let t = Instant::now();
    for _ in 0..n {
        let mut s = std::os::unix::net::UnixStream::connect(&d.sock).unwrap();
        use std::io::{BufRead, Write};
        s.write_all(b"GET o/none\n").unwrap();
        let mut l = String::new();
        std::io::BufReader::new(s).read_line(&mut l).unwrap();
    }
    eprintln!("bare connect + GET: {:?}", t.elapsed() / n);
}

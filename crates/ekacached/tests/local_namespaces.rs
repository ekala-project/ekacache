//! Local sockets and namespaces (`ecd-remote.md` §Local sockets and namespaces, adopted
//! 2026-12-23): sockets from the config's `local` section read their namespaces in order, store
//! PUTs in their write namespace or drop them, and never let a build on one socket change what
//! the command line's socket replays.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use common::{Client, Daemon, log_lines, put_req, run, rust_ecd, show};

/// A daemon on `root/sock` with `root/ro/socket` (reads main, writes nothing) and
/// `root/pr/socket` (reads main then scratch, writes scratch).
struct Host {
    d: Daemon,
    ro: PathBuf,
    pr: PathBuf,
    _root: tempfile::TempDir,
}

fn config(root: &Path, extra: &str) -> PathBuf {
    let ro = root.join("ro/socket");
    let pr = root.join("pr/socket");
    let cfg = root.join("ecd.json");
    std::fs::write(
        &cfg,
        format!(
            r#"{{{extra}"local": {{
                 "namespaces": {{"scratch": {{"size": "1G"}}}},
                 "sockets": [
                   {{"path": "{}"}},
                   {{"path": "{}", "read": ["main", "scratch"], "write": "scratch"}}]}}}}"#,
            ro.display(),
            pr.display()
        ),
    )
    .unwrap();
    cfg
}

fn start(extra: &str) -> Host {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path(), extra);
    let d = Daemon::start(
        &rust_ecd(),
        root.path(),
        &[("EKACACHED_CONFIG", cfg.to_str().unwrap())],
    );
    // the extra sockets' lines come after the command line's
    d.wait_line("pr/socket, read main scratch, write scratch");
    Host {
        d,
        ro: root.path().join("ro/socket"),
        pr: root.path().join("pr/socket"),
        _root: root,
    }
}

fn has(c: &mut Client, key: &[u8]) -> bool {
    let mut req = b"HAS ".to_vec();
    req.extend_from_slice(key);
    req.push(b'\n');
    c.send(&req);
    match c.line().as_slice() {
        b"1\n" => true,
        b"0\n" => false,
        l => panic!("HAS reply {}", show(l)),
    }
}

#[test]
fn startup_lines_sockets_and_namespace_store() {
    let h = start("");
    for p in [&h.ro, &h.pr, &h.d.sock] {
        let m = std::fs::metadata(p).unwrap();
        assert!(m.file_type().is_socket(), "{}", p.display());
        assert_eq!(m.permissions().mode() & 0o777, 0o666, "{}", p.display());
    }
    h.d.wait_line("ro/socket, read main, write none");
    let dir = h.d.root.join("cache/ekacache/namespaces/scratch");
    assert!(dir.is_dir());
    let root = h.d.root.clone();
    let (status, log) = h.d.stop();
    assert!(status.success());
    let lines = log_lines(&log, &root);
    assert!(
        lines.contains(&format!(
            "namespace scratch $ROOT/cache/ekacache/namespaces/scratch budget {}",
            1u64 << 30
        )),
        "{lines:?}"
    );
    // SIGTERM unlinks every socket
    assert!(!h.ro.exists());
    assert!(!h.pr.exists());
}

#[test]
fn a_read_only_socket_reads_main_and_drops_its_puts() {
    let h = start("");
    let mut main = h.d.connect();
    let mut ro = Client::connect_raw(&h.ro);
    main.put(b"o/k", b"trusted");
    assert_eq!(ro.get(b"o/k").as_deref(), Some(&b"trusted"[..]));
    assert!(has(&mut ro, b"o/k"));
    // answered OK, stored nowhere
    ro.put(b"o/new", b"planted");
    ro.put(b"m/k1", b"");
    assert_eq!(ro.get(b"o/new"), None);
    assert!(!has(&mut ro, b"o/new"));
    assert_eq!(main.get(b"o/new"), None);
    assert_eq!(main.get(b"m/k1"), None);
    // the connection is still in step after the dropped bodies
    assert!(main.stats().contains(" keys=1 "));
    assert!(ro.stats().contains(" keys=1 "));
}

#[test]
fn a_framed_put_on_a_read_only_socket_is_consumed_whole() {
    let h = start("");
    // version 0: the body is a framed value; it is skipped, not decoded
    let mut ro = Client::connect(&h.ro);
    ro.send(&put_req(b"o/a", b"not even a frame"));
    assert_eq!(show(&ro.line()), "OK\\n");
    ro.send(b"GET o/a\n");
    assert_eq!(show(&ro.line()), "MISS\\n");
}

#[test]
fn a_scratch_socket_writes_its_own_namespace() {
    let h = start("");
    let mut main = h.d.connect();
    let mut pr = Client::connect_raw(&h.pr);
    pr.put(b"o/pr", b"from a pr");
    assert_eq!(pr.get(b"o/pr").as_deref(), Some(&b"from a pr"[..]));
    assert!(has(&mut pr, b"o/pr"));
    // main never reads scratch
    assert_eq!(main.get(b"o/pr"), None);
    assert!(!has(&mut main, b"o/pr"));
    // the read order puts main first
    main.put(b"o/both", b"trusted");
    pr.put(b"o/both", b"planted");
    assert_eq!(pr.get(b"o/both").as_deref(), Some(&b"trusted"[..]));
    // STATS settles the socket's write namespace, and shows main's figures
    let s = pr.stats();
    assert!(s.contains(" keys=1 "), "{s}");
}

#[test]
fn a_scratch_write_cannot_take_or_redirect_a_main_key() {
    let h = start("");
    let mut main = h.d.connect();
    let mut pr = Client::connect_raw(&h.pr);
    // write-once is per namespace: a key taken in scratch first is still free in main
    pr.put(b"o/k2", b"planted");
    main.put(b"o/k2", b"compiled");
    assert_eq!(main.get(b"o/k2").as_deref(), Some(&b"compiled"[..]));
    // an empty manifest written from scratch does not replace main's
    main.put(b"m/k1", b"/build/a.h\tC:00\n");
    pr.put(b"m/k1", b"");
    assert_eq!(
        main.get(b"m/k1").as_deref(),
        Some(&b"/build/a.h\tC:00\n"[..])
    );
}

#[test]
fn metrics_show_namespace_stores_and_dropped_puts() {
    let h = start(r#""admin_listen": "127.0.0.1:0", "#);
    let admin = h.d.wait_line("admin listening on http 127.0.0.1:");
    let port: u16 = admin.rsplit(':').next().unwrap().parse().unwrap();
    let mut ro = Client::connect_raw(&h.ro);
    let mut pr = Client::connect_raw(&h.pr);
    ro.put(b"o/x", b"v");
    pr.put(b"o/y", b"v");
    assert!(pr.stats().contains(" keys=0 "));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").unwrap();
    let mut m = String::new();
    s.read_to_string(&mut m).unwrap();
    for want in [
        "ekacache_store_keys{role=\"local\"} 0\n",
        "ekacache_store_keys{role=\"local/scratch\"} 1\n",
        "ekacache_local_puts_denied_total 1\n",
    ] {
        assert!(m.contains(want), "{want:?} not in\n{m}");
    }
}

/// N3 (`ecd-remote.md` §Unread answers): a query GET that misses on a socket counts for each
/// namespace the socket does not read that holds the key; other keys and hits do not count.
#[test]
fn unread_answers_are_counted_per_namespace_and_tool() {
    let h = start(r#""admin_listen": "127.0.0.1:0", "#);
    let admin = h.d.wait_line("admin listening on http 127.0.0.1:");
    let port: u16 = admin.rsplit(':').next().unwrap().parse().unwrap();
    let mut main = h.d.connect();
    let mut pr = Client::connect_raw(&h.pr);
    pr.put(b"m/rs/aa", b"");
    pr.put(b"m/cc", b"");
    pr.put(b"o/cc", b"v");
    assert!(pr.stats().contains(" keys=0 "));
    // main does not read scratch: two manifest misses scratch would have answered
    assert_eq!(main.get(b"m/rs/aa"), None);
    assert_eq!(main.get(b"m/cc"), None);
    assert_eq!(main.get(b"m/cc"), None);
    // not a query GET, a key scratch lacks, and a hit: none count
    assert_eq!(main.get(b"o/cc"), None);
    assert_eq!(main.get(b"m/other"), None);
    main.put(b"m/hit", b"");
    pr.put(b"m/hit", b"");
    assert!(main.get(b"m/hit").is_some());
    // the scratch socket reads both, so nothing is unread for it
    assert_eq!(pr.get(b"m/none"), None);
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").unwrap();
    let mut m = String::new();
    s.read_to_string(&mut m).unwrap();
    for want in [
        "ekacache_local_unread_hits_total{namespace=\"scratch\",tool=\"cc\"} 2\n",
        "ekacache_local_unread_hits_total{namespace=\"scratch\",tool=\"rustc\"} 1\n",
        "ekacache_local_unread_hits_total{namespace=\"scratch\",tool=\"go\"} 0\n",
        "ekacache_local_unread_hits_total{namespace=\"main\",tool=\"cc\"} 0\n",
    ] {
        assert!(m.contains(want), "{want:?} not in\n{m}");
    }
}

#[test]
fn local_config_errors() {
    let root = tempfile::tempdir().unwrap();
    let sock = root.path().join("sock");
    let cfg = root.path().join("ecd.json");
    std::fs::write(
        &cfg,
        format!(
            r#"{{"local": {{"sockets": [{{"path": "{}"}}]}}}}"#,
            sock.display()
        ),
    )
    .unwrap();
    let cache = root.path().join("cache");
    let env: [(&str, &[u8]); 2] = [
        ("EKACACHED_CONFIG", cfg.as_os_str().as_encoded_bytes()),
        ("XDG_CACHE_HOME", cache.as_os_str().as_encoded_bytes()),
    ];
    let r = run(&rust_ecd(), &[sock.as_os_str().as_encoded_bytes()], &env);
    assert_eq!(r.code, Some(2));
    assert_eq!(
        String::from_utf8_lossy(&r.stderr),
        format!(
            "ecd: config {}: local socket \"{}\": same path as the command line's socket\n",
            cfg.display(),
            sock.display()
        )
    );
    std::fs::write(&cfg, r#"{"local": {"namespaces": {"main": {}}}}"#).unwrap();
    let r = run(&rust_ecd(), &[sock.as_os_str().as_encoded_bytes()], &env);
    assert_eq!(r.code, Some(2));
    assert_eq!(
        String::from_utf8_lossy(&r.stderr),
        format!(
            "ecd: config {}: local namespace \"main\": reserved\n",
            cfg.display()
        )
    );
}

#[test]
fn pipelined_requests_on_a_scratch_socket_after_a_half_close() {
    let h = start("");
    let mut main = h.d.connect();
    main.put(b"o/trusted", b"hello");
    let mut pr = Client::connect(&h.pr);
    pr.send(b"HELLO 2\nGET o/trusted\nPUT o/untrusted 1\nuGET o/untrusted\n");
    pr.half_close();
    let (rest, _) = pr.rest();
    assert_eq!(show(&rest), show(b"OK 2\nOK 5\nhelloOK\nOK 1\nu"));
}

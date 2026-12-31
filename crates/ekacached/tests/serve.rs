//! The server against an in-process daemon on a temporary socket (implementation/03 §Tests):
//! `legacy/jigd/serve_test.go` ported, the wire examples of `ecd-protocol.md`, the adopted
//! HELLO and Q-SLOT-1, the Go buffer sizes that show through, and every hang-up that can be
//! provoked from a client.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use common::{Client, End, InProc, eventually, put_req, show};
use ekacache_core::frame;
use ekacached::peer::Auth;

/// The STATS fields of §Query outcomes and §Time saved when no query has been made.
const NO_QUERIES: &str = " cc_hits=0 cc_new=0 cc_changed=0 cc_gone=0 \
     rustc_hits=0 rustc_new=0 rustc_changed=0 rustc_gone=0 \
     go_hits=0 go_new=0 go_changed=0 go_gone=0 \
     cc_timed=0 cc_saved_cpu_us=0 cc_saved_wall_us=0 \
     rustc_timed=0 rustc_saved_cpu_us=0 rustc_saved_wall_us=0";

fn path(srv: &InProc, name: &str) -> Vec<u8> {
    [
        srv.root().as_os_str().as_encoded_bytes(),
        b"/",
        name.as_bytes(),
    ]
    .concat()
}

/// `TestServeIdsAndPipelinedGets`: IDS answers one line per path in order, and pipelined GETs
/// are answered in order on one stream; then the one slot is taken, returned with DONE, taken
/// again and freed by hanging up.
#[test]
fn serve_ids_and_pipelined_gets() {
    let srv = InProc::start(1);
    std::fs::write(srv.root().join("h.h"), b"abc").unwrap();
    let mut c = srv.connect();
    let mut req = b"PUT k1 3\nabcIDS 2\n".to_vec();
    req.extend_from_slice(&path(&srv, "h.h"));
    req.push(b'\n');
    req.extend_from_slice(&path(&srv, "missing"));
    req.extend_from_slice(b"\nGET nope\nGET k1\n");
    c.send(&req);
    let mut got = Vec::new();
    for _ in 0..5 {
        let line = c.line_str();
        if line == "OK 3\n" {
            assert_eq!(c.exact(3), b"abc");
        }
        got.push(line.trim_end_matches('\n').to_owned());
    }
    assert_eq!(
        got,
        [
            "OK",
            "C:6437b3ac38465133ffb63b75273a8db5",
            "",
            "MISS",
            "OK 3"
        ]
    );

    c.send(b"SLOT b1\nDONE b1\nSLOT b1\n");
    for _ in 0..3 {
        assert_eq!(c.line_str(), "OK\n");
    }
    assert_eq!(srv.slots().0, 1);
    drop(c);
    let mut other = srv.connect();
    other.send(b"SLOT b2\n");
    assert_eq!(other.line_str(), "OK\n", "slot after hang-up");
}

/// `TestServeHangsUpOnEndlessLine`: a request line longer than the read buffer is a broken or
/// hostile client: hang up, don't buffer.
#[test]
fn serve_hangs_up_on_endless_line() {
    let srv = InProc::start(1);
    let mut c = srv.connect();
    let mut w = c.stream().try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        let junk = vec![b'a'; 1 << 16];
        while w.write_all(&junk).is_ok() {}
    });
    let (got, end) = c.rest();
    assert!(
        got.is_empty(),
        "daemon answered an endless line: {}",
        show(&got)
    );
    assert_ne!(end, End::Open, "daemon did not hang up");
    writer.join().unwrap();
}

/// `ecd-protocol.md` §Wire examples, byte for byte, then the three PUTs on their own
/// connections and their log lines.
#[test]
fn wire_examples() {
    let srv = InProc::start(2);
    let mut c = srv.connect();
    c.send(b"PUT k +3\nabc");
    assert_eq!(c.line(), b"OK\n");
    c.send("GET\u{a0}k\r\n".as_bytes());
    assert_eq!(c.line(), b"OK 3\n");
    assert_eq!(c.exact(3), b"abc");
    // IDS 0 writes nothing: the next reply is HAS's
    c.send(b"IDS 0\nHAS k\n");
    assert_eq!(c.line(), b"1\n");
    c.send(b"HAS z\n");
    assert_eq!(c.line(), b"0\n");
    c.send(b"DONE b\n");
    assert_eq!(c.line(), b"OK\n");
    assert_eq!(
        c.stats(),
        format!(
            "gets=1 hits=1 puts=1 ids=0 slots=0 waiting=0 keys=1 packs=1 bytes=29 live=3{NO_QUERIES}"
        )
    );
    assert!(srv.logs.lines().is_empty());

    for req in [&b"PUT k -1\n"[..], b"PUT k 5\nab", b"PUT k x\n"] {
        let mut c = srv.connect();
        c.send(req);
        c.half_close();
        let (got, end) = c.rest();
        assert!(got.is_empty(), "{}: {}", show(req), show(&got));
        assert_eq!(end, End::Eof, "{}", show(req));
    }
    assert_eq!(
        srv.logs.strings(),
        ["put k: bad put", "put k: unexpected EOF"]
    );
    // adopted Q-PROTO-2: none of the three was answered `OK` (Go counted two)
    assert!(srv.connect().stats().contains(" puts=1 "));
}

/// Adopted Q-PROTO-2: `puts` counts exactly the PUTs answered `OK`, and none of the PUTs that
/// hang up.
#[test]
fn puts_counts_only_accepted_puts() {
    let srv = InProc::start(1);
    let mut c = srv.connect();
    c.put(b"o/k", b"one");
    c.put(b"o/k", b"two");
    for req in [
        &b"PUT k x\n"[..],
        b"PUT k -1\n",
        b"PUT k 2147483649\n",
        b"PUT k 4\nab",
    ] {
        let (got, end) = transcript(&srv, req);
        assert!(got.is_empty() && end != End::Open, "{}", show(req));
    }
    let stats = srv.connect().stats();
    assert!(stats.contains(" puts=2 "), "{stats}");
    let (_, _, puts) = srv.ctx.counts();
    assert_eq!(puts, 2);
}

/// The rest of a connection that sent `req` and then EOF.
fn transcript(srv: &InProc, req: &[u8]) -> (Vec<u8>, End) {
    let mut c = srv.connect();
    c.send(req);
    c.half_close();
    c.rest()
}

/// [`transcript`] on a connection without HELLO.
fn transcript_v0(srv: &InProc, req: &[u8]) -> (Vec<u8>, End) {
    let mut c = srv.connect_v0();
    c.send(req);
    c.half_close();
    c.rest()
}

/// Adopted HELLO: `OK min(n, 2)` as the first request; anything else about it hangs up.
#[test]
fn hello() {
    let srv = InProc::start(2);
    for (req, want) in [
        (&b"HELLO 1\n"[..], &b"OK 1\n"[..]),
        (b"HELLO 2\n", b"OK 2\n"),
        (b"HELLO 7\n", b"OK 2\n"),
        (b"HELLO 2147483647\n", b"OK 2\n"),
        (b"HELLO +01\n", b"OK 1\n"),
        (b" HELLO\t1 \r\n", b"OK 1\n"),
        (b"HELLO 0\n", b""),
        (b"HELLO -1\n", b""),
        (b"HELLO 2147483648\n", b""),
        (b"HELLO x\n", b""),
        (b"HELLO\n", b""),
        (b"HELLO 1 1\n", b""),
        (b"hello 1\n", b""),
        // H11: only as the first request
        (b"HELLO 1\nHELLO 1\nSTATS\n", b"OK 1\n"),
        (b"HAS k\nHELLO 1\nHAS k\n", b"0\n"),
    ] {
        let (got, end) = transcript_v0(&srv, req);
        assert_eq!(show(&got), show(want), "{}", show(req));
        assert_eq!(end, End::Eof, "{}", show(req));
    }
    // version 2 carries raw values, and HELLO touches no counter
    let (got, _) = transcript_v0(&srv, b"HELLO 2\nPUT k 1\nxGET k\nSTATS\n");
    assert_eq!(
        show(&got),
        show(format!("OK 2\nOK\nOK 1\nxgets=1 hits=1 puts=1 ids=0 slots=0 waiting=0 keys=1 packs=1 bytes=27 live=1{NO_QUERIES}\n").as_bytes())
    );
}

/// B2 (§HELLO, §GET, §PUT): below version 2 a PUT body is a framed value that is decoded
/// before it is stored, and a GET hit is framed; version 2 sees the same raw value.
#[test]
fn framed_values_below_version_2() {
    let srv = InProc::start(1);
    let raw = b"hello hello hello hello".to_vec();
    let framed = frame::encode(&raw).unwrap();
    for hello in [&b""[..], b"HELLO 1\n"] {
        let mut c = srv.connect_v0();
        c.send(hello);
        if !hello.is_empty() {
            assert_eq!(c.line(), b"OK 1\n");
        }
        c.put(b"k", &framed);
        // stored raw: a v2 GET reads it back as it is
        assert_eq!(srv.connect().get(b"k"), Some(raw.clone()));
        // and a framed GET decodes to it
        let got = c.get(b"k").unwrap();
        assert_eq!(frame::decode(&got), Some(raw.clone()), "{}", show(hello));
    }
    // a raw PUT on v2 is read back framed on v0, and an empty value too
    let mut v2 = srv.connect();
    v2.put(b"r", b"raw bytes");
    v2.put(b"e", b"");
    assert_eq!(v2.get(b"r"), Some(b"raw bytes".to_vec()));
    let mut v0 = srv.connect_v0();
    assert_eq!(frame::decode(&v0.get(b"r").unwrap()).unwrap(), b"raw bytes");
    assert_eq!(frame::decode(&v0.get(b"e").unwrap()).unwrap(), b"");
    assert_eq!(v0.get(b"nope"), None);
    // other valid framed values: no frames at all for the empty value, concatenated frames
    v0.put(b"z", &[0, 0, 0, 0]);
    let mut two = 6u32.to_le_bytes().to_vec();
    two.extend(&frame::encode(b"abc").unwrap()[4..]);
    two.extend(&frame::encode(b"def").unwrap()[4..]);
    v0.put(b"two", &two);
    assert_eq!(v2.get(b"z"), Some(Vec::new()));
    assert_eq!(v2.get(b"two"), Some(b"abcdef".to_vec()));
    // a value of 4 MiB and more is decoded to, and framed in, a spool
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 253) as u8).collect();
    v0.put(b"big", &frame::encode(&big).unwrap());
    assert!(v2.get(b"big").unwrap() == big);
    assert!(frame::decode(&v0.get(b"big").unwrap()).unwrap() == big);
    assert!(srv.logs.lines().is_empty());
}

/// B2 §PUT step 5: a body that is not a framed value is `bad value`: logged, a hang-up, nothing
/// stored, and `puts` not counted (adopted Q-PROTO-2).
#[test]
fn bad_framed_put_hangs_up() {
    let srv = InProc::start(1);
    let good = frame::encode(b"hello world").unwrap();
    let mut long = good.clone();
    long.push(0);
    let mut short = good.clone();
    short[0] += 1;
    for (hello, body) in [
        (&b""[..], &b"abc"[..]),
        (b"", &good[..good.len() - 1]),
        (b"HELLO 1\n", &long[..]),
        (b"HELLO 1\n", &short[..]),
        (b"", &[1, 0, 0, 0][..]),
        (b"", &[0, 0, 0, 0x81][..]),
    ] {
        let mut req = hello.to_vec();
        req.extend(put_req(b"k", body));
        req.extend_from_slice(b"STATS\n");
        let (got, end) = transcript_v0(&srv, &req);
        let want: &[u8] = if hello.is_empty() { b"" } else { b"OK 1\n" };
        assert_eq!(show(&got), show(want), "{}", show(body));
        assert_eq!(end, End::Eof, "{}", show(body));
    }
    assert_eq!(srv.logs.strings(), vec!["put k: bad value"; 6]);
    let mut c = srv.connect();
    assert_eq!(c.get(b"k"), None);
    assert!(c.stats().starts_with("gets=1 hits=0 puts=0 "));
}

/// Adopted Q-SLOT-1: a queued SLOT whose peer hangs up is dequeued; the token goes to the next
/// waiter, not to the dead one.
#[test]
fn abandoned_waiter_is_dequeued() {
    let srv = InProc::start(1);
    let mut a = srv.connect();
    a.send(b"SLOT b\n");
    assert_eq!(a.line(), b"OK\n");
    let mut b = srv.connect();
    b.send(b"SLOT b\n");
    assert!(b.quiet());
    assert_eq!(srv.slots(), (1, 1));
    let t = Instant::now();
    drop(b);
    assert!(eventually(|| srv.slots() == (1, 0)), "waiter not dequeued");
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "dequeued after {:?}",
        t.elapsed()
    );
    let mut c = srv.connect();
    c.send(b"SLOT c\n");
    assert!(c.quiet());
    a.send(b"DONE b\n");
    assert_eq!(a.line(), b"OK\n");
    assert_eq!(c.line(), b"OK\n");
    assert_eq!(srv.slots(), (1, 0));
    drop(c);
    assert!(eventually(|| srv.slots() == (0, 0)));
}

/// A half-close is a hang-up too (the peer can send no DONE); the waiter is dequeued and the
/// connection closed.
#[test]
fn half_closed_waiter_is_dequeued() {
    let srv = InProc::start(1);
    let mut a = srv.connect();
    a.send(b"SLOT b\n");
    assert_eq!(a.line(), b"OK\n");
    let mut b = srv.connect();
    b.send(b"SLOT b\n");
    b.half_close();
    assert_eq!(b.rest(), (Vec::new(), End::Eof));
    assert_eq!(srv.slots(), (1, 0));
}

/// While a SLOT waits, requests pipelined after it are kept, and answered once it is granted.
#[test]
fn requests_behind_a_queued_slot_are_kept() {
    let srv = InProc::start(1);
    let mut a = srv.connect();
    a.send(b"SLOT x\n");
    assert_eq!(a.line(), b"OK\n");
    let mut b = srv.connect();
    b.send(b"SLOT y\nHAS z\n");
    assert!(b.quiet());
    b.send(b"STATS\n");
    assert!(b.quiet());
    a.send(b"DONE x\n");
    assert_eq!(a.line(), b"OK\n");
    assert_eq!(b.line(), b"OK\n");
    assert_eq!(b.line(), b"0\n");
    assert!(b.line_str().contains(" slots=1 waiting=0 "));
}

/// A connection's tokens go back when it hangs up, all of them; an unheld DONE changes nothing.
#[test]
fn hang_up_releases_every_token() {
    let srv = InProc::start(3);
    let mut a = srv.connect();
    a.send(b"DONE b\nSLOT b\nSLOT b\nSLOT c\nDONE d\n");
    for _ in 0..5 {
        assert_eq!(a.line(), b"OK\n");
    }
    assert_eq!(srv.slots(), (3, 0));
    a.send(b"DONE b\nDONE b\nDONE b\n");
    for _ in 0..3 {
        assert_eq!(a.line(), b"OK\n");
    }
    assert_eq!(srv.slots(), (1, 0));
    a.send(b"SLOT b\n");
    assert_eq!(a.line(), b"OK\n");
    drop(a);
    assert!(eventually(|| srv.slots() == (0, 0)));
}

/// `TestSlotsFewestHeldFirst` across connections: the build holding fewer tokens is woken
/// first, whatever the arrival order.
#[test]
fn fewest_held_first_over_the_wire() {
    let srv = InProc::start(2);
    let mut a = srv.connect();
    a.send(b"SLOT big\nSLOT big\n");
    assert_eq!(a.line(), b"OK\n");
    assert_eq!(a.line(), b"OK\n");
    let mut big = srv.connect();
    big.send(b"SLOT big\n");
    assert!(eventually(|| srv.slots() == (2, 1)));
    let mut small = srv.connect();
    small.send(b"SLOT small\n");
    assert!(eventually(|| srv.slots() == (2, 2)));
    a.send(b"DONE big\n");
    assert_eq!(a.line(), b"OK\n");
    assert_eq!(small.line(), b"OK\n");
    assert!(big.quiet());
    a.send(b"DONE big\n");
    assert_eq!(a.line(), b"OK\n");
    assert_eq!(big.line(), b"OK\n");
}

/// Q-PROTO-5 and the 4 096-byte reply buffer: answers leave in full buffers only, and a failed
/// path line drops what is still buffered.
#[test]
fn ids_cut_short_delivers_whole_buffers() {
    let srv = InProc::start(1);
    let mut req = b"IDS 5000\n".to_vec();
    for _ in 0..4500 {
        req.extend_from_slice(b"/nope\n");
    }
    let (got, end) = transcript(&srv, &req);
    assert_eq!(got, vec![b'\n'; 4096]);
    assert_eq!(end, End::Eof);

    std::fs::write(srv.root().join("h.h"), b"abc").unwrap();
    let mut req = b"IDS 3\n".to_vec();
    req.extend_from_slice(&path(&srv, "h.h"));
    req.extend_from_slice(b"\n/x\n");
    let (got, end) = transcript(&srv, &req);
    assert_eq!(show(&got), "");
    assert_eq!(end, End::Eof);

    // a path line is not tokenized, and only its \n is stripped
    std::fs::write(srv.root().join("a b"), b"").unwrap();
    let mut req = b"IDS 3\n".to_vec();
    for name in ["a b", "h.h\r", "a b"] {
        req.extend_from_slice(&path(&srv, name));
        req.push(b'\n');
    }
    req.extend_from_slice(b"STATS\n");
    let (got, _) = transcript(&srv, &req);
    let got = String::from_utf8(got).unwrap();
    let mut lines = got.lines();
    assert_eq!(lines.next(), Some("C:af1349b9f5f9a1a6a0404dea36dcc949"));
    assert_eq!(lines.next(), Some(""));
    assert_eq!(lines.next(), Some("C:af1349b9f5f9a1a6a0404dea36dcc949"));
    // h.h from the earlier batch is memoised too
    assert!(lines.next().unwrap().contains(" ids=2 "), "{got}");
}

/// H2 at the boundary: 65 535 bytes and the newline fit, one more byte does not.
#[test]
fn line_limit() {
    let srv = InProc::start(1);
    let mut req = b"GET ".to_vec();
    req.resize(65_535, b'k');
    req.push(b'\n');
    req.extend_from_slice(b"HAS k\n");
    assert_eq!(transcript(&srv, &req), (b"MISS\n0\n".to_vec(), End::Eof));

    let mut req = b"GET ".to_vec();
    req.resize(65_536, b'k');
    req.extend_from_slice(b"\nHAS k\n");
    let (got, end) = transcript(&srv, &req);
    assert_eq!(show(&got), "");
    // the newline and HAS were never read: Linux reports that as ECONNRESET, while macOS
    // drops the unread bytes and gives a plain EOF
    let unread = if cfg!(target_os = "linux") {
        End::Reset
    } else {
        End::Eof
    };
    assert_eq!(end, unread);

    // a partial line before EOF is discarded (Q-PROTO-11)
    assert_eq!(
        transcript(&srv, b"HAS k\nSTATS"),
        (b"0\n".to_vec(), End::Eof)
    );
}

/// H3, H4, H5, H7: malformed requests hang up without a reply and without logging.
#[test]
fn malformed_requests_hang_up() {
    let srv = InProc::start(1);
    for req in [
        &b""[..],
        b"\n",
        b" \t\r\n",
        b"GET\n",
        b"GET a b\n",
        b"get k\n",
        b"STATS x\n",
        b"FOO\n",
        b"GET\xa0k\n",
        "GET\u{200b}k\n".as_bytes(),
        b"PUT k\n",
        b"PUT k 0x3\n",
        b"PUT k 3e0\n",
        b"PUT k ++3\n",
        b"PUT k 9223372036854775808\n",
        b"IDS x\n",
        b"IDS -1\n",
        b"IDS 1048577\n",
        b"IDS 99999999999999999999\n",
        b"IDS 1048576\n",
        b"SLOT\n",
        b"DONE a b\n",
    ] {
        let (got, end) = transcript(&srv, req);
        assert_eq!(show(&got), "", "{}", show(req));
        assert_eq!(end, End::Eof, "{}", show(req));
    }
    assert!(srv.logs.lines().is_empty(), "{:?}", srv.logs.strings());
    assert!(
        srv.connect()
            .stats()
            .starts_with("gets=0 hits=0 puts=0 ids=0 ")
    );
}

/// Unicode separators split fields the way Go's `strings.Fields` does.
#[test]
fn unicode_separators() {
    let srv = InProc::start(1);
    for sep in [
        "\t", "\u{b}", "\u{c}", "\r", " ", "\u{85}", "\u{a0}", "\u{1680}", "\u{2000}", "\u{200a}",
        "\u{2028}", "\u{2029}", "\u{202f}", "\u{205f}", "\u{3000}",
    ] {
        let req = format!("{sep}HAS{sep}{sep}k{sep}\n");
        assert_eq!(
            transcript(&srv, req.as_bytes()),
            (b"0\n".to_vec(), End::Eof),
            "{sep:?}"
        );
    }
}

/// H6: a PUT the store refuses is logged and hangs up, and is not counted (adopted Q-PROTO-2).
#[test]
fn refused_puts_are_logged() {
    let srv = InProc::start(1);
    let long = vec![b'k'; 4097];
    let mut req = b"PUT ".to_vec();
    req.extend_from_slice(&long);
    req.extend_from_slice(b" 1\nx");
    for req in [
        &b"PUT k -1\n"[..],
        b"PUT k 2147483649\n",
        &req,
        b"PUT k 3\n",
        b"PUT k 5\nab",
        b"PUT big 5000000\nabc",
    ] {
        let (got, _) = transcript(&srv, req);
        assert_eq!(show(&got), "", "{}", show(req));
    }
    let mut want = vec!["put k: bad put".to_owned(), "put k: bad put".to_owned()];
    want.push(format!("put {}: bad put", "k".repeat(4097)));
    want.extend(["put k: EOF", "put k: unexpected EOF", "put big: EOF"].map(String::from));
    assert_eq!(srv.logs.strings(), want);
    let stats = srv.connect().stats();
    assert!(
        stats.contains(" puts=0 ") && stats.contains(" keys=0 "),
        "{stats}"
    );

    // the largest key and an empty value are fine
    let key = vec![b'k'; 4096];
    let mut c = srv.connect();
    c.put(&key, b"");
    c.put(b"z", b"");
    assert_eq!(c.get(&key), Some(Vec::new()));
    let (got, _) = transcript(&srv, b"PUT k -0\nGET k\n");
    assert_eq!(got, b"OK\nOK 0\n");
}

/// Values in memory, spooled values (4 MiB and up) and GET bodies larger than the chunk size,
/// with requests pipelined behind them.
#[test]
fn large_values() {
    let srv = InProc::start(1);
    let small: Vec<u8> = (0..(1u32 << 20) + 3).map(|i| (i % 251) as u8).collect();
    let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 253) as u8).collect();
    let mut c = srv.connect();
    let mut req = put_req(b"small", &small);
    req.extend_from_slice(&put_req(b"big", &big));
    c.send(&req);
    assert_eq!(c.line(), b"OK\n");
    assert_eq!(c.line(), b"OK\n");
    c.send(b"GET big\nGET small\nHAS big\n");
    assert_eq!(c.line_str(), "OK 5000000\n");
    assert!(c.exact(big.len()) == big);
    assert_eq!(c.line_str(), format!("OK {}\n", small.len()));
    assert!(c.exact(small.len()) == small);
    assert_eq!(c.line(), b"1\n");
    assert!(srv.logs.lines().is_empty());
}

/// H10 and H9 from the client side: a client that goes away in the middle of a large GET only
/// ends its own connection.
#[test]
fn vanishing_reader() {
    let srv = InProc::start(1);
    let big = vec![7u8; 8 << 20];
    let mut c = srv.connect();
    c.put(b"big", &big);
    for _ in 0..3 {
        let mut c = srv.connect();
        c.send(b"GET big\nGET big\n");
        assert_eq!(c.line_str(), format!("OK {}\n", big.len()));
        c.exact(10);
    }
    let mut c = srv.connect();
    assert!(c.stats().starts_with("gets=3 hits=3 puts=1 "));
    assert!(srv.logs.lines().is_empty());
}

/// H9, adopted Q-STORE-6: a pack shorter than the index says fails the record check before the
/// header, so the GET misses, the entry is dropped and the daemon logs it.
#[test]
fn short_pack_misses() {
    let srv = InProc::start(1);
    let mut c = srv.connect();
    c.put(b"k", &[b'v'; 100]);
    // the PUT is stored after its answer (ecd-store.md §Put queue)
    srv.ctx.store.settle();
    for e in std::fs::read_dir(srv.root().join("packs")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "pack") {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .unwrap()
                .set_len(50)
                .unwrap();
        }
    }
    c.send(b"GET k\nHAS k\n");
    c.half_close();
    let (got, end) = c.rest();
    assert_eq!(show(&got), show(b"MISS\n0\n"));
    assert_eq!(end, End::Eof);
    assert!(
        srv.logs
            .lines()
            .iter()
            .any(|l| l.ends_with(b"crc k: mismatch in pack 000001")),
        "{:?}",
        srv.logs.lines()
    );
}

/// Q-DAEMON-8: off Linux every peer is served (`peer_other.go`), whatever its uid.
#[cfg(not(target_os = "linux"))]
#[test]
fn every_peer_is_served_off_linux() {
    let me = rustix::process::getuid().as_raw();
    let srv = InProc::with_auth(
        1,
        Auth {
            uid: me.wrapping_add(1),
            nixbld: -1,
        },
    );
    assert!(srv.connect().stats().starts_with("gets=0 "));
}

/// H1: a peer that is neither the daemon's user, root, nixbld nor an auto-allocated uid is
/// closed on without a byte read.
#[cfg(target_os = "linux")]
#[test]
fn foreign_peer_is_refused() {
    let me = rustix::process::getuid().as_raw();
    if me == 0
        || (ekacached::peer::AUTO_UIDS..ekacached::peer::AUTO_UIDS + ekacached::peer::AUTO_COUNT)
            .contains(&me)
    {
        eprintln!("note: running as uid {me}, which is always allowed; skipping");
        return;
    }
    let srv = InProc::with_auth(
        1,
        Auth {
            uid: me + 1,
            nixbld: -1,
        },
    );
    let mut c = srv.connect_v0();
    c.send(b"STATS\n");
    let (got, end) = c.rest();
    assert_eq!(show(&got), "");
    assert_ne!(end, End::Open);
    // and its own group is enough
    let gid = rustix::process::getgid().as_raw();
    let srv = InProc::with_auth(
        1,
        Auth {
            uid: me + 1,
            nixbld: i64::from(gid),
        },
    );
    assert!(srv.connect().stats().starts_with("gets=0 "));
}

/// The stats line is the Go format, counters included.
#[test]
fn stats_counts() {
    let srv = InProc::start(4);
    std::fs::write(srv.root().join("h.h"), b"abc").unwrap();
    let mut c = srv.connect();
    c.put(b"a", b"xyz");
    assert_eq!(c.get(b"a"), Some(b"xyz".to_vec()));
    assert_eq!(c.get(b"b"), None);
    let mut req = b"HAS a\nHAS b\nSLOT q\nIDS 2\n".to_vec();
    req.extend_from_slice(&path(&srv, "h.h"));
    req.push(b'\n');
    req.extend_from_slice(&path(&srv, "h.h"));
    req.push(b'\n');
    c.send(&req);
    for want in [
        "1",
        "0",
        "OK",
        "C:6437b3ac38465133ffb63b75273a8db5",
        "C:6437b3ac38465133ffb63b75273a8db5",
    ] {
        assert_eq!(c.line_str(), format!("{want}\n"));
    }
    assert_eq!(
        c.stats(),
        format!(
            "gets=2 hits=1 puts=1 ids=1 slots=1 waiting=0 keys=1 packs=1 bytes=29 live=3{NO_QUERIES}"
        )
    );
}

/// §Query outcomes (adopted 2026-12-27): each connection settles its query as one outcome,
/// from the GETs ec sends and what comes after them.
#[test]
fn query_outcomes() {
    let srv = InProc::start(2);
    let mut c = srv.connect();
    for (k, v) in [
        (&b"m/hit"[..], &b"manifest"[..]),
        (b"o/k2hit", b"object"),
        (b"m/failed", b"manifest"),
        (b"r/k2failed", b"1"),
        (b"m/gone", b"manifest"),
        (b"m/changed", b"manifest"),
        (b"m/rs/hit", b"manifest"),
        (b"o/k2rs", b"blob"),
        (b"go/a/hit", b"oid"),
    ] {
        c.put(k, v);
    }
    // the PUTs above settle nothing: no query was open
    let fields = |s: &str| s[s.find(" cc_hits=").unwrap()..].to_owned();
    assert_eq!(fields(&c.stats()), NO_QUERIES);
    let mut c = srv.connect();
    let gets = |c: &mut Client, keys: &[&[u8]]| {
        for k in keys {
            c.get(k);
        }
    };
    // cc: a hit, a cached failure, a new key, an evicted object
    gets(
        &mut c,
        &[b"m/hit", b"r/k2hit", b"o/k2hit", b"d/k2hit", b"e/k2hit"],
    );
    gets(
        &mut c,
        &[b"m/failed", b"r/k2failed", b"o/k2failed", b"d/k2failed"],
    );
    gets(&mut c, &[b"m/new"]);
    gets(&mut c, &[b"m/gone", b"r/k2gone", b"o/k2gone"]);
    // changed inputs: the manifest, IDS, then the compile's SLOT settles it
    gets(&mut c, &[b"m/changed"]);
    c.send(b"IDS 0\nSLOT b\n");
    assert_eq!(c.line(), b"OK\n");
    // rustc and go hits; a go action whose output was evicted
    gets(&mut c, &[b"m/rs/hit", b"o/k2rs", b"e/k2rs"]);
    gets(&mut c, &[b"m/rs/new", b"go/a/hit", b"go/o/nope"]);
    // a manifest hit left open at the hang-up counts as changed inputs
    gets(&mut c, &[b"m/rs/hit"]);
    drop(c);
    let want = " cc_hits=2 cc_new=1 cc_changed=1 cc_gone=1 \
                rustc_hits=1 rustc_new=1 rustc_changed=1 rustc_gone=0 \
                go_hits=0 go_new=0 go_changed=0 go_gone=1 \
                cc_timed=0 cc_saved_cpu_us=0 cc_saved_wall_us=0 \
                rustc_timed=0 rustc_saved_cpu_us=0 rustc_saved_wall_us=0";
    assert!(eventually(|| fields(&srv.connect().stats()) == want));
}

/// §Time saved (adopted 2026-12-28): a hit adds the cost its `t/` GET found, as ec asks for
/// it, before the result.
#[test]
fn time_saved() {
    let srv = InProc::start(2);
    let mut c = srv.connect();
    for (k, v) in [
        (&b"m/hit"[..], &b"manifest"[..]),
        (b"t/k2hit", b"1500 2000\n"),
        (b"o/k2hit", b"object"),
        (b"m/failed", b"manifest"),
        (b"r/k2failed", b"1"),
        (b"t/k2failed", b"7 9\n"),
        (b"m/old", b"manifest"),
        (b"o/k2old", b"object"),
        (b"m/bad", b"manifest"),
        (b"t/k2bad", b"junk"),
        (b"o/k2bad", b"object"),
        (b"m/gone", b"manifest"),
        (b"t/k2gone", b"5 5\n"),
        (b"m/rs/hit", b"manifest"),
        (b"t/k2rs", b"100 40\n"),
        (b"o/k2rs", b"blob"),
    ] {
        c.put(k, v);
    }
    let mut c = srv.connect();
    let gets = |c: &mut Client, keys: &[&[u8]]| {
        for k in keys {
            c.get(k);
        }
    };
    // cc, as ec asks: r/ t/ o/ d/ e/. A hit, a cached failure, an entry stored before t/, one
    // whose t/ does not parse, and one whose object is gone
    gets(
        &mut c,
        &[
            b"m/hit", b"r/k2hit", b"t/k2hit", b"o/k2hit", b"d/k2hit", b"e/k2hit",
        ],
    );
    gets(
        &mut c,
        &[b"m/failed", b"r/k2failed", b"t/k2failed", b"o/k2failed"],
    );
    gets(&mut c, &[b"m/old", b"r/k2old", b"t/k2old", b"o/k2old"]);
    gets(&mut c, &[b"m/bad", b"r/k2bad", b"t/k2bad", b"o/k2bad"]);
    gets(&mut c, &[b"m/gone", b"r/k2gone", b"t/k2gone", b"o/k2gone"]);
    // rustc: t/ o/ e/; a t/ with no query open counts nothing
    gets(&mut c, &[b"m/rs/hit", b"t/k2rs", b"o/k2rs", b"e/k2rs"]);
    gets(&mut c, &[b"t/k2rs"]);
    // the value is sent as stored
    assert_eq!(c.get(b"t/k2hit").as_deref(), Some(&b"1500 2000\n"[..]));
    drop(c);
    let want = " cc_hits=4 cc_new=0 cc_changed=0 cc_gone=1 \
                rustc_hits=1 rustc_new=0 rustc_changed=0 rustc_gone=0 \
                go_hits=0 go_new=0 go_changed=0 go_gone=0 \
                cc_timed=2 cc_saved_cpu_us=1507 cc_saved_wall_us=2009 \
                rustc_timed=1 rustc_saved_cpu_us=100 rustc_saved_wall_us=40";
    let fields = |s: &str| s[s.find(" cc_hits=").unwrap()..].to_owned();
    assert!(eventually(|| fields(&srv.connect().stats()) == want));
}

/// A connection is served on its own: one blocked in SLOT does not hold up another.
#[test]
fn connections_are_independent() {
    let srv = InProc::start(1);
    let mut a = srv.connect();
    a.send(b"SLOT b\n");
    assert_eq!(a.line(), b"OK\n");
    let mut b = srv.connect();
    b.send(b"SLOT b\n");
    let mut c = Client::connect_raw(&srv.sock);
    c.put(b"k", b"v");
    assert_eq!(c.get(b"k"), Some(b"v".to_vec()));
    // b's SLOT is served on its own connection, so it may not have queued yet
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !c.stats().contains(" slots=1 waiting=1 ") {
        assert!(std::time::Instant::now() < deadline, "b never queued");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(b.quiet());
}

//! `IDS` identities (`behaviors/ecd-identities.md`): `legacy/jigd/identity_test.go` ported, and
//! the edges of the algorithm (store prefix, `Clean`, symlinks, file types, the memo).

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::symlink;
use std::path::Path;

use ekacached::identity::Identities;

const ABC: &[u8] = b"C:6437b3ac38465133ffb63b75273a8db5";
const EMPTY: &[u8] = b"C:af1349b9f5f9a1a6a0404dea36dcc949";

fn b(p: &Path) -> Vec<u8> {
    p.as_os_str().as_encoded_bytes().to_vec()
}

fn s(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// `behaviors/ecd-identities.md §The identity value` test vectors, from
/// `tests/vectors/ecd-identities.toml` (`implementation/12-testing.md §L1: spec vectors`).
#[test]
fn identity_value_vectors() {
    let file = ekacache_testkit::vectors::VectorFile::load("ecd-identities");
    let store = tempfile::tempdir().unwrap();
    let ids = Identities::new(&b(store.path()));
    for (i, v) in file.of_kind("identity", 2).into_iter().enumerate() {
        let path = store.path().join(format!("f{i}"));
        std::fs::write(&path, v.bytes("contents")).unwrap();
        let got = ids.of(&b(&path));
        assert_eq!(s(&got), v.str("identity"), "{}", v.label());
        assert_eq!(got.len(), 34, "{}", v.label());
    }
    // the L2 ports below spell the same two values
    let all: Vec<&str> = file.vectors.iter().map(|v| v.str("identity")).collect();
    assert_eq!(all, [s(ABC), s(EMPTY)]);
}

/// `implementation/16-performance.md` §D5: a cold batch, hashed partly on several threads,
/// gives the answers one-by-one lookups give, in order, misses included.
#[test]
fn a_cold_batch_answers_in_order() {
    let store = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for i in 0..300u32 {
        let path = store.path().join(format!("f{i}"));
        if i % 7 != 3 {
            // large enough that the batch outlasts the serial budget
            let body: Vec<u8> = (0..(64u32 << 10) + i).map(|x| (x ^ i) as u8).collect();
            std::fs::write(&path, body).unwrap();
        }
        paths.push(b(&path));
    }
    paths.push(b"/elsewhere/x".to_vec());
    let got = Identities::new(&b(store.path())).of_many(&paths);
    let one = Identities::new(&b(store.path()));
    let want: Vec<Vec<u8>> = paths.iter().map(|p| one.of(p)).collect();
    assert_eq!(got, want);
    assert!(got[3].is_empty() && got[300].is_empty() && got[0].len() == 34);
}

/// `TestIdentityMatchesJigAndTracksRewrites`.
#[test]
fn identity_matches_ec_and_tracks_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h.h");
    std::fs::write(&path, b"abc").unwrap();
    let ids = Identities::new(&b(dir.path()));
    // ec: "C:" + Digest(HashOf("abc")).hex(), BLAKE3 truncated to 128 bits
    assert_eq!(s(&ids.of(&b(&path))), s(ABC));
    assert_eq!(s(&ids.of(&b(&path))), s(ABC), "memoised lookup");
    assert_eq!(ids.len(), 1);
    std::fs::write(&path, b"abcd").unwrap();
    let got = ids.of(&b(&path));
    assert!(
        got != ABC && !got.is_empty(),
        "rewrite not noticed: {}",
        s(&got)
    );
    assert_eq!(ids.len(), 1);
    assert!(ids.of(&b(&dir.path().join("missing"))).is_empty());
    assert!(
        ids.of(&b(dir.path())).is_empty(),
        "unreadable paths must yield empty identities"
    );
}

/// `TestIdentityOnlyUnderStore`: the socket is open to every sandboxed build, so IDS must not be
/// a read oracle for the host.
#[test]
fn identity_only_under_store() {
    let store = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (st, hm) = (store.path(), home.path());
    let secret = hm.join("id_ed25519");
    std::fs::write(&secret, b"key").unwrap();
    std::fs::write(st.join("h.h"), b"abc").unwrap();
    // a build's output may hold symlinks pointing anywhere
    symlink(&secret, st.join("link")).unwrap();
    symlink(hm, st.join("dir")).unwrap();
    symlink(st.join("h.h"), st.join("inside")).unwrap();
    let ids = Identities::new(&b(st));
    let mut dotdot = b(st);
    dotdot.extend_from_slice(b"/../");
    dotdot.extend_from_slice(hm.file_name().unwrap().as_encoded_bytes());
    dotdot.extend_from_slice(b"/id_ed25519");
    let mut sibling = b(st);
    sibling.extend_from_slice(b"x/h.h");
    for p in [
        b(&secret),
        dotdot,
        sibling,
        b(st),
        b(&st.join("link")),
        b(&st.join("dir").join("id_ed25519")),
    ] {
        assert!(ids.of(&p).is_empty(), "{}: leaked", s(&p));
    }
    assert!(
        !ids.of(&b(&st.join("h.h"))).is_empty(),
        "store path not identified"
    );
    assert!(
        !ids.of(&b(&st.join("inside"))).is_empty(),
        "store path not identified"
    );
}

/// §Algorithm steps 1 and 2: the path as asked must be clean and under the configured prefix;
/// the resolved one under the resolved store.
#[test]
fn lexical_checks() {
    let store = tempfile::tempdir().unwrap();
    let st = store.path();
    std::fs::create_dir(st.join("sub")).unwrap();
    std::fs::write(st.join("sub/f"), b"abc").unwrap();
    std::fs::write(st.join("empty"), b"").unwrap();
    let ids = Identities::new(&b(st));
    let good = b(&st.join("sub/f"));
    assert_eq!(ids.of(&good), ABC);
    assert_eq!(ids.of(&b(&st.join("empty"))), EMPTY);
    let root = s(&b(st));
    for bad in [
        format!("{root}//sub/f"),
        format!("{root}/./sub/f"),
        format!("{root}/sub/../sub/f"),
        format!("{root}/sub/f/"),
        format!("{root}/sub"),
        format!("{root}/sub/f/x"),
        "sub/f".to_owned(),
        String::new(),
    ] {
        assert!(ids.of(bad.as_bytes()).is_empty(), "{bad:?}");
    }
    // a NUL cannot be in a path the kernel sees
    let mut nul = good.clone();
    nul.extend_from_slice(b"\0x");
    assert!(ids.of(&nul).is_empty());
    // the store configured with a trailing slash or unclean is cleaned
    let ids = Identities::new(format!("{root}/sub/..//").as_bytes());
    assert_eq!(ids.store(), format!("{root}/").as_bytes());
    assert_eq!(ids.of(&good), ABC);
}

/// A store reached through a symlink: paths are asked under the configured name and resolve
/// under the real one (Q-ID-5).
#[test]
fn store_behind_a_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("f"), b"abc").unwrap();
    symlink(&real, tmp.path().join("store")).unwrap();
    symlink("f", real.join("rel")).unwrap();
    symlink("../real/f", real.join("up")).unwrap();
    symlink("../elsewhere", real.join("out")).unwrap();
    std::fs::write(tmp.path().join("elsewhere"), b"abc").unwrap();
    symlink("loop", real.join("loop")).unwrap();
    symlink("nothing", real.join("dangling")).unwrap();
    let ids = Identities::new(&b(&tmp.path().join("store")));
    let st = tmp.path().join("store");
    assert_eq!(ids.of(&b(&st.join("f"))), ABC);
    assert_eq!(ids.of(&b(&st.join("rel"))), ABC);
    assert_eq!(ids.of(&b(&st.join("up"))), ABC);
    for name in ["out", "loop", "dangling"] {
        assert!(ids.of(&b(&st.join(name))).is_empty(), "{name}");
    }
    // the real name is not the configured prefix
    assert!(ids.of(&b(&real.join("f"))).is_empty());
    assert_eq!(ids.len(), 3);
}

/// Only regular files have identities, and nothing that is not one is memoised.
#[test]
fn file_types() {
    let store = tempfile::tempdir().unwrap();
    let st = store.path();
    std::os::unix::net::UnixListener::bind(st.join("sock")).unwrap();
    std::fs::create_dir(st.join("d")).unwrap();
    symlink("/dev/null", st.join("null")).unwrap();
    let ids = Identities::new(&b(st));
    for name in ["sock", "d", "null"] {
        assert!(ids.of(&b(&st.join(name))).is_empty(), "{name}");
    }
    assert_eq!(ids.len(), 0);
}

/// The memo is guarded by inode, size and mtime: a replacement file with the same size and a
/// restored mtime is still noticed through its inode.
#[test]
fn memo_stamp() {
    let store = tempfile::tempdir().unwrap();
    let st = store.path();
    let f = st.join("f");
    std::fs::write(&f, b"abc").unwrap();
    let ids = Identities::new(&b(st));
    assert_eq!(ids.of(&b(&f)), ABC);
    let mtime = std::fs::metadata(&f).unwrap().modified().unwrap();
    let tmp = st.join("f.new");
    std::fs::write(&tmp, b"xyz").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&tmp)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    std::fs::rename(&tmp, &f).unwrap();
    let got = ids.of(&b(&f));
    assert!(got != ABC && got.len() == 34, "{}", s(&got));
    // the memo is never pruned: one entry per path ever identified
    assert_eq!(ids.len(), 1);
}

/// ADOPTED Q-ID-6: a FIFO with no writer is opened without blocking and gets `""`, like any
/// other non-regular file. (Device nodes need root to create; sockets are in `file_types`.)
#[test]
fn fifo_without_writer_is_refused_promptly() {
    let store = tempfile::tempdir().unwrap();
    let st = store.path().to_owned();
    // mkfifo(1): rustix has no mkfifo/mknod on every target and the tests carry no unsafe
    let made = std::process::Command::new("mkfifo")
        .arg(st.join("fifo"))
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo: {made}");
    symlink("fifo", st.join("to-fifo")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    // on a thread: if the open blocks, the test fails on the timeout instead of hanging
    std::thread::spawn(move || {
        let ids = Identities::new(&b(&st));
        let got = (
            ids.of(&b(&st.join("fifo"))),
            ids.of(&b(&st.join("to-fifo"))),
            ids.len(),
        );
        let _ = tx.send(got);
    });
    let (direct, linked, memo) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("IDS on a FIFO blocked");
    assert!(direct.is_empty(), "{}", s(&direct));
    assert!(linked.is_empty(), "{}", s(&linked));
    assert_eq!(memo, 0);
    // regular files are still read through the non-blocking descriptor
    std::fs::write(store.path().join("f"), b"abc").unwrap();
    let ids = Identities::new(&b(store.path()));
    assert_eq!(ids.of(&b(&store.path().join("f"))), ABC);
}

/// ADOPTED Q-ID-2: a file much larger than the hashing buffer is hashed as a stream and gets
/// the identity of its whole contents (the same as hashing it in one piece).
#[test]
fn large_file_hashes_while_streaming() {
    let store = tempfile::tempdir().unwrap();
    // 3 MiB + 7 bytes of a non-repeating pattern: many 64 KiB reads and a ragged last one
    let data: Vec<u8> = (0u32..(3 << 20) + 7)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let path = store.path().join("big");
    std::fs::write(&path, &data).unwrap();
    let mut h = ekacache_core::hasher::Hasher::new();
    h.update(&data);
    let mut want = b"C:".to_vec();
    want.extend_from_slice(&h.finish().to_hex());
    let ids = Identities::new(&b(store.path()));
    assert_eq!(s(&ids.of(&b(&path))), s(&want));
}

// ADOPTED Q-ID-7: trusted store roots. Tests cannot make root-owned files, so they trust the
// test user's uid and "canonicalise" a tree the way Nix does: no write bits anywhere.

fn me(dir: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).unwrap().uid()
}

fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Read-only (`0444` files, `0555` directories) or writable again, depth first; symlinks
/// untouched.
fn chmod_tree(p: &Path, writable: bool) {
    let meta = std::fs::symlink_metadata(p).unwrap();
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        set_mode(p, 0o755);
        for e in std::fs::read_dir(p).unwrap() {
            chmod_tree(&e.unwrap().path(), writable);
        }
        set_mode(p, if writable { 0o755 } else { 0o555 });
    } else {
        set_mode(p, if writable { 0o644 } else { 0o444 });
    }
}

/// Rewrite a file in place, its mode restored: what no registered path ever sees, so only the
/// fast path keeps answering the old identity.
fn tamper(file: &Path, data: &[u8]) {
    set_mode(file, 0o644);
    std::fs::write(file, data).unwrap();
    set_mode(file, 0o444);
}

/// A store whose trees are made writable again before the temporary directory is removed.
struct Store(tempfile::TempDir);

impl Store {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    /// `<store>/<name>/<rel>` holding `data`, the root left writable.
    fn put(&self, name: &str, rel: &str, data: &[u8]) -> std::path::PathBuf {
        let p = self.path().join(name).join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        p
    }
    fn register(&self, name: &str) {
        chmod_tree(&self.path().join(name), false);
    }
    fn unregister(&self, name: &str) {
        chmod_tree(&self.path().join(name), true);
    }
    fn ids(&self) -> Identities {
        Identities::with_trusted_owner(&b(self.path()), Some(me(self.path())))
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        chmod_tree(self.0.path(), true);
    }
}

/// A registered root: later lookups answer from the memo without opening the file, as long as
/// the root's stamp is unchanged; the full algorithm still answers the first time.
#[test]
fn trusted_root_answers_from_the_memo() {
    let st = Store::new();
    let h = st.put("aaaa-glibc-dev", "include/h.h", b"abc");
    st.register("aaaa-glibc-dev");
    let ids = st.ids();
    assert_eq!(s(&ids.of(&b(&h))), s(ABC));
    tamper(&h, b"abcd");
    assert_eq!(
        s(&ids.of(&b(&h))),
        s(ABC),
        "trusted root: answered from the memo"
    );
    // with the fast path off, the same tree is re-read as before
    let plain = Identities::with_trusted_owner(&b(st.path()), None);
    assert_ne!(s(&plain.of(&b(&h))), s(ABC));
    // the memo still counts one entry per path (ids= in STATS)
    assert_eq!(ids.len(), 1);
}

/// A file directly in the store is its own root.
#[test]
fn trusted_file_root() {
    let st = Store::new();
    let f = st.path().join("bbbb-config.h");
    std::fs::write(&f, b"abc").unwrap();
    set_mode(&f, 0o444);
    let ids = st.ids();
    assert_eq!(s(&ids.of(&b(&f))), s(ABC));
    // rewriting it in place changes its ctime, which is the root's stamp
    tamper(&f, b"xyz");
    assert_ne!(s(&ids.of(&b(&f))), s(ABC));
}

/// A root that is collected and rebuilt with other contents gets a new stamp.
#[test]
fn rebuilt_root_is_noticed() {
    let st = Store::new();
    let h = st.put("cccc-lib", "include/h.h", b"abc");
    st.register("cccc-lib");
    let ids = st.ids();
    assert_eq!(s(&ids.of(&b(&h))), s(ABC));
    st.unregister("cccc-lib");
    std::fs::remove_dir_all(st.path().join("cccc-lib")).unwrap();
    st.put("cccc-lib", "include/h.h", b"");
    st.register("cccc-lib");
    assert_eq!(s(&ids.of(&b(&h))), s(EMPTY));
    // and the new answer is trusted in turn
    tamper(&h, b"abc");
    assert_eq!(s(&ids.of(&b(&h))), s(EMPTY));
}

/// What is not a registered path keeps the per-file stamp: a writable root (a build's output
/// in progress), a writable file in a read-only root, a root owned by someone else.
#[test]
fn untrusted_roots_take_the_full_path() {
    let st = Store::new();
    let building = st.put("dddd-out", "h.h", b"abc");
    let ids = st.ids();
    assert_eq!(s(&ids.of(&b(&building))), s(ABC));
    std::fs::write(&building, b"abcd").unwrap();
    assert_ne!(s(&ids.of(&b(&building))), s(ABC), "writable root trusted");

    let writable = st.put("eeee-mixed", "h.h", b"abc");
    st.register("eeee-mixed");
    set_mode(&writable, 0o644);
    assert_eq!(s(&ids.of(&b(&writable))), s(ABC));
    std::fs::write(&writable, b"abcd").unwrap();
    assert_ne!(s(&ids.of(&b(&writable))), s(ABC), "writable file trusted");

    let other = st.put("ffff-other", "h.h", b"abc");
    st.register("ffff-other");
    let strangers = Identities::with_trusted_owner(&b(st.path()), Some(me(st.path()) + 1));
    assert_eq!(s(&strangers.of(&b(&other))), s(ABC));
    tamper(&other, b"abcd");
    assert_ne!(
        s(&strangers.of(&b(&other))),
        s(ABC),
        "foreign owner trusted"
    );
}

/// Symlinks: one that leaves the store is still refused under a registered root; one into
/// another registered root ties the answer to both roots; one through a directory outside
/// the store is answered but never trusted.
#[test]
fn trusted_roots_and_symlinks() {
    let st = Store::new();
    let home = tempfile::tempdir().unwrap();
    let secret = home.path().join("id_ed25519");
    std::fs::write(&secret, b"key").unwrap();

    let target = st.put("gggg-glibc", "include/stdio.h", b"abc");
    st.register("gggg-glibc");
    let env = st.path().join("hhhh-env");
    std::fs::create_dir_all(env.join("include")).unwrap();
    symlink(&target, env.join("include/stdio.h")).unwrap();
    symlink(&secret, env.join("include/secret.h")).unwrap();
    // out of the store and back in: answered today, so answered still
    let hop = home.path().join("hop");
    symlink(&target, &hop).unwrap();
    symlink(&hop, env.join("include/hop.h")).unwrap();
    st.register("hhhh-env");
    let ids = st.ids();

    let secret_h = b(&env.join("include/secret.h"));
    assert!(ids.of(&secret_h).is_empty(), "leaked");
    assert!(ids.of(&secret_h).is_empty(), "leaked from the memo");

    let linked = b(&env.join("include/stdio.h"));
    assert_eq!(s(&ids.of(&linked)), s(ABC));
    tamper(&target, b"abcd");
    assert_eq!(s(&ids.of(&linked)), s(ABC), "both roots unchanged");
    // the target's root rebuilt: noticed through the link
    st.unregister("gggg-glibc");
    std::fs::remove_dir_all(st.path().join("gggg-glibc")).unwrap();
    st.put("gggg-glibc", "include/stdio.h", b"");
    st.register("gggg-glibc");
    assert_eq!(s(&ids.of(&linked)), s(EMPTY));

    let hopped = b(&env.join("include/hop.h"));
    assert_eq!(s(&ids.of(&hopped)), s(EMPTY));
    tamper(&target, b"abc");
    assert_eq!(
        s(&ids.of(&hopped)),
        s(ABC),
        "a resolution through a directory outside the store was trusted"
    );
}

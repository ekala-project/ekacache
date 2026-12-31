//! File identities for `IDS` (`behaviors/ecd-identities.md` §The identity value,
//! §Configuration, §Algorithm, §The memo, §Trusted store roots; `implementation/03-ecd-server.md`
//! §Identities).
//!
//! An identity is `C:` + the first 128 bits of BLAKE3 over the file, in lowercase hex, for a
//! regular file that really lies under the store, and `""` for anything else. Errors are never
//! logged and never memoised. The memo is keyed by the path as asked, guarded by
//! (inode, size, mtime ns) of the opened file, and never pruned (Q-ID-1 kept).
//!
//! Q-ID-2 (adopted 2026-11-30): the file is hashed as a stream, not read into memory first. The bytes hashed (exactly
//! `st_size` of them, a shorter file gives `""`) and the result are the same as Go's.
//!
//! Q-ID-7 (adopted 2026-12-04): a store path Nix has registered is immutable. Its root
//! (`<store>/<name>`) is owned by root with no write bits, which no build user can arrange. An
//! answer that depends only on such roots (the asked path's, each symlink's on the way, the
//! file's) and is for a file that is itself root-owned and read-only is memoised against the
//! roots' (device, inode, ctime ns). While those are unchanged, a lookup answers from the memo
//! with one `lstat` per root: no path walk, no open, no read. Everything else takes the full
//! algorithm, as before.
//!
//! `implementation/16-performance.md` §D5 (no behaviour change): a batch of paths is answered
//! in order, the first ones in turn; once that has taken [`SERIAL_BUDGET`], the rest are shared
//! among up to [`IDS_THREADS`] threads and the answers put back in order. Files are hashed
//! through a per-thread 64 KiB buffer, zero-filled once per thread rather than per file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use ekacache_core::hasher::{Digest, Hasher};

use crate::gofs;
use crate::gopath;

/// `C:` and 32 hex digits.
pub const ID_LEN: usize = 34;

/// §D5: how long a batch is answered on one thread before the rest is spread out. Memo hits
/// and trusted roots take a microsecond or two each, so a warm batch never leaves this.
const SERIAL_BUDGET: Duration = Duration::from_micros(200);
/// §D5: most threads hashing one batch.
pub const IDS_THREADS: usize = 4;

thread_local! {
    /// §D5: the read buffer of [`hash_file`], one per thread.
    static HASH_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 1 << 16]);
}

/// `HashOf` over the first `want` bytes of `f`, and how many there were: the bytes and digest of
/// `ekacache_core::hasher::hash_reader`, through the thread's buffer.
fn hash_file(f: &File, want: u64) -> std::io::Result<(Digest, u64)> {
    HASH_BUF.with_borrow_mut(|buf| {
        let mut r = f.take(want);
        let mut h = Hasher::new();
        let mut total = 0u64;
        loop {
            match r.read(buf) {
                Ok(0) => return Ok((h.finish(), total)),
                Ok(n) => {
                    h.update(&buf[..n]);
                    total += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    })
}

/// What guards a memo entry (Q-ID-3: no device, no ctime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    ino: u64,
    size: i64,
    mtime_ns: i64,
}

/// Q-ID-7: what pins a trusted store root. Nix sets the ctime when it canonicalises a path, so a
/// path collected and rebuilt (even on a reused inode) gets a new stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootStamp {
    dev: u64,
    ino: u64,
    ctime_ns: i64,
}

/// The trusted roots an answer depends on, with their stamps, in the order the resolution met
/// them.
type Roots = Arc<[(Box<[u8]>, RootStamp)]>;

#[derive(Debug, Clone)]
struct Entry {
    stamp: Stamp,
    id: [u8; ID_LEN],
    /// Q-ID-7: empty unless the answer may be given from the roots' stamps alone.
    roots: Roots,
}

/// `Identities`: the store prefixes and the memo.
#[derive(Debug)]
pub struct Identities {
    /// `Clean(storeDir) + "/"`
    store: Vec<u8>,
    /// `Clean(EvalSymlinks(storeDir)) + "/"`, or `Clean(storeDir) + "/"` if that failed;
    /// resolved once (Q-ID-5)
    real_store: Vec<u8>,
    /// Q-ID-7: the owner of registered store paths (root); `None` turns the fast path off.
    trusted_owner: Option<u32>,
    known: RwLock<HashMap<Vec<u8>, Entry>>,
}

impl Identities {
    /// `NewIdentities(storeDir)`, trusting root-owned read-only store roots (Q-ID-7).
    pub fn new(store_dir: &[u8]) -> Identities {
        Self::with_trusted_owner(store_dir, Some(0))
    }

    /// `new` with another owner for registered store paths, or `None` for no trusted roots.
    /// Tests use it: they cannot make root-owned files.
    pub fn with_trusted_owner(store_dir: &[u8], trusted_owner: Option<u32>) -> Identities {
        let real = gofs::eval_symlinks(store_dir).unwrap_or_else(|| store_dir.to_vec());
        let mut store = gopath::clean(store_dir);
        store.push(b'/');
        let mut real_store = gopath::clean(&real);
        real_store.push(b'/');
        Identities {
            store,
            real_store,
            trusted_owner,
            known: RwLock::new(HashMap::new()),
        }
    }

    /// The configured prefix, with its trailing slash.
    pub fn store(&self) -> &[u8] {
        &self.store
    }

    /// `Of(path)`: the identity of a regular file under the store, `""` otherwise.
    pub fn of(&self, path: &[u8]) -> Vec<u8> {
        self.lookup(path).map(|id| id.to_vec()).unwrap_or_default()
    }

    /// [`Identities::of`] for every path, in order (§D5): in turn for [`SERIAL_BUDGET`], then
    /// the rest on up to [`IDS_THREADS`] threads.
    pub fn of_many(&self, paths: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let start = Instant::now();
        let mut out = Vec::with_capacity(paths.len());
        let mut i = 0;
        while i < paths.len() && (i == 0 || start.elapsed() < SERIAL_BUDGET) {
            out.push(self.of(&paths[i]));
            i += 1;
        }
        let rest = &paths[i..];
        let threads = IDS_THREADS.min(rest.len() / 2);
        if threads < 2 {
            out.extend(rest.iter().map(|p| self.of(p)));
            return out;
        }
        let next = AtomicUsize::new(0);
        let answers = Mutex::new(vec![Vec::new(); rest.len()]);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = rest.get(j) else { return };
                        let id = self.of(p);
                        answers.lock().unwrap_or_else(PoisonError::into_inner)[j] = id;
                    }
                });
            }
        });
        out.extend(answers.into_inner().unwrap_or_else(PoisonError::into_inner));
        out
    }

    fn lookup(&self, path: &[u8]) -> Option<[u8; ID_LEN]> {
        if !path.starts_with(&self.store) || gopath::clean(path) != path {
            return None;
        }
        if let Some(id) = self.trusted_hit(path) {
            return Some(id);
        }
        // store trees hold symlinks, also ones a hostile build pointed out of the store
        let mut links = Vec::new();
        let real = gofs::eval_symlinks_with(path, &mut |l| links.push(l.to_vec()))?;
        if !real.starts_with(&self.real_store) {
            return None;
        }
        // Q-ID-7: stamped before the open, so a root replaced while the file is read cannot
        // pin the old contents under its new stamp
        let roots = self.trusted_roots(path, &links, &real);
        // type and location are checked on the opened descriptor: a build owns directories
        // under its $out and can swap one for a symlink between any two path lookups
        // ADOPTED Q-ID-6: O_NONBLOCK, so a FIFO with no writer cannot block the open (and pin a
        // blocking thread forever); it is then refused by the fstat below like any other
        // non-regular file. Reads of a regular file ignore O_NONBLOCK. std adds O_CLOEXEC.
        let f = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(gofs::nul_free(&real)?)
            .ok()?;
        let meta = f.metadata().ok()?;
        if !meta.file_type().is_file() || !fd_under(&f, &self.real_store) {
            return None;
        }
        let stamp = Stamp {
            ino: meta.ino(),
            size: meta.size() as i64,
            mtime_ns: meta
                .mtime()
                .wrapping_mul(1_000_000_000)
                .wrapping_add(meta.mtime_nsec()),
        };
        let memo = self
            .known
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .cloned();
        let id = match &memo {
            Some(e) if e.stamp == stamp => e.id,
            _ => {
                // exactly st_size bytes: a file that grew is hashed up to the stat size, one
                // that shrank reads short and has no identity
                let want = u64::try_from(stamp.size).ok()?;
                let (digest, n) = hash_file(&f, want).ok()?;
                if n != want {
                    return None;
                }
                let mut id = [0u8; ID_LEN];
                id[..2].copy_from_slice(b"C:");
                id[2..].copy_from_slice(&digest.to_hex());
                id
            }
        };
        let roots: Roots = roots
            .filter(|r| self.is_canonical(&meta) && self.still_resolves(path, &real, r))
            .map_or_else(|| Arc::from([]), Arc::from);
        // a memo hit with nothing new to record writes nothing
        if memo.is_some_and(|e| e.stamp == stamp && e.roots == roots) {
            return Some(id);
        }
        // Q-ID-4: concurrent misses both hash, the last write wins
        self.known
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_vec(), Entry { stamp, id, roots });
        Some(id)
    }

    /// Q-ID-7: the memoised answer for `path` if it depends only on trusted roots that still
    /// carry the stamps it was recorded under.
    fn trusted_hit(&self, path: &[u8]) -> Option<[u8; ID_LEN]> {
        self.trusted_owner?;
        let (id, roots) = {
            let memo = self.known.read().unwrap_or_else(PoisonError::into_inner);
            let e = memo.get(path)?;
            (e.id, Arc::clone(&e.roots))
        };
        let current = !roots.is_empty()
            && roots
                .iter()
                .all(|(root, stamp)| self.root_stamp(root) == Some(*stamp));
        current.then_some(id)
    }

    /// Q-ID-7: `<store>/<name>` (or `<real store>/<name>`) of a path under the store.
    fn root_of<'a>(&self, p: &'a [u8]) -> Option<&'a [u8]> {
        for prefix in [&self.store, &self.real_store] {
            if let Some(rest) = p.strip_prefix(prefix.as_slice()) {
                let name = rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
                return (name > 0).then(|| &p[..prefix.len() + name]);
            }
        }
        None
    }

    /// Q-ID-7: the stamp of a root Nix has registered: not a symlink, owned by the trusted
    /// owner, no write bits. `None` for anything else (a build's output in progress, a
    /// single-user store).
    fn root_stamp(&self, root: &[u8]) -> Option<RootStamp> {
        let meta = std::fs::symlink_metadata(gofs::nul_free(root)?).ok()?;
        if meta.file_type().is_symlink() || !self.is_canonical(&meta) {
            return None;
        }
        Some(RootStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime_ns: meta
                .ctime()
                .wrapping_mul(1_000_000_000)
                .wrapping_add(meta.ctime_nsec()),
        })
    }

    /// Owned by the trusted owner, no write bits (what Nix's canonicalisation leaves).
    fn is_canonical(&self, meta: &Metadata) -> bool {
        self.trusted_owner == Some(meta.uid()) && meta.mode() & 0o222 == 0
    }

    /// Q-ID-7: the roots a resolution of `path` to `real` through the symlinks `links`
    /// depended on, stamped, without repeats. `None` when one is not a trusted store root.
    fn trusted_roots(
        &self,
        path: &[u8],
        links: &[Vec<u8>],
        real: &[u8],
    ) -> Option<Vec<(Box<[u8]>, RootStamp)>> {
        self.trusted_owner?;
        let mut roots: Vec<(Box<[u8]>, RootStamp)> = Vec::new();
        let all = std::iter::once(path)
            .chain(links.iter().map(Vec::as_slice))
            .chain(std::iter::once(real));
        for p in all {
            let root = self.root_of(p)?;
            if roots.iter().any(|(r, _)| **r == *root) {
                continue;
            }
            roots.push((root.into(), self.root_stamp(root)?));
        }
        Some(roots)
    }

    /// Q-ID-7: after the read, `path` still resolves to `real` through roots with the same
    /// stamps, so the answer cannot mix a resolution through a replaced root with the file.
    fn still_resolves(&self, path: &[u8], real: &[u8], roots: &[(Box<[u8]>, RootStamp)]) -> bool {
        let mut links = Vec::new();
        let again = gofs::eval_symlinks_with(path, &mut |l| links.push(l.to_vec()));
        again.as_deref() == Some(real)
            && self.trusted_roots(path, &links, real).as_deref() == Some(roots)
    }

    /// `Len()`: memo entries, reported as `ids=` in STATS.
    pub fn len(&self) -> usize {
        self.known
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `fdUnder`: by the kernel's account (`/proc/self/fd/N`), the open file lives under `dir`
/// (which has a trailing slash).
#[cfg(target_os = "linux")]
fn fd_under(f: &File, dir: &[u8]) -> bool {
    use std::os::fd::AsRawFd;
    match std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())) {
        Ok(at) => at.as_os_str().as_encoded_bytes().starts_with(dir),
        Err(_) => false,
    }
}

/// `peer_other.go`: no descriptor check off Linux (Q-DAEMON-8).
#[cfg(not(target_os = "linux"))]
fn fd_under(_f: &File, _dir: &[u8]) -> bool {
    true
}

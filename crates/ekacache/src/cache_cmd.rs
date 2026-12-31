//! `ec cache …` and `ec slot …` (`behaviors/ec-cache-commands.md`, `main.cc:37-74`,
//! `dir_mode.cc`). Phase P4.
//!
//! - `ec cache get|put <key> <file>`: plain blobs (§ec cache).
//! - `ec cache put-dir|get-dir <key> <dir>`: a tree as `b/<hash>` blobs plus a listing
//!   (§Directory trees).
//! - `ec slot <program> [args…]` (§ec slot).
//!
//! Adopted here: Q-CLIENT-2 (`ec cache put` exits 1 when the PUT is not acknowledged, and every
//! failed PUT is reported as `ec: cache put <key> failed`), Q-DIR-1 / Q-KEY-1 (path mode stores
//! and restores text unchanged: `Store::stored` / `Store::restored`), Q-DISPATCH-4 /
//! Q-DISPATCH-5 (`ec slot` reports a failed fork or exec, superseding Q-DIR-7; done in
//! `process::run`), Q-DIR-4 (`put-dir` exits 1 with a message on a filesystem error and PUTs no
//! listing), Q-DIR-5 (`get-dir` refuses a listing with unsafe paths before writing anything:
//! `unsafe_entry`), Q-DISPATCH-3 (`ec cache` usage errors and unknown verbs exit 2 with the
//! usage, superseding the first two points of Q-DIR-6). Everything else is reproduced,
//! including Q-DIR-2 (readdir order), Q-DIR-3 (double read) and the rest of Q-DIR-6.

use std::collections::HashSet;
use std::fs::{FileType, ReadDir};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use ekacache_core::bytes::{os_bytes, os_path, parse_uint_octal, split, split_whitespace};
use ekacache_core::fspath;
use ekacache_core::hasher::hash_of;
use ekacache_core::store_path::Store;

use crate::client::Client;
use crate::process::{self, Capture};
use crate::{Ctx, log, slot as slot_guard, sys, util};

/// Files per pipelined `HAS`/`PUT` or `GET` round (`kBatch`).
const BATCH: usize = 256;
/// The mode of a listing line whose mode field does not parse (`kDefaultMode`).
const DEFAULT_MODE: u64 = 0o644;
/// The permission bits a listing records (`kPermBits`): setuid, setgid and sticky are dropped.
const PERM_BITS: u32 = 0o777;
const SLOT_USAGE: &[u8] = b"usage: ec slot <program> [args...]\n";

/// `ec cache`'s usage text (ADOPTED Q-DISPATCH-3, §ec cache).
pub const CACHE_USAGE: &[u8] = b"usage: ec cache get|put <key> <file>
       ec cache get-dir|put-dir <key> <dir>
";

/// `RunCacheMode(args, socket)` (§ec cache): exactly three arguments.
pub fn run(args: &[Vec<u8>], ctx: &mut Ctx) -> i32 {
    if let [flag] = args
        && (flag == b"--help" || flag == b"-h")
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(CACHE_USAGE);
        let _ = out.flush();
        return 0;
    }
    // ADOPTED Q-DISPATCH-3: a wrong argument count is a usage error
    let [verb, key, path] = args else {
        let _ = std::io::stderr().write_all(CACHE_USAGE);
        return 2;
    };
    match verb.as_slice() {
        b"put-dir" => return put_dir(&ctx.socket, &ctx.store, key, path),
        b"get-dir" => return get_dir(&ctx.socket, &ctx.store, key, path),
        b"get" | b"put" => {}
        _ => {
            // ADOPTED Q-DISPATCH-3: an unknown verb is an error, not `get`
            let mut msg = b"ec: cache: unknown verb \"".to_vec();
            msg.extend_from_slice(verb);
            msg.extend_from_slice(b"\"\n");
            msg.extend_from_slice(CACHE_USAGE);
            let _ = std::io::stderr().write_all(&msg);
            return 2;
        }
    }
    let mut client = Client::new();
    if !client.connect(&ctx.socket) {
        return 2;
    }
    if verb == b"put" {
        let Some(data) = util::read_file(path) else {
            return 1;
        };
        if client.put(key, &data) {
            return 0;
        }
        // ADOPTED Q-CLIENT-2: a refused or unanswered PUT is reported and exits 1
        log::put_failed(key);
        return 1;
    }
    // `get`
    match client.get(key) {
        Some(blob) if util::write_file(path, &blob) => 0,
        _ => 1,
    }
}

/// `RunSlotMode(args, socket)` (§ec slot): run the program holding an ecd job slot.
pub fn slot(args: &[Vec<u8>], ctx: &mut Ctx) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        let _ = std::io::stderr().write_all(SLOT_USAGE);
        return 2;
    };
    let mut client = Client::new();
    slot_guard::hold(&mut client, &ctx.socket, &mut ctx.env, |_, env| {
        // ADOPTED Q-DISPATCH-4, Q-DISPATCH-5: `run` reports a failed fork or exec on stderr
        process::run(program, rest, Capture::Inherit, env).status
    })
}

fn blob_key(hash_hex: &[u8]) -> Vec<u8> {
    let mut k = b"b/".to_vec();
    k.extend_from_slice(hash_hex);
    k
}

/// A filesystem error during `put-dir`'s walk: the path that could not be read and the error
/// (ADOPTED Q-DIR-4, where legacy's throwing `std::filesystem` calls terminated the process).
struct WalkError {
    path: Vec<u8>,
    errno: i32,
}

impl WalkError {
    fn new(path: &[u8], err: &std::io::Error) -> Self {
        Self {
            path: path.to_vec(),
            // every error here comes from a system call; EIO if one ever does not
            errno: err.raw_os_error().unwrap_or(libc::EIO),
        }
    }
}

/// An entry of the walk: its path (`<dir>/…`, built with `operator/`) and its `readdir` type.
struct Dent {
    path: Vec<u8>,
    kind: FileType,
}

/// `recursive_directory_iterator(root)` with no options (§put-dir step 2): pre-order, each
/// directory's entries in `readdir` order (Q-DIR-2 kept: not sorted), symlinks to directories
/// listed but not descended into. Like libstdc++'s `increment`, a subdirectory is opened when the
/// walk moves past its entry. Failing to open or read any directory, the root included, is a
/// `WalkError` (ADOPTED Q-DIR-4).
struct Walk {
    stack: Vec<(Vec<u8>, ReadDir)>,
    descend: Option<Vec<u8>>,
}

impl Walk {
    fn new(root: &[u8]) -> Result<Self, WalkError> {
        let top = std::fs::read_dir(os_path(root)).map_err(|e| WalkError::new(root, &e))?;
        Ok(Self {
            stack: vec![(root.to_vec(), top)],
            descend: None,
        })
    }

    fn next(&mut self) -> Result<Option<Dent>, WalkError> {
        if let Some(dir) = self.descend.take() {
            let sub = std::fs::read_dir(os_path(&dir)).map_err(|e| WalkError::new(&dir, &e))?;
            self.stack.push((dir, sub));
        }
        loop {
            let Some((dir, entries)) = self.stack.last_mut() else {
                return Ok(None);
            };
            match entries.next() {
                None => {
                    self.stack.pop();
                }
                Some(Err(e)) => return Err(WalkError::new(dir, &e)), // ADOPTED Q-DIR-4
                Some(Ok(entry)) => {
                    let path = fspath::join(dir, os_bytes(&entry.file_name()));
                    // `d_type`, or `lstat` when the filesystem does not report it
                    // ADOPTED Q-DIR-4
                    let kind = entry.file_type().map_err(|e| WalkError::new(&path, &e))?;
                    if kind.is_dir() {
                        self.descend = Some(path.clone());
                    }
                    return Ok(Some(Dent { path, kind }));
                }
            }
        }
    }
}

/// `PutDir(socket, key, dir)` (§put-dir).
fn put_dir(socket: &[u8], store: &Store, key: &[u8], dir: &[u8]) -> i32 {
    let mut client = Client::new();
    if !client.connect(socket) {
        return 2;
    }
    match put_tree(&mut client, store, key, dir) {
        Ok(()) => 0,
        Err(err) => {
            // ADOPTED Q-DIR-4: a message and exit 1; the listing was not PUT
            let mut msg = b"ec: put-dir ".to_vec();
            msg.extend_from_slice(key);
            msg.extend_from_slice(b": cannot read ");
            msg.extend_from_slice(&err.path);
            msg.extend_from_slice(b": ");
            msg.extend_from_slice(&sys::strerror(err.errno));
            msg.push(b'\n');
            let _ = std::io::stderr().write_all(&msg);
            1
        }
    }
}

/// The walk, the uploads, the listing's PUT and the summary of `put_dir`. A walk error returns
/// before the listing is PUT; the blobs already uploaded stay.
fn put_tree(client: &mut Client, store: &Store, key: &[u8], dir: &[u8]) -> Result<(), WalkError> {
    let mut up = Uploader {
        client,
        store,
        uploaded: 0,
        reported: false,
    };
    let mut listing = Vec::new();
    let mut pending: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut files: usize = 0;
    let mut walk = Walk::new(dir)?;
    while let Some(dent) = walk.next()? {
        let rel = fspath::relative(&dent.path, dir);
        if dent.kind.is_symlink() {
            let target = std::fs::read_link(os_path(&dent.path))
                .map_err(|e| WalkError::new(&dent.path, &e))?; // ADOPTED Q-DIR-4
            listing.extend_from_slice(b"l 0 ");
            listing.extend_from_slice(os_bytes(target.as_os_str()));
            listing.push(b'\t');
            listing.extend_from_slice(&rel);
            listing.push(b'\n');
            continue;
        }
        if !dent.kind.is_file() {
            continue;
        }
        let Some(data) = util::read_file(&dent.path) else {
            continue;
        };
        // `stat` with its result ignored: a zeroed `struct stat` gives mode 0
        let mode = std::fs::metadata(os_path(&dent.path)).map_or(0, |m| m.mode() & PERM_BITS);
        let hash = hash_of(&store.stored(&data)).hex();
        listing.extend_from_slice(format!("f {mode:o} ").as_bytes());
        listing.extend_from_slice(&hash);
        listing.push(b'\t');
        listing.extend_from_slice(&rel);
        listing.push(b'\n');
        pending.push((blob_key(&hash), dent.path));
        files += 1;
        if pending.len() == BATCH {
            up.upload(&pending);
            pending.clear();
        }
    }
    up.upload(&pending);
    let uploaded = up.uploaded;
    if !up.client.put(key, &listing) {
        log::put_failed(key); // ADOPTED Q-CLIENT-2
    }
    let mut msg = b"ec: put-dir ".to_vec();
    msg.extend_from_slice(key);
    msg.extend_from_slice(format!(": {files} files, {uploaded} new\n").as_bytes());
    let _ = std::io::stderr().write_all(&msg);
    Ok(())
}

/// `Upload(cache, pending)` (§put-dir): the blobs the daemon lacks.
struct Uploader<'a> {
    client: &'a mut Client,
    store: &'a Store,
    /// PUTs sent, the `new` of the summary (duplicates count twice).
    uploaded: usize,
    /// Whether a failed blob PUT was already reported: the connection is dead after the first.
    reported: bool,
}

impl Uploader<'_> {
    fn upload(&mut self, pending: &[(Vec<u8>, Vec<u8>)]) {
        let keys: Vec<&[u8]> = pending.iter().map(|(k, _)| k.as_slice()).collect();
        let have = self.client.has_many(&keys);
        let mut puts: Vec<(&[u8], Vec<u8>)> = Vec::new();
        for ((blob_key, file), have) in pending.iter().zip(have) {
            if have {
                continue;
            }
            // Q-DIR-3 kept: the file is read again; the listing's hash is from the first read
            if let Some(data) = util::read_file(file) {
                puts.push((blob_key, self.store.stored(&data).into_owned()));
            }
        }
        let stored = self.client.put_many(&puts);
        if let Some((failed, _)) = puts.get(stored)
            && !self.reported
        {
            log::put_failed(failed); // ADOPTED Q-CLIENT-2
            self.reported = true;
        }
        self.uploaded += puts.len();
    }
}

/// One parsed listing line (`Entry`). Public for the `listing_parse` fuzz target.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    kind: u8,
    mode: u64,
    /// The blob hash (`f`) or the link target (`l`).
    reference: Vec<u8>,
    rel: Vec<u8>,
}

impl Entry {
    /// The first byte of the first field: `f`, `l` or another kind `get-dir` discards.
    #[must_use]
    pub fn kind(&self) -> u8 {
        self.kind
    }

    /// The path, everything after the first tab.
    #[must_use]
    pub fn rel(&self) -> &[u8] {
        &self.rel
    }
}

/// `ParseListing(text)` (§get-dir step 3): lines without a tab, or whose part before the first
/// tab is not three words, are skipped; a mode that is not octal is `0644`.
#[must_use]
pub fn parse_listing(text: &[u8]) -> Vec<Entry> {
    split(text, b'\n', false)
        .into_iter()
        .filter_map(|line| {
            let tab = line.iter().position(|&c| c == b'\t')?;
            let [kind, mode, reference] = split_whitespace(&line[..tab])[..] else {
                return None;
            };
            Some(Entry {
                kind: *kind.first()?,
                mode: parse_uint_octal(mode).unwrap_or(DEFAULT_MODE),
                reference: reference.to_vec(),
                rel: line[tab + 1..].to_vec(),
            })
        })
        .collect()
}

/// ADOPTED Q-DIR-5 (§get-dir, Listing paths): the `rel` of the first `l` or `f` entry, in
/// listing order, that `get-dir` refuses: one that is not a relative path of plain components
/// (empty, `.` or `..` components, which also catches a leading `/`, a trailing `/` and `//`, or
/// a NUL byte), or one that lies below another `l` entry's path, where writing it would follow
/// a symlink the listing itself creates. Public for the `listing_parse` fuzz target.
#[must_use]
pub fn unsafe_entry(entries: &[Entry]) -> Option<&[u8]> {
    let links: HashSet<&[u8]> = entries
        .iter()
        .filter(|e| e.kind == b'l')
        .map(|e| e.rel.as_slice())
        .collect();
    entries
        .iter()
        .filter(|e| e.kind == b'l' || e.kind == b'f')
        .map(|e| e.rel.as_slice())
        .find(|rel| !plain_relative(rel) || below_link(rel, &links))
}

/// One or more `/`-separated components, none of them empty, `.` or `..`, and no NUL.
fn plain_relative(rel: &[u8]) -> bool {
    !rel.contains(&0)
        && rel
            .split(|&c| c == b'/')
            .all(|c| !c.is_empty() && c != b"." && c != b"..")
}

/// Whether a proper prefix of `rel`, ending before one of its `/`, is a symlink entry's path.
fn below_link(rel: &[u8], links: &HashSet<&[u8]>) -> bool {
    rel.iter()
        .enumerate()
        .any(|(i, &c)| c == b'/' && links.contains(&rel[..i]))
}

/// `create_directories(p, ignored)`.
fn create_directories(p: &[u8]) {
    let _ = std::fs::create_dir_all(os_path(p));
}

/// `chmod(path, static_cast<unsigned>(mode))`, result ignored: all 12 low bits as parsed.
fn chmod(path: &[u8], mode: u64) {
    #[allow(clippy::cast_possible_truncation)] // `static_cast<unsigned>`
    let mode = mode as u32;
    let _ = std::fs::set_permissions(os_path(path), std::fs::Permissions::from_mode(mode));
}

/// `GetDir(socket, key, dir)` (§get-dir).
fn get_dir(socket: &[u8], store: &Store, key: &[u8], dir: &[u8]) -> i32 {
    let mut client = Client::new();
    if !client.connect(socket) {
        return 2;
    }
    let Some(listing) = client.get(key) else {
        return 1;
    };
    let mut entries = parse_listing(&listing);
    // ADOPTED Q-DIR-5: the whole listing is checked before anything is created
    if let Some(rel) = unsafe_entry(&entries) {
        let mut msg = b"ec: get-dir ".to_vec();
        msg.extend_from_slice(key);
        msg.extend_from_slice(b": unsafe path in listing: ");
        msg.extend_from_slice(rel);
        msg.push(b'\n');
        let _ = std::io::stderr().write_all(&msg);
        return 1;
    }
    // blobs are evicted independently of listings: a partial tree must not pass for a warm one
    let mut written: Vec<Vec<u8>> = Vec::new();
    for entry in entries.iter().filter(|e| e.kind == b'l') {
        // checked above (ADOPTED Q-DIR-5): `rel` is relative, so `dest` is below `dir`
        let dest = fspath::join(dir, &entry.rel);
        create_directories(&fspath::parent_path(&dest));
        sys::remove(&dest);
        let _ = std::os::unix::fs::symlink(os_path(&entry.reference), os_path(&dest));
        written.push(dest); // recorded even when creating it failed
    }
    entries.retain(|e| e.kind == b'f');
    let mut missing: usize = 0;
    for batch in entries.chunks(BATCH) {
        let keys: Vec<Vec<u8>> = batch.iter().map(|e| blob_key(&e.reference)).collect();
        let blobs = client.get_many(&keys);
        for (entry, blob) in batch.iter().zip(blobs) {
            let dest = fspath::join(dir, &entry.rel);
            create_directories(&fspath::parent_path(&dest));
            match blob {
                Some(blob) if util::write_file(&dest, &store.restored(&blob)) => {
                    chmod(&dest, entry.mode);
                    written.push(dest);
                }
                _ => missing += 1,
            }
        }
    }
    let mut msg = b"ec: get-dir ".to_vec();
    msg.extend_from_slice(key);
    msg.extend_from_slice(format!(": {} files, {missing} missing\n", entries.len()).as_bytes());
    let _ = std::io::stderr().write_all(&msg);
    if missing != 0 {
        // a pre-existing file that was overwritten is deleted, not restored; directories stay
        for path in &written {
            sys::remove(path);
        }
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: u8, mode: u64, reference: &str, rel: &str) -> Entry {
        Entry {
            kind,
            mode,
            reference: reference.into(),
            rel: rel.into(),
        }
    }

    #[test]
    fn listing_parse() {
        let text = b"f 755 abc\tbin/tool\n\nl 0 /nix/store/x-y/lib\tlib\n\
            f 9z9 h\tbad mode\nf 4755 h2\t a\tb \nno tab here\nf 644\tshort\n\
            f 1 2 3\tfour words\nd 700 x\tdir\n  l\t0\tt\tsp\n";
        assert_eq!(
            parse_listing(text),
            vec![
                entry(b'f', 0o755, "abc", "bin/tool"),
                entry(b'l', 0, "/nix/store/x-y/lib", "lib"),
                entry(b'f', 0o644, "h", "bad mode"),
                entry(b'f', 0o4755, "h2", " a\tb "),
                entry(b'd', 0o700, "x", "dir"),
                // `  l\t0\tt\tsp`: one word before the first tab, skipped
            ]
        );
        assert!(parse_listing(b"").is_empty());
    }

    #[test]
    fn walk_is_preorder_and_skips_dir_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f"), "").unwrap();
        std::fs::write(root.join("top"), "").unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        let root_b = format!("{}/", root.display()).into_bytes();
        let mut walk = Walk::new(&root_b).ok().unwrap();
        let mut seen = Vec::new();
        while let Some(d) = walk.next().ok().unwrap() {
            let rel = String::from_utf8(fspath::relative(&d.path, &root_b)).unwrap();
            seen.push((rel, d.kind.is_dir(), d.kind.is_symlink()));
        }
        let pos = |name: &str| seen.iter().position(|(r, ..)| r == name).unwrap();
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert!(pos("a") < pos("a/b") && pos("a/b") < pos("a/b/f"));
        assert_eq!(pos("a/b") + 1, pos("a/b/f"));
        assert!(seen[pos("link")].2);
        // the root's trailing slash does not double up
        assert!(seen.iter().all(|(r, ..)| !r.starts_with('/')));
    }

    #[test]
    fn join_semantics_of_rel() {
        // `root / rel`; an absolute rel would discard the root, which is why
        // `unsafe_entry` refuses one (ADOPTED Q-DIR-5)
        assert_eq!(fspath::join(b"/out", b"/etc/x"), b"/etc/x");
        assert_eq!(fspath::join(b"/out", b"../x"), b"/out/../x");
        assert_eq!(fspath::join(b"out/", b"a/b"), b"out/a/b");
    }

    /// ADOPTED Q-DIR-5: the paths `get-dir` refuses, and the first one in listing order.
    #[test]
    fn listing_paths_are_checked() {
        let first = |text: &[u8]| unsafe_entry(&parse_listing(text)).map(<[u8]>::to_vec);
        let ok: &[&[u8]] = &[
            b"f 644 h\ta\n",
            b"f 644 h\tbin/tool\nl 0 /abs/target\tlib\nl 0 ../up\tshare/link\n",
            b"f 644 h\t.hidden/..x/...\n",
            b"f 644 h\tsp ace/tab\there\n",
            // a file and a link of the same path: the file replaces the link, not through it
            b"l 0 t\tx\nf 644 h\tx\n",
            b"l 0 t\tab\nf 644 h\tabc/d\n",
            // kinds other than `l` and `f` are discarded, so not checked
            b"d 700 x\t/etc\n",
            b"",
        ];
        for text in ok {
            assert_eq!(first(text), None, "{:?}", String::from_utf8_lossy(text));
        }
        let bad: &[(&[u8], &[u8])] = &[
            (b"f 644 h\t/etc/passwd\n", b"/etc/passwd"),
            (b"f 644 h\t..\n", b".."),
            (b"f 644 h\ta/../../b\n", b"a/../../b"),
            (b"l 0 t\t../x\n", b"../x"),
            (b"f 644 h\t\n", b""),
            (b"f 644 h\t.\n", b"."),
            (b"f 644 h\ta/./b\n", b"a/./b"),
            (b"f 644 h\ta//b\n", b"a//b"),
            (b"f 644 h\ta/\n", b"a/"),
            (b"f 644 h\ta\0b\n", b"a\0b"),
            // below a link of the same listing, whichever comes first
            (b"l 0 /etc\tx\nf 644 h\tx/passwd\n", b"x/passwd"),
            (b"f 644 h\tx/y/z\nl 0 /etc\tx/y\n", b"x/y/z"),
            (b"l 0 /etc\tx\nl 0 t\tx/y\n", b"x/y"),
            // the first bad entry in listing order is reported
            (b"f 644 h\tok\nf 644 h\t/b\nf 644 h\t../c\n", b"/b"),
        ];
        for (text, rel) in bad {
            assert_eq!(
                first(text).as_deref(),
                Some(*rel),
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
    }

    #[test]
    fn chmod_applies_all_twelve_bits() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, "").unwrap();
        let pb = p.as_os_str().as_encoded_bytes();
        chmod(pb, 0o1640);
        let m = std::fs::metadata(&p).unwrap().mode();
        assert_eq!(m & 0o7777, 0o1640);
        // bits above the twelve are truncated to `unsigned` and then ignored by the kernel
        chmod(pb, 0o600 | (1 << 40));
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o7777, 0o600);
    }
}

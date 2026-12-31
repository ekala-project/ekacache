//! Store paths, identity modes, masking and lexical keys (`behaviors/ec-keys.md §Store paths`,
//! `§Key: lexical normalisation`, `§InputId`).
//!
//! `STORE_DIR` is the build-time constant `EKACACHE_STORE_DIR` (see `build.rs`). `Store` is built from
//! an explicit `Env` snapshot; it never reads `std::env` itself.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;

use crate::build_top::{self, BuildTop};
use crate::bytes::{find_byte_from, find_from, os_path, replace_all_cow, split};
use crate::env::Env;
use crate::fspath;
use crate::hasher::{Hasher, hash_of};

include!(concat!(env!("OUT_DIR"), "/store_dir.rs"));

/// Base-32 characters before the `-` in a store path name.
pub const STORE_HASH_LENGTH: usize = 32;

/// Nix base-32 (no `e o u t`).
const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// Nix store hashes never contain `e`: no real path collides with the placeholder.
const OUT_PLACEHOLDER: &[u8; STORE_HASH_LENGTH] = b"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// How much `input_id_streamed` reads at a time.
const STREAM_CHUNK: usize = 64 * 1024;

/// What may follow a store root in a depfile, response file or config text.
const PATH_ENDS: &[u8] = b" \t\n\\:\"';,)]}>";

/// `IsStorePath(p)` ⇔ `len(p) > len(STORE)` ∧ `p` starts with `STORE` ∧ `p[len(STORE)] == '/'`.
#[must_use]
pub fn is_store_path(p: &[u8]) -> bool {
    p.len() > STORE_DIR.len() && p.starts_with(STORE_DIR) && p[STORE_DIR.len()] == b'/'
}

/// `StateDir()`: `STORE` up to its last `/`, + `/var/nix` (`/nix/store` → `/nix/var/nix`).
#[must_use]
pub fn state_dir() -> Vec<u8> {
    let cut = STORE_DIR.iter().rposition(|&c| c == b'/').unwrap_or(0);
    let mut out = STORE_DIR[..cut].to_vec();
    out.extend_from_slice(b"/var/nix");
    out
}

/// The default ecd socket: `StateDir() + "/ekacache/socket"`.
#[must_use]
pub fn default_socket() -> Vec<u8> {
    let mut out = state_dir();
    out.extend_from_slice(b"/ekacache/socket");
    out
}

fn is_store_hash(t: &[u8]) -> bool {
    t.len() == STORE_HASH_LENGTH && t.iter().all(|c| NIX_BASE32.contains(c))
}

/// `MaskHashes(text)` (`store.cc:61-72`): every `STORE/<32 base-32 chars>-` becomes
/// `STORE/*-`; scanning resumes at `h + 1` in the modified text.
///
/// Built in one pass (C1). After a hit, `h + 1` in the modified text is `h + 32` in the
/// original, right after the hash; a base-32 hash holds no `/`, and every match of `STORE/`
/// starts with one, so nothing is skipped that legacy's rescan could match.
#[must_use]
pub fn mask_hashes(text: &[u8]) -> Vec<u8> {
    mask_hashes_cow(text).into_owned()
}

/// `mask_hashes`, borrowing `text` when it has no hash to mask (C4).
#[must_use]
pub fn mask_hashes_cow(text: &[u8]) -> Cow<'_, [u8]> {
    let mut prefix = Vec::with_capacity(STORE_DIR.len() + 1);
    prefix.extend_from_slice(STORE_DIR);
    prefix.push(b'/');
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut pos = 0;
    while let Some(hit) = find_from(text, &prefix, pos) {
        let h = hit + prefix.len();
        if text.len() > h + STORE_HASH_LENGTH
            && text[h + STORE_HASH_LENGTH] == b'-'
            && is_store_hash(&text[h..h + STORE_HASH_LENGTH])
        {
            let o = out.get_or_insert_with(|| Vec::with_capacity(text.len()));
            o.extend_from_slice(&text[copied..h]);
            o.push(b'*');
            copied = h + STORE_HASH_LENGTH;
            pos = copied;
        } else {
            pos = h + 1;
        }
    }
    match out {
        None => Cow::Borrowed(text),
        Some(mut o) => {
            o.extend_from_slice(&text[copied..]);
            Cow::Owned(o)
        }
    }
}

/// `f(&c)`, keeping `c` itself when `f` leaves it as it is: a chain of masks allocates only
/// where one of them changes something (C4).
fn then(c: Cow<'_, [u8]>, f: impl FnOnce(&[u8]) -> Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    let changed = match f(&c) {
        Cow::Owned(o) => Some(o),
        Cow::Borrowed(_) => None,
    };
    changed.map_or(c, Cow::Owned)
}

/// `MaskRandomNames`: cmake's `TryCompile-XXXXXX` and `cmTC_xxxxx` scratch names get one fixed
/// spelling each.
#[must_use]
pub fn mask_random_names(text: &[u8]) -> Vec<u8> {
    mask_random_names_cow(Cow::Borrowed(text)).into_owned()
}

/// `mask_random_names` in place, copying a borrowed text only when a name is masked (C4).
fn mask_random_names_cow(mut t: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    for (prefix, width) in [(&b"TryCompile-"[..], 6usize), (&b"cmTC_"[..], 5usize)] {
        let mut pos = 0;
        while let Some(hit) = find_from(&t, prefix, pos) {
            let start = hit + prefix.len();
            if t.len() < start + width {
                break;
            }
            if t[start..start + width]
                .iter()
                .all(u8::is_ascii_alphanumeric)
            {
                t.to_mut()[start..start + width].fill(b'#');
            }
            pos = hit + prefix.len();
        }
    }
    t
}

/// `NormalizePathArg(arg)` (`store.cc`): the value of a path-like argument, lexically
/// normalised. `-D`/`-U` are program text and stay as they are.
#[must_use]
pub fn normalize_path_arg(arg: &[u8]) -> Vec<u8> {
    normalize_path_arg_cow(arg).into_owned()
}

/// `normalize_path_arg`, borrowing `arg` when it comes out unchanged (C4).
fn normalize_path_arg_cow(arg: &[u8]) -> Cow<'_, [u8]> {
    if arg.starts_with(b"-D") || arg.starts_with(b"-U") {
        return Cow::Borrowed(arg);
    }
    let start;
    if arg.starts_with(b"--") {
        match arg.iter().position(|&c| c == b'=') {
            None => return Cow::Borrowed(arg),
            Some(eq) => start = eq + 1,
        }
    } else if arg.first() == Some(&b'-') && arg.len() > 2 && arg[1] != b'-' {
        // single-dash option glued to its value (Q-KEY-9: split after two bytes)
        let mut s = 2;
        if let Some(eq) = arg.iter().position(|&c| c == b'=')
            && !arg[..eq].contains(&b'/')
        {
            s = eq + 1;
        }
        start = s;
    } else if arg.first() == Some(&b'-') {
        return Cow::Borrowed(arg);
    } else {
        start = 0;
    }
    let value = &arg[start..];
    if !value.contains(&b'/') && !value.starts_with(b".") {
        return Cow::Borrowed(arg);
    }
    let mut normal = fspath::normalize(value);
    if normal.len() > 1 && normal.last() == Some(&b'/') {
        normal.pop();
    }
    if normal.is_empty() {
        normal.push(b'.');
    }
    if normal == value {
        return Cow::Borrowed(arg);
    }
    let mut out = arg[..start].to_vec();
    out.extend_from_slice(&normal);
    Cow::Owned(out)
}

/// `EKACACHE_STORE_IDENTITY`: exactly `content` selects content mode; anything else is path mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityMode {
    Path,
    Content,
}

/// The `Store` singleton of legacy, constructed once from the environment.
#[derive(Debug)]
pub struct Store {
    mode: IdentityMode,
    /// `$out`, verbatim ("" when unset).
    out: Vec<u8>,
    /// Its 32 hash characters; empty outside a build and in path mode.
    out_hash: Vec<u8>,
    /// PROTOTYPE: its name part (after `<hash>-`), when `EKACACHE_MASK_OUT_NAME` is set.
    out_name: Vec<u8>,
    /// Masked root → real root, in construction order; the first of duplicates wins.
    roots: Vec<(Vec<u8>, Vec<u8>)>,
    /// Identities the daemon answered for (`RememberIdentity`).
    known_ids: RefCell<HashMap<Vec<u8>, Vec<u8>>>,
    /// ADOPTED 2026-12-14 (`ec-rustc-mode.md §Relocatable keys`): set by rustc mode only.
    build_top: Option<BuildTop>,
}

impl Store {
    /// `Store::Store()` (`store.cc:29-44`).
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let mode = if env.get("EKACACHE_STORE_IDENTITY") == Some(b"content") {
            IdentityMode::Content
        } else {
            IdentityMode::Path
        };
        let out = env.get("out").unwrap_or_default().to_vec();
        // PROTOTYPE (needs sign-off): also mask the name part of `$out`, so that two
        // versions whose output names have the same length share keys and objects.
        let mask_name = env
            .get("EKACACHE_MASK_OUT_NAME")
            .is_some_and(|v| !v.is_empty());
        let mut s = Self {
            mode,
            out,
            out_hash: Vec::new(),
            out_name: Vec::new(),
            roots: Vec::new(),
            known_ids: RefCell::new(HashMap::new()),
            build_top: None,
        };
        if mode == IdentityMode::Path && !mask_name {
            return s;
        }
        let n = STORE_DIR.len();
        if is_store_path(&s.out)
            && s.out.len() > n + 1 + STORE_HASH_LENGTH
            && s.out[n + 1 + STORE_HASH_LENGTH] == b'-'
        {
            s.out_hash = s.out[n + 1..n + 1 + STORE_HASH_LENGTH].to_vec();
            if mask_name {
                let start = n + 2 + STORE_HASH_LENGTH;
                let end = find_byte_from(&s.out, b'/', start).unwrap_or(s.out.len());
                s.out_name = s.out[start..end].to_vec();
            }
        }
        if mode == IdentityMode::Path {
            return s;
        }
        let roots_env = env.get("EKACACHE_STORE_ROOTS").unwrap_or_default();
        let mut roots: Vec<Vec<u8>> = split(roots_env, b' ', false)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        roots.push(s.out.clone());
        for mut root in roots {
            // <store>/<hash-name>[/…]
            if let Some(cut) = find_byte_from(&root, b'/', n + 1) {
                root.truncate(cut);
            }
            let masked = mask_hashes(&root);
            if masked != root && !s.roots.iter().any(|(m, _)| *m == masked) {
                s.roots.push((masked, root));
            }
        }
        s
    }

    #[must_use]
    pub fn mode(&self) -> IdentityMode {
        self.mode
    }

    #[must_use]
    pub fn by_content(&self) -> bool {
        self.mode == IdentityMode::Content
    }

    /// `$out` as read at construction.
    #[must_use]
    pub fn out(&self) -> &[u8] {
        &self.out
    }

    /// ADOPTED 2026-12-14 (`ec-rustc-mode.md` and `ec-cc-mode.md §Relocatable keys`): from now
    /// on `key` masks the build directory and `resolve` puts it back. rustc and cc modes call
    /// this; go and the other modes do not.
    pub fn set_build_top(&mut self, build_top: Option<BuildTop>) {
        self.build_top = build_top;
    }

    /// The build directory `key` masks, if any.
    #[must_use]
    pub fn build_top(&self) -> Option<&BuildTop> {
        self.build_top.as_ref()
    }

    /// `Key(arg)` = `MaskForReplay(MaskRandomNames(NormalizePathArg(arg)))`, then, with a build
    /// directory set, `MaskBuildTop` (ADOPTED 2026-12-14).
    #[must_use]
    pub fn key(&self, arg: &[u8]) -> Vec<u8> {
        let k = self.key_keeping_build_top_cow(arg);
        match &self.build_top {
            Some(bt) => then(k, |k| bt.mask(k)).into_owned(),
            None => k.into_owned(),
        }
    }

    /// `Key(arg)` without `MaskBuildTop`: for a value the output carries verbatim and the build
    /// reads back, such as a cc `-D` define (`ec-cc-mode.md §Relocatable keys`, item 2).
    #[must_use]
    pub fn key_keeping_build_top(&self, arg: &[u8]) -> Vec<u8> {
        self.key_keeping_build_top_cow(arg).into_owned()
    }

    /// `key_keeping_build_top`, borrowing `arg` while no step changes it (C4).
    fn key_keeping_build_top_cow<'a>(&self, arg: &'a [u8]) -> Cow<'a, [u8]> {
        let k = mask_random_names_cow(normalize_path_arg_cow(arg));
        if self.by_content() {
            then(k, mask_hashes_cow)
        } else {
            k
        }
    }

    /// `MaskForReplay(text)`: `MaskHashes` in content mode, the identity in path mode.
    #[must_use]
    pub fn mask_for_replay<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        if self.by_content() {
            mask_hashes_cow(text)
        } else {
            Cow::Borrowed(text)
        }
    }

    /// `STORE/<out_hash>-` and `STORE/eeee…e-`, the same length; `None` without an out hash.
    fn out_needles(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        if self.out_hash.is_empty() {
            return None;
        }
        let spell = |hash: &[u8], name: &[u8]| {
            let mut n = Vec::with_capacity(STORE_DIR.len() + 2 + STORE_HASH_LENGTH + name.len());
            n.extend_from_slice(STORE_DIR);
            n.push(b'/');
            n.extend_from_slice(hash);
            n.push(b'-');
            n.extend_from_slice(name);
            n
        };
        // PROTOTYPE: with a name, `STORE/<hash>-<name>` ↔ `STORE/eeee…e-eee…e`, the same length.
        let placeholder_name = vec![b'e'; self.out_name.len()];
        Some((
            spell(&self.out_hash, &self.out_name),
            spell(OUT_PLACEHOLDER, &placeholder_name),
        ))
    }

    fn swap_out_hash<'a>(&self, bytes: &'a [u8], back: bool) -> Cow<'a, [u8]> {
        let Some((real, placeholder)) = self.out_needles() else {
            return Cow::Borrowed(bytes);
        };
        let (from, into) = if back {
            (&placeholder, &real)
        } else {
            (&real, &placeholder)
        };
        // borrowed when the out hash does not occur (C4)
        match replace_all_cow(bytes, from, into) {
            Cow::Borrowed(_) => Cow::Borrowed(bytes),
            Cow::Owned(o) => Cow::Owned(o),
        }
    }

    /// `MaskOut(bytes)`: `STORE/<out_hash>-` → `STORE/eeee…e-`. Identity without an out hash.
    #[must_use]
    pub fn mask_out<'a>(&self, b: &'a [u8]) -> Cow<'a, [u8]> {
        self.swap_out_hash(b, false)
    }

    /// `UnmaskOut(bytes)`: the reverse of `mask_out`.
    #[must_use]
    pub fn unmask_out<'a>(&self, b: &'a [u8]) -> Cow<'a, [u8]> {
        self.swap_out_hash(b, true)
    }

    /// `Resolve(p)` (`store.cc:158-168`): a masked store path back to this build's root; `None`
    /// for a root the build lacks. Paths not starting with `STORE/*-` are returned unchanged.
    #[must_use]
    pub fn resolve<'a>(&self, p: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        let mut masked_prefix = STORE_DIR.to_vec();
        masked_prefix.extend_from_slice(b"/*-");
        if !p.starts_with(&masked_prefix) {
            // ADOPTED 2026-12-14: a path `key` gave `/build` is back in this build's directory
            if let Some(bt) = &self.build_top
                && p.starts_with(build_top::PLACEHOLDER)
                && matches!(p.get(build_top::PLACEHOLDER.len()), None | Some(b'/'))
            {
                let mut out = bt.top().to_vec();
                out.extend_from_slice(&p[build_top::PLACEHOLDER.len()..]);
                return Some(Cow::Owned(out));
            }
            return Some(Cow::Borrowed(p));
        }
        let slash = find_byte_from(p, b'/', STORE_DIR.len() + 3);
        let root = &p[..slash.unwrap_or(p.len())];
        let (_, real) = self.roots.iter().find(|(m, _)| m == root)?;
        let mut out = real.clone();
        if let Some(s) = slash {
            out.extend_from_slice(&p[s..]);
        }
        Some(Cow::Owned(out))
    }

    /// `ResolveAll(text)` (`store.cc:170-185`), used on replayed depfiles and `get-dir` text.
    ///
    /// ADOPTED Q-KEY-1: in path mode this is the identity (legacy masks in both modes). In
    /// content mode: mask, then put each known root back where it is followed by end of text,
    /// `/`, or one of `` \t\n\\:"';,)]}>``.
    #[must_use]
    pub fn resolve_all<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        if !self.by_content() {
            return Cow::Borrowed(text); // ADOPTED Q-KEY-1
        }
        let mut t = mask_hashes(text);
        for (masked, real) in &self.roots {
            // one pass per root (C1): the scan resumes at the end of the masked root, hit or
            // not, so it never looks at the text it put in
            let mut out: Option<Vec<u8>> = None;
            let mut copied = 0;
            let mut pos = 0;
            while let Some(hit) = find_from(&t, masked, pos) {
                let end = hit + masked.len();
                pos = end;
                if end < t.len() && t[end] != b'/' && !PATH_ENDS.contains(&t[end]) {
                    continue;
                }
                let o = out.get_or_insert_with(|| Vec::with_capacity(t.len()));
                o.extend_from_slice(&t[copied..hit]);
                o.extend_from_slice(real);
                copied = end;
            }
            if let Some(mut o) = out {
                o.extend_from_slice(&t[copied..]);
                t = o;
            }
        }
        Cow::Owned(t)
    }

    /// `Stored(bytes)` (`dir_mode.cc`): the form a `put-dir` file takes as a blob.
    ///
    /// ADOPTED Q-KEY-1 / Q-DIR-1: path mode stores bytes unchanged; content mode masks store
    /// hashes in NUL-free (text) files.
    #[must_use]
    pub fn stored<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        if self.by_content() && !bytes.contains(&0) {
            mask_hashes_cow(bytes)
        } else {
            Cow::Borrowed(bytes)
        }
    }

    /// `Restored(blob)` (`dir_mode.cc`): `ResolveAll` for NUL-free blobs (the identity in path
    /// mode, adopted Q-KEY-1).
    #[must_use]
    pub fn restored<'a>(&self, blob: &'a [u8]) -> Cow<'a, [u8]> {
        if blob.contains(&0) {
            Cow::Borrowed(blob)
        } else {
            self.resolve_all(blob)
        }
    }

    /// `ToolId(path)` (`store.cc:187-192`): `Key(canonical(dirname) / basename)`, or `Key(path)`
    /// when `canonical` fails (including the empty dirname of a bare name).
    #[must_use]
    pub fn tool_id(&self, path: &[u8]) -> Vec<u8> {
        let dir = fspath::parent_path(path);
        if dir.is_empty() {
            return self.key(path);
        }
        match std::fs::canonicalize(os_path(&dir)) {
            Ok(real) => self.key(&fspath::join(
                real.as_os_str().as_bytes(),
                fspath::filename(path),
            )),
            Err(_) => self.key(path),
        }
    }

    /// `DaemonMayIdentify(path)`: content mode, a store path, and not `$out` or under it.
    #[must_use]
    pub fn daemon_may_identify(&self, path: &[u8]) -> bool {
        let under_out = !self.out.is_empty()
            && path.starts_with(&self.out)
            && (path.len() == self.out.len() || path[self.out.len()] == b'/');
        self.by_content() && is_store_path(path) && !under_out
    }

    /// `RememberIdentity(path, id)`.
    pub fn remember_identity(&self, path: &[u8], id: Vec<u8>) {
        self.known_ids.borrow_mut().insert(path.to_vec(), id);
    }

    /// `InputId(path)` (`store.cc:204-217`): `S:<path>` for a store path in path mode (never
    /// opened); a remembered daemon answer; else `C:<HashOf(bytes or MaskOut(bytes))>`; `None`
    /// when the file cannot be read.
    #[must_use]
    pub fn input_id(&self, path: &[u8]) -> Option<Vec<u8>> {
        self.input_id_with(path, &mut |_| {})
    }

    /// `input_id`, handing the file's bytes to `seen` when it reads them, so that a caller
    /// scanning the same file need not read it again.
    pub fn input_id_with(&self, path: &[u8], seen: &mut dyn FnMut(&[u8])) -> Option<Vec<u8>> {
        if is_store_path(path) && !self.by_content() {
            let mut id = b"S:".to_vec();
            id.extend_from_slice(path);
            return Some(id);
        }
        if let Some(known) = self.known_ids.borrow().get(path) {
            return Some(known.clone());
        }
        if path.is_empty() {
            return None;
        }
        let content = std::fs::read(os_path(path)).ok()?;
        seen(&content);
        Some(self.content_id(path, &content))
    }

    /// `input_id_with(path, seen) == Some(want)`, without building the `S:` id of a store path
    /// in path mode or copying a remembered one (C2).
    pub fn input_id_is(&self, path: &[u8], want: &[u8], seen: &mut dyn FnMut(&[u8])) -> bool {
        if is_store_path(path) && !self.by_content() {
            return want.strip_prefix(b"S:") == Some(path);
        }
        if let Some(known) = self.known_ids.borrow().get(path) {
            return known.as_slice() == want;
        }
        self.input_id_with(path, seen).as_deref() == Some(want)
    }

    /// `input_id`, reading the file through `buf` (kept for the next call) instead of reading
    /// it whole, and hashing `MaskOut` of each piece as it goes (C3). The id is the same: BLAKE3
    /// is incremental, and the bytes hashed are those of `MaskOut(bytes)`.
    pub fn input_id_streamed(&self, path: &[u8], buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        if is_store_path(path) && !self.by_content() {
            let mut id = b"S:".to_vec();
            id.extend_from_slice(path);
            return Some(id);
        }
        if let Some(known) = self.known_ids.borrow().get(path) {
            return Some(known.clone());
        }
        if path.is_empty() {
            return None;
        }
        let mut file = std::fs::File::open(os_path(path)).ok()?;
        self.content_id_from(path, &mut file, buf, STREAM_CHUNK)
            .ok()
    }

    /// `content_id(path, <everything r gives>)`, read `chunk` bytes at a time into `buf`. A hit
    /// of `MaskOut`'s needle is hashed as the placeholder; the last `needle.len() - 1` bytes of
    /// each read are held back for the next, since a hit may start in them.
    fn content_id_from(
        &self,
        path: &[u8],
        r: &mut impl std::io::Read,
        buf: &mut Vec<u8>,
        chunk: usize,
    ) -> std::io::Result<Vec<u8>> {
        let needles = if is_store_path(path) {
            None
        } else {
            self.out_needles()
        };
        let keep = needles.as_ref().map_or(0, |(from, _)| from.len() - 1);
        if buf.len() < keep + chunk {
            buf.resize(keep + chunk, 0);
        }
        let mut h = Hasher::new();
        let mut held = 0;
        loop {
            let n = match r.read(&mut buf[held..held + chunk]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let end = held + n;
            let Some((from, into)) = &needles else {
                h.update(&buf[..end]);
                continue;
            };
            let w = &buf[..end];
            let mut pos = 0;
            while let Some(hit) = find_from(w, from, pos) {
                h.update(&w[pos..hit]);
                h.update(into);
                pos = hit + from.len();
            }
            let safe = pos.max(end.saturating_sub(keep));
            h.update(&w[pos..safe]);
            buf.copy_within(safe..end, 0);
            held = end - safe;
        }
        h.update(&buf[..held]);
        let mut id = b"C:".to_vec();
        id.extend_from_slice(&h.finish().to_hex());
        Ok(id)
    }

    /// The `C:` id `input_id` gives `path` when it reads `content` from it: `HashOf(bytes)` for
    /// a store path, `HashOf(MaskOut(bytes))` otherwise.
    #[must_use]
    pub fn content_id(&self, path: &[u8], content: &[u8]) -> Vec<u8> {
        let digest = if is_store_path(path) {
            hash_of(content)
        } else {
            hash_of(&self.mask_out(content))
        };
        let mut id = b"C:".to_vec();
        id.extend_from_slice(&digest.to_hex());
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: impl AsRef<[u8]>) -> String {
        String::from_utf8(v.as_ref().to_vec()).unwrap()
    }

    fn path_store() -> Store {
        Store::from_env(&Env::default())
    }

    fn content_store(pairs: &[(&str, &str)]) -> Store {
        let mut v = vec![("EKACACHE_STORE_IDENTITY", "content")];
        v.extend_from_slice(pairs);
        Store::from_env(&Env::from_pairs(&v))
    }

    /// The vectors below spell `/nix/store`; they hold only for the default `EKACACHE_STORE_DIR`.
    fn default_store_dir() -> bool {
        STORE_DIR == b"/nix/store"
    }

    /// `mask_hashes` before C1: a `splice` per hit.
    fn mask_hashes_spliced(text: &[u8]) -> Vec<u8> {
        let mut prefix = STORE_DIR.to_vec();
        prefix.push(b'/');
        let mut t = text.to_vec();
        let mut pos = 0;
        while let Some(hit) = find_from(&t, &prefix, pos) {
            let h = hit + prefix.len();
            if t.len() > h + STORE_HASH_LENGTH
                && t[h + STORE_HASH_LENGTH] == b'-'
                && is_store_hash(&t[h..h + STORE_HASH_LENGTH])
            {
                t.splice(h..h + STORE_HASH_LENGTH, *b"*");
            }
            pos = h + 1;
        }
        t
    }

    /// `resolve_all` before C1, content mode.
    fn resolve_all_spliced(st: &Store, text: &[u8]) -> Vec<u8> {
        let mut t = mask_hashes_spliced(text);
        for (masked, real) in &st.roots {
            let mut pos = 0;
            while let Some(hit) = find_from(&t, masked, pos) {
                let end = hit + masked.len();
                if end < t.len() && t[end] != b'/' && !PATH_ENDS.contains(&t[end]) {
                    pos = end;
                    continue;
                }
                t.splice(hit..end, real.iter().copied());
                pos = hit + real.len();
            }
        }
        t
    }

    /// Text made of pieces that hit every branch: store prefixes, hashes (valid, short, with
    /// an `e`), masked roots, path ends and stray bytes.
    fn store_text() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        let piece = prop_oneof![
            Just([STORE_DIR, b"/"].concat()),
            Just(STORE_DIR.to_vec()),
            Just(b"0123456789abcdfghijklmnpqrsvwxyz".to_vec()),
            Just(b"1123456789abcdfghijklmnpqrsvwxy".to_vec()),
            Just(b"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_vec()),
            Just([STORE_DIR, b"/*-zlib"].concat()),
            Just([STORE_DIR, b"/*-zlib-ng"].concat()),
            Just([STORE_DIR, b"/*-pkg"].concat()),
            Just(b"-zlib".to_vec()),
            Just(b"-pkg".to_vec()),
            proptest::collection::vec(
                prop_oneof![
                    Just(b'-'),
                    Just(b'/'),
                    Just(b'*'),
                    Just(b' '),
                    Just(b':'),
                    Just(b'\n'),
                    Just(b'x'),
                    Just(b'a'),
                    any::<u8>()
                ],
                0..4
            ),
        ];
        proptest::collection::vec(piece, 0..24).prop_map(|v| v.concat())
    }

    proptest::proptest! {
        #[test]
        fn mask_hashes_matches_splicing(text in store_text()) {
            proptest::prop_assert_eq!(mask_hashes(&text), mask_hashes_spliced(&text));
        }

        #[test]
        fn resolve_all_matches_splicing(text in store_text()) {
            let roots = [
                [STORE_DIR, b"/1123456789abcdfghijklmnpqrsvwxyz-zlib/include"].concat(),
                [STORE_DIR, b"/2123456789abcdfghijklmnpqrsvwxyz-zlib-ng"].concat(),
                [STORE_DIR, b"/3123456789abcdfghijklmnpqrsvwxyz-zlib"].concat(),
            ];
            let roots = roots
                .iter()
                .map(|r| String::from_utf8(r.clone()).unwrap())
                .collect::<Vec<_>>()
                .join(" ");
            let out = s([STORE_DIR, b"/0123456789abcdfghijklmnpqrsvwxyz-pkg"].concat());
            let st = content_store(&[("out", &out), ("EKACACHE_STORE_ROOTS", &roots)]);
            proptest::prop_assert_eq!(st.roots.len(), 3);
            proptest::prop_assert_eq!(st.resolve_all(&text).into_owned(), resolve_all_spliced(&st, &text));
        }
    }

    #[test]
    fn mask_hashes_vectors() {
        if !default_store_dir() {
            return;
        }
        assert_eq!(
            s(mask_hashes(
                b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h"
            )),
            "/nix/store/*-zlib-1.3/include/zlib.h"
        );
        for t in [
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-x",
            "/nix/store/short-name",
            "/nix/store/*-name/x",
        ] {
            assert_eq!(s(mask_hashes(t.as_bytes())), t);
        }
        // every occurrence, anywhere
        assert_eq!(
            s(mask_hashes(
                b"-I/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a/x:\"/nix/store/1123456789abcdfghijklmnpqrsvwxyz-b\"x"
            )),
            "-I/nix/store/*-a/x:\"/nix/store/*-b\"x"
        );
    }

    /// Masking follows the build-time `STORE_DIR` (implementation/01-workspace.md §Build
    /// configuration); run with `EKACACHE_STORE_DIR=/gnu/store` to exercise a non-default store.
    #[test]
    fn masking_follows_store_dir() {
        let real = [
            STORE_DIR,
            b"/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h",
        ]
        .concat();
        let masked = [STORE_DIR, b"/*-zlib-1.3/include/zlib.h"].concat();
        assert_eq!(mask_hashes(&real), masked);
        let arg = [b"-I", &real[..]].concat();
        assert_eq!(path_store().key(&arg), arg);
        assert_eq!(content_store(&[]).key(&arg), [b"-I", &masked[..]].concat());
        assert!(is_store_path(&real));
        let id = [b"S:", &real[..]].concat();
        assert_eq!(path_store().input_id(&real), Some(id));
        if !default_store_dir() {
            let nix = b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h";
            assert_eq!(mask_hashes(nix), nix);
            assert!(!is_store_path(nix));
        }
    }

    #[test]
    fn modes() {
        assert_eq!(path_store().mode(), IdentityMode::Path);
        for v in ["", "Content", "path", "content "] {
            let st = Store::from_env(&Env::from_pairs(&[("EKACACHE_STORE_IDENTITY", v)]));
            assert_eq!(st.mode(), IdentityMode::Path, "{v:?}");
        }
        assert_eq!(content_store(&[]).mode(), IdentityMode::Content);
    }

    #[test]
    fn build_top_masked_in_keys_and_resolved_back() {
        let mut st = Store::from_env(&Env::default());
        let top = b"/nix/var/nix/builds/nix-9-9";
        assert_eq!(
            st.key(b"/nix/var/nix/builds/nix-9-9/src"),
            b"/nix/var/nix/builds/nix-9-9/src"
        );
        assert_eq!(st.resolve(b"/build/src").unwrap(), &b"/build/src"[..]);
        st.set_build_top(BuildTop::new(top));
        assert_eq!(st.key(b"/nix/var/nix/builds/nix-9-9/./src/"), b"/build/src");
        assert_eq!(
            st.key(b"--extern=a=/nix/var/nix/builds/nix-9-9/t/liba.rlib"),
            b"--extern=a=/build/t/liba.rlib"
        );
        assert_eq!(
            st.resolve(b"/build/src").unwrap(),
            &b"/nix/var/nix/builds/nix-9-9/src"[..]
        );
        assert_eq!(st.resolve(b"/build").unwrap(), &top[..]);
        assert_eq!(st.resolve(b"/buildx/y").unwrap(), &b"/buildx/y"[..]);
        assert_eq!(st.resolve(b"rel/x").unwrap(), &b"rel/x"[..]);
    }

    #[test]
    fn prototype_mask_out_name() {
        if !default_store_dir() {
            return;
        }
        let a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssl-3.6.2";
        let b = "/nix/store/9923456789abcdfghijklmnpqrsvwxyz-openssl-3.6.3";
        let c = "/nix/store/9923456789abcdfghijklmnpqrsvwxyz-openssl-3.6.10";
        let st = |out: &str, content: bool| {
            let mut pairs = vec![("out", out), ("EKACACHE_MASK_OUT_NAME", "1")];
            if content {
                pairs.push(("EKACACHE_STORE_IDENTITY", "content"));
            }
            Store::from_env(&Env::from_pairs(&pairs))
        };
        for content in [false, true] {
            let (sa, sb, sc) = (st(a, content), st(b, content), st(c, content));
            let arg = |out: &str| format!("-DOPENSSLDIR=\"{out}/etc/ssl\"");
            let ma = sa.mask_out(arg(a).as_bytes()).into_owned();
            assert_eq!(
                s(&ma),
                "-DOPENSSLDIR=\"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-eeeeeeeeeeeee/etc/ssl\""
            );
            // same length: same masked bytes, and each build unmasks to its own $out
            assert_eq!(sb.mask_out(arg(b).as_bytes()).into_owned(), ma);
            assert_eq!(s(sb.unmask_out(&ma)), arg(b));
            // another length: another placeholder
            assert_ne!(sc.mask_out(arg(c).as_bytes()).into_owned(), ma);
            // the other outputs (another hash) are left alone
            let dev = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-openssl-3.6.2-dev/include";
            assert_eq!(s(sa.mask_out(dev.as_bytes())), dev);
        }
        // without the switch, path mode stays the identity
        let p = Store::from_env(&Env::from_pairs(&[("out", a)]));
        assert_eq!(s(p.mask_out(a.as_bytes())), a);
    }

    #[test]
    fn mask_out_and_resolve() {
        if !default_store_dir() {
            return;
        }
        let out = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-pkg-1.0";
        let st = content_store(&[
            ("out", out),
            (
                "EKACACHE_STORE_ROOTS",
                " /nix/store/1123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include /nix/store/2123456789abcdfghijklmnpqrsvwxyz-zlib-1.3",
            ),
        ]);
        let text = format!("x {out}/lib y");
        let masked = st.mask_out(text.as_bytes()).into_owned();
        assert_eq!(
            s(&masked),
            "x /nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-pkg-1.0/lib y"
        );
        assert_eq!(s(st.unmask_out(&masked)), text);
        // path mode: identity
        let p = Store::from_env(&Env::from_pairs(&[("out", out)]));
        assert_eq!(s(p.mask_out(text.as_bytes())), text);
        // first root wins (Q-KEY-12)
        assert_eq!(
            s(st.resolve(b"/nix/store/*-zlib-1.3/include/zlib.h").unwrap()),
            "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h"
        );
        assert!(st.resolve(b"/nix/store/*-other/y.h").is_none());
        assert_eq!(s(st.resolve(b"rel/x.h").unwrap()), "rel/x.h");
        assert_eq!(s(st.resolve(b"/nix/store/*-pkg-1.0").unwrap()), out);
        // ResolveAll: whole roots only
        let dep = b"x.o: /nix/store/3123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h /nix/store/*-zlib-1.3-ng/a.h\n";
        assert_eq!(
            s(st.resolve_all(dep)),
            "x.o: /nix/store/1123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h /nix/store/*-zlib-1.3-ng/a.h\n"
        );
    }

    #[test]
    fn adopted_q_key_1_path_mode_resolve_all_is_identity() {
        let st = path_store();
        let dep = b"x.o: x.c /nix/store/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h\n";
        assert_eq!(st.resolve_all(dep), &dep[..]);
        assert_eq!(st.stored(dep), &dep[..]);
        assert_eq!(st.restored(dep), &dep[..]);
    }

    #[test]
    fn input_ids() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.h");
        std::fs::write(&f, b"int a;\n").unwrap();
        let fp = f.as_os_str().as_bytes();
        for st in [path_store(), content_store(&[])] {
            assert_eq!(
                s(st.input_id(fp).unwrap()),
                "C:0d937065826369d51c16019b838d8932"
            );
            assert_eq!(st.input_id(dir.path().as_os_str().as_bytes()), None);
            assert_eq!(st.input_id(b""), None);
            // input_id_with hands over the bytes it hashed; content_id agrees with input_id
            let mut seen = Vec::new();
            let id = st.input_id_with(fp, &mut |b| seen.push(b.to_vec()));
            assert_eq!(seen, vec![b"int a;\n".to_vec()]);
            assert_eq!(id, Some(st.content_id(fp, b"int a;\n")));
        }
        // a remembered id is not read
        let st = path_store();
        st.remember_identity(fp, b"C:00".to_vec());
        let mut read = false;
        assert_eq!(st.input_id_with(fp, &mut |_| read = true).unwrap(), b"C:00");
        assert!(!read);
        if default_store_dir() {
            let sp = b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h";
            assert_eq!(
                s(path_store().input_id(sp).unwrap()),
                "S:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-zlib-1.3/include/zlib.h"
            );
            assert_eq!(content_store(&[]).input_id(sp), None);
            let st = content_store(&[]);
            st.remember_identity(sp, b"C:00".to_vec());
            assert_eq!(st.input_id(sp).unwrap(), b"C:00");
        }
    }

    /// C2: `input_id_is` agrees with comparing `input_id`'s answer, in both modes, for store
    /// paths, other files, missing files and remembered ids.
    #[test]
    fn input_id_is_agrees_with_input_id() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.h");
        std::fs::write(&f, b"int a;\n").unwrap();
        let fp = f.as_os_str().as_bytes().to_vec();
        let sp = [
            STORE_DIR,
            b"/0123456789abcdfghijklmnpqrsvwxyz-zlib/include/zlib.h",
        ]
        .concat();
        let paths = [
            fp.clone(),
            sp.clone(),
            b"/nonexistent/x.h".to_vec(),
            Vec::new(),
        ];
        for st in [path_store(), content_store(&[])] {
            for pass in 0..2 {
                if pass == 1 {
                    st.remember_identity(&fp, b"C:00".to_vec());
                    st.remember_identity(&sp, b"C:11".to_vec());
                }
                for p in &paths {
                    let id = st.input_id(p);
                    let mut wants = vec![
                        b"S:".to_vec(),
                        [b"S:", &p[..]].concat(),
                        [b"S:", &p[..], b"x"].concat(),
                        b"C:00".to_vec(),
                        b"C:11".to_vec(),
                        b"C:0d937065826369d51c16019b838d8932".to_vec(),
                        Vec::new(),
                    ];
                    wants.extend(id.clone());
                    for want in &wants {
                        assert_eq!(
                            st.input_id_is(p, want, &mut |_| {}),
                            id.as_deref() == Some(&want[..]),
                            "{} {}",
                            s(p),
                            s(want)
                        );
                    }
                }
            }
        }
    }

    /// C3: the streamed id equals `content_id` of the whole bytes, with the out hash's needle
    /// anywhere, across read boundaries, cut at the end, and next to itself.
    #[test]
    fn streamed_ids_match_content_id() {
        let out = s([STORE_DIR, b"/0123456789abcdfghijklmnpqrsvwxyz-pkg"].concat());
        let st = content_store(&[("out", &out)]);
        let (needle, _) = st.out_needles().unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut buf = Vec::new();
        for case in 0..300 {
            let mut data = Vec::new();
            let pieces = rand() % 12;
            for _ in 0..pieces {
                match rand() % 4 {
                    0 => data.extend_from_slice(&needle),
                    1 => data.extend_from_slice(
                        &needle[..usize::try_from(rand()).unwrap() % needle.len()],
                    ),
                    2 => data.extend_from_slice(
                        &needle[usize::try_from(rand()).unwrap() % needle.len()..],
                    ),
                    _ => {
                        let n = usize::try_from(rand() % 80).unwrap();
                        data.extend(
                            (0..n)
                                .map(|_| b"/nix-store0123e"[usize::try_from(rand() % 15).unwrap()]),
                        );
                    }
                }
            }
            let chunk = 1 + usize::try_from(rand()).unwrap() % 70;
            for path in [&b"/tmp/x.rlib"[..], &[STORE_DIR, b"/x-y/lib.rlib"].concat()] {
                let want = st.content_id(path, &data);
                let got = st
                    .content_id_from(path, &mut &data[..], &mut buf, chunk)
                    .unwrap();
                assert_eq!(got, want, "case {case}, chunk {chunk}");
                let plain = path_store()
                    .content_id_from(path, &mut &data[..], &mut buf, chunk)
                    .unwrap();
                assert_eq!(plain, path_store().content_id(path, &data));
            }
        }
        // through a file, and the cases that never read it
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("lib.rlib");
        let mut data = vec![7u8; 3 * STREAM_CHUNK];
        data[STREAM_CHUNK - 5..STREAM_CHUNK - 5 + needle.len()].copy_from_slice(&needle);
        std::fs::write(&f, &data).unwrap();
        let fp = f.as_os_str().as_bytes();
        for st in [&st, &path_store()] {
            assert_eq!(st.input_id_streamed(fp, &mut buf), st.input_id(fp));
            assert_eq!(st.input_id_streamed(b"", &mut buf), None);
            let d = dir.path().as_os_str().as_bytes();
            assert_eq!(st.input_id_streamed(d, &mut buf), None);
            assert_eq!(st.input_id_streamed(b"/nonexistent/x", &mut buf), None);
        }
        let sp = [
            STORE_DIR,
            b"/0123456789abcdfghijklmnpqrsvwxyz-zlib/lib.rlib",
        ]
        .concat();
        assert_eq!(
            path_store().input_id_streamed(&sp, &mut buf),
            path_store().input_id(&sp)
        );
        st.remember_identity(fp, b"C:00".to_vec());
        assert_eq!(st.input_id_streamed(fp, &mut buf).unwrap(), b"C:00");
    }

    /// C4: `key` borrows its argument until a step changes it; the result is still each step
    /// applied in turn, in both modes and with a build directory.
    #[test]
    fn key_is_the_steps_in_turn() {
        let real = s([STORE_DIR, b"/0123456789abcdfghijklmnpqrsvwxyz-zlib/include"].concat());
        let top = "/nix/var/nix/builds/nix-1-2";
        let args = [
            "-c".to_owned(),
            "-DX=a/./b".to_owned(),
            "--sysroot=/a/./b/".to_owned(),
            "--flag".to_owned(),
            "-Ia/b".to_owned(),
            "-I./x".to_owned(),
            "-I/a/b".to_owned(),
            format!("-I{real}"),
            format!("-I{real}/../x"),
            format!("{top}/TryCompile-abc123/cmTC_12345.c"),
            format!("-o{top}/out/./a.o"),
            "plain".to_owned(),
            ".".to_owned(),
            "./".to_owned(),
            String::new(),
        ];
        for mut st in [path_store(), content_store(&[])] {
            for bt in [None, BuildTop::new(top.as_bytes())] {
                st.set_build_top(bt.clone());
                for a in &args {
                    let mut want = mask_random_names(&normalize_path_arg(a.as_bytes()));
                    if st.by_content() {
                        want = mask_hashes(&want);
                    }
                    assert_eq!(st.key_keeping_build_top(a.as_bytes()), want, "{a}");
                    if let Some(bt) = &bt {
                        want = bt.mask(&want).into_owned();
                    }
                    assert_eq!(st.key(a.as_bytes()), want, "{a}");
                }
            }
        }
        // replace_all and mask_out borrow when nothing matches
        assert!(matches!(
            crate::bytes::replace_all_cow(b"abc", b"x", b"y"),
            Cow::Borrowed(_)
        ));
        let out = s([STORE_DIR, b"/0123456789abcdfghijklmnpqrsvwxyz-pkg"].concat());
        let st = content_store(&[("out", &out)]);
        assert!(matches!(st.mask_out(b"no out here"), Cow::Borrowed(_)));
        assert!(matches!(st.unmask_out(b"no out here"), Cow::Borrowed(_)));
        assert!(matches!(mask_hashes_cow(b"/x/y"), Cow::Borrowed(_)));
    }

    #[test]
    fn store_dir_helpers() {
        if !default_store_dir() {
            return;
        }
        assert_eq!(s(state_dir()), "/nix/var/nix");
        assert_eq!(s(default_socket()), "/nix/var/nix/ekacache/socket");
        assert!(is_store_path(b"/nix/store/"));
        assert!(!is_store_path(b"/nix/store"));
        assert!(!is_store_path(b"/nix/storex/a"));
        let st = content_store(&[("out", "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-o")]);
        assert!(st.daemon_may_identify(b"/nix/store/x-zlib/a.h"));
        assert!(!st.daemon_may_identify(b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-o"));
        assert!(!st.daemon_may_identify(b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-o/x"));
        assert!(st.daemon_may_identify(b"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-ox"));
        assert!(!path_store().daemon_may_identify(b"/nix/store/x-zlib/a.h"));
    }

    #[test]
    fn tool_ids() {
        let st = path_store();
        assert_eq!(st.tool_id(b"gcc"), b"gcc");
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let p = dir.path().join("sub/../cc");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let got = st.tool_id(p.as_os_str().as_bytes());
        assert_eq!(s(got), format!("{}/cc", real.display()));
        assert_eq!(s(st.tool_id(b"/does/not/exist/cc")), "/does/not/exist/cc");
    }
}

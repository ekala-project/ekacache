//! The extern id cache (`behaviors/ec-rustc-mode.md` §Extern id cache, adopted 2026-12-31;
//! `behaviors/environment.md` `EKACACHE_ID_CACHE`).
//!
//! Each crate a build compiles hashes every `--extern` file again. The `extern:` value of a path
//! is kept in `$TMPDIR/.ekacache-ids-<euid>`, keyed by the file's `stat` and the value's
//! context, and reused while the stat is unchanged. The value is the one ec would compute; any
//! error just means the file is hashed.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ekacache_core::bytes::os_path;
use ekacache_core::env::Env;
use ekacache_core::hasher::hash_of;

/// The first bytes of an entry's context: bump it when a value's meaning changes.
const CONTEXT_TAG: &[u8] = b"rs-extern-id-1\0";
/// A file changed this recently (seconds) may change again within its timestamp.
const RACY_SECS: i64 = 2;
/// The largest entry read: a context with a long path plus a short value.
const MAX_ENTRY: u64 = 64 * 1024;

/// Where entries live, or `None` when the cache is off.
pub struct IdCache {
    dir: Option<PathBuf>,
    /// `("content" or "path") + "\0" + Env("out") + "\0"`, the context before the path.
    prefix: Vec<u8>,
    /// How old (seconds) a file's mtime and ctime must be before its value is written.
    racy: i64,
}

impl IdCache {
    /// The cache for this process: §Extern id cache **Directory**.
    #[must_use]
    pub fn open(env: &Env, by_content: bool) -> Self {
        let mut prefix = CONTEXT_TAG.to_vec();
        prefix.extend_from_slice(if by_content { b"content" } else { b"path" });
        prefix.push(0);
        prefix.extend_from_slice(env.get("out").unwrap_or_default());
        prefix.push(0);
        let dir = if env.get("EKACACHE_ID_CACHE") == Some(b"0") {
            None
        } else {
            let tmp = env.get("TMPDIR").unwrap_or(b"/tmp");
            (!tmp.is_empty()).then(|| own_dir(tmp)).flatten()
        };
        Self {
            dir,
            prefix,
            racy: RACY_SECS,
        }
    }

    /// A cache that is always off (tests, and callers without an environment).
    #[must_use]
    pub fn off() -> Self {
        Self {
            dir: None,
            prefix: Vec::new(),
            racy: RACY_SECS,
        }
    }

    /// The value for `path`: from its entry when that is current, else `compute()`, which is
    /// then written when the file is old enough. `None` (`?`) is never cached.
    pub fn get_or(
        &self,
        path: &[u8],
        compute: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let Some(dir) = &self.dir else {
            return compute();
        };
        let Ok(before) = std::fs::metadata(os_path(path)) else {
            return compute();
        };
        let mut context = self.prefix.clone();
        context.extend_from_slice(path);
        let name = hash_of(&context).hex();
        let entry = dir.join(os_path(&name));
        let line = stat_line(&before);
        if let Some(value) = read_entry(&entry, &line, &context) {
            return Some(value);
        }
        let value = compute()?;
        if let Ok(after) = std::fs::metadata(os_path(path))
            && stat_line(&after) == line
            && settled(&after, self.racy)
        {
            write_entry(dir, &name, &entry, &line, &context, &value);
        }
        Some(value)
    }
}

/// `D` when it exists or can be made, is a real directory owned by the effective uid, and has
/// no group or other permissions.
#[allow(clippy::verbose_bit_mask)] // a permission mask reads better than trailing_zeros
fn own_dir(tmp: &[u8]) -> Option<PathBuf> {
    let euid = rustix::process::geteuid().as_raw();
    let mut d = tmp.to_vec();
    d.extend_from_slice(b"/.ekacache-ids-");
    d.extend_from_slice(euid.to_string().as_bytes());
    let dir = os_path(&d).to_path_buf();
    let _ = DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    let private = m.mode() & 0o077 == 0; // no group or other bits
    (m.file_type().is_dir() && m.uid() == euid && private).then_some(dir)
}

/// `"<dev> <ino> <size> <mtime_s> <mtime_ns> <ctime_s> <ctime_ns>"`.
fn stat_line(m: &std::fs::Metadata) -> Vec<u8> {
    format!(
        "{} {} {} {} {} {} {}",
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    )
    .into_bytes()
}

/// Both the mtime and the ctime are at least `racy` seconds in the past.
fn settled(m: &std::fs::Metadata, racy: i64) -> bool {
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    let now = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    m.mtime().max(m.ctime()) <= now.saturating_sub(racy)
}

/// The entry's layout: `"v1\n" + stat + "\n" + context + "\n" + value`.
fn entry_bytes(line: &[u8], context: &[u8], value: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(5 + line.len() + context.len() + value.len());
    b.extend_from_slice(b"v1\n");
    b.extend_from_slice(line);
    b.push(b'\n');
    b.extend_from_slice(context);
    b.push(b'\n');
    b.extend_from_slice(value);
    b
}

/// The value of a current entry: same stat line and context.
fn read_entry(entry: &Path, line: &[u8], context: &[u8]) -> Option<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(entry)
        .ok()?;
    let mut bytes = Vec::new();
    f.take(MAX_ENTRY).read_to_end(&mut bytes).ok()?;
    let head = entry_bytes(line, context, b"");
    let value = bytes.strip_prefix(head.as_slice())?;
    (!value.is_empty()).then(|| value.to_vec())
}

/// Write `D/.<name>.<pid>` and rename it to the entry. Errors are ignored.
fn write_entry(dir: &Path, name: &[u8], entry: &Path, line: &[u8], context: &[u8], value: &[u8]) {
    let mut tmp = b".".to_vec();
    tmp.extend_from_slice(name);
    tmp.push(b'.');
    tmp.extend_from_slice(std::process::id().to_string().as_bytes());
    let tmp = dir.join(os_path(&tmp));
    let write = |f: &mut File| f.write_all(&entry_bytes(line, context, value));
    let ok = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| write(&mut f));
    if ok.is_err() || std::fs::rename(&tmp, entry).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn env(tmp: &Path, extra: &[(&str, &str)]) -> Env {
        let mut v = vec![("TMPDIR".to_owned(), tmp.display().to_string())];
        v.extend(
            extra
                .iter()
                .map(|(k, val)| ((*k).to_owned(), (*val).to_owned())),
        );
        Env::from_pairs(&v)
    }

    fn counted(c: &IdCache, path: &[u8], calls: &Cell<u32>, value: &[u8]) -> Option<Vec<u8>> {
        c.get_or(path, || {
            calls.set(calls.get() + 1);
            Some(value.to_vec())
        })
    }

    #[test]
    fn reuses_a_settled_file_and_notices_changes() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("libx.rlib");
        std::fs::write(&f, b"one").unwrap();
        let p = f.as_os_str().as_encoded_bytes();
        let mut c = IdCache::open(&env(t.path(), &[]), false);
        assert!(c.dir.is_some());
        let calls = Cell::new(0);
        // a file changed within the last two seconds is never cached
        assert_eq!(counted(&c, p, &calls, b"C:1").unwrap(), b"C:1");
        assert_eq!(counted(&c, p, &calls, b"C:1").unwrap(), b"C:1");
        assert_eq!(calls.get(), 2);
        c.racy = 0;
        assert_eq!(counted(&c, p, &calls, b"C:1").unwrap(), b"C:1");
        assert_eq!(counted(&c, p, &calls, b"C:x").unwrap(), b"C:1");
        assert_eq!(calls.get(), 3);
        // a changed stat is a miss
        std::fs::write(&f, b"two!").unwrap();
        assert_eq!(counted(&c, p, &calls, b"C:2").unwrap(), b"C:2");
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn entry_round_trip_and_context() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("libx.rlib");
        std::fs::write(&f, b"one").unwrap();
        let p = f.as_os_str().as_encoded_bytes();
        let c = IdCache::open(&env(t.path(), &[("out", "/nix/store/a-x")]), true);
        let dir = c.dir.clone().unwrap();
        let line = stat_line(&std::fs::metadata(&f).unwrap());
        let mut context = c.prefix.clone();
        context.extend_from_slice(p);
        let name = hash_of(&context).hex();
        write_entry(
            &dir,
            &name,
            &dir.join(os_path(&name)),
            &line,
            &context,
            b"C:ab",
        );
        let calls = Cell::new(0);
        assert_eq!(counted(&c, p, &calls, b"C:new").unwrap(), b"C:ab");
        assert_eq!(calls.get(), 0);
        // another `out` or another mode is another context
        for other in [
            IdCache::open(&env(t.path(), &[("out", "/nix/store/b-x")]), true),
            IdCache::open(&env(t.path(), &[("out", "/nix/store/a-x")]), false),
        ] {
            assert_eq!(counted(&other, p, &calls, b"C:new").unwrap(), b"C:new");
        }
        assert_eq!(calls.get(), 2);
        // a stale stat line is a miss
        std::fs::write(&f, b"longer").unwrap();
        assert_eq!(counted(&c, p, &calls, b"C:new").unwrap(), b"C:new");
        // `?` is not cached, and a missing file is computed
        assert_eq!(c.get_or(b"/nonexistent/x", || None), None);
    }

    #[test]
    fn off_when_disabled_or_unsafe() {
        let t = tempfile::tempdir().unwrap();
        assert!(
            IdCache::open(&env(t.path(), &[("EKACACHE_ID_CACHE", "0")]), false)
                .dir
                .is_none()
        );
        assert!(IdCache::open(&env(Path::new(""), &[]), false).dir.is_none());
        // group-writable, or a symlink: off
        let euid = rustix::process::geteuid().as_raw();
        let d = t.path().join(format!(".ekacache-ids-{euid}"));
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o770)).unwrap();
        assert!(IdCache::open(&env(t.path(), &[]), false).dir.is_none());
        std::fs::remove_dir(&d).unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), &d).unwrap();
        assert!(IdCache::open(&env(t.path(), &[]), false).dir.is_none());
    }
}

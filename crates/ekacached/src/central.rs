//! The central store: N independent pack stores, one per shard, chosen by key hash
//! (`behaviors/ecd-remote.md` §Central store layout; `implementation/14-ecd-remote.md`
//! §Architecture, §Why the store work is split).
//!
//! Each shard is a whole [`Store`] (`ecd-store.md`) with its own lock, active pack, demoter and
//! budget, so PUTs to different shards run in parallel and a GET waits only for PUTs to its own
//! shard. An entry written under namespace `ns` and wire key `k` is stored under `ns/k`, in shard
//! `FNV-1a-64(ns/k) mod N`. N is fixed when the store is created and recorded in `<dir>/SHARDS`.
//!
//! Purges (`behaviors/ecd-remote.md` §Purges): the rules live in `<dir>/PURGES`, are loaded
//! before the shards open (each shard filters its entries with them once loaded) and checked by
//! every publish; a purge appends its rule, activates it, then walks every shard's index.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use crate::config::StoreCfg;
use crate::goerr::GoErr;
use crate::gofs;
use crate::log::Logger;
use crate::store::{
    Body, Clock, Filter, MAX_KEY, Stats, Store, StoreConfig, SystemClock, Tier, ValueReader,
};

/// What a purge rule matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purge {
    /// entries stored under `<ns>/`
    Ns(String),
    /// entries written by this identity
    Writer(String),
    /// every entry
    Cutoff,
}

/// A purge rule: it matches entries written strictly before `time`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub time: i64,
    pub what: Purge,
}

impl Rule {
    pub fn matches(&self, key: &[u8], writer: &[u8], time: i64) -> bool {
        time < self.time
            && match &self.what {
                Purge::Ns(ns) => namespace(key) == Some(ns.as_bytes()),
                Purge::Writer(w) => writer == w.as_bytes(),
                Purge::Cutoff => true,
            }
    }

    /// The line in `PURGES`.
    pub fn line(&self) -> Vec<u8> {
        match &self.what {
            Purge::Ns(ns) => format!("{} ns {ns}\n", self.time),
            Purge::Writer(w) => format!("{} writer {w}\n", self.time),
            Purge::Cutoff => format!("{} cutoff\n", self.time),
        }
        .into_bytes()
    }

    /// A `PURGES` line without its `\n`.
    pub fn parse(line: &[u8]) -> Option<Rule> {
        let line = std::str::from_utf8(line).ok()?;
        let f: Vec<&str> = line.split(' ').collect();
        let time = match crate::net::proto::num(f.first()?.as_bytes()) {
            crate::net::proto::Num::Ok(t) => i64::try_from(t).ok()?,
            _ => return None,
        };
        let what = match f[1..] {
            ["ns", ns] if crate::config::good_namespace(ns) => Purge::Ns(ns.to_owned()),
            ["writer", w] if crate::config::good_name(w) => Purge::Writer(w.to_owned()),
            ["cutoff"] => Purge::Cutoff,
            _ => return None,
        };
        Some(Rule { time, what })
    }
}

/// The namespace of a stored key: the bytes before its first `/`.
fn namespace(key: &[u8]) -> Option<&[u8]> {
    key.iter().position(|&b| b == b'/').map(|i| &key[..i])
}

/// The active rules, reduced to the latest time per namespace, per writer and for the cutoff.
#[derive(Debug, Default)]
struct Rules {
    cutoff: Option<i64>,
    ns: HashMap<Vec<u8>, i64>,
    writer: HashMap<Vec<u8>, i64>,
}

impl Rules {
    fn add(&mut self, r: &Rule) {
        let slot = match &r.what {
            Purge::Ns(ns) => self.ns.entry(ns.as_bytes().to_vec()).or_insert(i64::MIN),
            Purge::Writer(w) => self.writer.entry(w.as_bytes().to_vec()).or_insert(i64::MIN),
            Purge::Cutoff => self.cutoff.get_or_insert(i64::MIN),
        };
        *slot = (*slot).max(r.time);
    }

    fn purged(&self, key: &[u8], writer: &[u8], time: i64) -> bool {
        self.cutoff.is_some_and(|t| time < t)
            || namespace(key)
                .and_then(|ns| self.ns.get(ns))
                .is_some_and(|t| time < *t)
            || self.writer.get(writer).is_some_and(|t| time < *t)
    }
}

/// FNV-1a, 64 bits.
pub fn fnv1a64(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &c in b {
        h ^= u64::from(c);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The key an entry is stored under: `<ns>/<key>`, or `None` if that is longer than the
/// store's key limit (Q-REMOTE-4).
pub fn stored_key(ns: &str, key: &[u8]) -> Option<Vec<u8>> {
    let len = ns.len() + 1 + key.len();
    if len > MAX_KEY {
        return None;
    }
    let mut k = Vec::with_capacity(len);
    k.extend_from_slice(ns.as_bytes());
    k.push(b'/');
    k.extend_from_slice(key);
    Some(k)
}

/// The shards of the central store.
pub struct CentralStore {
    shards: Vec<Store>,
    rules: Arc<RwLock<Rules>>,
    /// `<dir>/PURGES`; held while a purge appends, so rules are written in order
    purges: Mutex<Vec<u8>>,
    root: Vec<u8>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for CentralStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CentralStore")
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}

/// `size / n`, but a non-zero budget never divides to 0 (which would mean unbounded).
fn share(budget: i64, n: u32) -> i64 {
    if budget <= 0 {
        return 0;
    }
    (budget / i64::from(n)).max(1)
}

fn shard_dir(root: &[u8], i: u32) -> Vec<u8> {
    let mut d = root.to_vec();
    d.extend_from_slice(format!("/shard-{i:03}").as_bytes());
    d
}

impl CentralStore {
    /// Check or create `<dir>/SHARDS`, then open every shard in order. The error is the text to
    /// log before exiting 1.
    pub fn open(cfg: &StoreCfg, log: &Logger) -> Result<CentralStore, Vec<u8>> {
        Self::open_with_clock(cfg, log, Arc::new(SystemClock))
    }

    /// `open` with a clock for write times and purges (tests).
    pub fn open_with_clock(
        cfg: &StoreCfg,
        log: &Logger,
        clock: Arc<dyn Clock>,
    ) -> Result<CentralStore, Vec<u8>> {
        check_shards_file(cfg)?;
        let mut purges = cfg.dir.clone();
        purges.extend_from_slice(b"/PURGES");
        let mut rules = Rules::default();
        for r in load_purges(&cfg.dir, &purges, log)? {
            rules.add(&r);
        }
        let rules = Arc::new(RwLock::new(rules));
        let filter: Filter = {
            let rules = Arc::clone(&rules);
            Arc::new(move |k: &[u8], w: &[u8], t: i64| {
                rules
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .purged(k, w, t)
            })
        };
        let mut shards = Vec::with_capacity(cfg.shards as usize);
        for i in 0..cfg.shards {
            let mut tiers = vec![Tier {
                dir: shard_dir(&cfg.dir, i),
                budget: share(cfg.size, cfg.shards),
            }];
            if let Some(cold) = &cfg.cold_dir {
                tiers.push(Tier {
                    dir: shard_dir(cold, i),
                    budget: share(cfg.cold_size, cfg.shards),
                });
            }
            let mut sc = StoreConfig::new(tiers);
            sc.logger = log.clone();
            sc.clock = Arc::clone(&clock);
            sc.filter = Some(Arc::clone(&filter));
            shards.push(Store::open(sc).map_err(|e| e.text())?);
        }
        Ok(CentralStore {
            shards,
            rules,
            purges: Mutex::new(purges),
            root: cfg.dir.clone(),
            clock,
        })
    }

    /// The per-shard tiers as `(root dir, budget per shard)`, for the startup log.
    pub fn tier_lines(cfg: &StoreCfg) -> Vec<Vec<u8>> {
        let mut roots = vec![(cfg.dir.clone(), share(cfg.size, cfg.shards))];
        if let Some(cold) = &cfg.cold_dir {
            roots.push((cold.clone(), share(cfg.cold_size, cfg.shards)));
        }
        roots
            .into_iter()
            .enumerate()
            .map(|(i, (dir, b))| {
                let mut msg = format!("central tier {i} ").into_bytes();
                msg.extend_from_slice(&dir);
                if b > 0 {
                    msg.extend_from_slice(format!(" budget {b}").as_bytes());
                } else {
                    msg.extend_from_slice(b" budget unbounded");
                }
                msg
            })
            .collect()
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// The shard that holds `stored`.
    pub fn shard(&self, stored: &[u8]) -> &Store {
        let n = self.shards.len() as u64;
        &self.shards[(fnv1a64(stored) % n) as usize]
    }

    /// The first namespace in `read` that holds `key`.
    pub fn get(&self, read: &[String], key: &[u8]) -> Option<ValueReader> {
        self.find(read, key).map(|(_, v)| v)
    }

    /// [`CentralStore::get`] and the shard the value is in (whose tier 0 spools the framed
    /// value, `ecd-remote.md` §Bodies).
    pub fn find(&self, read: &[String], key: &[u8]) -> Option<(&Store, ValueReader)> {
        read.iter().find_map(|ns| {
            let k = stored_key(ns, key)?;
            let shard = self.shard(&k);
            shard.get(&k).map(|v| (shard, v))
        })
    }

    /// PUT `stored` written by identity `writer`.
    pub fn put(&self, stored: &[u8], size: i64, body: Body, writer: &str) -> Result<(), GoErr> {
        self.shard(stored)
            .put_as(stored, size, body, writer.as_bytes())
    }

    /// The server's clock, unix ns (purge times, the CUTOFF bound).
    pub fn now(&self) -> i64 {
        self.clock.now_ns()
    }

    /// §Purges steps 1 to 3: append the rule to `PURGES` and fsync, activate it, drop the
    /// entries it matches from every shard. The number dropped, or the error to log.
    pub fn purge(&self, rule: &Rule) -> Result<usize, GoErr> {
        {
            let path = self.purges.lock().unwrap_or_else(PoisonError::into_inner);
            append_rule(&self.root, &path, rule)?;
            self.rules
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .add(rule);
        }
        Ok(self
            .shards
            .iter()
            .map(|s| s.purge(|k, w, t| rule.matches(k, w, t)))
            .sum())
    }

    /// GETs that found a bad record, all shards.
    pub fn crc_errors(&self) -> i64 {
        self.shards.iter().map(Store::crc_errors).sum()
    }

    /// `ecd-remote.md` §Metrics: every shard's figures, summed.
    pub fn figures(&self) -> crate::store::StoreFigures {
        let mut acc = crate::store::StoreFigures::default();
        for s in &self.shards {
            acc.add(s.figures());
        }
        acc
    }

    /// The figures of every shard, summed.
    pub fn stats(&self) -> Stats {
        self.shards.iter().fold(Stats::default(), |mut acc, s| {
            let st = s.stats();
            acc.keys += st.keys;
            acc.packs += st.packs;
            acc.bytes += st.bytes;
            acc.live += st.live;
            acc
        })
    }

    /// Close every shard (each seals its active pack). The first error is returned after all
    /// shards were closed.
    pub fn close(&self) -> Result<(), Vec<u8>> {
        let mut first = None;
        for s in &self.shards {
            if let Err(e) = s.close() {
                first.get_or_insert(e.text());
            }
        }
        first.map_or(Ok(()), Err)
    }
}

/// Read `PURGES` (missing = no rules). A last line without `\n` is truncated away and logged;
/// any other bad line is the fatal error.
fn load_purges(root: &[u8], path: &[u8], log: &Logger) -> Result<Vec<Rule>, Vec<u8>> {
    let mut f = match gofs::open_rdwr(path) {
        Ok(f) => f,
        Err(e) if e.errno() == Some(libc::ENOENT) => return Ok(Vec::new()),
        Err(e) => return Err(e.text()),
    };
    let mut b = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut b).map_err(|e| GoErr::path("read", path, &e).text())?;
    let whole = b.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
    if whole < b.len() {
        gofs::truncate(&f, path, whole as i64).map_err(|e| e.text())?;
        gofs::fsync(&f, path).map_err(|e| e.text())?;
        log.log(b"PURGES: dropped torn last line");
    }
    let mut out = Vec::new();
    for (i, line) in b[..whole].split_inclusive(|&c| c == b'\n').enumerate() {
        let Some(r) = Rule::parse(&line[..line.len() - 1]) else {
            let mut msg = b"central store ".to_vec();
            msg.extend_from_slice(root);
            msg.extend_from_slice(format!(": PURGES line {}: bad rule", i + 1).as_bytes());
            return Err(msg);
        };
        out.push(r);
    }
    Ok(out)
}

/// Append one rule and fsync (and the directory, when the file is new).
fn append_rule(root: &[u8], path: &[u8], rule: &Rule) -> Result<(), GoErr> {
    let existed = gofs::open(path).is_ok();
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .open(ekacache_core::bytes::os_path(path))
        .map_err(|e| GoErr::path("open", path, &e))?;
    f.write_all(&rule.line())
        .map_err(|e| GoErr::path("write", path, &e))?;
    gofs::fsync(&f, path)?;
    if !existed {
        gofs::fsync_dir(root)?;
    }
    Ok(())
}

fn check_shards_file(cfg: &StoreCfg) -> Result<(), Vec<u8>> {
    gofs::mkdir_all(&cfg.dir, 0o755).map_err(|e| e.text())?;
    let mut path = cfg.dir.clone();
    path.extend_from_slice(b"/SHARDS");
    let want = format!("{}\n", cfg.shards);
    match gofs::open(&path) {
        Ok(mut f) => {
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut f, &mut got)
                .map_err(|e| crate::goerr::GoErr::path("read", &path, &e).text())?;
            if got != want.as_bytes() {
                let mut msg = b"central store ".to_vec();
                msg.extend_from_slice(&cfg.dir);
                msg.extend_from_slice(b": has ");
                msg.extend_from_slice(got.strip_suffix(b"\n").unwrap_or(&got));
                msg.extend_from_slice(format!(" shards, config says {}", cfg.shards).as_bytes());
                return Err(msg);
            }
            Ok(())
        }
        Err(e) if e.errno() == Some(libc::ENOENT) => {
            // write a temp file and rename it, so a crash never leaves a half-written count
            let mut tmp = path.clone();
            tmp.extend_from_slice(b".tmp");
            let mut f = gofs::create(&tmp).map_err(|e| e.text())?;
            f.write_all(want.as_bytes())
                .map_err(|e| crate::goerr::GoErr::path("write", &tmp, &e).text())?;
            gofs::fsync(&f, &tmp).map_err(|e| e.text())?;
            drop(f);
            gofs::rename(&tmp, &path).map_err(|e| e.text())?;
            gofs::fsync_dir(&cfg.dir).map_err(|e| e.text())
        }
        Err(e) => Err(e.text()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_vectors() {
        // behaviors/ecd-remote.md §Central store layout
        assert_eq!(fnv1a64(b"ci/o/abc"), 0xa431_4d3d_3ac7_6c90);
        assert_eq!(fnv1a64(b"ci/o/abc") % 16, 0);
        assert_eq!(fnv1a64(b"a/k"), 0xe620_ba19_0468_c016);
        assert_eq!(fnv1a64(b"a/k") % 16, 6);
    }

    #[test]
    fn stored_keys_and_the_limit() {
        assert_eq!(stored_key("ci", b"o/x").unwrap(), b"ci/o/x");
        assert!(stored_key("ci", &vec![b'k'; MAX_KEY - 3]).is_some());
        assert!(stored_key("ci", &vec![b'k'; MAX_KEY - 2]).is_none());
    }

    #[test]
    fn budgets_split_per_shard() {
        assert_eq!(share(0, 16), 0);
        assert_eq!(share(160, 16), 10);
        assert_eq!(share(5, 16), 1);
    }
}

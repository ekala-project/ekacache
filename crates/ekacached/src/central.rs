//! The central store: N independent pack stores, one per shard, chosen by key hash
//! (`behaviors/ecd-remote.md` §Central store layout; `implementation/14-ecd-remote.md`
//! §Architecture, §Why the store work is split).
//!
//! Each shard is a whole [`Store`] (`ecd-store.md`) with its own lock, active pack, demoter and
//! budget, so PUTs to different shards run in parallel and a GET waits only for PUTs to its own
//! shard. An entry written under namespace `ns` and wire key `k` is stored under `ns/k`, in shard
//! `FNV-1a-64(ns/k) mod N`. N is fixed when the store is created and recorded in `<dir>/SHARDS`.
//! Records are v1 records (R1); v2 records are R2.

use std::io::Write;

use crate::config::StoreCfg;
use crate::gofs;
use crate::log::Logger;
use crate::store::{MAX_KEY, Stats, Store, StoreConfig, Tier, ValueReader};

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
#[derive(Debug)]
pub struct CentralStore {
    shards: Vec<Store>,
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
        check_shards_file(cfg)?;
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
            shards.push(Store::open(sc).map_err(|e| e.text())?);
        }
        Ok(CentralStore { shards })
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
        read.iter().find_map(|ns| {
            let k = stored_key(ns, key)?;
            self.shard(&k).get(&k)
        })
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

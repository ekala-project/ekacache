//! Budgets, victims, demotion and eviction (`ecd-store.md` §Budgets, victims, demotion and
//! eviction; adopted Q-STORE-7 for the fsyncs, Q-STORE-12 and the unlinks outside the lock
//! (2026-12-31); Q-STORE-8, Q-STORE-10, Q-STORE-13
//! kept).
//!
//! `moveDown` to a slower tier is split into the unlocked copy (`begin`) and the locked switch
//! (`commit`), exactly where `spec/store.qnt` splits `demoteStep` and `demoteCommit`.

use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;

use super::load::{self, HintItem};
use super::{DemoteStep, Inner, Shared};
use crate::goerr::GoErr;
use crate::gofs;

/// A demotion whose files are in place in the next tier, waiting for the switch.
#[derive(Debug)]
pub struct Prepared {
    id: u32,
    from: usize,
    file: File,
    dest: Vec<u8>,
}

impl Prepared {
    /// The pack being demoted.
    pub fn id(&self) -> u32 {
        self.id
    }
}

enum Begun {
    Evicted,
    Copied(Prepared),
}

/// The demoter thread: for each kick, demote until no tier has a victim. Ends when the store
/// drops the sender, after the kicks already queued.
pub(crate) fn demoter(s: &Arc<Shared>, rx: &Receiver<()>) {
    while rx.recv().is_ok() {
        run_loop(s);
    }
}

/// The demoter's inner loop: victim under the lock, move without it; on a failure log
/// `pack %06d: <err>` and stop (the next kick retries).
pub(crate) fn run_loop(s: &Shared) {
    loop {
        let v = {
            let inner = s.write();
            let v = victim(s, &inner);
            s.moving.store(v.is_some(), Ordering::SeqCst);
            v
        };
        let Some(id) = v else {
            break;
        };
        let res = move_down(s, id);
        s.moving.store(false, Ordering::SeqCst);
        if let Err(e) = res {
            log_failure(s, id, &e);
            break;
        }
    }
}

/// One iteration for the manual demoter.
pub(crate) fn step(s: &Shared) -> DemoteStep {
    let v = victim(s, &s.write());
    let Some(id) = v else {
        return DemoteStep::Idle;
    };
    match begin(s, id) {
        Ok(Begun::Evicted) => DemoteStep::Evicted(id),
        Ok(Begun::Copied(p)) => DemoteStep::Copied(p),
        Err(e) => {
            log_failure(s, id, &e);
            DemoteStep::Failed(id)
        }
    }
}

fn log_failure(s: &Shared, id: u32, e: &GoErr) {
    let mut msg = format!("pack {id:06}: ").into_bytes();
    msg.extend_from_slice(&e.text());
    s.log.log(&msg);
}

/// `victim()`: in the first tier that is over its (positive) budget and has a sealed pack other
/// than the active one with no reservations, the pack that sorts first by: stale first, then `used` ascending, then id.
/// Called with the lock held.
pub(crate) fn victim(s: &Shared, inner: &Inner) -> Option<u32> {
    for (t, tier) in s.tiers.iter().enumerate() {
        if tier.budget <= 0 || inner.totals[t] <= tier.budget {
            continue;
        }
        let best = inner
            .packs
            .iter()
            // adopted Q-STORE-16: not a pack still being written or not yet sealed
            .filter(|(id, p)| {
                p.tier == t && Some(**id) != inner.active && p.outstanding == 0 && p.sealed
            })
            .min_by_key(|(id, p)| (!p.stale(), p.used(), **id));
        if let Some((id, _)) = best {
            return Some(*id);
        }
    }
    None
}

/// `moveDown(p)`: evict from the last tier, else demote to the next one.
pub(crate) fn move_down(s: &Shared, id: u32) -> Result<(), GoErr> {
    match begin(s, id)? {
        Begun::Evicted => Ok(()),
        Begun::Copied(p) => {
            commit(s, p);
            Ok(())
        }
    }
}

fn begin(s: &Shared, id: u32) -> Result<Begun, GoErr> {
    let Some((from, used)) = s.read().packs.get(&id).map(|p| (p.tier, p.used())) else {
        return Ok(Begun::Evicted);
    };
    if from + 1 == s.tiers.len() {
        evict(s, from, id);
        return Ok(Begun::Evicted);
    }
    // without the lock: reads keep coming from the old file until the switch
    for ext in ["pack", "hint"] {
        move_file(s, &s.name(from, id, ext), &s.name(from + 1, id, ext))?;
    }
    // adopted Q-STORE-7: the destination entries are durable before the source goes
    gofs::fsync_dir(&s.tiers[from + 1].dir)?;
    let dest = s.name(from + 1, id, "pack");
    let file = gofs::open_rdwr(&dest)?;
    let _ = gofs::set_mtime(&dest, used);
    Ok(Begun::Copied(Prepared {
        id,
        from,
        file,
        dest,
    }))
}

/// Eviction from the last tier. Without the lock, read the keys and block hashes the pack's
/// hint lists: every entry that can still point into a sealed pack is among them. Under the
/// lock, drop those entries that still point into it (older records of these keys are not
/// re-indexed, Q-STORE-8; recipes elsewhere that name its blocks dangle, §Get), then the pack.
/// If the hint did not account for every entry of the pack, walk the index after all
/// (Q-STORE-12). The files go once the lock is released (adopted 2026-12-31).
fn evict(s: &Shared, from: usize, id: u32) {
    let hint = load::hint_file(&s.name(from, id, "hint"));
    let mut inner = s.write();
    // what the log line reports: the live bytes before eviction
    let live = inner.packs.get(&id).map_or(0, |p| p.live);
    for e in load::hint_entries(hint.as_deref().map_or(&[][..], |b| &b[4..])) {
        match e {
            HintItem::Key { key, .. } => {
                if inner.index.get(key).is_some_and(|l| l.pack == id) {
                    inner.unindex(key);
                }
            }
            HintItem::Block(.., hash) => {
                if inner.blocks.get(&hash).is_some_and(|b| b.pack == id) {
                    inner.unindex_block(&hash);
                }
            }
        }
    }
    if inner.packs.get(&id).is_some_and(|p| p.entries > 0) {
        let gone: Vec<Arc<[u8]>> = inner
            .index
            .iter()
            .filter(|(_, l)| l.pack == id)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &gone {
            inner.unindex(k);
        }
        let gone: Vec<super::record::Hash> = inner
            .blocks
            .iter()
            .filter(|(_, b)| b.pack == id)
            .map(|(h, _)| *h)
            .collect();
        for h in &gone {
            inner.unindex_block(h);
        }
    }
    let Some(p) = inner.packs.remove(&id) else {
        return;
    };
    inner.totals[from] -= p.size;
    drop(inner);
    // ADOPTED 2026-12-31 (ecd-store.md §moveDown): unlinked with no lock held; nothing can
    // find the pack any more, and readers keep its descriptor
    let _ = gofs::remove(&s.name(from, id, "pack"));
    let _ = gofs::remove(&s.name(from, id, "hint"));
    s.log.logf(format_args!(
        "evicted pack {id:06} ({} MiB, {} MiB live)",
        p.size >> 20,
        live >> 20
    ));
}

/// The locked switch: the pack now lives in the next tier; the old files go, once the lock is
/// released (adopted 2026-12-31).
pub(crate) fn commit(s: &Shared, prepared: Prepared) {
    let Prepared {
        id,
        from,
        file,
        dest,
    } = prepared;
    let mut inner = s.write();
    let Some(p) = inner.packs.get_mut(&id) else {
        return;
    };
    p.file = Arc::new(file);
    p.tier = from + 1;
    p.path = dest;
    let (size, live) = (p.size, p.live);
    inner.totals[from] -= size;
    inner.totals[from + 1] += size;
    drop(inner);
    // ADOPTED 2026-12-31 (ecd-store.md §moveDown): unlinked with no lock held; the pack
    // already points at its new files
    let _ = gofs::remove(&s.name(from, id, "pack"));
    let _ = gofs::remove(&s.name(from, id, "hint"));
    let mut msg = format!("demoted pack {id:06} to ").into_bytes();
    msg.extend_from_slice(&s.tiers[from + 1].dir);
    msg.extend_from_slice(format!(" ({} MiB, {} MiB live)", size >> 20, live >> 20).as_bytes());
    s.log.log(&msg);
}

/// `moveFile(from, to)`: hard-link, where an existing destination counts as success
/// (Q-STORE-10); else copy to `<to>.tmp` and rename (the source stays until the caller removes
/// it). Adopted Q-STORE-7: the copy is fsynced before the rename.
fn move_file(s: &Shared, from: &[u8], to: &[u8]) -> Result<(), GoErr> {
    if !s.force_copy {
        match gofs::link(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if gofs::is_exist(&e) => return Ok(()),
            Err(_) => {}
        }
    }
    let src = gofs::open(from)?;
    let mut tmp = to.to_vec();
    tmp.extend_from_slice(b".tmp");
    let dst = gofs::create(&tmp)?;
    let (_, res) = gofs::copy_file(&dst, &tmp, 0, &src, from, 0);
    if let Err(e) = res.and_then(|()| gofs::fsync(&dst, &tmp)) {
        drop(dst);
        let _ = gofs::remove(&tmp);
        return Err(e);
    }
    drop(dst);
    gofs::rename(&tmp, to)
}

//! Reused zstd compression contexts for block records (`ecd-store.md` §Pack file format, §Put;
//! B2, adopted 2026-12-05). The contexts change no byte that is stored.
//!
//! `zstd::bulk::compress` creates a context, and the context allocates and initialises its
//! workspace, on every call. Blocks are 2-16 KiB, so for a block that set-up costs as much as
//! the work itself. The store keeps a pool of contexts instead, made and warmed at `OpenStore`:
//! a PUT of a span takes one for its compress step and gives it back after.
//!
//! A reused context gives the same output as a fresh one: `ZSTD_compress2` starts a new session
//! on every call, and the parameters (level 1, the defaults otherwise) are the ones `bulk` sets.

use std::sync::{Mutex, PoisonError};

use zstd::bulk::Compressor;

use super::BLOCK_MAX;

/// The zstd level of block records (`ecd-store.md` §Pack file format).
pub(crate) const BLOCK_LEVEL: i32 = 1;

/// Contexts made at open: one per CPU, at most this many.
const PREFILL_MAX: usize = 16;
/// Contexts kept when given back; more than this are freed.
const KEEP: usize = 64;

pub(crate) struct Pool {
    c: Mutex<Vec<Compressor<'static>>>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pool")
    }
}

impl Pool {
    /// A pool holding warmed contexts, one per CPU (at most [`PREFILL_MAX`]). A context that
    /// cannot be made is left out; [`Pool::compressor`] tries again later.
    pub fn new() -> Pool {
        let n = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(PREFILL_MAX);
        let mut cs = Vec::with_capacity(n);
        // a block's worth of data, so each workspace is sized for the largest block now rather
        // than grown at a PUT
        let sample = vec![0u8; BLOCK_MAX];
        let mut z = Vec::with_capacity(zstd::zstd_safe::compress_bound(BLOCK_MAX));
        for _ in 0..n {
            if let Ok(mut c) = Compressor::new(BLOCK_LEVEL) {
                let _ = c.compress_to_buffer(&sample, &mut z);
                cs.push(c);
            }
        }
        Pool { c: Mutex::new(cs) }
    }

    /// A level-1 compression context from the pool, or a new one when it is empty.
    pub fn compressor(&self) -> Option<Compressor<'static>> {
        let c = self.c.lock().unwrap_or_else(PoisonError::into_inner).pop();
        c.or_else(|| Compressor::new(BLOCK_LEVEL).ok())
    }

    pub fn give_compressor(&self, c: Compressor<'static>) {
        let mut cs = self.c.lock().unwrap_or_else(PoisonError::into_inner);
        if cs.len() < KEEP {
            cs.push(c);
        }
    }
}

/// Compress one block into `out` (cleared first) at level 1; `false` on a zstd error.
pub(crate) fn compress_into(c: &mut Compressor<'static>, raw: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    out.reserve(zstd::zstd_safe::compress_bound(raw.len()));
    c.compress_to_buffer(raw, out).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(n: usize, seed: u64) -> Vec<u8> {
        // compressible: runs of a few symbols
        let mut s = seed;
        (0..n)
            .map(|i| {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                if i % 7 < 4 { b'a' } else { (s >> 59) as u8 }
            })
            .collect()
    }

    #[test]
    fn reused_contexts_match_fresh_ones() {
        let pool = Pool::new();
        let mut c = pool.compressor().unwrap();
        let mut z = Vec::new();
        for (i, n) in [2048, 16_384, 1, 5000, 16_384, 3000, 0, 9999]
            .into_iter()
            .enumerate()
        {
            let v = bytes(n, i as u64);
            assert!(compress_into(&mut c, &v, &mut z));
            assert_eq!(
                z,
                zstd::bulk::compress(&v, BLOCK_LEVEL).unwrap(),
                "size {n}"
            );
            assert_eq!(zstd::bulk::decompress(&z, n).unwrap(), v);
        }
        pool.give_compressor(c);
    }
}

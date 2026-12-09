//! Reused zstd compression contexts for block records (`ecd-store.md` §Pack file format, §Put;
//! B2, adopted 2026-12-05), and the raw-block frame a framed value wraps a raw block in
//! ([`push_raw_frame`]; `ecd-protocol.md` §GET, `ecd-remote.md` §Bodies). The contexts change
//! no byte that is stored.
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

/// The largest zstd block (`ZSTD_BLOCKSIZE_MAX`, 128 KiB).
const ZSTD_BLOCK_MAX: usize = 128 << 10;
/// `Single_Segment_flag` of a zstd `Frame_Header_Descriptor`.
const SINGLE: u8 = 1 << 5;

/// Append to `out` one zstd frame holding `raw` uncompressed: no compression work, so a block
/// stored raw (it did not shrink) can go into a framed value as it is. RFC 8878: the magic, a
/// single-segment frame header with the content size and no checksum or dictionary, then
/// `Raw_Block`s of at most 128 KiB, the last one flagged.
pub(crate) fn push_raw_frame(out: &mut Vec<u8>, raw: &[u8]) {
    let n = raw.len();
    out.reserve(18 + n + 3 * (n / ZSTD_BLOCK_MAX));
    out.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    // Frame_Header_Descriptor: FCS_Field_Size flag in bits 7-6, Single_Segment in bit 5; with
    // Single_Segment set there is no Window_Descriptor and the window is the content size
    match n {
        0..=255 => {
            out.push(SINGLE);
            out.push(n as u8);
        }
        256..=65_791 => {
            out.push((1 << 6) | SINGLE);
            out.extend_from_slice(&((n - 256) as u16).to_le_bytes());
        }
        _ => {
            if let Ok(n) = u32::try_from(n) {
                out.push((2 << 6) | SINGLE);
                out.extend_from_slice(&n.to_le_bytes());
            } else {
                out.push((3 << 6) | SINGLE);
                out.extend_from_slice(&(n as u64).to_le_bytes());
            }
        }
    }
    let mut rest = raw;
    loop {
        let take = rest.len().min(ZSTD_BLOCK_MAX);
        let last = take == rest.len();
        // Block_Header, 3 bytes little-endian: Last_Block in bit 0, Block_Type 0 (Raw) in
        // bits 1-2, Block_Size in bits 3-23
        let h = (u32::from(last)) | ((take as u32) << 3);
        out.extend_from_slice(&h.to_le_bytes()[..3]);
        out.extend_from_slice(&rest[..take]);
        rest = &rest[take..];
        if last {
            break;
        }
    }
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

    #[test]
    fn raw_frames_decode_to_their_bytes() {
        let sizes = [
            0,
            1,
            255,
            256,
            2048,
            16_384,
            65_791,
            65_792,
            ZSTD_BLOCK_MAX,
            ZSTD_BLOCK_MAX + 1,
            3 * ZSTD_BLOCK_MAX + 7,
        ];
        for n in sizes {
            let v = bytes(n, n as u64);
            let mut f = b"prefix".to_vec();
            push_raw_frame(&mut f, &v);
            let frame = &f[6..];
            // one whole frame that says its content size, as libzstd reads it
            assert_eq!(
                zstd::zstd_safe::find_frame_compressed_size(frame).ok(),
                Some(frame.len()),
                "size {n}"
            );
            assert_eq!(
                zstd::zstd_safe::get_frame_content_size(frame).ok(),
                Some(Some(n as u64)),
                "size {n}"
            );
            assert_eq!(zstd::bulk::decompress(frame, n).unwrap(), v, "size {n}");
            assert_eq!(zstd::stream::decode_all(frame).unwrap(), v, "size {n}");
        }
    }
}

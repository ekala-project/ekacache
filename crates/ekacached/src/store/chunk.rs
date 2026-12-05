//! Content-defined chunking for the block-store study (`store::survey`, and later the block
//! store itself). Not yet part of any normative format.
//!
//! A gear rolling hash, as in FastCDC without normalisation: for each byte `b`,
//! `h = (h << 1) + GEAR[b]` (wrapping), so `h`'s top bits depend on the last 64 bytes only. A
//! block ends after byte `i` when it is at least `min` long and the top `bits` bits of `h` are
//! zero, or when it reaches `max`. The hash restarts at each boundary, so an insertion or
//! deletion changes only the blocks around it. The mean block length is about
//! `min + 2^bits`.
//!
//! `GEAR` is 256 values of SplitMix64 from seed 0, so boundaries are fixed for all builds.

/// Block size parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub min: usize,
    /// The number of top hash bits that must be zero: a cut is tried with probability
    /// `2^-bits` per byte past `min`.
    pub bits: u32,
    pub max: usize,
}

impl Params {
    /// Blocks averaging about `avg` bytes (rounded up to a power of two, at least 64):
    /// `min = avg / 2`, a cut probability of `2 / avg` per byte past it, and `max = 4 * avg`.
    pub fn with_average(avg: usize) -> Params {
        let avg = avg.max(64).next_power_of_two();
        let min = avg / 2;
        Params {
            min,
            bits: (avg - min).ilog2(),
            max: 4 * avg,
        }
    }
}

const fn splitmix64(state: u64) -> (u64, u64) {
    let s = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = s;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (s, z ^ (z >> 31))
}

const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut state = 0u64;
    let mut i = 0;
    while i < 256 {
        let (s, v) = splitmix64(state);
        state = s;
        t[i] = v;
        i += 1;
    }
    t
};

/// The length of the first block of `data` (all of it when shorter than a block).
pub fn cut(data: &[u8], p: Params) -> usize {
    let n = data.len().min(p.max);
    if n <= p.min {
        return n;
    }
    let shift = 64 - p.bits;
    let mut h: u64 = 0;
    // the hash of the 64 bytes before `min` decides the first possible cut
    let start = p.min.saturating_sub(64);
    for (i, &b) in data.iter().enumerate().take(n).skip(start) {
        h = (h << 1).wrapping_add(GEAR[b as usize]);
        if i + 1 >= p.min && h >> shift == 0 {
            return i + 1;
        }
    }
    n
}

/// The blocks of `data`, in order; they concatenate to `data`. Empty data has no blocks.
pub fn blocks(data: &[u8], p: Params) -> impl Iterator<Item = &[u8]> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (b, r) = rest.split_at(cut(rest, p));
        rest = r;
        Some(b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                let (ns, v) = splitmix64(s);
                s = ns;
                v as u8
            })
            .collect()
    }

    #[test]
    fn gear_is_fixed() {
        // SplitMix64(0): the first outputs of the reference generator
        assert_eq!(GEAR[0], 0xe220_a839_7b1d_cdaf);
        assert_eq!(GEAR[1], 0x6e78_9e6a_a1b9_65f4);
    }

    #[test]
    fn params() {
        let p = Params::with_average(8192);
        assert_eq!((p.min, p.bits, p.max), (4096, 12, 32768));
        assert_eq!(Params::with_average(5000), Params::with_average(8192));
    }

    #[test]
    fn blocks_cover_the_data_within_bounds() {
        let p = Params::with_average(1024);
        let d = data(200_000, 1);
        let bs: Vec<&[u8]> = blocks(&d, p).collect();
        assert_eq!(bs.concat(), d);
        let (last, rest) = bs.split_last().unwrap();
        assert!(rest.iter().all(|b| b.len() >= p.min && b.len() <= p.max));
        assert!(!last.is_empty() && last.len() <= p.max);
        let mean = d.len() / bs.len();
        assert!((900..1800).contains(&mean), "mean block {mean}");
        assert_eq!(blocks(&[], p).count(), 0);
        assert_eq!(blocks(&d[..100], p).collect::<Vec<_>>(), vec![&d[..100]]);
        // all-zero data never matches (h only grows), so it is cut at max
        let z = vec![0u8; 10_000];
        assert!(blocks(&z, p).all(|b| b.len() == p.max || b.len() == 10_000 % p.max));
    }

    #[test]
    fn an_insertion_changes_only_nearby_blocks() {
        let p = Params::with_average(1024);
        let a = data(100_000, 2);
        let mut b = a.clone();
        b.splice(50_000..50_000, *b"inserted");
        let set: std::collections::HashSet<&[u8]> = blocks(&a, p).collect();
        let bb: Vec<&[u8]> = blocks(&b, p).collect();
        let shared: usize = bb
            .iter()
            .filter(|x| set.contains(*x))
            .map(|x| x.len())
            .sum();
        assert!(
            shared * 100 / b.len() >= 95,
            "shared {shared} of {}",
            b.len()
        );
    }
}

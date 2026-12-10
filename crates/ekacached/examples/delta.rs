//! Measurements behind the delta-compression proposal (`implementation/17-delta-compression.md`
//! §Measurements, phase C0): what a zstd delta against a similar value would store, against
//! whole values and the block store (B2). What it costs is in the `delta/` benchmarks
//! (`benches/store.rs`).
//!
//! ```console
//! $ cargo run --release -p ekacached --example delta -- pairs [<seen dir>...] < pairs.tsv
//! $ cargo run --release -p ekacached --example delta -- sim < families.tsv
//! ```
//!
//! Deltas are `ekacached::store::delta`: one zstd frame of the target compressed with the base
//! as a single-use prefix, long-distance matching on and a window covering both.
//!
//! **pairs** reads `<target>\t<base>` lines (an empty base: none) and prints totals in KiB: raw,
//! zstd-1 and zstd-3 of the targets alone, the block store (4 KiB average blocks, a block not
//! yet seen stored at zstd-1, 32 bytes per block reference, values of at most 2047 bytes
//! inline), and deltas at levels 1 and 3 (zstd alone where there is no base). The files in each
//! `<seen dir>` are put through the block store first, as the store's earlier contents.
//!
//! **sim** replays a series of builds through four store policies. Input lines are
//! `<family hex>\t<path>` (an empty family: none), as the `ekacache` example `families`
//! prints; a `#<name>` line starts a build. Policies:
//!
//! - zstd-1: every distinct value whole;
//! - blocks: B2;
//! - A: a delta against the family's base when it is under 0.8 × the value's zstd-1 size,
//!   else blocks, and the value becomes the family's base;
//! - B: the same, else whole at zstd-1.
//!
//! Values of at most 2047 bytes are inline in every policy and not counted; a value identical
//! to one already stored is free in every policy; values and bases over 128 MiB never delta.
//! It prints a markdown row per build (what it adds, in KiB and as a share of zstd-1) and the
//! total.

#![allow(clippy::cast_precision_loss)] // sizes in KiB and ratios, for reading

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead};

use ekacached::store::chunk::{Params, blocks};
use ekacached::store::delta::{self, DELTA_MAX};

const INLINE_MAX: usize = 2047;
const BLOCK_REF: usize = 32;

fn read(path: &str) -> io::Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))
}

fn encode(target: &[u8], base: &[u8], level: i32) -> io::Result<Vec<u8>> {
    delta::encode(target, base, level).map_err(io::Error::other)
}

fn z1(v: &[u8]) -> io::Result<usize> {
    Ok(zstd::bulk::compress(v, 1)?.len())
}

/// What a value's blocks add to a block store holding `seen`.
fn new_blocks(seen: &mut HashSet<[u8; 32]>, v: &[u8]) -> io::Result<usize> {
    let mut n = 0;
    for b in blocks(v, Params::with_average(4096)) {
        n += BLOCK_REF;
        if seen.insert(*blake3::hash(b).as_bytes()) {
            n += z1(b)?;
        }
    }
    Ok(n)
}

fn kib(n: usize) -> f64 {
    n as f64 / 1024.0
}

fn pairs(seen_dirs: &[String]) -> io::Result<()> {
    let mut seen = HashSet::new();
    for dir in seen_dirs {
        for e in std::fs::read_dir(dir)? {
            let v = std::fs::read(e?.path())?;
            if v.len() > INLINE_MAX {
                new_blocks(&mut seen, &v)?;
            }
        }
    }
    let (mut n, mut based, mut raw, mut a1, mut a3, mut blk, mut d1, mut d3) =
        (0, 0, 0, 0, 0, 0, 0, 0);
    for line in io::stdin().lock().lines() {
        let line = line?;
        let (tp, bp) = line.split_once('\t').unwrap_or((&line, ""));
        let t = read(tp)?;
        n += 1;
        raw += t.len();
        let (t1, t3) = (z1(&t)?, zstd::bulk::compress(&t, 3)?.len());
        a1 += t1;
        a3 += t3;
        blk += if t.len() <= INLINE_MAX {
            t.len()
        } else {
            new_blocks(&mut seen, &t)?
        };
        if bp.is_empty() {
            d1 += t1;
            d3 += t3;
        } else {
            based += 1;
            let b = read(bp)?;
            for (level, sum) in [(1, &mut d1), (3, &mut d3)] {
                let d = encode(&t, &b, level)?;
                if delta::decode(&d, &b, t.len()).ok().as_deref() != Some(&t[..]) {
                    return Err(io::Error::other(format!("{tp}: delta does not round-trip")));
                }
                *sum += d.len();
            }
        }
    }
    println!(
        "values={n} with_base={based} raw={:.0} zstd1={:.0} zstd3={:.0} blocks={:.0} delta1={:.0} delta3={:.0}",
        kib(raw),
        kib(a1),
        kib(a3),
        kib(blk),
        kib(d1),
        kib(d3)
    );
    Ok(())
}

#[derive(Default, Clone, Copy)]
struct Acc {
    values: usize,
    same: usize,
    raw: usize,
    z1: usize,
    blocks: usize,
    a: usize,
    b: usize,
    based: usize,
    kept: usize,
}

impl std::ops::AddAssign for Acc {
    fn add_assign(&mut self, o: Acc) {
        self.values += o.values;
        self.same += o.same;
        self.raw += o.raw;
        self.z1 += o.z1;
        self.blocks += o.blocks;
        self.a += o.a;
        self.b += o.b;
        self.based += o.based;
        self.kept += o.kept;
    }
}

fn row(name: &str, x: &Acc) {
    let pct = |v: usize| {
        if x.z1 > 0 {
            100.0 * v as f64 / x.z1 as f64
        } else {
            0.0
        }
    };
    println!(
        "| {name} | {} ({} identical) | {:.0} | {:.0} | {:.0} ({:.0}%) | {:.0} ({:.0}%) | {:.0} ({:.0}%) | {} / {} |",
        x.values,
        x.same,
        kib(x.raw),
        kib(x.z1),
        kib(x.blocks),
        pct(x.blocks),
        kib(x.a),
        pct(x.a),
        kib(x.b),
        pct(x.b),
        x.based,
        x.kept
    );
}

/// One policy's delta step: the delta's size if it is kept, else `None` (and the value becomes
/// the family's base).
fn try_delta(
    bases: &mut HashMap<String, Vec<u8>>,
    family: &str,
    v: &[u8],
    whole: usize,
    based: &mut usize,
) -> io::Result<Option<usize>> {
    if family.is_empty() || v.len() > DELTA_MAX {
        return Ok(None);
    }
    if let Some(base) = bases.get(family) {
        *based += 1;
        let d = encode(v, base, 1)?;
        if delta::worth_keeping(d.len(), whole) {
            return Ok(Some(d.len()));
        }
    }
    bases.insert(family.to_owned(), v.to_vec());
    Ok(None)
}

fn sim() -> io::Result<()> {
    let mut seen_values = HashSet::new();
    let (mut b2, mut a_blocks) = (HashSet::new(), HashSet::new());
    let (mut a_bases, mut b_bases) = (HashMap::new(), HashMap::new());
    let (mut cur, mut total, mut name) = (Acc::default(), Acc::default(), None::<String>);
    println!(
        "| Build | Values over {INLINE_MAX} B | Raw | zstd-1 | Blocks (B2) | A: delta, else blocks | B: delta, else zstd-1 | With a base / delta kept (B) |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let mut lines: Vec<String> = io::stdin().lock().lines().collect::<io::Result<_>>()?;
    lines.push("#".into());
    for line in lines {
        if let Some(next) = line.strip_prefix('#') {
            if let Some(n) = name.take() {
                row(&n, &cur);
                total += cur;
            }
            cur = Acc::default();
            name = Some(next.to_owned());
            continue;
        }
        let (family, path) = line.split_once('\t').unwrap_or(("", &line));
        let v = read(path)?;
        if v.len() <= INLINE_MAX {
            continue;
        }
        cur.values += 1;
        cur.raw += v.len();
        if !seen_values.insert(*blake3::hash(&v).as_bytes()) {
            cur.same += 1;
            continue;
        }
        let whole = z1(&v)?;
        cur.z1 += whole;
        cur.blocks += new_blocks(&mut b2, &v)?;
        let mut unused = 0;
        cur.a += match try_delta(&mut a_bases, family, &v, whole, &mut unused)? {
            Some(d) => d,
            None => new_blocks(&mut a_blocks, &v)?,
        };
        cur.b += match try_delta(&mut b_bases, family, &v, whole, &mut cur.based)? {
            Some(d) => {
                cur.kept += 1;
                d
            }
            None => whole,
        };
    }
    row("**total**", &total);
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("pairs") => pairs(&args[1..]),
        Some("sim") => sim(),
        _ => {
            eprintln!(
                "usage: delta pairs [<seen dir>...] < pairs.tsv\n       delta sim < families.tsv"
            );
            std::process::exit(2);
        }
    }
}

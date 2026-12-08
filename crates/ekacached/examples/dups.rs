//! How much of a pack store is duplicate values: the measurement behind the content-addressing
//! study. Read-only; safe to run against a live store (as a user who can read its packs).
//!
//! ```console
//! $ cargo run --release -p ekacached --example dups -- [--decoded] [--top N] [--blocks[=SIZES]] [--zstd-level N] [--totals] <dir>...
//! ```
//!
//! Pass every directory of **one** store: a local store's tier directories (by default
//! `~/.cache/ekacache/packs`, plus `$EKACACHED_COLD`), or a central store's `store.dir` (and its
//! `cold_dir`). Pack files are found recursively; each central `shard-NNN` is a store of its own.
//! Values are compared by their stored bytes, which is what ecd could deduplicate without
//! reading them; `--decoded` also compares the bytes ec compressed, which shows whether
//! different zstd builds hide duplicates. `--top N` lists the N most wasteful duplicated values
//! (default 10, with up to three of their keys).
//!
//! `--blocks` also simulates a content-addressed block store: every live value is decoded
//! (implies `--decoded`), split into content-defined blocks (`ekacached::store::chunk`), and the
//! distinct blocks counted, for all values and for `o/` values alone. `SIZES` is a
//! comma-separated list of average block sizes in KiB (default `1,2,4,8,16,32`); each row
//! compares the block store's size (distinct blocks plus recipes) with the values' decoded
//! size and with what the store holds today, uncompressed and with each distinct block
//! compressed (zstd level 1, or `--zstd-level N`; a block that does not shrink counts at its
//! own length). A B2 store's values are read back whole: inline values as stored, recipes
//! joined from their blocks.
//!
//! Packs of the block store (B2) get a report of their own: live keys inline and as recipes,
//! their logical bytes, the distinct blocks with their stored and raw bytes, and what
//! deduplication and compression saved. See `ekacached::store::survey`. `--totals` prints
//! only three of its numbers, in bytes, for scripts: logical, distinct raw blocks, and their
//! stored bytes.

use std::path::PathBuf;
use std::process::ExitCode;

use ekacached::store::survey::{Decoder, Survey};

fn main() -> ExitCode {
    let mut decoded = false;
    let mut top = 10;
    let mut block_sizes: Option<Vec<usize>> = None;
    let mut level = 1;
    let mut totals = false;
    let mut dirs = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--decoded") => decoded = true,
            Some("--top") => match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(n) => top = n,
                None => return usage(),
            },
            Some("--zstd-level") => match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(n) => level = n,
                None => return usage(),
            },
            Some("--totals") => totals = true,
            Some("--blocks") => block_sizes = Some(vec![1, 2, 4, 8, 16, 32]),
            Some(s) if s.starts_with("--blocks=") => {
                match s["--blocks=".len()..]
                    .split(',')
                    .map(str::parse)
                    .collect::<Result<Vec<usize>, _>>()
                {
                    Ok(v) if !v.is_empty() && v.iter().all(|&k| k > 0) => block_sizes = Some(v),
                    _ => return usage(),
                }
            }
            Some("-h" | "--help") => return usage(),
            Some(s) if s.starts_with('-') => return usage(),
            _ => dirs.push(PathBuf::from(a)),
        }
    }
    if dirs.is_empty() {
        return usage();
    }
    let decoded = decoded || block_sizes.is_some();
    let decoder: Option<Decoder> =
        decoded.then(|| -> Decoder { Box::new(ekacache_core::frame::decode) });
    let mut survey = Survey::new(decoder);
    for d in &dirs {
        if let Err(e) = survey.add_dir(d) {
            eprintln!("dups: {}: {e}", d.display());
            return ExitCode::FAILURE;
        }
    }
    if totals {
        let r = survey.block_report();
        println!(
            "{} {} {}",
            r.logical_bytes(),
            r.block_raw_bytes,
            r.block_stored_bytes
        );
        return ExitCode::SUCCESS;
    }
    // the report of packs from before B2, and one of B2 packs
    let old = survey.has_old_packs() || !survey.has_block_packs();
    if old {
        print!("{}", survey.report(top));
    }
    if survey.has_block_packs() {
        print!("{}{}", if old { "\n" } else { "" }, survey.block_report());
    }
    if let Some(sizes) = block_sizes {
        let mut avgs = vec![0];
        avgs.extend(sizes.iter().map(|k| k << 10));
        // zstd per distinct block, as ecd stores it: level 1 is ec's frame without its 4-byte
        // header
        let zstd = move |b: &[u8]| {
            let n = if level == 1 {
                ekacache_core::frame::encode(b)
                    .map_or(b.len(), |f| f.len() - ekacache_core::frame::HEADER)
            } else {
                zstd::bulk::compress(b, level).map_or(b.len(), |c| c.len())
            };
            n.min(b.len())
        };
        match survey.blocks(&avgs, Some(&zstd)) {
            Ok(b) => print!("\n{b}"),
            Err(e) => {
                eprintln!("dups: reading values: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: dups [--decoded] [--top N] [--blocks[=KIB,...]] [--zstd-level N] [--totals] <store dir>..."
    );
    ExitCode::from(2)
}

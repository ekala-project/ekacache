//! How much of a pack store is duplicate values: the measurement behind the content-addressing
//! study. Read-only; safe to run against a live store (as a user who can read its packs).
//!
//! ```console
//! $ cargo run --release -p ekacached --example dups -- [--decoded] [--top N] <dir>...
//! ```
//!
//! Pass every directory of **one** store: a local store's tier directories (by default
//! `~/.cache/ekacache/packs`, plus `$EKACACHED_COLD`), or a central store's `store.dir` (and its
//! `cold_dir`). Pack files are found recursively; each central `shard-NNN` is a store of its own.
//! Values are compared by their stored bytes, which is what ecd could deduplicate without
//! reading them; `--decoded` also compares the bytes ec compressed, which shows whether
//! different zstd builds hide duplicates. `--top N` lists the N most wasteful duplicated values
//! (default 10, with up to three of their keys). See `ekacached::store::survey`.

use std::path::PathBuf;
use std::process::ExitCode;

use ekacached::store::survey::{Decoder, Survey};

fn main() -> ExitCode {
    let mut decoded = false;
    let mut top = 10;
    let mut dirs = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--decoded") => decoded = true,
            Some("--top") => match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(n) => top = n,
                None => return usage(),
            },
            Some("-h" | "--help") => return usage(),
            Some(s) if s.starts_with('-') => return usage(),
            _ => dirs.push(PathBuf::from(a)),
        }
    }
    if dirs.is_empty() {
        return usage();
    }
    let decoder: Option<Decoder> =
        decoded.then(|| -> Decoder { Box::new(ekacache_core::frame::decode) });
    let mut survey = Survey::new(decoder);
    for d in &dirs {
        if let Err(e) = survey.add_dir(d) {
            eprintln!("dups: {}: {e}", d.display());
            return ExitCode::FAILURE;
        }
    }
    print!("{}", survey.report(top));
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!("usage: dups [--decoded] [--top N] <store dir>...");
    ExitCode::from(2)
}

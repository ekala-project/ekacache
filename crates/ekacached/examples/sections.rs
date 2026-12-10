//! Would a block store aware of ELF sections share more? (`implementation/17-delta-compression.md`
//! §Would blocks aware of ELF sections help?, phase C0.)
//!
//! ```console
//! $ cargo run --release -p ekacached --example sections -- [--seen <dir>] <dir>
//! ```
//!
//! Reads every ELF64 little-endian file under `<dir>` in path order and counts the bytes of the
//! sections (non-empty, not `SHT_NOBITS`) whose content is identical to a section seen before:
//! in an earlier file, or in any file under `--seen <dir>` (the store's earlier contents). Prints
//! the total and duplicated bytes, the duplicated bytes at zstd-1, and the eight largest
//! section kinds (`.text`, `.debug`, `.rela.debug`, …, prefixed `compressed` for
//! `SHF_COMPRESSED`). Files that are not ELF64-LE are skipped.

#![allow(clippy::cast_precision_loss)] // sizes in KiB and ratios, for reading

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;

const SHT_NOBITS: u32 = 8;
const SHF_COMPRESSED: u64 = 0x800;

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(d: &[u8], o: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(d.get(o..o + 8)?.try_into().ok()?)).ok()
}

struct Section<'a> {
    name: &'a [u8],
    flags: u64,
    data: &'a [u8],
}

/// The sections of an ELF64-LE file, or `None` if it is not one or is malformed.
fn sections(d: &[u8]) -> Option<Vec<Section<'_>>> {
    if d.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let shoff = u64_at(d, 0x28)?;
    let entsize = usize::from(u16_at(d, 0x3a)?);
    let count = usize::from(u16_at(d, 0x3c)?);
    let strndx = usize::from(u16_at(d, 0x3e)?);
    let header = |i: usize| shoff.checked_add(i.checked_mul(entsize)?);
    let strtab = u64_at(d, header(strndx)? + 0x18)?;
    let mut out = Vec::new();
    for i in 0..count {
        let h = header(i)?;
        let name_off = u32_at(d, h)? as usize;
        let kind = u32_at(d, h + 4)?;
        let flags = u64_at(d, h + 8)? as u64;
        let (off, size) = (u64_at(d, h + 0x18)?, u64_at(d, h + 0x20)?);
        if kind == 0 || kind == SHT_NOBITS || size == 0 {
            continue;
        }
        let name = d.get(strtab.checked_add(name_off)?..)?;
        let name = &name[..name.iter().position(|&c| c == 0)?];
        let data = d.get(off..off.checked_add(size)?)?;
        out.push(Section { name, flags, data });
    }
    Some(out)
}

fn kind(s: &Section) -> String {
    let base = [
        ".rela.debug",
        ".debug",
        ".rela",
        ".text",
        ".rodata",
        ".data",
        ".symtab",
        ".strtab",
        ".eh_frame",
        ".group",
    ]
    .into_iter()
    .find(|p| s.name.starts_with(p.as_bytes()))
    .unwrap_or("other");
    if s.flags & SHF_COMPRESSED != 0 {
        format!("compressed {base}")
    } else {
        base.to_owned()
    }
}

/// Every file under `dir`, recursively, in path order.
fn files(dir: &Path) -> io::Result<Vec<Vec<u8>>> {
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.is_file() {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut paths = Vec::new();
    walk(dir, &mut paths)?;
    paths.sort();
    paths.into_iter().map(std::fs::read).collect()
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (seen_dir, dir) = match args.as_slice() {
        [d] => (None, d),
        [flag, s, d] if flag == "--seen" => (Some(s), d),
        _ => {
            eprintln!("usage: sections [--seen <dir>] <dir>");
            std::process::exit(2);
        }
    };
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    if let Some(s) = seen_dir {
        for f in files(Path::new(s))? {
            for sec in sections(&f).unwrap_or_default() {
                seen.insert(*blake3::hash(sec.data).as_bytes());
            }
        }
    }
    let (mut total, mut dup): (BTreeMap<String, usize>, BTreeMap<String, usize>) =
        (BTreeMap::new(), BTreeMap::new());
    let mut dup_z1 = 0usize;
    for f in files(Path::new(dir))? {
        for sec in sections(&f).unwrap_or_default() {
            let k = kind(&sec);
            *total.entry(k.clone()).or_default() += sec.data.len();
            if !seen.insert(*blake3::hash(sec.data).as_bytes()) {
                *dup.entry(k).or_default() += sec.data.len();
                dup_z1 += zstd::bulk::compress(sec.data, 1)?.len();
            }
        }
    }
    let kib = |n: usize| n as f64 / 1024.0;
    let (t, d): (usize, usize) = (total.values().sum(), dup.values().sum());
    println!(
        "all sections {:.0} KiB, duplicated {:.0} KiB ({:.0}%), those at zstd-1 {:.0} KiB",
        kib(t),
        kib(d),
        100.0 * d as f64 / t.max(1) as f64,
        kib(dup_z1)
    );
    let mut kinds: Vec<_> = total.iter().collect();
    kinds.sort_by(|a, b| b.1.cmp(a.1));
    for (k, n) in kinds.into_iter().take(8) {
        println!(
            "  {k:24} {:8.0} KiB, duplicated {:7.0} KiB",
            kib(*n),
            kib(dup.get(k).copied().unwrap_or(0))
        );
    }
    Ok(())
}

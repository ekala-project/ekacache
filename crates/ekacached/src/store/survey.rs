//! Offline survey of the duplicate values in a pack store, for the study of content addressing.
//! Read-only and not part of the daemon: `examples/dups.rs` is its command line.
//!
//! It reads both pack formats, telling them apart by a pack's first magic, with the central
//! layout of `ecd-remote.md` §Central store layout:
//!
//! - **Before B2** (records `EKR1`/`EKRD`, the layout of the value records of `ecd-store.md`
//!   §Pack file format). Every record of every pack is scanned, with the acceptance rules of
//!   §load for an unsealed pack: a record whose CRC does not match is skipped, and the scan of a
//!   pack stops at the first bytes that are not a plausible record. Of the records of one key the
//!   later one wins (pack id, then offset), as in `load`. The live values are then grouped by a
//!   BLAKE3 hash of their stored bytes (what ecd receives: ec's length-prefixed zstd frame), and
//!   optionally of their decoded bytes ([`Survey::report`]).
//! - **B2** (`ecd-store.md` §Pack file format: `EKV1` value records, `EKS1` spans holding `EKB1`
//!   blocks and an `EKC1` recipe, dead `EKVD`/`EKSD` stepped over), scanned as §load scans an
//!   unsealed pack: a span whose items stop parsing is left at that item (torn), and the scan of
//!   a pack stops at the first bytes that are not a plausible record or span. Of the value and
//!   recipe records of one key the later one wins, as above. The report
//!   ([`Survey::block_report`]) gives the logical bytes (inline values plus each recipe's total
//!   `T`), the distinct blocks by hash (a hash recorded again, in another span or pack, is a
//!   recopy: §Put, §moveDown), their stored and raw bytes, and so what deduplication and
//!   compression each saved. A store holds packs of one format, since B2 removes the old ones at
//!   load (§Old packs), but a directory with both is reported in two parts.
//!
//! Differences from what a running daemon would index, all small: hint files are not read, so a
//! record with a bad CRC in a sealed pack is not counted (the daemon indexes it and fails the
//! GET); purge rules (`PURGES`) are not applied; in a pack being written, records after a
//! reserved range whose value has not landed yet are not read (they are counted as the tail);
//! and every block present counts, where the daemon's block index keeps one location per hash.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::chunk::{Params, blocks};
use super::record::{
    BLOCK_HEADER, Head, MAGIC, MAGIC_BLOCK, MAGIC_DEAD, MAGIC_OLD, MAGIC_RECIPE, MAGIC_SPAN,
    MAGIC_SPAN_DEAD, REC_HEADER, SPAN_HEADER, parse_block_header, parse_record_header,
    parse_span_header,
};
use super::{BLOCK_MAX, INLINE_MAX, MAX_KEY, MAX_VALUE};
use crate::crc32c::Crc;

/// One record whose CRC matched.
pub struct Record<'a> {
    /// Offset of the record (its magic) in the pack.
    pub off: u64,
    pub time: i64,
    pub writer: &'a [u8],
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// What the scan of one pack found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PackScan {
    /// Records whose CRC matched.
    pub records: u64,
    pub dead: u64,
    pub bad_crc: u64,
    /// Where the scan stopped; `size - end` bytes were not read.
    pub end: u64,
    pub size: u64,
}

/// Scan one pack file from the start, calling `f` for each record whose CRC matches.
pub fn scan_pack(path: &Path, mut f: impl FnMut(Record<'_>)) -> io::Result<PackScan> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut r = BufReader::with_capacity(1 << 20, file);
    let mut out = PackScan {
        size,
        ..PackScan::default()
    };
    let mut buf = Vec::new();
    let mut off = 0u64;
    loop {
        let mut hdr = [0u8; REC_HEADER];
        if size - off < REC_HEADER as u64 || r.read_exact(&mut hdr).is_err() {
            break;
        }
        let h = parse_record_header(&hdr);
        let end = off + h.rec_len();
        if !MAGIC_OLD.contains(&h.magic)
            || h.klen == 0
            || h.klen as usize > MAX_KEY
            || i64::from(h.vlen) > MAX_VALUE
            || end > size
        {
            break;
        }
        let rest = (end - off) as usize - REC_HEADER;
        buf.resize(rest, 0);
        if r.read_exact(&mut buf).is_err() {
            break;
        }
        if h.magic == MAGIC_OLD[1] {
            out.dead += 1;
        } else if Crc::new().update(&hdr[8..]).update(&buf).finish() == h.crc {
            out.records += 1;
            let (writer, rest) = buf.split_at(usize::from(h.wlen));
            let (key, value) = rest.split_at(h.klen as usize);
            f(Record {
                off,
                time: h.time,
                writer,
                key,
                value,
            });
        } else {
            out.bad_crc += 1;
        }
        off = end;
    }
    out.end = off;
    Ok(out)
}

/// A record or block of a B2 pack whose CRC matched.
pub enum Item<'a> {
    /// An `EKV1` value record at `off`: its value is `len` bytes at `voff`.
    Value {
        off: u64,
        voff: u64,
        key: &'a [u8],
        len: u64,
    },
    /// An `EKC1` recipe: the value's total length `T` and its hashes (32 bytes each).
    Recipe {
        off: u64,
        key: &'a [u8],
        total: u64,
        hashes: &'a [u8],
    },
    /// An `EKB1` block record at `off`: stored length `s`, raw length `r`, flags (bit 0 zstd).
    Block {
        off: u64,
        hash: &'a [u8; 32],
        s: u32,
        r: u32,
        flags: u8,
    },
}

/// What the scan of one B2 pack found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlockPackScan {
    pub values: u64,
    pub recipes: u64,
    pub blocks: u64,
    pub dead_values: u64,
    pub dead_spans: u64,
    /// Spans whose items stopped parsing before the span's end (a write cut off).
    pub torn_spans: u64,
    pub bad_crc: u64,
    /// Where the scan stopped; `size - end` bytes were not read.
    pub end: u64,
    pub size: u64,
}

/// Whether a pack's first magic is one B2 writes (`ecd-store.md` §Pack file format).
fn is_block_pack(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    File::open(path)
        .and_then(|f| f.read_exact_at(&mut magic, 0))
        .is_ok()
        && [MAGIC, MAGIC_DEAD, MAGIC_SPAN, MAGIC_SPAN_DEAD].contains(&magic)
}

/// Scan one B2 pack from the start as `ecd-store.md` §load scans an unsealed pack, calling `f`
/// for each value record, recipe and block whose CRC matches.
pub fn scan_block_pack(path: &Path, mut f: impl FnMut(Item<'_>)) -> io::Result<BlockPackScan> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut out = BlockPackScan {
        size,
        ..BlockPackScan::default()
    };
    let mut buf = Vec::new();
    let mut off = 0u64;
    loop {
        let mut magic = [0u8; 4];
        if size - off < SPAN_HEADER as u64 || file.read_exact_at(&mut magic, off).is_err() {
            break;
        }
        if magic == MAGIC || magic == MAGIC_DEAD {
            let mut hdr = [0u8; REC_HEADER];
            if size - off < REC_HEADER as u64 || file.read_exact_at(&mut hdr, off).is_err() {
                break;
            }
            let h = parse_record_header(&hdr);
            let end = off + h.rec_len();
            if h.klen == 0
                || h.klen as usize > MAX_KEY
                || i64::from(h.vlen) > INLINE_MAX
                || end > size
            {
                break;
            }
            if magic == MAGIC_DEAD {
                out.dead_values += 1;
            } else {
                match read_checked(&file, off, &hdr, &h, &mut buf) {
                    None => break,
                    Some(false) => out.bad_crc += 1,
                    Some(true) => {
                        out.values += 1;
                        let w = usize::from(h.wlen);
                        f(Item::Value {
                            off,
                            voff: off + (REC_HEADER + w) as u64 + u64::from(h.klen),
                            key: &buf[w..w + h.klen as usize],
                            len: u64::from(h.vlen),
                        });
                    }
                }
            }
            off = end;
        } else if magic == MAGIC_SPAN || magic == MAGIC_SPAN_DEAD {
            let mut hdr = [0u8; SPAN_HEADER];
            if file.read_exact_at(&mut hdr, off).is_err() {
                break;
            }
            let Some((_, len)) = parse_span_header(&hdr) else {
                break;
            };
            if len > 1 << 32 || off + SPAN_HEADER as u64 + len > size {
                break;
            }
            let end = off + SPAN_HEADER as u64 + len;
            if magic == MAGIC_SPAN_DEAD {
                out.dead_spans += 1;
            } else {
                scan_span(
                    &file,
                    off + SPAN_HEADER as u64,
                    end,
                    &mut buf,
                    &mut out,
                    &mut f,
                );
            }
            off = end;
        } else {
            break;
        }
    }
    out.end = off;
    Ok(out)
}

/// The items of one span (§load `scanSpan`), stopping at the first that cannot be parsed.
fn scan_span(
    file: &File,
    mut at: u64,
    end: u64,
    buf: &mut Vec<u8>,
    out: &mut BlockPackScan,
    visit: &mut impl FnMut(Item<'_>),
) {
    while at < end {
        let mut magic = [0u8; 4];
        if file.read_exact_at(&mut magic, at).is_err() {
            break;
        }
        if magic == MAGIC_BLOCK && at + BLOCK_HEADER as u64 <= end {
            let mut hdr = [0u8; BLOCK_HEADER];
            if file.read_exact_at(&mut hdr, at).is_err() {
                break;
            }
            let head = parse_block_header(&hdr);
            let rec_end = at + BLOCK_HEADER as u64 + u64::from(head.s);
            if !head.plausible(BLOCK_MAX as u32) || rec_end > end {
                break;
            }
            buf.resize(head.s as usize, 0);
            if file.read_exact_at(buf, at + BLOCK_HEADER as u64).is_err() {
                break;
            }
            if Crc::new().update(&hdr[8..]).update(buf).finish() == head.crc {
                out.blocks += 1;
                visit(Item::Block {
                    off: at,
                    hash: &head.hash,
                    s: head.s,
                    r: head.r,
                    flags: head.flags,
                });
            } else {
                out.bad_crc += 1;
            }
            at = rec_end;
        } else if magic == MAGIC_RECIPE && at + REC_HEADER as u64 <= end {
            let mut hdr = [0u8; REC_HEADER];
            if file.read_exact_at(&mut hdr, at).is_err() {
                break;
            }
            let head = parse_record_header(&hdr);
            if head.klen == 0
                || head.klen as usize > MAX_KEY
                || head.vlen < 40
                || !(head.vlen - 8).is_multiple_of(32)
                || at + head.rec_len() > end
            {
                break;
            }
            match read_checked(file, at, &hdr, &head, buf) {
                None => break,
                Some(false) => out.bad_crc += 1,
                Some(true) => {
                    out.recipes += 1;
                    let wlen = usize::from(head.wlen);
                    let kend = wlen + head.klen as usize;
                    let mut total = [0u8; 8];
                    total.copy_from_slice(&buf[kend..kend + 8]);
                    visit(Item::Recipe {
                        off: at,
                        key: &buf[wlen..kend],
                        total: u64::from_le_bytes(total),
                        hashes: &buf[kend + 8..],
                    });
                }
            }
            at += head.rec_len();
        } else {
            break;
        }
    }
    if at < end {
        out.torn_spans += 1;
    }
}

/// Read the rest of the value or recipe record at `off` (writer, key, body) into `buf` and
/// check its CRC. `None` on an I/O error.
fn read_checked(
    file: &File,
    off: u64,
    hdr: &[u8; REC_HEADER],
    h: &Head,
    buf: &mut Vec<u8>,
) -> Option<bool> {
    buf.resize(usize::try_from(h.rec_len()).ok()? - REC_HEADER, 0);
    file.read_exact_at(buf, off + REC_HEADER as u64).ok()?;
    Some(Crc::new().update(&hdr[8..]).update(buf).finish() == h.crc)
}

type Hash = [u8; 16];
/// A live entry's key: its store (a central shard, or the local store) and the stored key.
type LiveKey = (u16, Box<[u8]>);

fn hash(b: &[u8]) -> Hash {
    let mut h = [0u8; 16];
    h.copy_from_slice(&blake3::hash(b).as_bytes()[..16]);
    h
}

/// A decoder for `--decoded`: stored bytes to the client's bytes, `None` if they do not decode.
pub type Decoder = Box<dyn Fn(&[u8]) -> Option<Vec<u8>>>;

struct Live {
    pack: u32,
    off: u64,
    /// Offset of the value in the pack.
    voff: u64,
    time: i64,
    len: u32,
    hash: Hash,
    /// The hash of the decoded value; that of the stored bytes when it does not decode.
    decoded: Hash,
}

/// The survey of one store: its tier directories, or a central store's directory (every
/// `shard-NNN` below it is a store of its own, and a cold tier's `shard-NNN` joins the hot one
/// of the same name).
pub struct Survey {
    decoder: Option<Decoder>,
    groups: Vec<Vec<u8>>,
    packs: HashMap<(u16, u32), PathBuf>,
    live: HashMap<LiveKey, Live>,
    pub pack_files: u64,
    /// Pack files whose id another tier already had (a leftover of an interrupted demotion,
    /// which the daemon deletes) or that could not be read.
    pub skipped_packs: u64,
    pub disk_bytes: u64,
    pub records: u64,
    pub dead: u64,
    pub bad_crc: u64,
    pub superseded: u64,
    pub superseded_bytes: u64,
    pub tail_bytes: u64,
    pub tail_packs: u64,
    b2: BlockSide,
}

/// A live key of a B2 store: its record's place, its value's length and (inline) place, and a
/// recipe's hashes.
struct BlockLive {
    pack: u32,
    off: u64,
    voff: u64,
    len: u64,
    hashes: Option<Vec<[u8; 32]>>,
}

/// One distinct block of a B2 store: its lengths, and the record a scan found it in.
struct BlockAt {
    s: u32,
    r: u32,
    flags: u8,
    pack: (u16, u32),
    off: u64,
}

/// What the B2 packs hold: live keys, every distinct block, and the scan counters.
#[derive(Default)]
struct BlockSide {
    live: HashMap<LiveKey, BlockLive>,
    blocks: HashMap<[u8; 32], BlockAt>,
    counts: BlockCounts,
}

impl Survey {
    pub fn new(decoder: Option<Decoder>) -> Survey {
        Survey {
            decoder,
            groups: Vec::new(),
            packs: HashMap::new(),
            live: HashMap::new(),
            b2: BlockSide::default(),
            pack_files: 0,
            skipped_packs: 0,
            disk_bytes: 0,
            records: 0,
            dead: 0,
            bad_crc: 0,
            superseded: 0,
            superseded_bytes: 0,
            tail_bytes: 0,
            tail_packs: 0,
        }
    }

    /// Add every `<digits>.pack` file under `root` (recursively), in path order.
    pub fn add_dir(&mut self, root: &Path) -> io::Result<()> {
        let mut found = Vec::new();
        walk(root, &mut found)?;
        found.sort();
        for path in found {
            self.add_pack(&path);
        }
        Ok(())
    }

    fn group(&mut self, path: &Path) -> u16 {
        let dir = path
            .parent()
            .and_then(Path::file_name)
            .map(std::ffi::OsStr::as_encoded_bytes)
            .unwrap_or_default();
        let name = match dir.strip_prefix(b"shard-") {
            Some(d) if !d.is_empty() && d.iter().all(u8::is_ascii_digit) => dir.to_vec(),
            _ => Vec::new(),
        };
        if let Some(i) = self.groups.iter().position(|g| *g == name) {
            return i as u16;
        }
        self.groups.push(name);
        (self.groups.len() - 1) as u16
    }

    fn add_pack(&mut self, path: &Path) {
        let Some(id) = pack_id(path) else { return };
        let g = self.group(path);
        let b2 = is_block_pack(path);
        if b2 {
            self.b2.counts.pack_files += 1;
        } else {
            self.pack_files += 1;
        }
        if self.packs.contains_key(&(g, id)) {
            if b2 {
                self.b2.counts.skipped_packs += 1;
            } else {
                self.skipped_packs += 1;
            }
            return;
        }
        self.packs.insert((g, id), path.to_path_buf());
        if b2 {
            self.add_block_pack(path, g, id);
            return;
        }
        let Survey {
            decoder,
            live,
            superseded,
            superseded_bytes,
            ..
        } = self;
        let scan = scan_pack(path, |r| {
            let stored = hash(r.value);
            let decoded = decoder
                .as_ref()
                .and_then(|d| d(r.value))
                .map_or(stored, |v| hash(&v));
            let new = Live {
                pack: id,
                off: r.off,
                voff: r.off + (REC_HEADER + r.writer.len() + r.key.len()) as u64,
                time: r.time,
                len: r.value.len() as u32,
                hash: stored,
                decoded,
            };
            match live.get_mut(&(g, r.key.into())) {
                Some(old) if (old.pack, old.off) > (id, r.off) => {
                    *superseded += 1;
                    *superseded_bytes += u64::from(new.len);
                }
                Some(old) => {
                    *superseded += 1;
                    *superseded_bytes += u64::from(old.len);
                    *old = new;
                }
                None => {
                    live.insert((g, r.key.into()), new);
                }
            }
        });
        match scan {
            Ok(s) => {
                self.disk_bytes += s.size;
                self.records += s.records;
                self.dead += s.dead;
                self.bad_crc += s.bad_crc;
                if s.end < s.size {
                    self.tail_packs += 1;
                    self.tail_bytes += s.size - s.end;
                }
            }
            Err(_) => self.skipped_packs += 1,
        }
    }

    fn add_block_pack(&mut self, path: &Path, g: u16, id: u32) {
        let BlockSide {
            live,
            blocks,
            counts,
        } = &mut self.b2;
        let scan = scan_block_pack(path, |item| {
            let (off, voff, key, len, hashes) = match item {
                Item::Block {
                    off,
                    hash,
                    s,
                    r,
                    flags,
                } => {
                    let at = BlockAt {
                        s,
                        r,
                        flags,
                        pack: (g, id),
                        off,
                    };
                    if blocks.insert(*hash, at).is_some() {
                        counts.recopied += 1;
                        counts.recopied_bytes += u64::from(s);
                    }
                    return;
                }
                Item::Value {
                    off,
                    voff,
                    key,
                    len,
                } => (off, voff, key, len, None),
                Item::Recipe {
                    off,
                    key,
                    total,
                    hashes,
                } => {
                    let hs = hashes
                        .chunks_exact(32)
                        .map(|c| {
                            let mut h = [0u8; 32];
                            h.copy_from_slice(c);
                            h
                        })
                        .collect();
                    (off, 0, key, total, Some(hs))
                }
            };
            let new = BlockLive {
                pack: id,
                off,
                voff,
                len,
                hashes,
            };
            match live.get_mut(&(g, key.into())) {
                Some(old) if (old.pack, old.off) > (id, off) => {
                    counts.superseded += 1;
                    counts.superseded_bytes += new.len;
                }
                Some(old) => {
                    counts.superseded += 1;
                    counts.superseded_bytes += old.len;
                    *old = new;
                }
                None => {
                    live.insert((g, key.into()), new);
                }
            }
        });
        match scan {
            Ok(s) => {
                counts.disk_bytes += s.size;
                counts.values += s.values;
                counts.recipes += s.recipes;
                counts.blocks += s.blocks;
                counts.dead_values += s.dead_values;
                counts.dead_spans += s.dead_spans;
                counts.torn_spans += s.torn_spans;
                counts.bad_crc += s.bad_crc;
                if s.end < s.size {
                    counts.tail_packs += 1;
                    counts.tail_bytes += s.size - s.end;
                }
            }
            Err(_) => counts.skipped_packs += 1,
        }
    }

    /// Whether any B2 pack was found.
    pub fn has_block_packs(&self) -> bool {
        self.b2.counts.pack_files > 0
    }

    /// Whether any non-empty pack of the format from before B2 was found (an empty pack, such
    /// as a B2 store's new active one, has no magic to tell; it counts with the old ones).
    pub fn has_old_packs(&self) -> bool {
        self.disk_bytes > 0
    }

    /// Summarise the B2 packs.
    pub fn block_report(&self) -> BlockStoreReport {
        let b = &self.b2;
        let mut rep = BlockStoreReport {
            counts: b.counts.clone(),
            live_keys: b.live.len() as u64,
            distinct_blocks: b.blocks.len() as u64,
            ..BlockStoreReport::default()
        };
        for at in b.blocks.values() {
            rep.block_stored_bytes += u64::from(at.s);
            rep.block_raw_bytes += u64::from(at.r);
        }
        let mut referenced: HashSet<&[u8; 32]> = HashSet::new();
        let mut classes: Vec<BlockClassRow> = Vec::new();
        for ((g, key), l) in &b.live {
            let central = !self.groups[*g as usize].is_empty();
            let name = class(key, central);
            let ci = classes
                .iter()
                .position(|r| r.name == name)
                .unwrap_or_else(|| {
                    classes.push(BlockClassRow {
                        name: name.to_owned(),
                        ..BlockClassRow::default()
                    });
                    classes.len() - 1
                });
            let row = &mut classes[ci];
            row.bytes += l.len;
            match &l.hashes {
                None => {
                    rep.inline_keys += 1;
                    rep.inline_bytes += l.len;
                    row.inline += 1;
                }
                Some(hs) => {
                    rep.recipe_keys += 1;
                    rep.recipe_bytes += l.len;
                    rep.refs += hs.len() as u64;
                    row.recipes += 1;
                    if hs.iter().any(|h| !b.blocks.contains_key(h)) {
                        rep.dangling += 1;
                    }
                    referenced.extend(hs.iter());
                }
            }
        }
        for h in referenced {
            if let Some(at) = b.blocks.get(h) {
                rep.referenced_blocks += 1;
                rep.referenced_stored_bytes += u64::from(at.s);
                rep.referenced_raw_bytes += u64::from(at.r);
            }
        }
        classes.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.name.cmp(&b.name)));
        rep.classes = classes;
        rep
    }

    /// Group the live values and summarise; `top` is how many of the most wasteful duplicated
    /// values to list.
    pub fn report(&self, top: usize) -> Report {
        struct Group {
            first: (i64, u16, u32, u64),
            copies: u64,
            len: u32,
        }
        let mut groups: HashMap<Hash, Group> = HashMap::new();
        let mut decoded: HashMap<Hash, u32> = HashMap::new();
        let mut per_ns: HashSet<(&[u8], Hash)> = HashSet::new();
        let mut rep = Report {
            live_keys: self.live.len() as u64,
            ..Report::default()
        };
        let mut ns_unique_bytes = 0u64;
        let mut namespaces: HashSet<&[u8]> = HashSet::new();
        for ((g, key), l) in &self.live {
            rep.live_bytes += u64::from(l.len);
            let at = (l.time, *g, l.pack, l.off);
            let e = groups.entry(l.hash).or_insert(Group {
                first: at,
                copies: 0,
                len: l.len,
            });
            e.copies += 1;
            e.first = e.first.min(at);
            decoded.entry(l.decoded).or_insert(l.len);
            let ns = namespace(key, !self.groups[*g as usize].is_empty());
            namespaces.insert(ns);
            if per_ns.insert((ns, l.hash)) {
                ns_unique_bytes += u64::from(l.len);
            }
        }
        rep.unique_values = groups.len() as u64;
        rep.unique_bytes = groups.values().map(|g| u64::from(g.len)).sum();
        rep.namespaces = namespaces.len() as u64;
        rep.per_namespace_dup_bytes = rep.live_bytes - ns_unique_bytes;
        if self.decoder.is_some() {
            rep.decoded_unique_values = Some(decoded.len() as u64);
            rep.decoded_unique_bytes = Some(decoded.values().map(|l| u64::from(*l)).sum());
        }

        let mut worst: Vec<(&Hash, &Group)> = groups.iter().filter(|(_, g)| g.copies > 1).collect();
        worst.sort_by_key(|(h, g)| (std::cmp::Reverse((g.copies - 1) * u64::from(g.len)), **h));
        worst.truncate(top);
        let mut examples: HashMap<Hash, Vec<Vec<u8>>> =
            worst.iter().map(|(h, _)| (**h, Vec::new())).collect();

        let mut classes: Vec<Row> = Vec::new();
        let mut sizes: Vec<Row> = SIZE_BUCKETS
            .iter()
            .map(|(name, _)| Row {
                name: (*name).to_owned(),
                ..Row::default()
            })
            .collect();
        for ((g, key), l) in &self.live {
            let central = !self.groups[*g as usize].is_empty();
            let name = class(key, central);
            let ci = classes
                .iter()
                .position(|r| r.name == name)
                .unwrap_or_else(|| {
                    classes.push(Row {
                        name: name.to_owned(),
                        ..Row::default()
                    });
                    classes.len() - 1
                });
            let si = SIZE_BUCKETS
                .iter()
                .position(|(_, max)| u64::from(l.len) < *max)
                .unwrap_or(SIZE_BUCKETS.len() - 1);
            let grp = &groups[&l.hash];
            let dup = grp.first != (l.time, *g, l.pack, l.off);
            for row in [&mut classes[ci], &mut sizes[si]] {
                row.values += 1;
                row.bytes += u64::from(l.len);
                if dup {
                    row.dup_values += 1;
                    row.dup_bytes += u64::from(l.len);
                }
            }
            if let Some(ex) = examples.get_mut(&l.hash)
                && ex.len() < 3
            {
                ex.push(key.to_vec());
            }
        }
        classes.sort_by(|a, b| b.dup_bytes.cmp(&a.dup_bytes).then(a.name.cmp(&b.name)));
        rep.classes = classes;
        rep.sizes = sizes;
        rep.top = worst
            .iter()
            .map(|(h, g)| Top {
                copies: g.copies,
                len: g.len,
                keys: examples.remove(*h).unwrap_or_default(),
            })
            .collect();
        rep.survey = SurveyCounts {
            pack_files: self.pack_files,
            skipped_packs: self.skipped_packs,
            disk_bytes: self.disk_bytes,
            records: self.records,
            dead: self.dead,
            bad_crc: self.bad_crc,
            superseded: self.superseded,
            superseded_bytes: self.superseded_bytes,
            tail_bytes: self.tail_bytes,
            tail_packs: self.tail_packs,
        };
        rep
    }
}

impl Survey {
    /// Simulate a block store over the live values: each value (decoded, with a decoder) is
    /// split into content-defined blocks of each average size in `avgs` (0 = whole values),
    /// and the distinct blocks counted, for all values and for `o/` values alone. With a
    /// `compressor` (bytes to compressed length), each distinct block's compressed size is
    /// counted too. Reads every live value again. A B2 store's values are read whole (a
    /// recipe's blocks decompressed and joined; a dangling recipe is left out), and their
    /// bytes "today" are their raw length.
    pub fn blocks(
        &self,
        avgs: &[usize],
        compressor: Option<&Compressor>,
    ) -> io::Result<BlockReport> {
        let mut order: Vec<_> = self.live.iter().collect();
        order.sort_by_key(|((g, _), l)| (*g, l.pack, l.voff));
        let mut scopes: [Scope; 2] = [Scope::new("all", avgs), Scope::new("o", avgs)];
        let mut file: Option<((u16, u32), File)> = None;
        let mut buf = Vec::new();
        for ((g, key), l) in order {
            let at = (*g, l.pack);
            if file.as_ref().is_none_or(|(k, _)| *k != at) {
                file = Some((at, File::open(&self.packs[&at])?));
            }
            let Some((_, f)) = file.as_ref() else {
                continue;
            };
            buf.resize(l.len as usize, 0);
            f.read_exact_at(&mut buf, l.voff)?;
            let decoded = self.decoder.as_ref().and_then(|d| d(&buf));
            let raw = decoded.as_deref().unwrap_or(&buf);
            let central = !self.groups[*g as usize].is_empty();
            let n = if class(key, central) == "o" { 2 } else { 1 };
            for sc in &mut scopes[..n] {
                sc.add(raw, u64::from(l.len), compressor);
            }
        }
        // B2 values: inline ones as stored, recipes put back together from their blocks
        let mut order: Vec<_> = self.b2.live.iter().collect();
        order.sort_by_key(|((g, _), l)| (*g, l.pack, l.off));
        let mut files: HashMap<(u16, u32), File> = HashMap::new();
        let mut value = Vec::new();
        for ((g, key), l) in order {
            value.clear();
            match &l.hashes {
                None => {
                    let f = open_cached(&mut files, &self.packs, (*g, l.pack))?;
                    buf.resize(l.len as usize, 0);
                    f.read_exact_at(&mut buf, l.voff)?;
                    value.extend_from_slice(&buf);
                }
                Some(hs) => {
                    let mut whole = true;
                    for h in hs {
                        let Some(at) = self.b2.blocks.get(h) else {
                            whole = false;
                            break;
                        };
                        let f = open_cached(&mut files, &self.packs, at.pack)?;
                        buf.resize(at.s as usize, 0);
                        f.read_exact_at(&mut buf, at.off + BLOCK_HEADER as u64)?;
                        if at.flags & 1 == 0 {
                            value.extend_from_slice(&buf);
                        } else {
                            let raw = zstd::bulk::decompress(&buf, at.r as usize)?;
                            value.extend_from_slice(&raw);
                        }
                    }
                    // a dangling recipe has no value to simulate
                    if !whole {
                        continue;
                    }
                }
            }
            let central = !self.groups[*g as usize].is_empty();
            let n = if class(key, central) == "o" { 2 } else { 1 };
            for sc in &mut scopes[..n] {
                sc.add(&value, value.len() as u64, compressor);
            }
        }
        let [all, objects] = scopes;
        Ok(BlockReport {
            decoded: self.decoder.is_some(),
            compressed: compressor.is_some(),
            all: all.rows,
            objects: objects.rows,
        })
    }
}

/// The pack file `at`, opened once.
fn open_cached<'a>(
    files: &'a mut HashMap<(u16, u32), File>,
    packs: &HashMap<(u16, u32), PathBuf>,
    at: (u16, u32),
) -> io::Result<&'a File> {
    match files.entry(at) {
        Entry::Occupied(e) => Ok(e.into_mut()),
        Entry::Vacant(e) => {
            let path = packs
                .get(&at)
                .ok_or_else(|| io::Error::other("block in an unknown pack"))?;
            Ok(e.insert(File::open(path)?))
        }
    }
}

struct Scope {
    rows: Vec<BlockRow>,
    seen: Vec<HashSet<Hash>>,
}

impl Scope {
    fn new(name: &str, avgs: &[usize]) -> Scope {
        Scope {
            rows: avgs
                .iter()
                .map(|&avg| BlockRow {
                    scope: name.to_owned(),
                    avg: if avg == 0 {
                        0
                    } else {
                        Params::with_average(avg).min * 2
                    },
                    ..BlockRow::default()
                })
                .collect(),
            seen: avgs.iter().map(|_| HashSet::new()).collect(),
        }
    }

    fn add(&mut self, raw: &[u8], stored: u64, compressor: Option<&Compressor>) {
        for (row, seen) in self.rows.iter_mut().zip(&mut self.seen) {
            row.values += 1;
            row.raw_bytes += raw.len() as u64;
            row.today_bytes += stored;
            let mut one = |b: &[u8]| {
                row.refs += 1;
                if seen.insert(hash(b)) {
                    row.distinct += 1;
                    row.distinct_bytes += b.len() as u64;
                    if let Some(c) = compressor {
                        row.compressed_bytes += c(b) as u64;
                    }
                }
            };
            if row.avg == 0 {
                if !raw.is_empty() {
                    one(raw);
                }
            } else {
                blocks(raw, Params::with_average(row.avg)).for_each(one);
            }
        }
    }
}

/// A compressor for [`Survey::blocks`]: bytes to their compressed length.
pub type Compressor = dyn Fn(&[u8]) -> usize;

/// Bytes of a block reference in a recipe (a BLAKE3-256 hash).
pub const REF_BYTES: u64 = 32;
/// Rough bytes of memory per distinct block in an in-memory block index (hash, location,
/// map overhead).
pub const INDEX_BYTES: u64 = 64;

/// One scope and block size of [`Survey::blocks`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockRow {
    pub scope: String,
    /// The average block size; 0 for whole values.
    pub avg: usize,
    pub values: u64,
    /// The values' bytes as a block store would see them (decoded).
    pub raw_bytes: u64,
    /// The same values' bytes in the store today.
    pub today_bytes: u64,
    /// Block references: the recipes' total length in blocks.
    pub refs: u64,
    pub distinct: u64,
    pub distinct_bytes: u64,
    /// The distinct blocks' compressed bytes, with a compressor.
    pub compressed_bytes: u64,
}

impl BlockRow {
    /// Distinct blocks plus recipes.
    pub fn block_store_bytes(&self) -> u64 {
        self.distinct_bytes + self.refs * REF_BYTES
    }

    /// Compressed distinct blocks plus recipes.
    pub fn compressed_store_bytes(&self) -> u64 {
        self.compressed_bytes + self.refs * REF_BYTES
    }
}

/// The result of [`Survey::blocks`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockReport {
    /// Whether values were decoded first.
    pub decoded: bool,
    /// Whether blocks were also compressed.
    pub compressed: bool,
    pub all: Vec<BlockRow>,
    pub objects: Vec<BlockRow>,
}

impl fmt::Display for BlockReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "block store, over {} bytes (recipes {REF_BYTES} B per block; index ~{INDEX_BYTES} B per distinct block)",
            if self.decoded { "decoded" } else { "stored" }
        )?;
        writeln!(
            f,
            "{:<6} {:>9} {:>9} {:>10} {:>10} {:>11} {:>8} {:>9} {:>10}{}",
            "values",
            "blocks",
            "mean",
            "refs",
            "distinct",
            "store",
            "vs raw",
            "vs today",
            "index",
            if self.compressed {
                format!(" {:>11} {:>9}", "zstd store", "vs today")
            } else {
                String::new()
            }
        )?;
        for rows in [&self.all, &self.objects] {
            let Some(first) = rows.first() else { continue };
            if first.values == 0 {
                continue;
            }
            writeln!(
                f,
                "{}: {} values, {} decoded, {} stored today",
                first.scope,
                first.values,
                human(first.raw_bytes),
                human(first.today_bytes)
            )?;
            for r in rows {
                let size = if r.avg == 0 {
                    "whole".to_owned()
                } else {
                    human(r.avg as u64)
                };
                let zstd = if self.compressed {
                    format!(
                        " {:>11} {:>9}",
                        human(r.compressed_store_bytes()),
                        ratio(r.compressed_store_bytes(), r.today_bytes)
                    )
                } else {
                    String::new()
                };
                writeln!(
                    f,
                    "{:<6} {:>9} {:>9} {:>10} {:>10} {:>11} {:>8} {:>9} {:>10}{zstd}",
                    "",
                    size,
                    human(r.raw_bytes / r.refs.max(1)),
                    r.refs,
                    r.distinct,
                    human(r.block_store_bytes()),
                    pct(r.block_store_bytes(), r.raw_bytes),
                    ratio(r.block_store_bytes(), r.today_bytes),
                    human(r.distinct * INDEX_BYTES),
                )?;
            }
        }
        Ok(())
    }
}

#[allow(clippy::cast_precision_loss)]
fn ratio(a: u64, b: u64) -> String {
    if b == 0 {
        "-".to_owned()
    } else {
        format!("{:.2}x", a as f64 / b as f64)
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            walk(&e.path(), out)?;
        } else if t.is_file() && pack_id(&e.path()).is_some() {
            out.push(e.path());
        }
    }
    Ok(())
}

/// The id of a `<digits>.pack` file name.
fn pack_id(path: &Path) -> Option<u32> {
    let name = path.file_name()?.as_encoded_bytes();
    let digits = name.strip_suffix(b".pack")?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// A central key's namespace (up to the first `/`); a local key has none.
fn namespace(key: &[u8], central: bool) -> &[u8] {
    if !central {
        return b"";
    }
    key.iter()
        .position(|&b| b == b'/')
        .map_or(key, |i| &key[..i])
}

/// The key's prefix class (`ec-keys.md` §Key types and prefixes), after the namespace of a
/// central key. Anything else (verbatim `ec cache put` keys) is `other`.
fn class(key: &[u8], central: bool) -> &'static str {
    let k = if central {
        key.iter()
            .position(|&b| b == b'/')
            .map_or(&b""[..], |i| &key[i + 1..])
    } else {
        key
    };
    let mut seg = k.split(|&b| b == b'/');
    let first = seg.next().unwrap_or_default();
    let second = seg.next();
    match (first, second) {
        (b"m", Some(b"rs")) => "m/rs",
        (b"m", Some(_)) => "m",
        (b"o", Some(_)) => "o",
        (b"e", Some(_)) => "e",
        (b"d", Some(_)) => "d",
        (b"r", Some(_)) => "r",
        (b"b", Some(_)) => "b",
        (b"go", Some(b"a")) => "go/a",
        (b"go", Some(b"o")) => "go/o",
        _ => "other",
    }
}

const SIZE_BUCKETS: [(&str, u64); 6] = [
    ("< 64 B", 64),
    ("64 B - 1 KiB", 1 << 10),
    ("1 - 16 KiB", 16 << 10),
    ("16 - 256 KiB", 256 << 10),
    ("256 KiB - 4 MiB", 4 << 20),
    (">= 4 MiB", u64::MAX),
];

/// One row of a breakdown. Of the values with the same stored bytes, the first written is the
/// original and every other one a duplicate, counted in the row of its own key or size.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub values: u64,
    pub bytes: u64,
    pub dup_values: u64,
    pub dup_bytes: u64,
}

/// One of the most wasteful duplicated values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Top {
    pub copies: u64,
    pub len: u32,
    /// Up to three of its keys.
    pub keys: Vec<Vec<u8>>,
}

/// The scan's counters.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SurveyCounts {
    pub pack_files: u64,
    pub skipped_packs: u64,
    pub disk_bytes: u64,
    pub records: u64,
    pub dead: u64,
    pub bad_crc: u64,
    pub superseded: u64,
    pub superseded_bytes: u64,
    pub tail_bytes: u64,
    pub tail_packs: u64,
}

/// The survey's result. Byte counts are of stored values (record headers and keys left out).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub survey: SurveyCounts,
    pub live_keys: u64,
    pub live_bytes: u64,
    /// Distinct stored values and their bytes: what a store keeping one copy of each would hold.
    pub unique_values: u64,
    pub unique_bytes: u64,
    /// The same by decoded bytes, with a decoder.
    pub decoded_unique_values: Option<u64>,
    pub decoded_unique_bytes: Option<u64>,
    pub namespaces: u64,
    /// The bytes deduplication within each namespace alone would save.
    pub per_namespace_dup_bytes: u64,
    pub classes: Vec<Row>,
    pub sizes: Vec<Row>,
    pub top: Vec<Top>,
}

impl Report {
    /// The bytes keeping one copy of each stored value would save.
    pub fn dup_bytes(&self) -> u64 {
        self.live_bytes - self.unique_bytes
    }
}

// display only: the precision lost above 2^52 bytes does not show at one decimal
#[allow(clippy::cast_precision_loss)]
fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[allow(clippy::cast_precision_loss)]
fn pct(part: u64, whole: u64) -> String {
    if whole == 0 {
        "-".to_owned()
    } else {
        format!("{:.1}%", 100.0 * part as f64 / whole as f64)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.survey;
        writeln!(
            f,
            "packs     {} files, {} on disk ({} skipped)",
            s.pack_files,
            human(s.disk_bytes),
            s.skipped_packs
        )?;
        writeln!(
            f,
            "records   {} read: {} live, {} superseded ({}), {} dead, {} bad CRC",
            s.records,
            self.live_keys,
            s.superseded,
            human(s.superseded_bytes),
            s.dead,
            s.bad_crc
        )?;
        if s.tail_packs > 0 {
            writeln!(
                f,
                "          {} not read at the end of {} packs (torn, or being written)",
                human(s.tail_bytes),
                s.tail_packs
            )?;
        }
        writeln!(f)?;
        writeln!(
            f,
            "live values         {} in {} keys",
            human(self.live_bytes),
            self.live_keys
        )?;
        writeln!(
            f,
            "distinct (stored)   {} in {} values; duplicates {} ({})",
            human(self.unique_bytes),
            self.unique_values,
            human(self.dup_bytes()),
            pct(self.dup_bytes(), self.live_bytes)
        )?;
        if let (Some(n), Some(b)) = (self.decoded_unique_values, self.decoded_unique_bytes) {
            let dup = self.live_bytes - b;
            writeln!(
                f,
                "distinct (decoded)  {} stored bytes in {n} values; duplicates {} ({})",
                human(b),
                human(dup),
                pct(dup, self.live_bytes)
            )?;
        }
        if self.namespaces > 1 {
            writeln!(
                f,
                "within namespaces   duplicates {} ({}) over {} namespaces",
                human(self.per_namespace_dup_bytes),
                pct(self.per_namespace_dup_bytes, self.live_bytes),
                self.namespaces
            )?;
        }
        for (title, rows) in [("key class", &self.classes), ("value size", &self.sizes)] {
            writeln!(f)?;
            writeln!(
                f,
                "{title:<16} {:>10} {:>11} {:>10} {:>11} {:>7}",
                "values", "bytes", "dups", "dup bytes", "dup %"
            )?;
            for r in rows.iter().filter(|r| r.values > 0) {
                writeln!(
                    f,
                    "{:<16} {:>10} {:>11} {:>10} {:>11} {:>7}",
                    r.name,
                    r.values,
                    human(r.bytes),
                    r.dup_values,
                    human(r.dup_bytes),
                    pct(r.dup_bytes, r.bytes)
                )?;
            }
        }
        if !self.top.is_empty() {
            writeln!(f)?;
            writeln!(f, "most duplicated     copies       size     wasted  keys")?;
            for t in &self.top {
                let keys: Vec<String> = t
                    .keys
                    .iter()
                    .map(|k| String::from_utf8_lossy(k).into_owned())
                    .collect();
                writeln!(
                    f,
                    "                    {:>6} {:>10} {:>10}  {}",
                    t.copies,
                    human(u64::from(t.len)),
                    human((t.copies - 1) * u64::from(t.len)),
                    keys.join(" ")
                )?;
            }
        }
        Ok(())
    }
}

/// The B2 scan's counters.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockCounts {
    pub pack_files: u64,
    pub skipped_packs: u64,
    pub disk_bytes: u64,
    pub values: u64,
    pub recipes: u64,
    pub blocks: u64,
    pub dead_values: u64,
    pub dead_spans: u64,
    pub torn_spans: u64,
    pub bad_crc: u64,
    /// Value and recipe records a later record of the same key replaced, and their logical
    /// bytes.
    pub superseded: u64,
    pub superseded_bytes: u64,
    /// Block records whose hash an earlier one already had, and their stored bytes.
    pub recopied: u64,
    pub recopied_bytes: u64,
    pub tail_bytes: u64,
    pub tail_packs: u64,
}

/// One key class of a B2 store.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockClassRow {
    pub name: String,
    pub inline: u64,
    pub recipes: u64,
    /// Logical bytes: the values' lengths.
    pub bytes: u64,
}

/// The B2 part of the survey. Logical bytes are the values' lengths: an inline value's `v`, a
/// recipe's `T`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockStoreReport {
    pub counts: BlockCounts,
    pub live_keys: u64,
    pub inline_keys: u64,
    pub inline_bytes: u64,
    pub recipe_keys: u64,
    pub recipe_bytes: u64,
    /// The live recipes' hashes, counted with repeats.
    pub refs: u64,
    /// Live recipes with a hash no block record has.
    pub dangling: u64,
    /// Every distinct block present, and their stored (`s`) and raw (`r`) bytes.
    pub distinct_blocks: u64,
    pub block_stored_bytes: u64,
    pub block_raw_bytes: u64,
    /// The distinct blocks some live recipe names.
    pub referenced_blocks: u64,
    pub referenced_stored_bytes: u64,
    pub referenced_raw_bytes: u64,
    pub classes: Vec<BlockClassRow>,
}

impl BlockStoreReport {
    pub fn logical_bytes(&self) -> u64 {
        self.inline_bytes + self.recipe_bytes
    }

    /// What the live keys take: inline values, the blocks they name, and the recipes' hashes
    /// (record headers and keys left out).
    pub fn held_bytes(&self) -> u64 {
        self.inline_bytes + self.referenced_stored_bytes + self.refs * REF_BYTES
    }
}

impl fmt::Display for BlockStoreReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.counts;
        writeln!(
            f,
            "block packs         {} files, {} on disk ({} skipped)",
            c.pack_files,
            human(c.disk_bytes),
            c.skipped_packs
        )?;
        writeln!(
            f,
            "records   {} values, {} recipes, {} blocks read: {} live keys, {} superseded ({})",
            c.values,
            c.recipes,
            c.blocks,
            self.live_keys,
            c.superseded,
            human(c.superseded_bytes),
        )?;
        writeln!(
            f,
            "          {} dead values, {} dead spans, {} torn spans, {} bad CRC",
            c.dead_values, c.dead_spans, c.torn_spans, c.bad_crc
        )?;
        if c.tail_packs > 0 {
            writeln!(
                f,
                "          {} not read at the end of {} packs (torn, or being written)",
                human(c.tail_bytes),
                c.tail_packs
            )?;
        }
        writeln!(f)?;
        writeln!(
            f,
            "live keys           {}: {} inline ({}), {} recipes ({}, {} block references)",
            self.live_keys,
            self.inline_keys,
            human(self.inline_bytes),
            self.recipe_keys,
            human(self.recipe_bytes),
            self.refs
        )?;
        if self.dangling > 0 {
            writeln!(
                f,
                "                    {} recipes dangle (a block was evicted)",
                self.dangling
            )?;
        }
        writeln!(
            f,
            "blocks              {} distinct, {} stored, {} raw; {} recopied ({})",
            self.distinct_blocks,
            human(self.block_stored_bytes),
            human(self.block_raw_bytes),
            c.recopied,
            human(c.recopied_bytes)
        )?;
        let unnamed = self.distinct_blocks - self.referenced_blocks;
        if unnamed > 0 {
            writeln!(
                f,
                "                    {unnamed} not named by a live recipe ({} stored)",
                human(self.block_stored_bytes - self.referenced_stored_bytes)
            )?;
        }
        writeln!(
            f,
            "logical             {}; held {} ({}): inline, named blocks and recipes",
            human(self.logical_bytes()),
            human(self.held_bytes()),
            ratio(self.held_bytes(), self.logical_bytes())
        )?;
        let dedup = self.recipe_bytes.saturating_sub(self.referenced_raw_bytes);
        writeln!(
            f,
            "  deduplication     recipes {} over {} of distinct blocks: saved {} ({})",
            human(self.recipe_bytes),
            human(self.referenced_raw_bytes),
            human(dedup),
            pct(dedup, self.recipe_bytes)
        )?;
        let zstd = self
            .referenced_raw_bytes
            .saturating_sub(self.referenced_stored_bytes);
        writeln!(
            f,
            "  compression       blocks {} raw, {} stored: saved {} ({})",
            human(self.referenced_raw_bytes),
            human(self.referenced_stored_bytes),
            human(zstd),
            pct(zstd, self.referenced_raw_bytes)
        )?;
        writeln!(f)?;
        writeln!(
            f,
            "{:<16} {:>10} {:>10} {:>11}",
            "key class", "inline", "recipes", "bytes"
        )?;
        for r in &self.classes {
            writeln!(
                f,
                "{:<16} {:>10} {:>10} {:>11}",
                r.name,
                r.inline,
                r.recipes,
                human(r.bytes)
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_and_namespaces() {
        assert_eq!(class(b"o/abc", false), "o");
        assert_eq!(class(b"m/rs/abc", false), "m/rs");
        assert_eq!(class(b"m/abc", false), "m");
        assert_eq!(class(b"go/o/abc", false), "go/o");
        assert_eq!(class(b"mykey", false), "other");
        assert_eq!(class(b"ci/o/abc", true), "o");
        assert_eq!(class(b"ci/e/abc", true), "e");
        assert_eq!(namespace(b"ci/o/abc", true), b"ci");
        assert_eq!(namespace(b"o/abc", false), b"");
    }

    #[test]
    fn pack_ids() {
        assert_eq!(pack_id(Path::new("/x/000042.pack")), Some(42));
        assert_eq!(pack_id(Path::new("/x/1234567.pack")), Some(1_234_567));
        assert_eq!(pack_id(Path::new("/x/000042.hint")), None);
        assert_eq!(pack_id(Path::new("/x/put-1.pack")), None);
        assert_eq!(pack_id(Path::new("/x/.pack")), None);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(3 << 30), "3.0 GiB");
    }
}

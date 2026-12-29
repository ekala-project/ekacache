//! The identity of a proc-macro dylib (`behaviors/ec-rustc-mode.md §Relocatable keys`, item 7,
//! adopted 2026-12-14, and item 8, adopted 2026-12-24 as Q-RS-12).
//!
//! On macOS rustc links a proc-macro with its absolute output path as the install name
//! (`LC_ID_DYLIB`). ld64 derives `LC_UUID` from the contents, and the ad-hoc code signature
//! covers the header, so the same proc-macro linked in two build directories differs in those
//! three places and nowhere else. Every crate that uses it would get a new `extern:` field.
//! `MachoDylibId` hashes the dylib without them.
//!
//! On Linux a Nix build links every shared object with `-rpath $out/lib` (`NIX_LDFLAGS`), so
//! the same proc-macro `.so` differs between two derivations in its `DT_RUNPATH` string and,
//! when that string changes length, in the layout of the segment that holds `.dynstr`.
//! `ElfDylibId` hashes it without the `$out` entries and without that shift.

use ekacache_core::hasher::hash_of;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const HEADER: usize = 32;
const LC_SEGMENT_64: u32 = 0x19;
const LC_ID_DYLIB: u32 = 0xd;
const LC_UUID: u32 = 0x1b;
const LC_CODE_SIGNATURE: u32 = 0x1d;
/// `segment_command_64` and `section_64` sizes, and where their file offsets sit.
const SEGMENT: usize = 72;
const SEGMENT_FILEOFF: usize = 40;
const SEGMENT_FILESIZE: usize = 48;
const SEGMENT_NSECTS: usize = 64;
const SECTION: usize = 80;
const SECTION_OFFSET: usize = 48;

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn offset(v: u64) -> Option<usize> {
    usize::try_from(v).ok()
}

/// `MachoDylibId(bytes)`: `"M:" + hex(HashOf(normal))` for a little-endian 64-bit Mach-O
/// file, or `None` for anything else, including one whose load commands do not parse.
/// `normal` is:
///
/// 1. `"macho\n"`, the header without `sizeofcmds`;
/// 2. each load command in order, whole, except `LC_ID_DYLIB` (its `cmd` and the timestamp
///    and versions, not the name or `cmdsize`), `LC_UUID` and `LC_CODE_SIGNATURE` (`cmd`
///    only);
/// 3. the file from the lowest non-zero file offset of a segment or section to its end,
///    without the bytes `LC_CODE_SIGNATURE` points at.
#[must_use]
pub fn macho_dylib_id(bytes: &[u8]) -> Option<Vec<u8>> {
    if le32(bytes, 0)? != MH_MAGIC_64 {
        return None;
    }
    let ncmds = le32(bytes, 16)?;
    let sizeofcmds = offset(u64::from(le32(bytes, 20)?))?;
    let cmds_end = HEADER.checked_add(sizeofcmds)?;
    if cmds_end > bytes.len() {
        return None;
    }
    let mut normal = b"macho\n".to_vec();
    normal.extend_from_slice(&bytes[..20]);
    normal.extend_from_slice(&bytes[24..HEADER]);

    let mut content_start = bytes.len();
    let mut signature = 0..0;
    let mut at = HEADER;
    for _ in 0..ncmds {
        let cmd = le32(bytes, at)?;
        let size = offset(u64::from(le32(bytes, at + 4)?))?;
        let end = at.checked_add(size)?;
        if size < 8 || end > cmds_end {
            return None;
        }
        let command = &bytes[at..end];
        match cmd {
            LC_ID_DYLIB => {
                normal.extend_from_slice(&command[..4]);
                normal.extend_from_slice(command.get(12..24)?);
            }
            LC_UUID => normal.extend_from_slice(&command[..4]),
            LC_CODE_SIGNATURE => {
                normal.extend_from_slice(&command[..4]);
                let off = offset(u64::from(le32(command, 8)?))?;
                let len = offset(u64::from(le32(command, 12)?))?;
                signature = off..off.checked_add(len)?;
            }
            _ => {
                if cmd == LC_SEGMENT_64 {
                    if size < SEGMENT {
                        return None;
                    }
                    let fileoff = offset(le64(command, SEGMENT_FILEOFF)?)?;
                    let filesize = le64(command, SEGMENT_FILESIZE)?;
                    if fileoff > 0 && filesize > 0 {
                        content_start = content_start.min(fileoff);
                    }
                    let nsects = offset(u64::from(le32(command, SEGMENT_NSECTS)?))?;
                    for i in 0..nsects {
                        let s = SEGMENT.checked_add(i.checked_mul(SECTION)?)?;
                        let off = offset(u64::from(le32(command, s + SECTION_OFFSET)?))?;
                        if off > 0 {
                            content_start = content_start.min(off);
                        }
                    }
                }
                normal.extend_from_slice(command);
            }
        }
        at = end;
    }
    if content_start < cmds_end {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate().skip(content_start) {
        if !signature.contains(&i) {
            normal.push(b);
        }
    }
    let mut id = b"M:".to_vec();
    id.extend_from_slice(&hash_of(&normal).to_hex());
    Some(id)
}

const ELF_HEADER: usize = 64;
const ELF_PHDR: usize = 56;
const ELF_SHDR: usize = 64;
const ELF_SYM: usize = 24;
const ELF_DYN: usize = 16;
const PT_LOAD: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOBITS: u32 = 8;
const SHT_DYNSYM: u32 = 11;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;
/// The `.dynamic` tags whose value is an address.
const DT_ADDRESS_TAGS: &[u64] = &[
    3,           // DT_PLTGOT
    4,           // DT_HASH
    5,           // DT_STRTAB
    6,           // DT_SYMTAB
    7,           // DT_RELA
    12,          // DT_INIT
    13,          // DT_FINI
    17,          // DT_REL
    23,          // DT_JMPREL
    25,          // DT_INIT_ARRAY
    26,          // DT_FINI_ARRAY
    32,          // DT_PREINIT_ARRAY
    36,          // DT_RELR
    0x6fff_fef5, // DT_GNU_HASH
    0x6fff_fff0, // DT_VERSYM
    0x6fff_fffc, // DT_VERDEF
    0x6fff_fffe, // DT_VERNEED
];

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// One section header, as `ElfDylibId` reads it.
struct Section {
    name: Vec<u8>,
    header: [u8; ELF_SHDR],
    kind: u32,
    addr: u64,
    offset: usize,
    size: usize,
    link: usize,
}

impl Section {
    fn range(&self) -> std::ops::Range<usize> {
        self.offset..self.offset + self.size
    }
}

/// The `$out` entries of a run path: `entry == out` or below `out/`. Nothing is dropped
/// without an absolute `out` other than `/`.
fn kept_run_path(value: &[u8], out: Option<&[u8]>) -> Vec<u8> {
    let out = out.filter(|o| o.starts_with(b"/") && o.len() > 1);
    let under_out = |e: &[u8]| {
        out.is_some_and(|o| e == o || (e.starts_with(o) && e.get(o.len()) == Some(&b'/')))
    };
    let kept: Vec<&[u8]> = value
        .split(|&c| c == b':')
        .filter(|e| !under_out(e))
        .collect();
    kept.join(&b':')
}

/// `ElfDylibId(bytes, out)` (ADOPTED 2026-12-24, Q-RS-12): `"E:" + hex(HashOf(normal))` for a
/// little-endian 64-bit ELF file with a run path, or `None` for anything else (see
/// `behaviors/ec-rustc-mode.md §Relocatable keys` item 8 for the conditions and `normal`).
///
/// `normal` covers the ELF header, every program header (the segment holding `.dynstr`
/// without its sizes), and every section's header fields and contents, except that:
///
/// - the sections after `.dynstr` in its segment (`shifted`) are without `sh_addr` and
///   `sh_offset`;
/// - `.dynstr` is without its run-path strings;
/// - `.dynamic` is without `DT_RPATH`, `DT_RUNPATH` and `DT_STRSZ`, and an address into a
///   shifted section is written as that section's index and the offset into it;
/// - a symbol defined in a shifted section has its value as an offset into it;
///
/// followed by each run path without its `$out` entries.
#[must_use]
pub fn elf_dylib_id(bytes: &[u8], out: Option<&[u8]>) -> Option<Vec<u8>> {
    if bytes.get(..6)? != b"\x7fELF\x02\x01" || bytes.len() < ELF_HEADER {
        return None;
    }
    let phoff = offset(le64(bytes, 32)?)?;
    let shoff = offset(le64(bytes, 40)?)?;
    let phnum = usize::from(le16(bytes, 56)?);
    let shnum = usize::from(le16(bytes, 60)?);
    let shstrndx = usize::from(le16(bytes, 62)?);
    if usize::from(le16(bytes, 54)?) != ELF_PHDR
        || usize::from(le16(bytes, 58)?) != ELF_SHDR
        || shstrndx >= shnum
    {
        return None;
    }
    let phdrs = bytes.get(phoff..phoff.checked_add(phnum.checked_mul(ELF_PHDR)?)?)?;
    let shdrs = bytes.get(shoff..shoff.checked_add(shnum.checked_mul(ELF_SHDR)?)?)?;

    let mut sections = Vec::with_capacity(shnum);
    for h in shdrs.chunks_exact(ELF_SHDR) {
        let kind = le32(h, 4)?;
        let offset_ = offset(le64(h, 24)?)?;
        let size = offset(le64(h, 32)?)?;
        if kind != SHT_NOBITS && offset_.checked_add(size)? > bytes.len() {
            return None;
        }
        sections.push(Section {
            name: Vec::new(),
            header: h.try_into().ok()?,
            kind,
            addr: le64(h, 16)?,
            offset: offset_,
            size,
            link: offset(u64::from(le32(h, 40)?))?,
        });
    }
    let names = &bytes[sections[shstrndx].range()];
    for s in &mut sections {
        let at = offset(u64::from(le32(&s.header, 0)?))?;
        let rest = names.get(at..)?;
        s.name = rest[..rest.iter().position(|&c| c == 0)?].to_vec();
    }

    let mut dynamics = sections
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == SHT_DYNAMIC);
    let (dyn_index, dynamic) = dynamics.next()?;
    if dynamics.next().is_some() || dynamic.size % ELF_DYN != 0 {
        return None;
    }
    let str_index = dynamic.link;
    let dynstr = sections.get(str_index).filter(|s| s.kind == SHT_STRTAB)?;
    let strings = &bytes[dynstr.range()];
    let entries: Vec<(u64, u64)> = bytes[dynamic.range()]
        .chunks_exact(ELF_DYN)
        .map(|e| Some((le64(e, 0)?, le64(e, 8)?)))
        .collect::<Option<_>>()?;

    // the run-path strings: tag, value, and the byte range they take in `.dynstr`
    let mut run_paths = Vec::new();
    for &(tag, value) in &entries {
        if tag == DT_RPATH || tag == DT_RUNPATH {
            let at = offset(value)?;
            let len = strings.get(at..)?.iter().position(|&c| c == 0)?;
            run_paths.push((tag, at..at + len + 1));
        }
    }
    if run_paths.is_empty() {
        return None;
    }

    // the segment that holds `.dynstr`, and the sections after it there
    let mut string_segment = None;
    for (i, p) in phdrs.chunks_exact(ELF_PHDR).enumerate() {
        let start = offset(le64(p, 8)?)?;
        let end = start.checked_add(offset(le64(p, 32)?)?)?;
        if le32(p, 0)? == PT_LOAD && start <= dynstr.offset && dynstr.range().end <= end {
            string_segment = Some((i, end));
            break;
        }
    }
    let (segment_index, segment_end) = string_segment?;
    let shifted: Vec<bool> = sections
        .iter()
        .map(|s| s.kind != SHT_NOBITS && s.offset >= dynstr.range().end && s.offset < segment_end)
        .collect();
    let shifted_at = |addr: u64| {
        sections
            .iter()
            .enumerate()
            .find(|&(i, s)| {
                shifted[i] && s.addr <= addr && addr < s.addr.saturating_add(s.size as u64)
            })
            .map(|(i, s)| (i, addr - s.addr))
    };

    let mut normal = b"elf\n".to_vec();
    normal.extend_from_slice(&bytes[..ELF_HEADER]);
    for (i, p) in phdrs.chunks_exact(ELF_PHDR).enumerate() {
        if i == segment_index {
            normal.extend_from_slice(&p[..32]);
            normal.extend_from_slice(&p[48..]);
        } else {
            normal.extend_from_slice(p);
        }
    }
    for (i, s) in sections.iter().enumerate() {
        let contents: Vec<u8> = if s.kind == SHT_NOBITS {
            Vec::new()
        } else if i == str_index {
            let mut c = Vec::with_capacity(s.size);
            for (at, &b) in bytes[s.range()].iter().enumerate() {
                if !run_paths.iter().any(|(_, r)| r.contains(&at)) {
                    c.push(b);
                }
            }
            c
        } else if i == dyn_index {
            let mut c = Vec::with_capacity(s.size);
            for &(tag, value) in &entries {
                if matches!(tag, DT_RPATH | DT_RUNPATH | DT_STRSZ) {
                    continue;
                }
                c.extend_from_slice(&tag.to_le_bytes());
                if let Some((j, into)) =
                    shifted_at(value).filter(|_| DT_ADDRESS_TAGS.contains(&tag))
                {
                    c.push(1);
                    c.extend_from_slice(&(j as u64).to_le_bytes());
                    c.extend_from_slice(&into.to_le_bytes());
                } else {
                    c.push(0);
                    c.extend_from_slice(&value.to_le_bytes());
                }
            }
            c
        } else if (s.kind == SHT_SYMTAB || s.kind == SHT_DYNSYM) && s.size % ELF_SYM == 0 {
            let mut c = bytes[s.range()].to_vec();
            for sym in c.chunks_exact_mut(ELF_SYM) {
                let shndx = usize::from(le16(sym, 6)?);
                if shifted.get(shndx) == Some(&true) {
                    let into = le64(sym, 8)?.wrapping_sub(sections[shndx].addr);
                    sym[8..16].copy_from_slice(&into.to_le_bytes());
                }
            }
            c
        } else {
            bytes[s.range()].to_vec()
        };
        normal.extend_from_slice(&s.name);
        normal.push(0);
        normal.extend_from_slice(&s.header[4..16]); // sh_type, sh_flags
        if !shifted[i] {
            normal.extend_from_slice(&s.header[16..32]); // sh_addr, sh_offset
        }
        normal.extend_from_slice(&s.header[40..64]); // sh_link, sh_info, sh_addralign, sh_entsize
        let len = if s.kind == SHT_NOBITS {
            s.size
        } else {
            contents.len()
        };
        normal.extend_from_slice(&(len as u64).to_le_bytes());
        normal.extend_from_slice(&contents);
    }
    for (tag, range) in &run_paths {
        normal.extend_from_slice(if *tag == DT_RPATH {
            b"\nrpath="
        } else {
            b"\nrunpath="
        });
        normal.extend_from_slice(&kept_run_path(&strings[range.start..range.end - 1], out));
    }
    let mut id = b"E:".to_vec();
    id.extend_from_slice(&hash_of(&normal).to_hex());
    Some(id)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal dylib: header, LC_SEGMENT_64 with one section at 0x200, LC_ID_DYLIB `name`,
    /// LC_UUID `uuid`, LC_CODE_SIGNATURE over `sig`, then `code`.
    pub(crate) fn dylib(name: &str, uuid: u8, code: &[u8], sig: &[u8]) -> Vec<u8> {
        let push32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
        let push64 = |v: &mut Vec<u8>, x: u64| v.extend_from_slice(&x.to_le_bytes());
        let content = 0x200u32;
        let sig_off = content + u32::try_from(code.len()).unwrap();
        let mut cmds = Vec::new();
        // LC_SEGMENT_64 __TEXT, fileoff 0, one section
        push32(&mut cmds, LC_SEGMENT_64);
        push32(&mut cmds, u32::try_from(SEGMENT + SECTION).unwrap());
        cmds.extend_from_slice(b"__TEXT\0\0\0\0\0\0\0\0\0\0");
        push64(&mut cmds, 0); // vmaddr
        push64(&mut cmds, 0x1000); // vmsize
        push64(&mut cmds, 0); // fileoff
        push64(&mut cmds, u64::from(sig_off)); // filesize
        push32(&mut cmds, 5);
        push32(&mut cmds, 5);
        push32(&mut cmds, 1); // nsects
        push32(&mut cmds, 0);
        cmds.extend_from_slice(b"__text\0\0\0\0\0\0\0\0\0\0__TEXT\0\0\0\0\0\0\0\0\0\0");
        push64(&mut cmds, u64::from(content));
        push64(&mut cmds, code.len() as u64);
        push32(&mut cmds, content); // offset
        cmds.extend_from_slice(&[0; 28]);
        // LC_ID_DYLIB
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        while !(24 + n.len()).is_multiple_of(8) {
            n.push(0);
        }
        push32(&mut cmds, LC_ID_DYLIB);
        push32(&mut cmds, u32::try_from(24 + n.len()).unwrap());
        push32(&mut cmds, 24);
        push32(&mut cmds, 1); // timestamp
        push32(&mut cmds, 0x10000);
        push32(&mut cmds, 0x10000);
        cmds.extend_from_slice(&n);
        // LC_UUID
        push32(&mut cmds, LC_UUID);
        push32(&mut cmds, 24);
        cmds.extend_from_slice(&[uuid; 16]);
        // LC_CODE_SIGNATURE
        push32(&mut cmds, LC_CODE_SIGNATURE);
        push32(&mut cmds, 16);
        push32(&mut cmds, sig_off);
        push32(&mut cmds, u32::try_from(sig.len()).unwrap());

        let mut f = Vec::new();
        push32(&mut f, MH_MAGIC_64);
        push32(&mut f, 0x0100_000c); // arm64
        push32(&mut f, 0);
        push32(&mut f, 6); // MH_DYLIB
        push32(&mut f, 4);
        push32(&mut f, u32::try_from(cmds.len()).unwrap());
        push32(&mut f, 0x0010_0085);
        push32(&mut f, 0);
        f.extend_from_slice(&cmds);
        f.resize(content as usize, 0);
        f.extend_from_slice(code);
        f.extend_from_slice(sig);
        f
    }

    #[test]
    fn install_name_uuid_and_signature_do_not_count() {
        let a = dylib(
            "/nix/var/nix/builds/nix-1-2/t/libm.dylib",
            1,
            b"code",
            b"sig-a",
        );
        // a longer install name: the load commands grow, the content does not move
        let b = dylib(
            "/nix/var/nix/builds/nix-33333-4444444444/t/libm.dylib",
            2,
            b"code",
            b"sig-b",
        );
        let id = macho_dylib_id(&a).unwrap();
        assert!(id.starts_with(b"M:"));
        assert_eq!(id, macho_dylib_id(&b).unwrap());
        // the code does
        let c = dylib(
            "/nix/var/nix/builds/nix-1-2/t/libm.dylib",
            1,
            b"cods",
            b"sig-a",
        );
        assert_ne!(id, macho_dylib_id(&c).unwrap());
    }

    /// A minimal ELF shared object laid out the way GNU ld lays out a proc-macro: a first
    /// `PT_LOAD` with `.dynstr` (`libc.so.6`, then `runpath` last) and, after it, a section
    /// that moves when the run path grows; a second `PT_LOAD` at 0x1000 with `.text` (`code`)
    /// and `.dynamic`; then `.symtab` (a symbol in each of those two sections) and
    /// `.shstrtab`. Addresses equal file offsets.
    pub(crate) fn elf_so(runpath: &str, code: &[u8]) -> Vec<u8> {
        fn put16(v: &mut Vec<u8>, x: u16) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        fn put32(v: &mut Vec<u8>, x: u32) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        fn put64(v: &mut Vec<u8>, x: u64) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        let align8 = |x: usize| x.next_multiple_of(8);
        let dynstr_off = ELF_HEADER + 2 * ELF_PHDR;
        let mut dynstr = b"\0libc.so.6\0".to_vec();
        let runpath_at = dynstr.len();
        dynstr.extend_from_slice(runpath.as_bytes());
        dynstr.push(0);
        let verneed = b"verneed!".to_vec();
        let verneed_off = align8(dynstr_off + dynstr.len());
        let first_end = verneed_off + verneed.len();
        let text_off = 0x1000usize;
        let dynamic_off = align8(text_off + code.len());
        let mut dynamic = Vec::new();
        for (tag, value) in [
            (1u64, 1u64), // DT_NEEDED libc.so.6
            (DT_RUNPATH, runpath_at as u64),
            (5, dynstr_off as u64), // DT_STRTAB
            (DT_STRSZ, dynstr.len() as u64),
            (0x6fff_fffe, verneed_off as u64), // DT_VERNEED
            (0, 0),
        ] {
            put64(&mut dynamic, tag);
            put64(&mut dynamic, value);
        }
        let second_end = dynamic_off + dynamic.len();
        let mut symtab = vec![0u8; ELF_SYM];
        for (shndx, value) in [(2u16, verneed_off as u64 + 4), (3, text_off as u64)] {
            put32(&mut symtab, 0);
            symtab.extend_from_slice(&[0x12, 0]);
            put16(&mut symtab, shndx);
            put64(&mut symtab, value);
            put64(&mut symtab, 0);
        }
        let symtab_off = align8(second_end);
        let names = b"\0.dynstr\0.gnu.version_r\0.text\0.dynamic\0.symtab\0.shstrtab\0".to_vec();
        let name_at = |n: &str| {
            names
                .windows(n.len() + 1)
                .position(|w| &w[..n.len()] == n.as_bytes() && w[n.len()] == 0)
                .unwrap() as u32
        };
        let names_off = symtab_off + symtab.len();
        let shoff = align8(names_off + names.len());
        // (name, type, flags, offset, size, link, entsize)
        let sections: Vec<(u32, u32, u64, usize, usize, u32, u64)> = vec![
            (0, 0, 0, 0, 0, 0, 0),
            (
                name_at(".dynstr"),
                SHT_STRTAB,
                2,
                dynstr_off,
                dynstr.len(),
                0,
                0,
            ),
            (
                name_at(".gnu.version_r"),
                0x6fff_fffe,
                2,
                verneed_off,
                verneed.len(),
                1,
                0,
            ),
            (name_at(".text"), 1, 6, text_off, code.len(), 0, 0),
            (
                name_at(".dynamic"),
                SHT_DYNAMIC,
                3,
                dynamic_off,
                dynamic.len(),
                1,
                16,
            ),
            (
                name_at(".symtab"),
                SHT_SYMTAB,
                0,
                symtab_off,
                symtab.len(),
                0,
                24,
            ),
            (
                name_at(".shstrtab"),
                SHT_STRTAB,
                0,
                names_off,
                names.len(),
                0,
                0,
            ),
        ];

        let mut f = b"\x7fELF\x02\x01\x01".to_vec();
        f.resize(16, 0);
        put16(&mut f, 3); // ET_DYN
        put16(&mut f, 62); // x86-64
        put32(&mut f, 1);
        put64(&mut f, 0); // entry
        put64(&mut f, ELF_HEADER as u64);
        put64(&mut f, shoff as u64);
        put32(&mut f, 0);
        put16(&mut f, ELF_HEADER as u16);
        put16(&mut f, ELF_PHDR as u16);
        put16(&mut f, 2);
        put16(&mut f, ELF_SHDR as u16);
        put16(&mut f, sections.len() as u16);
        put16(&mut f, 6);
        for (flags, start, end) in [(4u32, 0usize, first_end), (5, text_off, second_end)] {
            put32(&mut f, PT_LOAD);
            put32(&mut f, flags);
            for _ in 0..3 {
                put64(&mut f, start as u64);
            }
            put64(&mut f, (end - start) as u64);
            put64(&mut f, (end - start) as u64);
            put64(&mut f, 0x1000);
        }
        let place = |f: &mut Vec<u8>, at: usize, data: &[u8]| {
            f.resize(at, 0);
            f.extend_from_slice(data);
        };
        place(&mut f, dynstr_off, &dynstr);
        place(&mut f, verneed_off, &verneed);
        place(&mut f, text_off, code);
        place(&mut f, dynamic_off, &dynamic);
        place(&mut f, symtab_off, &symtab);
        place(&mut f, names_off, &names);
        f.resize(shoff, 0);
        for (name, kind, flags, off, size, link, entsize) in sections {
            put32(&mut f, name);
            put32(&mut f, kind);
            put64(&mut f, flags);
            put64(&mut f, if flags & 2 != 0 { off as u64 } else { 0 });
            put64(&mut f, off as u64);
            put64(&mut f, size as u64);
            put32(&mut f, link);
            put32(&mut f, 0);
            put64(&mut f, 8);
            put64(&mut f, entsize);
        }
        f
    }

    const OUT_A: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-fd-10.2";
    const OUT_B: &str = "/nix/store/zyxwvsrqpnmlkjihgfdcba9876543210-ripgrep-with-a-long-name-14.1";
    const GLIBC: &str = "/nix/store/00000000000000000000000000000000-glibc/lib";

    /// ADOPTED Q-RS-12: the same proc-macro linked in two derivations, with run paths of
    /// different lengths, has one id; its code and the run path's other entries count.
    #[test]
    fn out_entries_and_their_layout_shift_do_not_count() {
        let in_a = elf_so(&format!("{OUT_A}/lib:{GLIBC}"), b"code");
        let in_b = elf_so(&format!("{OUT_B}/lib:{GLIBC}"), b"code");
        assert_ne!(in_a, in_b);
        let id = elf_dylib_id(&in_a, Some(OUT_A.as_bytes())).unwrap();
        assert!(id.starts_with(b"E:"));
        assert_eq!(id, elf_dylib_id(&in_b, Some(OUT_B.as_bytes())).unwrap());
        // `$out` itself, and `$out/lib64`, are dropped as well
        let bare_out = elf_so(&format!("{OUT_B}:{GLIBC}:{OUT_B}/lib64"), b"code");
        assert_eq!(id, elf_dylib_id(&bare_out, Some(OUT_B.as_bytes())).unwrap());

        // other code
        let other_code = elf_so(&format!("{OUT_A}/lib:{GLIBC}"), b"cods");
        assert_ne!(
            id,
            elf_dylib_id(&other_code, Some(OUT_A.as_bytes())).unwrap()
        );
        // another libc
        let other_libc = elf_so(&format!("{OUT_A}/lib:{GLIBC}2"), b"code");
        assert_ne!(
            id,
            elf_dylib_id(&other_libc, Some(OUT_A.as_bytes())).unwrap()
        );
        // a prefix of `$out` that is not a path below it stays
        let prefix = elf_so(&format!("{OUT_A}x/lib:{GLIBC}"), b"code");
        assert_ne!(id, elf_dylib_id(&prefix, Some(OUT_A.as_bytes())).unwrap());
        // without `$out` (or a relative one), the whole run path counts
        assert_ne!(elf_dylib_id(&in_a, None), elf_dylib_id(&in_b, None));
        assert_eq!(
            elf_dylib_id(&in_a, None),
            elf_dylib_id(&in_a, Some(b"nix/store"))
        );
        assert_eq!(elf_dylib_id(&in_a, None), elf_dylib_id(&in_a, Some(b"/")));
    }

    #[test]
    fn anything_else_has_no_elf_id() {
        let out = Some(OUT_A.as_bytes());
        assert_eq!(elf_dylib_id(b"", out), None);
        assert_eq!(elf_dylib_id(b"!<arch>\nrlib", out), None);
        let a = elf_so(&format!("{OUT_A}/lib"), b"code");
        // 32-bit, big-endian
        let mut c32 = a.clone();
        c32[4] = 1;
        assert_eq!(elf_dylib_id(&c32, out), None);
        let mut be = a.clone();
        be[5] = 2;
        assert_eq!(elf_dylib_id(&be, out), None);
        // truncated: the section headers are at the end
        assert_eq!(elf_dylib_id(&a[..a.len() - 1], out), None);
        // no run path: DT_RUNPATH turned into DT_NULL's neighbour DT_DEBUG
        let mut no_rp = a.clone();
        let dynamic = 0x1000 + 8; // `code` is 4 bytes, `.dynamic` is 8-aligned after it
        assert_eq!(le64(&no_rp, dynamic + ELF_DYN).unwrap(), DT_RUNPATH);
        no_rp[dynamic + ELF_DYN..dynamic + ELF_DYN + 8].copy_from_slice(&21u64.to_le_bytes());
        assert_eq!(elf_dylib_id(&no_rp, out), None);
        // Mach-O is not ELF
        assert_eq!(elf_dylib_id(&dylib("/x", 1, b"code", b"s"), out), None);
    }

    /// ADOPTED Q-RS-12, with the real toolchain: a proc-macro linked with `-rpath $out/lib` for
    /// two `$out` of different lengths has one id; a changed macro has another. Linked with
    /// `-z separate-code`, x86's default, so that only the string segment's tail moves.
    /// `ElfDylibId` is defined for ELF64 only, so a 32-bit host's rustc links a proc-macro that
    /// has none.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn real_proc_macro_in_two_derivations() {
        let have = std::process::Command::new("rustc")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !have {
            eprintln!("no rustc on PATH: skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // one source path and out-dir for every build: rustc writes the source path into the
        // proc-macro
        let src = dir.path().join("pm.rs");
        let od = dir.path().join("out");
        let build = |out: &str, body: &str| -> Option<Vec<u8>> {
            std::fs::write(
                &src,
                format!(
                    "extern crate proc_macro;\n#[proc_macro]\npub fn m(_: proc_macro::TokenStream) \
                     -> proc_macro::TokenStream {{ \"{body}\".parse().unwrap() }}\n"
                ),
            )
            .unwrap();
            let st = std::process::Command::new("rustc")
                .args([
                    "--crate-type=proc-macro",
                    "--crate-name=pm",
                    "--edition=2021",
                ])
                .arg(format!("-Clink-arg=-Wl,-rpath,{out}/lib"))
                // GNU ld defaults to `-z separate-code` only on x86. Without it (aarch64) the
                // text and rodata share the string segment, move with `.dynstr`, and their
                // PC-relative references change: a miss, as the spec allows. Pin the layout
                // this test is about on every architecture.
                .arg("-Clink-arg=-Wl,-z,separate-code")
                .arg("--out-dir")
                .arg(&od)
                .arg(&src)
                .status()
                .ok()?;
            if !st.success() {
                return None;
            }
            let so = std::fs::read(od.join("libpm.so")).ok()?;
            Some(elf_dylib_id(&so, Some(out.as_bytes())).expect("a proc-macro with a run path"))
        };
        let Some(a) = build(OUT_A, "1") else {
            eprintln!("rustc could not link a proc-macro: skipped");
            return;
        };
        assert_eq!(Some(a.clone()), build(OUT_B, "1"));
        assert_ne!(Some(a), build(OUT_A, "2"));
    }

    #[test]
    fn anything_else_has_no_macho_id() {
        assert_eq!(macho_dylib_id(b""), None);
        assert_eq!(macho_dylib_id(b"!<arch>\nrlib"), None);
        assert_eq!(
            macho_dylib_id(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0"),
            None
        );
        let a = dylib("/x/libm.dylib", 1, b"code", b"sig");
        // truncated inside the load commands
        assert_eq!(macho_dylib_id(&a[..60]), None);
        // a command size past sizeofcmds
        let mut bad = a.clone();
        bad[36..40].copy_from_slice(&0xffffu32.to_le_bytes());
        assert_eq!(macho_dylib_id(&bad), None);
    }
}

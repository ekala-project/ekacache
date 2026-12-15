//! The identity of a proc-macro dylib (`behaviors/ec-rustc-mode.md §Relocatable keys`, item 7,
//! adopted 2026-12-14).
//!
//! On macOS rustc links a proc-macro with its absolute output path as the install name
//! (`LC_ID_DYLIB`). ld64 derives `LC_UUID` from the contents, and the ad-hoc code signature
//! covers the header, so the same proc-macro linked in two build directories differs in those
//! three places and nowhere else. Every crate that uses it would get a new `extern:` field.
//! `MachoDylibId` hashes the dylib without them.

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

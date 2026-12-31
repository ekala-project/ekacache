//! Pack and hint file names (`ecd-store.md` §Directory layout and naming, §OpenStore: the name
//! table; adopted Q-STORE-3, Q-STORE-9, 2026-12-31).

use std::os::unix::ffi::OsStrExt;

use crate::gopath;

/// `fmt.Sprintf("%06d.%s", id, ext)`: at least 6 digits, more for ids above 999 999.
pub(crate) fn file_name(id: u32, ext: &str) -> Vec<u8> {
    format!("{id:06}.{ext}").into_bytes()
}

/// `packName(dir, id, ext)`: `filepath.Join(dir, "%06d.<ext>")`.
pub(crate) fn pack_path(dir: &[u8], id: u32, ext: &str) -> Vec<u8> {
    gopath::join(&[dir, &file_name(id, ext)])
}

/// `filepath.Glob(dir + "/*.pack")`, sorted: every directory entry whose name ends in `.pack`,
/// as `filepath.Join(dir, name)` together with the name, in bytewise order. An unreadable
/// directory yields nothing (Glob ignores I/O errors).
///
/// Glob would also interpret metacharacters in `dir` itself; ecd's tier directories are taken
/// literally here (the Go behaviour for a directory name containing `*?[\` is not specified
/// and is not reproduced).
pub(crate) fn glob_packs(dir: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(ekacache_core::bytes::os_path(dir)) else {
        return Vec::new();
    };
    let mut names: Vec<Vec<u8>> = rd
        .map_while(Result::ok)
        .map(|e| e.file_name().as_bytes().to_vec())
        .filter(|n| n.ends_with(b".pack"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| (gopath::join(&[dir, &n]), n))
        .collect()
}

/// The id of a pack file named `name`, or `None` for a name ecd does not write (adopted
/// Q-STORE-3, Q-STORE-9, 2026-12-31): the name must be exactly `%06d.pack` of a `uint32` id,
/// that is 6 to 10 decimal digits, zero-padded to 6 with no other leading zero, then `.pack`
/// and nothing else. Every id has exactly one such name, so two files in one directory never
/// name the same id, and ids above 999 999 are read back.
pub fn parse_pack_name(name: &[u8]) -> Option<u32> {
    let digits = name.strip_suffix(b".pack")?;
    if !(6..=10).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let id = digits
        .iter()
        .fold(0u64, |acc, b| acc * 10 + u64::from(b - b'0'));
    let id = u32::try_from(id).ok()?;
    // ADOPTED Q-STORE-9: only the id's own name (`42.pack` and `0000042.pack` are foreign)
    (file_name(id, "pack") == name).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ecd-store.md §OpenStore, one assertion per table row (adopted Q-STORE-3, Q-STORE-9)
    #[test]
    fn pack_name_table() {
        assert_eq!(parse_pack_name(b"000042.pack"), Some(42));
        assert_eq!(parse_pack_name(b"000000.pack"), Some(0));
        assert_eq!(parse_pack_name(b"999999.pack"), Some(999_999));
        assert_eq!(parse_pack_name(b"1000000.pack"), Some(1_000_000));
        assert_eq!(parse_pack_name(b"4294967295.pack"), Some(u32::MAX));
        for foreign in [
            &b"42.pack"[..],
            b"00042.pack",
            b"0000042.pack",
            b"0999999.pack",
            b" 00042.pack",
            b" 000042.pack",
            b"000042.pack.pack",
            b"000042.packed",
            b"000042.pac",
            b"4294967296.pack",
            b"99999999999.pack",
            b"+00042.pack",
            b"-00001.pack",
            b"abc.pack",
            b"00004x.pack",
            b".pack",
            b"\n000007.pack",
        ] {
            assert_eq!(parse_pack_name(foreign), None, "{foreign:?}");
        }
    }

    // every id's own name parses back to it
    #[test]
    fn names_round_trip() {
        for id in [0, 1, 42, 999_999, 1_000_000, 12_345_678, u32::MAX] {
            assert_eq!(parse_pack_name(&file_name(id, "pack")), Some(id));
        }
    }

    #[test]
    fn names() {
        assert_eq!(file_name(1, "pack"), b"000001.pack");
        assert_eq!(file_name(1_000_000, "hint"), b"1000000.hint");
        assert_eq!(
            pack_path(b"/c//packs/", 42, "hint.tmp"),
            b"/c/packs/000042.hint.tmp"
        );
    }
}

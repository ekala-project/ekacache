//! Crates that link, in rustc mode (`behaviors/ec-rustc-mode.md §Linking crates`, ADOPTED
//! Q-RS-15, 2026-12-25): binaries, tests, build scripts, proc-macros, cdylibs and dylibs.
//!
//! A link is keyed like a library crate plus what the linker reads (§Linking crates, "Key"):
//! the linker, `LIBRARY_PATH`, the wrapper environment cc mode keys for links
//! (`KeyEnvironment`), the library search directories and the static and shared libraries in
//! them. The build's output paths (`$out` and the rest of `$outputs`), which a Nix linker
//! wrapper writes into every RUNPATH, are replaced by placeholders of the same width in the
//! key, in env-dep values, in the stored files and in stderr (`Outputs`, "Output paths"), and
//! put back on a hit. A file that carries a GNU build ID, a hash over the file, is not stored
//! when it contained an output path (`has_gnu_build_id`, "Build IDs").

use std::borrow::Cow;

use ekacache_core::bytes::{os_path, replace_all, split_whitespace};
use ekacache_core::env::Env;
use ekacache_core::fspath;
use ekacache_core::keys::key_environment;
use ekacache_core::store_path::{STORE_DIR, STORE_HASH_LENGTH, Store, is_store_path};

use super::parse::RustInvocation;

/// The 32nd byte of the placeholder hash of output `i ≥ 1` is byte `i` of this (the Nix base-32
/// alphabet). Output 0's placeholder hash is all `e`, as in `MaskOut`.
const INDEX_BYTES: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// The kinds of `-L [KIND=]PATH` whose directory the linker searches for `-l` libraries.
const NATIVE_KINDS: &[&[u8]] = &[b"native", b"all"];

/// Every kind rustc accepts; a value without one of these before `=` is a path of kind `all`.
const KINDS: &[&[u8]] = &[b"dependency", b"crate", b"native", b"framework", b"all"];

/// The build's output paths and their placeholders (§Linking crates, "Output paths").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outputs {
    /// `(name, path, placeholder)`, in output order.
    entries: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
}

impl Outputs {
    /// The outputs: `out`, then each word of `$outputs` not seen before. Output `i` (counting
    /// from 0, for `i < 32`) is masked when its variable is set to a store path root
    /// `STORE/<32 bytes>-<name>`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let mut names: Vec<&[u8]> = vec![b"out"];
        if let Some(list) = env.get("outputs") {
            for w in split_whitespace(list) {
                if !names.contains(&w) {
                    names.push(w);
                }
            }
        }
        let mut entries = Vec::new();
        for (i, name) in names.iter().enumerate().take(INDEX_BYTES.len()) {
            let Some(path) = getenv(env, name) else {
                continue;
            };
            if is_output_path(path) {
                entries.push((name.to_vec(), path.to_vec(), placeholder(i, path.len())));
            }
        }
        Self { entries }
    }

    /// No output is masked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `MaskOutputs(bytes)`: every occurrence of each output path replaced by its placeholder.
    #[must_use]
    pub fn mask<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        self.swap(bytes, false)
    }

    /// `UnmaskOutputs(bytes)`: the reverse.
    #[must_use]
    pub fn unmask<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        self.swap(bytes, true)
    }

    fn swap<'a>(&self, bytes: &'a [u8], back: bool) -> Cow<'a, [u8]> {
        let mut text = Cow::Borrowed(bytes);
        for (_, path, placeholder) in &self.entries {
            let (from, to) = if back {
                (placeholder, path)
            } else {
                (path, placeholder)
            };
            if ekacache_core::bytes::contains(&text, from) {
                text = Cow::Owned(replace_all(&text, from, to));
            }
        }
        text
    }

    /// The `outputs=` key field: `<name>=<placeholder>\n` for each masked output.
    #[must_use]
    pub fn key_field(&self) -> Vec<u8> {
        let mut f = b"outputs=".to_vec();
        for (name, _, placeholder) in &self.entries {
            f.extend_from_slice(name);
            f.push(b'=');
            f.extend_from_slice(placeholder);
            f.push(b'\n');
        }
        f
    }
}

fn getenv<'a>(env: &'a Env, name: &[u8]) -> Option<&'a [u8]> {
    env.pairs()
        .iter()
        .find(|(k, _)| k.as_slice() == name)
        .map(|(_, v)| v.as_slice())
}

/// `STORE/<32 bytes>-<name>` with a non-empty name and no `/` after `STORE/`.
fn is_output_path(p: &[u8]) -> bool {
    let h = STORE_DIR.len() + 1;
    is_store_path(p)
        && p.len() > h + STORE_HASH_LENGTH + 1
        && p[h + STORE_HASH_LENGTH] == b'-'
        && !p[h..].contains(&b'/')
}

/// `STORE/` + 31 × `e` + (`e` for output 0, else `INDEX_BYTES[i]`) + `-` + `e` × the name's
/// length: as long as the path it stands for.
fn placeholder(i: usize, len: usize) -> Vec<u8> {
    let h = STORE_DIR.len() + 1;
    let mut p = STORE_DIR.to_vec();
    p.push(b'/');
    p.extend(std::iter::repeat_n(b'e', STORE_HASH_LENGTH - 1));
    p.push(if i == 0 { b'e' } else { INDEX_BYTES[i] });
    p.push(b'-');
    p.extend(std::iter::repeat_n(b'e', len - h - STORE_HASH_LENGTH - 1));
    p
}

/// The directories of `-L native=PATH`, `-L all=PATH` and `-L PATH`, in argv order.
#[must_use]
pub fn native_dirs(inv: &RustInvocation) -> Vec<Vec<u8>> {
    let mut dirs = Vec::new();
    for v in &inv.lib_dirs {
        let (kind, path) = match v.iter().position(|&c| c == b'=') {
            Some(eq) if KINDS.contains(&&v[..eq]) => (&v[..eq], &v[eq + 1..]),
            _ => (&b"all"[..], &v[..]),
        };
        if NATIVE_KINDS.contains(&kind) {
            dirs.push(path.to_vec());
        }
    }
    dirs
}

/// The libraries in `dir` the linker may pick for `-l`: the names of regular files (symlinks
/// followed) that end in `.a` or `.so` or contain `.so.`, sorted bytewise. Nothing when the
/// directory cannot be read.
#[must_use]
pub fn native_libs(dir: &[u8]) -> Vec<Vec<u8>> {
    let Ok(rd) = std::fs::read_dir(os_path(dir)) else {
        return Vec::new();
    };
    let mut names: Vec<Vec<u8>> = rd
        .map_while(Result::ok)
        .map(|e| e.file_name().into_encoded_bytes())
        .filter(|n| {
            n.ends_with(b".a") || n.ends_with(b".so") || ekacache_core::bytes::contains(n, b".so.")
        })
        .filter(|n| std::fs::metadata(os_path(&fspath::join(dir, n))).is_ok_and(|m| m.is_file()))
        .collect();
    names.sort();
    names
}

/// What a link's key has besides a library crate's.
pub struct LinkInputs<'a> {
    pub outputs: &'a Outputs,
    /// `OnPath(<the last -C linker= value, or cc>)`.
    pub linker_path: &'a [u8],
}

/// The link fields, after the env fields (§Linking crates, "Key"): `link_key_args`, `linker=`,
/// `LIBRARY_PATH=`, `env=`, `outputs=` and one `native=` field per native search directory.
/// All but `outputs=` pass through `MaskOutputs`.
#[must_use]
pub fn link_fields(
    store: &Store,
    inv: &RustInvocation,
    env: &Env,
    link: &LinkInputs<'_>,
) -> Vec<Vec<u8>> {
    let masked_top = |v: &[u8]| -> Vec<u8> {
        match store.build_top() {
            Some(bt) => bt.mask(v).into_owned(),
            None => v.to_vec(),
        }
    };
    let mask = |f: Vec<u8>| link.outputs.mask(&f).into_owned();
    let mut fields: Vec<Vec<u8>> = inv
        .link_key_args
        .iter()
        .map(|a| mask(store.key(a)))
        .collect();
    fields.push(mask(cat(b"linker=", &store.tool_id(link.linker_path))));
    fields.push(mask(cat(
        b"LIBRARY_PATH=",
        &masked_top(env.get("LIBRARY_PATH").unwrap_or_default()),
    )));
    fields.push(mask(cat(
        b"env=",
        &masked_top(&key_environment(env.raw_entries(), true)),
    )));
    fields.push(link.outputs.key_field());
    for dir in native_dirs(inv) {
        let mut f = cat(b"native=", &store.key(&dir));
        f.push(b'\n');
        for name in native_libs(&dir) {
            let id = store
                .input_id(&fspath::join(&dir, &name))
                .unwrap_or_else(|| b"?".to_vec());
            f.extend_from_slice(&name);
            f.push(b'\t');
            f.extend_from_slice(&id);
            f.push(b'\n');
        }
        fields.push(mask(f));
    }
    fields
}

fn cat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = a.to_vec();
    v.extend_from_slice(b);
    v
}

fn le_u16(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from(u16::from_le_bytes(
        b.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn le_u32(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from(u32::from_le_bytes(
        b.get(at..at + 4)?.try_into().ok()?,
    )))
}

fn le_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// `true` when `bytes` is a 64-bit little-endian ELF file with a `PT_NOTE` segment holding a
/// note named `GNU` of type 3 (`NT_GNU_BUILD_ID`). A note's descriptor and the next note start
/// at a multiple of 8 in a segment aligned to 8, else of 4 (from the file's start). Anything that
/// does not parse is `false`.
#[must_use]
pub fn has_gnu_build_id(bytes: &[u8]) -> bool {
    build_id(bytes).unwrap_or(false)
}

fn build_id(b: &[u8]) -> Option<bool> {
    if b.get(..6)? != b"\x7fELF\x02\x01" {
        return Some(false);
    }
    let phoff = usize::try_from(le_u64(b, 32)?).ok()?;
    let phentsize = usize::try_from(le_u16(b, 54)?).ok()?;
    let phnum = usize::try_from(le_u16(b, 56)?).ok()?;
    if phentsize < 56 {
        return Some(false);
    }
    for n in 0..phnum {
        let ph = phoff.checked_add(n.checked_mul(phentsize)?)?;
        if le_u32(b, ph)? != 4 {
            continue;
        }
        let off = usize::try_from(le_u64(b, ph + 8)?).ok()?;
        let size = usize::try_from(le_u64(b, ph + 32)?).ok()?;
        let align: usize = if le_u64(b, ph + 48)? == 8 { 8 } else { 4 };
        let end = off.checked_add(size)?.min(b.len());
        let pad = |x: usize| x.checked_add(align - 1).map(|y| y & !(align - 1));
        let mut at = off;
        while at.checked_add(12)? <= end {
            let namesz = usize::try_from(le_u32(b, at)?).ok()?;
            let descsz = usize::try_from(le_u32(b, at + 4)?).ok()?;
            let kind = le_u32(b, at + 8)?;
            let name = b.get(at + 12..(at + 12).checked_add(namesz)?)?;
            if name == b"GNU\0" && kind == 3 {
                return Some(true);
            }
            // the descriptor and the next note start on the segment's alignment
            let desc = pad((at + 12).checked_add(namesz)?)?;
            at = pad(desc.checked_add(descsz)?)?;
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rustc::parse::parse_rust_invocation;

    fn store_path(hash: u8, name: &str) -> String {
        format!(
            "{}/{}-{name}",
            String::from_utf8(STORE_DIR.to_vec()).unwrap(),
            String::from_utf8(vec![hash; 32]).unwrap()
        )
    }

    #[test]
    fn outputs_are_masked_to_the_same_width() {
        let out = store_path(b'a', "pkg-1.0");
        let lib = store_path(b'b', "pkg-1.0-lib");
        let env = Env::from_pairs(&[
            ("outputs", "out lib  out dev"),
            ("out", out.as_str()),
            ("lib", lib.as_str()),
            ("dev", "/not/a/store/path"),
        ]);
        let o = Outputs::from_env(&env);
        let text = format!("-rpath {out}/lib:{lib}/lib:{out}");
        let masked = o.mask(text.as_bytes()).into_owned();
        let store = String::from_utf8(STORE_DIR.to_vec()).unwrap();
        let p0 = format!("{store}/{}-eeeeeee", "e".repeat(32));
        let p1 = format!("{store}/{}1-eeeeeeeeeee", "e".repeat(31));
        assert_eq!(
            String::from_utf8(masked.clone()).unwrap(),
            format!("-rpath {p0}/lib:{p1}/lib:{p0}")
        );
        assert_eq!(masked.len(), text.len());
        assert_eq!(o.unmask(&masked), text.as_bytes());
        assert_eq!(
            String::from_utf8(o.key_field()).unwrap(),
            format!("outputs=out={p0}\nlib={p1}\n")
        );
        // the same width under another hash and name: the same key and stored bytes
        let other = store_path(b'c', "pkg-2.0");
        let o2 = Outputs::from_env(&Env::from_pairs(&[("out", other.as_str())]));
        assert_eq!(o2.mask(other.as_bytes()), p0.as_bytes());
        assert_eq!(o2.unmask(p0.as_bytes()), other.as_bytes());
        // nothing set: no outputs, nothing changes
        let none = Outputs::from_env(&Env::default());
        assert!(matches!(none.mask(text.as_bytes()), Cow::Borrowed(_)));
        assert_eq!(none.key_field(), b"outputs=");
        // not a store path root
        let sub = format!("{out}/lib");
        assert_eq!(
            Outputs::from_env(&Env::from_pairs(&[("out", sub.as_str())])),
            Outputs::default()
        );
    }

    #[test]
    fn native_search_directories() {
        let inv = parse_rust_invocation(&[
            "-L",
            "dependency=/d",
            "-L",
            "native=/n",
            "-Lall=/a",
            "-L=/plain",
            "-L",
            "crate=/c",
            "-L",
            "weird=x",
        ]);
        assert_eq!(
            native_dirs(&inv),
            [&b"/n"[..], b"/a", b"/plain", b"weird=x"]
        );

        let dir = tempfile::tempdir().unwrap();
        for f in [
            "libz.a",
            "libz.so",
            "libz.so.1",
            "libz.so.1.3",
            "z.o",
            "libz.rlib",
        ] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        std::fs::create_dir(dir.path().join("sub.a")).unwrap();
        let d = dir.path().as_os_str().as_encoded_bytes();
        assert_eq!(
            native_libs(d),
            [&b"libz.a"[..], b"libz.so", b"libz.so.1", b"libz.so.1.3"]
        );
        assert_eq!(native_libs(b"/nonexistent/dir"), Vec::<Vec<u8>>::new());
    }

    /// An ELF64 header with one `PT_NOTE` program header over `notes`, aligned to `align`.
    fn elf_with_notes(notes: &[u8], align: u64) -> Vec<u8> {
        let mut b = vec![0u8; 64 + 56];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        b[64..68].copy_from_slice(&4u32.to_le_bytes());
        b[72..80].copy_from_slice(&120u64.to_le_bytes());
        b[96..104].copy_from_slice(&(notes.len() as u64).to_le_bytes());
        b[112..120].copy_from_slice(&align.to_le_bytes());
        b.extend_from_slice(notes);
        b
    }

    fn note(name: &[u8], kind: u32, desc: &[u8], align: usize) -> Vec<u8> {
        let mut n = Vec::new();
        n.extend_from_slice(&(name.len() as u32).to_le_bytes());
        n.extend_from_slice(&(desc.len() as u32).to_le_bytes());
        n.extend_from_slice(&kind.to_le_bytes());
        n.extend_from_slice(name);
        while n.len() % align != 0 {
            n.push(0);
        }
        n.extend_from_slice(desc);
        while n.len() % align != 0 {
            n.push(0);
        }
        n
    }

    #[test]
    fn gnu_build_ids() {
        let abi = note(b"GNU\0", 1, &[0; 16], 4);
        let id = note(b"GNU\0", 3, &[7; 20], 4);
        assert!(has_gnu_build_id(&elf_with_notes(
            &[abi.clone(), id].concat(),
            4
        )));
        assert!(!has_gnu_build_id(&elf_with_notes(&abi, 4)));
        // another owner's type 3, and an 8-aligned segment
        assert!(!has_gnu_build_id(&elf_with_notes(
            &note(b"Go\0\0", 3, &[1; 8], 4),
            4
        )));
        let props = note(b"GNU\0", 5, &[0; 12], 8);
        let id8 = note(b"GNU\0", 3, &[7; 20], 8);
        assert!(has_gnu_build_id(&elf_with_notes(&[props, id8].concat(), 8)));
        // not ELF, truncated, a note running past the end
        assert!(!has_gnu_build_id(b"#!/bin/sh\n"));
        assert!(!has_gnu_build_id(&elf_with_notes(&[], 4)[..70]));
        let mut long = note(b"GNU\0", 3, &[7; 20], 4);
        long[0] = 200;
        assert!(!has_gnu_build_id(&elf_with_notes(&long, 4)));
    }
    /// The premise of the output placeholders, with the real rustc and linker: a binary linked
    /// with another `$out` of the same width differs only in that path, and `--build-id` is
    /// found.
    #[test]
    fn real_links_differ_only_in_the_output_path() {
        // links are cached on Linux only (§Linking crates): on macOS they get a .dSYM and an
        // ad-hoc signature, and ld64's LC_UUID hashes the whole image
        if cfg!(target_vendor = "apple") {
            eprintln!("links are not cached on Apple hosts: skipped");
            return;
        }
        let have = std::process::Command::new("rustc")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !have {
            eprintln!("no rustc on PATH: skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("main.rs");
        std::fs::write(&src, "fn main() { println!(\"hi\"); }\n").unwrap();
        let bin = dir.path().join("main");
        let build = |out: &str, extra: &[&str]| -> Option<Vec<u8>> {
            let st = std::process::Command::new("rustc")
                .args(["--edition=2021", "-o"])
                .arg(&bin)
                .arg(&src)
                .arg(format!("-Clink-arg=-Wl,-rpath,{out}/lib"))
                .args(extra)
                .status()
                .ok()?;
            st.success().then(|| std::fs::read(&bin).unwrap())
        };
        let a = store_path(b'a', "pkg-1.0");
        let b = store_path(b'b', "pkg-1.1");
        let (Some(bin_a), Some(bin_b)) = (build(&a, &[]), build(&b, &[])) else {
            eprintln!("rustc could not link: skipped");
            return;
        };
        assert_ne!(bin_a, bin_b);
        let oa = Outputs::from_env(&Env::from_pairs(&[("out", a.as_str())]));
        let ob = Outputs::from_env(&Env::from_pairs(&[("out", b.as_str())]));
        assert_eq!(oa.mask(&bin_a), ob.mask(&bin_b));
        assert_eq!(ob.unmask(&oa.mask(&bin_a)), &bin_b[..]);
        assert!(!has_gnu_build_id(&bin_a));
        let with_id = build(&a, &["-Clink-arg=-Wl,--build-id=sha1"]).unwrap();
        assert!(has_gnu_build_id(&with_id));
    }
}

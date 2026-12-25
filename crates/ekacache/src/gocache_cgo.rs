//! Native outputs of `ec gocacheprog` keyed on the C environment as well as Go's ActionID
//! (`behaviors/ec-gocacheprog.md §Adopted: the C environment in keys for native outputs`,
//! ADOPTED Q-GO-9, 2026-12-25; `spec/gocache.qnt` `nativeHitSameEnv`).
//!
//! - **§Native bodies**: [`is_native`]. An ELF or Mach-O body, a thin archive, or an `ar`
//!   archive with such a member, or a malformed one. Go's own objects start with `go object`.
//! - **§The fingerprint (`CEnv`)**: [`cenv`], computed once per session. The resolved
//!   `CC`/`CXX`/`FC`, then the `NIX_*` (less `KeyEnvironment`'s volatile names and
//!   `NIX_MAIN_PROGRAM`), `PKG_CONFIG*`, `*_DEPLOYMENT_TARGET` and compiler path entries, each
//!   with the build's outputs (`MaskOutputs`, `ec-rustc-mode.md §Linking crates`) and the build
//!   directory (`MaskBuildTop`) masked, sorted.
//! - **§Keys**: [`salted_key`] (`go/ac/<hex>`) and [`MARKER`] (the `go/a/` value `cgo`).
//!   `gocache.rs` does the §put and §get sequences.

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;

use ekacache_core::build_top::BuildTop;
use ekacache_core::bytes::split_whitespace;
use ekacache_core::env::Env;
use ekacache_core::hasher::Hasher;
use ekacache_core::keys::VOLATILE;

use crate::rustc::link::Outputs;

/// The `go/a/` value that says "look under `go/ac/`" (§Keys). OutputIDs are 32 bytes, so it
/// cannot be one.
pub const MARKER: &[u8] = b"cgo";

/// `go/ac/<Hasher().Field(action).Field(CEnv).Finish().hex>` (§Keys); `action_hex` is the
/// lowercase hex of the ActionID.
#[must_use]
pub fn salted_key(action_hex: &[u8], cenv: &[u8]) -> Vec<u8> {
    let d = Hasher::new().field(action_hex).field(cenv).finish();
    let mut k = b"go/ac/".to_vec();
    k.extend_from_slice(&d.hex());
    k
}

/// Kept whole (§The fingerprint, `CEnvEntries`).
const COMPILER_VARS: [&[u8]; 8] = [
    b"CPATH",
    b"C_INCLUDE_PATH",
    b"CPLUS_INCLUDE_PATH",
    b"OBJC_INCLUDE_PATH",
    b"GCC_EXEC_PREFIX",
    b"COMPILER_PATH",
    b"LIBRARY_PATH",
    b"SDKROOT",
];

/// Go's `cfg.DefaultCC` and `DefaultCXX`.
const DEFAULT_CC: &str = if cfg!(target_os = "macos") {
    "clang"
} else {
    "gcc"
};
const DEFAULT_CXX: &str = if cfg!(target_os = "macos") {
    "clang++"
} else {
    "g++"
};

/// `CEnv`, as lowercase hex (§The fingerprint).
#[must_use]
pub fn cenv(env: &Env) -> Vec<u8> {
    let mut h = Hasher::new();
    h.field(b"cenv=1");
    for (var, default) in [("CC", DEFAULT_CC), ("CXX", DEFAULT_CXX), ("FC", "gfortran")] {
        let mut f = format!("{var}=").into_bytes();
        f.extend_from_slice(&tool(env, env.non_empty(var), default.as_bytes()));
        h.field(&f);
    }
    for e in cenv_entries(env) {
        h.field(&e);
    }
    h.finish().hex()
}

/// `Tool(value, default)`: the first word, `Real` of itself when it has a `/`, else of its
/// first match on `$PATH`, else the word.
fn tool(env: &Env, value: Option<&[u8]>, default: &[u8]) -> Vec<u8> {
    let value = value.unwrap_or(default);
    let Some(&word) = split_whitespace(value).first() else {
        return Vec::new();
    };
    if word.contains(&b'/') {
        return real(word);
    }
    let found = env.get("PATH").and_then(|path| {
        path.split(|&c| c == b':')
            .filter(|d| !d.is_empty())
            .map(|d| {
                let mut p = d.to_vec();
                p.push(b'/');
                p.extend_from_slice(word);
                p
            })
            .find(|p| is_executable_file(p))
    });
    found.map_or_else(|| word.to_vec(), |p| real(&p))
}

fn is_executable_file(p: &[u8]) -> bool {
    std::fs::metadata(std::ffi::OsStr::from_bytes(p))
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `Real(p)`: every symlink resolved, or `p` when that fails. Store hashes are kept, in both
/// identity modes: they pin the compiler (`ToolId` would mask them in content mode).
fn real(p: &[u8]) -> Vec<u8> {
    std::fs::canonicalize(std::ffi::OsStr::from_bytes(p))
        .map_or_else(|_| p.to_vec(), |r| r.into_os_string().into_vec())
}

/// `CEnvEntries(environ)`: the kept `NAME=value` entries, masked, sorted bytewise.
#[must_use]
pub fn cenv_entries(env: &Env) -> Vec<Vec<u8>> {
    let outputs = Outputs::from_env(env);
    let build_top = BuildTop::from_env(env);
    let mut kept: Vec<Vec<u8>> = env
        .raw_entries()
        .filter(|entry| {
            let name = entry
                .iter()
                .position(|&c| c == b'=')
                .map_or(&entry[..], |i| &entry[..i]);
            COMPILER_VARS.contains(&name)
                || name.ends_with(b"_DEPLOYMENT_TARGET")
                || name.starts_with(b"PKG_CONFIG")
                || (name.starts_with(b"NIX_")
                    && !VOLATILE.contains(&name)
                    && name != b"NIX_MAIN_PROGRAM")
        })
        .map(|entry| {
            let masked = outputs.mask(&entry).into_owned();
            match &build_top {
                Some(bt) => bt.mask(&masked).into_owned(),
                None => masked,
            }
        })
        .collect();
    kept.sort();
    kept
}

const MACHO: [[u8; 4]; 4] = [
    [0xfe, 0xed, 0xfa, 0xce],
    [0xfe, 0xed, 0xfa, 0xcf],
    [0xce, 0xfa, 0xed, 0xfe],
    [0xcf, 0xfa, 0xed, 0xfe],
];

fn is_native_object(b: &[u8]) -> bool {
    b.starts_with(b"\x7fELF") || MACHO.iter().any(|m| b.starts_with(m))
}

/// ASCII decimal padded with spaces; `None` for anything else, an empty field included.
fn parse_decimal(field: &[u8]) -> Option<usize> {
    let digits = field.trim_ascii_end().trim_ascii_start();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// `IsNative(body)` (§Native bodies).
#[must_use]
pub fn is_native(body: &[u8]) -> bool {
    if is_native_object(body) || body.starts_with(b"!<thin>\n") {
        return true;
    }
    let Some(mut rest) = body.strip_prefix(b"!<arch>\n") else {
        return false;
    };
    // a malformed archive counts as native: a hit lost, never a wrong one
    while !rest.is_empty() {
        if rest.len() < 60 {
            return true;
        }
        let Some(size) = parse_decimal(&rest[48..58]) else {
            return true;
        };
        let data = &rest[60..];
        if size > data.len() {
            return true;
        }
        let data = &data[..size];
        // BSD long names: `#1/<n>`, the name is the first n bytes of the data
        let skip = match rest[..16].strip_prefix(b"#1/") {
            Some(n) => match parse_decimal(n) {
                Some(n) if n <= size => n,
                _ => return true,
            },
            None => 0,
        };
        if is_native_object(&data[skip..]) {
            return true;
        }
        let mut next = 60 + size;
        if size % 2 == 1 && rest.len() > next {
            next += 1;
        }
        rest = &rest[next..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, data: &[u8]) -> Vec<u8> {
        member_sized(name, &data.len().to_string(), data)
    }

    fn member_sized(name: &str, size: &str, data: &[u8]) -> Vec<u8> {
        let mut h =
            format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n", 0, 0, 0, 644).into_bytes();
        h.extend_from_slice(data);
        if data.len() % 2 == 1 {
            h.push(b'\n');
        }
        h
    }

    fn archive(members: &[Vec<u8>]) -> Vec<u8> {
        let mut a = b"!<arch>\n".to_vec();
        for m in members {
            a.extend_from_slice(m);
        }
        a
    }

    /// §Native bodies, the vector table.
    #[test]
    fn native_vectors() {
        let pkgdef = member("__.PKGDEF", b"go object linux amd64\n");
        let go_o = member("_go_.o", b"go object linux amd64 x");
        let elf = member("_x001.o", b"\x7fELF\x02\x01\x01");
        assert!(is_native(b"\x7fELF...."));
        for m in MACHO {
            assert!(is_native(&m));
        }
        assert!(!is_native(&archive(&[pkgdef.clone(), go_o.clone()])));
        assert!(is_native(&archive(&[pkgdef.clone(), go_o.clone(), elf])));
        assert!(is_native(&archive(&[member_sized("x.o", "abc", b"")])));
        assert!(!is_native(b"!<arch>\n"));
        assert!(is_native(b"!<thin>\n/x.o"));
        assert!(!is_native(b"text output"));
        assert!(!is_native(b"./a.go\n./b.go\n"));
        assert!(!is_native(b""));
    }

    #[test]
    fn malformed_archives_are_native() {
        let go_o = member("_go_.o", b"go object");
        // 1 to 59 bytes where a header should be
        let mut short = archive(std::slice::from_ref(&go_o));
        short.extend_from_slice(b"junk");
        assert!(is_native(&short));
        // a size past the end
        let mut long = archive(std::slice::from_ref(&go_o));
        long.extend_from_slice(&member_sized("x.o", "999", b"")[..60]);
        assert!(is_native(&long));
        // an empty size field
        assert!(is_native(&archive(&[member_sized("x.o", "", b"")])));
        // a BSD name length past the data, or not a number
        assert!(is_native(&archive(&[member("#1/40", b"short")])));
        assert!(is_native(&archive(&[member("#1/x", b"short")])));
    }

    #[test]
    fn bsd_names_and_padding() {
        // the magic is checked after the name
        let mut data = b"_x001.o\0".to_vec();
        data.extend_from_slice(b"\xcf\xfa\xed\xfe....");
        assert!(is_native(&archive(&[member("#1/8", &data)])));
        let mut go = b"_go_.o\0\0".to_vec();
        go.extend_from_slice(b"go object");
        assert!(!is_native(&archive(&[member("#1/8", &go)])));
        // an odd member is padded, and the next one is still found
        let odd = member("a.o", b"go object x");
        assert!(is_native(&archive(&[
            odd.clone(),
            member("b.o", b"\x7fELF")
        ])));
        // an odd last member without its pad byte ends the walk cleanly
        let mut a = archive(&[odd]);
        a.pop();
        assert!(!is_native(&a));
    }

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env::from_pairs(pairs)
    }

    const OUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x";
    const DEV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x-dev";
    const O: &str = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-e";

    /// §The fingerprint, the `CEnvEntries` vector.
    #[test]
    fn cenv_entries_vector() {
        let ldflags = format!("-rpath {OUT}/lib -L/nix/store/bbb-z/lib");
        let cflags = format!("-isystem {DEV}/include");
        let e = env(&[
            ("out", OUT),
            ("outputs", "out dev"),
            ("dev", DEV),
            ("PATH", "/bin"),
            ("NIX_BUILD_TOP", "/build"),
            ("NIX_MAIN_PROGRAM", "x"),
            ("NIX_LDFLAGS", &ldflags),
            ("NIX_CFLAGS_COMPILE", &cflags),
            ("PKG_CONFIG_PATH", "/nix/store/ccc-y-dev/lib/pkgconfig"),
            ("CGO_CFLAGS", "-O2 -g"),
        ]);
        let got: Vec<String> = cenv_entries(&e)
            .into_iter()
            .map(|b| String::from_utf8(b).unwrap())
            .collect();
        assert_eq!(
            got,
            [
                // in order: `$out` masks the start of `$dev` first
                format!("NIX_CFLAGS_COMPILE=-isystem {O}-dev/include"),
                format!("NIX_LDFLAGS=-rpath {O}/lib -L/nix/store/bbb-z/lib"),
                "PKG_CONFIG_PATH=/nix/store/ccc-y-dev/lib/pkgconfig".to_owned(),
            ]
        );
    }

    #[test]
    fn cenv_entries_names_and_build_top() {
        let e = env(&[
            ("NIX_BUILD_TOP", "/tmp/nix-build-1"),
            ("NIX_CFLAGS_COMPILE", "-I/tmp/nix-build-1/inc"),
            ("SDKROOT", "/sdk"),
            ("MACOSX_DEPLOYMENT_TARGET", "11.0"),
            ("LIBRARY_PATH", "/lib"),
            ("CPATH", "/inc"),
            ("NIX_SSL_CERT_FILE", "/cert"),
            ("HOME", "/home"),
        ]);
        let got: Vec<String> = cenv_entries(&e)
            .into_iter()
            .map(|b| String::from_utf8(b).unwrap())
            .collect();
        assert_eq!(
            got,
            [
                "CPATH=/inc",
                "LIBRARY_PATH=/lib",
                "MACOSX_DEPLOYMENT_TARGET=11.0",
                "NIX_CFLAGS_COMPILE=-I/build/inc",
                "SDKROOT=/sdk",
            ]
        );
    }

    #[test]
    fn cenv_masks_outputs_and_tracks_the_c_environment() {
        let base = |out: &str, cflags: &str| {
            env(&[
                ("out", out),
                ("CC", "/no/such/cc -m64"),
                ("NIX_LDFLAGS", &format!("-rpath {out}/lib")),
                ("NIX_CFLAGS_COMPILE", cflags),
            ])
        };
        let a = cenv(&base(OUT, "-frandom-seed=1"));
        // another derivation of the same width: the same fingerprint
        let other = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-x";
        assert_eq!(a, cenv(&base(other, "-frandom-seed=1")));
        // the seed, or any other C flag, changes it
        assert_ne!(a, cenv(&base(OUT, "-frandom-seed=2")));
        // as does the compiler
        let mut e = base(OUT, "-frandom-seed=1");
        e.set("CC", "/no/such/other-cc");
        assert_ne!(a, cenv(&e));
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn tool_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let real_cc = bin.join("real-cc");
        std::fs::write(&real_cc, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real_cc, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&real_cc, bin.join("cc")).unwrap();
        // not executable: skipped
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("cc"), "").unwrap();
        let path = format!("::{}:{}", plain.display(), bin.display());
        let e = env(&[("PATH", &path)]);
        let want = std::fs::canonicalize(&real_cc).unwrap();
        let want = want.as_os_str().as_bytes();
        assert_eq!(tool(&e, Some(b"cc -m64"), b"gcc"), want);
        assert_eq!(tool(&e, None, b"cc"), want);
        let by_path = format!("{} --flag", bin.join("cc").display());
        assert_eq!(tool(&e, Some(by_path.as_bytes()), b"gcc"), want);
        // no match: the word itself, quotes not interpreted
        assert_eq!(tool(&e, Some(b"\"nope\" x"), b"gcc"), b"\"nope\"");
        assert_eq!(tool(&e, Some(b"/no/such/cc"), b"gcc"), b"/no/such/cc");
    }

    #[test]
    fn salted_keys() {
        let k = salted_key(b"ab", b"00");
        assert!(k.starts_with(b"go/ac/"));
        assert_eq!(k.len(), 6 + 32);
        assert_ne!(k, salted_key(b"ab", b"01"));
        assert_ne!(k, salted_key(b"ac", b"00"));
    }
}

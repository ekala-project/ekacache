//! Value families (`implementation/17-delta-compression.md` §Families): a 16-byte digest of
//! the parts of a compile that stay the same across a rebuild of the same output, which would
//! let ecd pick an earlier value to store a new one as a delta against.
//!
//! This is the C0 measurement step of that proposal, which is not adopted: nothing in ec's
//! pipeline calls these functions, and nothing reaches the wire or the log. The
//! `families` example computes them from a compile log, for the delta simulator.

use ekacache_core::fspath;
use ekacache_core::hasher::{Digest, Hasher};

use crate::cc::Invocation;
use crate::process::ProcEnv;

/// A path as the family sees it: made absolute against `cwd`, normalised lexically, and, when
/// under `build_top`, with that prefix and the next component removed. The next component is
/// the source root, which a tarball names with its version (`sqlite-autoconf-3500300`). A
/// file directly in `build_top` keeps its name.
#[must_use]
pub fn family_path(p: &[u8], cwd: &[u8], build_top: Option<&[u8]>) -> Vec<u8> {
    let Some(abs) = fspath::absolute_in(p, cwd) else {
        return Vec::new();
    };
    let abs = fspath::normalize(&abs);
    let Some(top) = build_top.filter(|t| fspath::is_absolute(t)) else {
        return abs;
    };
    let top = fspath::normalize(top);
    let top = top.strip_suffix(b"/").unwrap_or(&top);
    let Some(rel) = abs
        .strip_prefix(top)
        .and_then(|r| r.strip_prefix(b"/"))
        .filter(|r| !r.is_empty())
    else {
        return abs;
    };
    match rel.iter().position(|&c| c == b'/') {
        Some(i) => rel[i + 1..].to_vec(),
        None => rel.to_vec(),
    }
}

/// The family of a cc value: `"cc"`, the key class (`o/`, `e/`, `d/`), the source through
/// [`family_path`], and `$pname` (empty when unset).
///
/// The output is left out: a source compiled into two outputs (libtool's PIC and non-PIC
/// objects, curl's `libcurl` and `libcurlu`) gives near-identical values, and one family lets
/// the second be a delta against the first (17 §C0 results).
#[must_use]
pub fn cc_family(
    class: &[u8],
    source: &[u8],
    cwd: &[u8],
    build_top: Option<&[u8]>,
    pname: &[u8],
) -> Digest {
    Hasher::new()
        .field(b"cc")
        .field(class)
        .field(&family_path(source, cwd, build_top))
        .field(pname)
        .finish()
}

/// [`cc_family`] of a classified compile, with `$NIX_BUILD_TOP` and `$pname` from `env`.
/// `None` when the compile has no single source or no output (a link, a query, `-E` to
/// stdout).
#[must_use]
pub fn cc_family_of(class: &[u8], inv: &Invocation, cwd: &[u8], env: &ProcEnv) -> Option<Digest> {
    if !inv.compile_only || inv.to_stdout || inv.source.is_empty() || inv.output.is_empty() {
        return None;
    }
    Some(cc_family(
        class,
        &inv.source,
        cwd,
        env.get("NIX_BUILD_TOP"),
        env.get("pname").unwrap_or_default(),
    ))
}

/// The family of a rustc value: `"rs"`, the key class, `--crate-name`, the `--crate-type`s in
/// the order given, and `--target` (empty when unset).
#[must_use]
pub fn rustc_family<T: AsRef<[u8]>>(
    class: &[u8],
    crate_name: &[u8],
    crate_types: &[T],
    target: &[u8],
) -> Digest {
    let mut h = Hasher::new();
    h.field(b"rs").field(class).field(crate_name);
    h.field(crate_types.len().to_string().as_bytes());
    for t in crate_types {
        h.field(t.as_ref());
    }
    h.field(target).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOP: Option<&[u8]> = Some(b"/build");

    #[test]
    fn paths_lose_the_build_top_and_the_source_root() {
        for (p, cwd, want) in [
            ("src/x.c", "/build/zstd-1.5.7/lib", "lib/src/x.c"),
            ("../lib/x.o", "/build/zstd-1.5.7/build", "lib/x.o"),
            ("sqlite-autoconf-3500400/sqlite3.c", "/build", "sqlite3.c"),
            ("/build/curl-8.19.0/lib/a.c", "/elsewhere", "lib/a.c"),
            ("x.c", "/build", "x.c"),
            ("x.c", "/tmp/w", "/tmp/w/x.c"),
            ("/buildx/y/z.c", "/", "/buildx/y/z.c"),
            ("a/./b/../c.c", "/build/s", "a/c.c"),
        ] {
            assert_eq!(
                family_path(p.as_bytes(), cwd.as_bytes(), TOP),
                want.as_bytes(),
                "{p} in {cwd}"
            );
        }
        assert_eq!(family_path(b"x.c", b"/w", None), b"/w/x.c");
        assert_eq!(family_path(b"x.c", b"/w", Some(b"/build/")), b"/w/x.c");
        assert_eq!(family_path(b"s/x.c", b"/build", Some(b"/build/")), b"x.c");
        assert_eq!(family_path(b"", b"/w", TOP), b"");
    }

    #[test]
    fn a_version_bump_keeps_the_family() {
        let a = cc_family(b"o/", b"src/a.c", b"/build/p-1.0", TOP, b"p");
        let b = cc_family(b"o/", b"src/a.c", b"/build/p-1.1", TOP, b"p");
        assert_eq!(a, b);
        let spelled = cc_family(b"o/", b"p-1.1/src/a.c", b"/build", TOP, b"p");
        assert_eq!(a, spelled);
    }

    #[test]
    fn two_outputs_of_one_source_share_a_family() {
        let env = ProcEnv::new(ekacache_core::env::Env::from_pairs(&[
            ("NIX_BUILD_TOP", "/build"),
            ("pname", "curl"),
        ]));
        let of = |args: &[&str]| {
            let inv = crate::cc::parse_invocation(args, &env);
            cc_family_of(b"o/", &inv, b"/build/curl-8.19.0/lib", &env)
        };
        let lib = of(&["-c", "-fPIC", "-o", ".libs/libcurl_la-ftp.o", "ftp.c"]);
        let unit = of(&["-c", "-DUNITTESTS", "-o", "libcurlu_la-ftp.o", "ftp.c"]);
        assert!(lib.is_some());
        assert_eq!(lib, unit);
        assert_eq!(of(&["-E", "ftp.c"]), None);
        assert_eq!(of(&["-o", "curl", "a.o", "b.o"]), None);
    }

    #[test]
    fn each_field_separates_families() {
        let base = cc_family(b"o/", b"a.c", b"/build/s", TOP, b"p");
        for other in [
            cc_family(b"e/", b"a.c", b"/build/s", TOP, b"p"),
            cc_family(b"o/", b"b.c", b"/build/s", TOP, b"p"),
            cc_family(b"o/", b"a.c", b"/build/s", TOP, b"q"),
            cc_family(b"o/", b"a.c", b"/build/s/t", TOP, b"p"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn rustc_families_count_their_crate_types() {
        let lib = rustc_family(b"o/", b"iets", &[b"lib"], b"");
        assert_eq!(lib, rustc_family(b"o/", b"iets", &[b"lib"], b""));
        assert_ne!(
            lib,
            rustc_family(b"o/", b"iets", &[&b"lib"[..], &b""[..]], b"")
        );
        assert_ne!(lib, rustc_family(b"o/", b"iets", &[b"rlib"], b""));
        assert_ne!(
            lib,
            rustc_family(b"o/", b"iets", &[b"lib"], b"x86_64-unknown-linux-gnu")
        );
        assert_ne!(lib, rustc_family::<&[u8]>(b"o/", b"iets", &[], b"lib"));
    }
}

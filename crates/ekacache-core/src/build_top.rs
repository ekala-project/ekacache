//! The build directory under one spelling (`behaviors/ec-rustc-mode.md §Relocatable keys`,
//! adopted 2026-12-14).
//!
//! A Linux sandbox always presents the build directory as `/build`. Nix on macOS, and any
//! unsandboxed build, uses a fresh `/nix/var/nix/builds/nix-<pid>-<n>` every time, so a key that
//! spells the directory out never matches across builds. `BuildTop` swaps that prefix for
//! `/build` in key text and back again in what a hit writes or a lookup reads.

use std::borrow::Cow;

use crate::env::Env;
use crate::fspath;

/// The spelling a masked build directory takes: the sandbox's own, so sandboxed keys are
/// unchanged.
pub const PLACEHOLDER: &[u8] = b"/build";

/// What may come before a path in key text, a dep-info file or an env value.
const BEFORE: &[u8] = b" \t\n=:\"',;(";

/// A path starts a word at the start of the text, after a byte of `BEFORE`, or glued to an
/// option: after `-` and ASCII letters (`-I`, `-isystem`, `-L`) that themselves start the text
/// or follow a byte of `BEFORE`.
fn starts_word(text: &[u8], at: usize) -> bool {
    if at == 0 || BEFORE.contains(&text[at - 1]) {
        return true;
    }
    let letters = text[..at]
        .iter()
        .rev()
        .take_while(|c| c.is_ascii_alphabetic())
        .count();
    let dash = at - letters;
    letters > 0
        && dash > 0
        && text[dash - 1] == b'-'
        && (dash == 1 || BEFORE.contains(&text[dash - 2]))
}

/// What may follow a whole directory in such text (`=`: `--remap-path-prefix=<dir>=<to>`).
const AFTER: &[u8] = b"/ \t\n\\:\"';,)]}>=";

/// `$NIX_BUILD_TOP`, when it is a directory other than `/build`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildTop {
    top: Vec<u8>,
}

impl BuildTop {
    /// From `NIX_BUILD_TOP`: set, absolute, and after lexical normalisation neither `/` nor
    /// `/build`. Otherwise there is nothing to mask.
    #[must_use]
    pub fn from_env(env: &Env) -> Option<Self> {
        Self::new(env.get("NIX_BUILD_TOP")?)
    }

    /// `top` normalised, or `None` as for `from_env`.
    #[must_use]
    pub fn new(top: &[u8]) -> Option<Self> {
        if top.first() != Some(&b'/') {
            return None;
        }
        let mut top = fspath::normalize(top);
        while top.len() > 1 && top.last() == Some(&b'/') {
            top.pop();
        }
        (top.len() > 1 && top != PLACEHOLDER).then_some(Self { top })
    }

    /// The real directory.
    #[must_use]
    pub fn top(&self) -> &[u8] {
        &self.top
    }

    /// `MaskBuildTop(text)`: every whole occurrence of the build directory becomes `/build`.
    #[must_use]
    pub fn mask<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        swap(text, &self.top, PLACEHOLDER)
    }

    /// `UnmaskBuildTop(text)`: every whole occurrence of `/build` becomes the build directory.
    #[must_use]
    pub fn unmask<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        swap(text, PLACEHOLDER, &self.top)
    }
}

/// Replace `from` by `to` where it starts at a word boundary and ends the text or is followed by
/// a byte of `AFTER`. Scanning resumes after the replacement.
fn swap<'a>(text: &'a [u8], from: &[u8], to: &[u8]) -> Cow<'a, [u8]> {
    let whole = |at: usize| {
        let end = at + from.len();
        starts_word(text, at) && (end == text.len() || AFTER.contains(&text[end]))
    };
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut at = 0;
    while at + from.len() <= text.len() {
        if text[at..].starts_with(from) && whole(at) {
            let o = out.get_or_insert_with(|| Vec::with_capacity(text.len()));
            o.extend_from_slice(&text[copied..at]);
            o.extend_from_slice(to);
            at += from.len();
            copied = at;
        } else {
            at += 1;
        }
    }
    match out {
        None => Cow::Borrowed(text),
        Some(mut o) => {
            o.extend_from_slice(&text[copied..]);
            Cow::Owned(o)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOP: &[u8] = b"/nix/var/nix/builds/nix-123-456";

    fn s(b: &[u8]) -> &str {
        std::str::from_utf8(b).unwrap()
    }

    #[test]
    fn only_a_real_other_directory_is_masked() {
        let env = |v: &str| Env::from_pairs(&[("NIX_BUILD_TOP", v)]);
        assert_eq!(BuildTop::from_env(&Env::default()), None);
        assert_eq!(BuildTop::from_env(&env("")), None);
        assert_eq!(BuildTop::from_env(&env("rel/dir")), None);
        assert_eq!(BuildTop::from_env(&env("/")), None);
        assert_eq!(BuildTop::from_env(&env("/build")), None);
        assert_eq!(BuildTop::from_env(&env("/build/")), None);
        assert_eq!(
            BuildTop::from_env(&env("/tmp/./nix-build-1//"))
                .unwrap()
                .top(),
            b"/tmp/nix-build-1"
        );
    }

    #[test]
    fn whole_directories_in_key_text() {
        let bt = BuildTop::new(TOP).unwrap();
        let cases: [(&str, &str); 7] = [
            ("/nix/var/nix/builds/nix-123-456", "/build"),
            ("/nix/var/nix/builds/nix-123-456/source", "/build/source"),
            (
                "--extern=a=/nix/var/nix/builds/nix-123-456/t/liba.rlib",
                "--extern=a=/build/t/liba.rlib",
            ),
            (
                "-Lnative=/nix/var/nix/builds/nix-123-456/out",
                "-Lnative=/build/out",
            ),
            // another build's directory with this one as a prefix is not this one
            (
                "/nix/var/nix/builds/nix-123-4567/x",
                "/nix/var/nix/builds/nix-123-4567/x",
            ),
            // nor is it inside another path
            (
                "/x/nix/var/nix/builds/nix-123-456/y",
                "/x/nix/var/nix/builds/nix-123-456/y",
            ),
            (
                "a: /nix/var/nix/builds/nix-123-456/s.rs \\\n /nix/var/nix/builds/nix-123-456/g.rs\n",
                "a: /build/s.rs \\\n /build/g.rs\n",
            ),
        ];
        for (text, masked) in cases {
            assert_eq!(s(&bt.mask(text.as_bytes())), masked, "{text}");
        }
        assert!(matches!(bt.mask(b"/nix/store/x/build/y"), Cow::Borrowed(_)));
    }

    #[test]
    fn glued_options() {
        let bt = BuildTop::new(TOP).unwrap();
        let cases: [(&str, &str); 6] = [
            ("-I/nix/var/nix/builds/nix-123-456/inc", "-I/build/inc"),
            ("-isystem/nix/var/nix/builds/nix-123-456", "-isystem/build"),
            ("-L/nix/var/nix/builds/nix-123-456/lib", "-L/build/lib"),
            // a glued option's value must start with the directory itself
            (
                "-I/x/nix/var/nix/builds/nix-123-456",
                "-I/x/nix/var/nix/builds/nix-123-456",
            ),
            (
                "a/nix/var/nix/builds/nix-123-456",
                "a/nix/var/nix/builds/nix-123-456",
            ),
            (
                "-I/nix/var/nix/builds/nix-123-4567",
                "-I/nix/var/nix/builds/nix-123-4567",
            ),
        ];
        for (arg, masked) in cases {
            assert_eq!(s(&bt.mask(arg.as_bytes())), masked, "{arg}");
        }
        // in an env value, and back
        let flags = b"NIX_LDFLAGS=-L/nix/var/nix/builds/nix-123-456/lib -lfoo";
        let masked = bt.mask(flags).into_owned();
        assert_eq!(s(&masked), "NIX_LDFLAGS=-L/build/lib -lfoo");
        assert_eq!(bt.unmask(&masked), &flags[..]);
        // a word that is not an option, or a dash inside a word, is no boundary
        assert_eq!(
            s(&bt.mask(b"x-I/nix/var/nix/builds/nix-123-456 foo/nix/var/nix/builds/nix-123-456")),
            "x-I/nix/var/nix/builds/nix-123-456 foo/nix/var/nix/builds/nix-123-456"
        );
    }

    #[test]
    fn unmask_reverses_mask_on_whole_placeholders() {
        let bt = BuildTop::new(TOP).unwrap();
        let text = b"t.d: /nix/var/nix/builds/nix-123-456/s.rs /nix/store/h-v/build.rs\n";
        let masked = bt.mask(text).into_owned();
        assert_eq!(s(&masked), "t.d: /build/s.rs /nix/store/h-v/build.rs\n");
        assert_eq!(bt.unmask(&masked), &text[..]);
        // `/build` inside a path, or as the start of a longer name, stays
        assert_eq!(s(&bt.unmask(b"/x/build/y /buildx")), "/x/build/y /buildx");
    }
}

//! The cc request key k1 (`behaviors/ec-cc-mode.md §Request key (k1)`, §Relocatable keys,
//! `behaviors/ec-keys.md §k1 field sequences`, `cc_mode.cc:98-128`).

use std::borrow::Cow;

use ekacache_core::bytes::contains;
use ekacache_core::hasher::Hasher;
use ekacache_core::keys::{RequestKey, Tool, key_environment_pairs};
use ekacache_core::store_path::Store;

use super::Invocation;
use crate::process::ProcEnv;

/// `fs::current_path()`. Legacy throws `filesystem_error` when `getcwd` fails and dies by
/// `std::terminate`; the port aborts without libstdc++'s text (as for Q-DRV-10).
pub fn current_dir() -> Vec<u8> {
    match std::env::current_dir() {
        Ok(cwd) => cwd.into_os_string().into_encoded_bytes(),
        Err(_) => std::process::abort(),
    }
}

/// `ComputeRequestKey(compiler, inv, primary)`: `cc=`, `cwd=`, `src=` (not for `link`), `mode=`,
/// `LIBRARY_PATH=` (links), `env=`, the key args, the primary. `cwd` is the current directory.
#[must_use]
pub fn request_key(
    store: &Store,
    compiler: &[u8],
    inv: &Invocation,
    primary: &[u8],
    env: &ProcEnv,
    cwd: &[u8],
) -> RequestKey {
    let links = inv.links();
    let field = |name: &[u8], value: &[u8]| [name, value].concat();
    // ADOPTED 2026-12-14 (§Relocatable keys): `Key` masks the build directory itself; these
    // fields are not `Key`ed
    let top = |text: Cow<'_, [u8]>| match store.build_top() {
        Some(bt) => bt.mask(&text).into_owned(),
        None => text.into_owned(),
    };
    let mut h = Hasher::new();
    h.field(&field(b"cc=", &store.tool_id(compiler)));
    // relative -I/-include and __FILE__ depend on it
    h.field(&field(b"cwd=", &store.key(cwd)));
    // identical bytes at another path are another __FILE__, DW_AT_name and depfile prerequisite
    if !inv.link {
        h.field(&field(b"src=", &store.key(&store.mask_out(&inv.source))));
    }
    h.field(if inv.link {
        b"mode=link"
    } else if inv.link_one {
        b"mode=link-one"
    } else {
        b"mode=compile"
    });
    if links {
        let library_path = env.get_or("LIBRARY_PATH", b"");
        h.field(&field(
            b"LIBRARY_PATH=",
            &top(store.mask_for_replay(library_path)),
        ));
    }
    let environment = key_environment_pairs(env.env().pairs(), links);
    h.field(&field(
        b"env=",
        &top(store.mask_for_replay(&store.mask_out(&environment))),
    ));
    // never Key()ed: dependency paths a link embeds verbatim (PT_INTERP, RUNPATH)
    let mut after_define = false;
    for arg in &inv.key_args {
        let embedded = links && (contains(arg, b"dynamic-linker") || contains(arg, b"rpath"));
        // ADOPTED 2026-12-14 (§Relocatable keys, item 2): a macro's value is compiled in as a
        // literal the program may read at run time, so its build directory stays
        let define = after_define || is_define(arg);
        after_define = arg == b"-D" || arg == b"-U";
        let masked = store.mask_out(arg);
        if embedded {
            h.field(&masked);
        } else if define {
            h.field(&store.key_keeping_build_top(&masked));
        } else {
            h.field(&store.key(&masked));
        }
    }
    // a link's primary is `<input>=<InputId>` lines; a compile's is source bytes, never masked
    if inv.link {
        h.field(&top(store.mask_out(primary)));
    } else {
        h.field(&store.mask_out(primary));
    }
    RequestKey::new(Tool::Cc, &h.finish())
}

/// `-D<macro>` or `-U<macro>`, glued. The separate form is `-D` followed by the macro.
fn is_define(arg: &[u8]) -> bool {
    arg.starts_with(b"-D") || arg.starts_with(b"-U")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ekacache_core::env::Env;

    // jig_test.cc TestKeyEnvironment, through the ekacache-core function k1 uses
    #[test]
    fn key_environment_vector() {
        use ekacache_core::keys::key_environment;
        let env = [
            "PATH=/bin",
            "NIX_HARDENING_ENABLE=bindnow relro",
            "NIX_BUILD_TOP=/build",
            "CPATH=/inc",
            "NIX_LDFLAGS=-rpath /nix/store/x/lib",
            "NIX_LOG_FD=2",
            "NIX_ATTRS_SH_FILE=/build/.attrs.sh",
        ];
        assert_eq!(key_environment(env, false), b"CPATH=/inc\n");
        assert_eq!(
            key_environment(env, true),
            b"CPATH=/inc\nNIX_HARDENING_ENABLE=bindnow relro\nNIX_LDFLAGS=-rpath /nix/store/x/lib\n"
        );
    }

    /// The field sequence, spelt out with the hasher.
    #[test]
    fn fields() {
        let store = Store::from_env(&Env::default());
        let env = ProcEnv::new(Env::from_pairs(&[
            ("CPATH", "/inc"),
            ("NIX_LDFLAGS", "-L/x"),
            ("LIBRARY_PATH", "/lib"),
        ]));
        let inv = Invocation {
            source: b"a.c".to_vec(),
            key_args: vec![b"-O2".to_vec(), b"-Wl,-rpath,/r".to_vec()],
            compile_only: true,
            ..Invocation::default()
        };
        let mut h = Hasher::new();
        h.field(&[b"cc=".as_slice(), &store.tool_id(b"/cc/bin/clang")].concat())
            .field(b"cwd=/w")
            .field(b"src=a.c")
            .field(b"mode=compile")
            .field(b"env=CPATH=/inc\n")
            .field(b"-O2")
            .field(&store.key(b"-Wl,-rpath,/r"))
            .field(b"int x;");
        let want = RequestKey::new(Tool::Cc, &h.finish());
        let got = request_key(&store, b"/cc/bin/clang", &inv, b"int x;", &env, b"/w");
        assert_eq!(got, want);

        let link = Invocation {
            link: true,
            source: b"prog".to_vec(),
            key_args: vec![b"a.o".to_vec(), b"-Wl,-rpath,/r".to_vec()],
            ..Invocation::default()
        };
        let mut h = Hasher::new();
        h.field(&[b"cc=".as_slice(), &store.tool_id(b"cc")].concat())
            .field(b"cwd=/w")
            .field(b"mode=link")
            .field(b"LIBRARY_PATH=/lib")
            .field(b"env=CPATH=/inc\nNIX_LDFLAGS=-L/x\n")
            .field(&store.key(b"a.o"))
            .field(b"-Wl,-rpath,/r")
            .field(b"a.o=C:x\n");
        let want = RequestKey::new(Tool::Cc, &h.finish());
        assert_eq!(
            request_key(&store, b"cc", &link, b"a.o=C:x\n", &env, b"/w"),
            want
        );
        let one = Invocation {
            link_one: true,
            ..link.clone()
        };
        assert_ne!(request_key(&store, b"cc", &one, b"", &env, b"/w"), want);
    }

    /// ADOPTED 2026-12-14 (§Relocatable keys): the same compile and link in two build
    /// directories, and in `/build`, have one k1; an embedded rpath still names its directory.
    #[test]
    fn relocatable_across_build_directories() {
        use ekacache_core::build_top::BuildTop;

        let k1_in = |top: &str, rpath: &str| {
            let env = Env::from_pairs(&[
                ("NIX_BUILD_TOP", top),
                ("CPATH", &format!("{top}/inc")),
                ("LIBRARY_PATH", &format!("{top}/lib")),
                ("NIX_LDFLAGS", &format!("-L{top}/lib")),
            ]);
            let mut store = Store::from_env(&env);
            store.set_build_top(BuildTop::from_env(&env));
            let env = ProcEnv::new(env);
            let cwd = format!("{top}/source");
            let compile = Invocation {
                source: format!("{top}/source/a.c").into_bytes(),
                key_args: vec![
                    b"-c".to_vec(),
                    format!("-I{top}/source/include").into_bytes(),
                ],
                compile_only: true,
                ..Invocation::default()
            };
            let link = Invocation {
                link: true,
                source: b"prog".to_vec(),
                key_args: vec![
                    format!("{top}/source/a.o").into_bytes(),
                    format!("-Wl,-rpath,{rpath}").into_bytes(),
                ],
                ..Invocation::default()
            };
            let primary = format!("{top}/source/a.o=C:x\n");
            (
                request_key(&store, b"cc", &compile, b"int x;", &env, cwd.as_bytes()),
                request_key(
                    &store,
                    b"cc",
                    &link,
                    primary.as_bytes(),
                    &env,
                    cwd.as_bytes(),
                ),
            )
        };
        let a = k1_in("/nix/var/nix/builds/nix-1-2", "/r");
        assert_eq!(a, k1_in("/nix/var/nix/builds/nix-3-4", "/r"));
        assert_eq!(a, k1_in("/build", "/r"));
        // a path a link embeds verbatim is not masked
        let in_top = k1_in(
            "/nix/var/nix/builds/nix-1-2",
            "/nix/var/nix/builds/nix-1-2/lib",
        );
        let other = k1_in(
            "/nix/var/nix/builds/nix-3-4",
            "/nix/var/nix/builds/nix-3-4/lib",
        );
        assert_eq!(in_top.0, other.0);
        assert_ne!(in_top.1, other.1);
    }

    /// ADOPTED 2026-12-14 (§Relocatable keys, item 2): a define that names the build directory
    /// keeps it, glued or separate; one that does not is relocatable.
    #[test]
    fn defines_keep_the_build_directory() {
        use ekacache_core::build_top::BuildTop;

        let k1_in = |top: &str, args: &[String]| {
            let env = Env::from_pairs(&[("NIX_BUILD_TOP", top)]);
            let mut store = Store::from_env(&env);
            store.set_build_top(BuildTop::from_env(&env));
            let env = ProcEnv::new(env);
            let mut key_args = vec![b"-c".to_vec()];
            key_args.extend(args.iter().map(|a| a.clone().into_bytes()));
            let compile = Invocation {
                source: format!("{top}/source/a.c").into_bytes(),
                key_args,
                compile_only: true,
                ..Invocation::default()
            };
            let cwd = format!("{top}/source");
            request_key(&store, b"cc", &compile, b"int x;", &env, cwd.as_bytes())
        };
        let (a, b) = ("/nix/var/nix/builds/nix-1-2", "/nix/var/nix/builds/nix-3-4");
        let glued = |t: &str| vec![format!("-DDATA=\"{t}/source/tests/data\"")];
        let separate = |t: &str| vec!["-D".to_string(), format!("DATA=\"{t}/data\"")];
        let undef = |t: &str| vec![format!("-U{t}")];
        let include = |t: &str| vec![format!("-I{t}/inc"), "-DX=1".to_string()];
        assert_ne!(k1_in(a, &glued(a)), k1_in(b, &glued(b)));
        assert_ne!(k1_in(a, &separate(a)), k1_in(b, &separate(b)));
        assert_ne!(k1_in(a, &undef(a)), k1_in(b, &undef(b)));
        // only the argument after a lone -D/-U is a define
        assert_eq!(k1_in(a, &include(a)), k1_in(b, &include(b)));
        assert_eq!(
            k1_in(a, &glued("/nix/store/x")),
            k1_in(b, &glued("/nix/store/x"))
        );
    }
}

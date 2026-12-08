//! Benchmarks of the ec launcher (`doc/benchmarks.md`).
//!
//! - `ec/…`: in-process pieces of a hit: receiving values from the daemon, restoring rustc
//!   outputs, parsing a cc invocation and computing its request key.
//! - `e2e/…`: whole ec processes against a real ecd: a cc hit (trivial, many headers, content
//!   mode), the overhead ec adds to a miss, a rustc hit, and process start-up. They need ecd
//!   (`$EC_RUST_ECD`, else an `ecd` next to the `ec` this bench was built with: run
//!   `cargo build --release -p ekacached` first) and a C compiler (`$EKACACHE_TEST_GCC`, else
//!   `cc` on PATH); rustc ones need `rustc` on PATH. Missing pieces skip with a message. They
//!   run `$EC_RUST_EC` if set (say the static `ec` of `nix-build -A ekacache`), else the `ec`
//!   this bench was built with.
//!
//! `cargo bench -p ekacache --bench ec -- [FILTER…] [--quick] [--save F] [--baseline F]`

// single-letter names for the harness, the store and the value read like the docs' examples
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::many_single_char_names
)]

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ekacache::client::Client;
use ekacache::process::ProcEnv;
use ekacache::rustc::pack;
use ekacache_core::env::Env;
use ekacache_core::keys::key_environment;
use ekacache_core::store_path::Store;
use ekacache_testkit::bench::{Bench, object_like_bytes};

const EC: &str = env!("CARGO_BIN_EXE_ec");

fn main() {
    let mut b = Bench::from_args();
    client(&mut b);
    restore(&mut b);
    keys(&mut b);
    e2e(&mut b);
    b.finish();
}

/// A fake daemon on one end of a socket pair: answers every `GET` with `value`.
fn fake_daemon(value: Vec<u8>) -> (Client, std::thread::JoinHandle<()>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let h = std::thread::spawn(move || {
        let mut w = theirs.try_clone().unwrap();
        let mut r = BufReader::new(theirs);
        let mut line = Vec::new();
        let head = format!("OK {}\n", value.len()).into_bytes();
        loop {
            line.clear();
            if r.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                return;
            }
            if w.write_all(&head).is_err() || w.write_all(&value).is_err() {
                return;
            }
        }
    });
    (Client::from_fd(ours.into(), 2), h)
}

fn client(b: &mut Bench) {
    if !b.wants_group("ec/client") {
        return;
    }
    for (label, n) in [
        ("4K", 4 << 10),
        ("1M", 1 << 20),
        ("16M", 16 << 20),
        ("64M", 64 << 20),
    ] {
        let name = format!("ec/client/get/{label}");
        if !b.wants(&name) {
            continue;
        }
        let (mut c, h) = fake_daemon(object_like_bytes(n, 1));
        b.run(&name, n as u64, || c.get(b"r/x/o").unwrap().len());
        drop(c);
        h.join().unwrap();
    }
}

fn restore(b: &mut Bench) {
    if !b.wants_group("ec/rustc") {
        return;
    }
    // an rlib, an rmeta and a .d, as a cargo hit restores them
    let src = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for (name, n) in [
        ("libbig-0123abcd.rlib", 24 << 20),
        ("libbig-0123abcd.rmeta", 4 << 20),
        ("big-0123abcd.d", 4 << 10),
    ] {
        let p = src.path().join(name);
        std::fs::write(&p, object_like_bytes(n, n as u64)).unwrap();
        paths.push(p.into_os_string().into_encoded_bytes());
    }
    let blob = pack::pack_files(&paths, b"0123abcd");
    b.run("ec/rustc/pack_files/28M", blob.len() as u64, || {
        pack::pack_files(&paths, b"0123abcd")
    });
    let out = tempfile::tempdir().unwrap();
    let dir = out.path().as_os_str().as_encoded_bytes().to_vec();
    b.run("ec/rustc/unpack_files/28M", blob.len() as u64, || {
        assert!(pack::unpack_files(&blob, &dir, b"0123abcd"));
    });
}

fn nix_like_env() -> Env {
    // the size of a stdenv builder's environment
    let mut pairs: Vec<(String, String)> = (0..150)
        .map(|i| {
            (
                format!("VAR_{i}"),
                format!("/nix/store/{i:032}-pkg-{i}/bin:/nix/store/{i:032}-other/lib"),
            )
        })
        .collect();
    pairs.push((
        "NIX_CFLAGS_COMPILE".into(),
        "-frandom-seed=abc -isystem /nix/store/x".into(),
    ));
    pairs.push(("NIX_LDFLAGS".into(), "-rpath /nix/store/y/lib".into()));
    pairs.push(("CPATH".into(), "/nix/store/z/include".into()));
    Env::from_pairs(&pairs)
}

fn keys(b: &mut Bench) {
    if !b.wants_group("ec/cc") {
        return;
    }
    let env = ProcEnv::new(nix_like_env());
    let args: Vec<Vec<u8>> = [
        "-c",
        "-O2",
        "-g",
        "-fPIC",
        "-Wall",
        "-DNDEBUG",
        "-Iinclude",
        "-I../common/include",
        "-isystem",
        "/nix/store/00000000000000000000000000000000-zlib-dev/include",
        "-MD",
        "-MF",
        "obj/foo.d",
        "-o",
        "obj/foo.o",
        "src/foo.c",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();
    b.run("ec/cc/parse_invocation/16-args", 0, || {
        ekacache::cc::parse_invocation(&args, &env)
    });
    let inv = ekacache::cc::parse_invocation(&args, &env);
    let store = Store::from_env(env.env());
    // a bare compiler name: tool_id skips canonicalize, so this is the in-memory work
    b.run("ec/cc/request_key/16-args", 0, || {
        ekacache::cc::request_key(&store, b"gcc", &inv, b"int x;\n", &env, b"/build/src")
    });
    // what a hit pays: the `k=v` copies, then the filter
    b.run("ec/cc/key_environment/153-vars", 0, || {
        key_environment(env.env().raw_entries(), false)
    });
}

// ---- end to end ---------------------------------------------------------------------------

struct Daemon {
    child: Child,
    sock: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_ecd() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("EC_RUST_ECD") {
        return Some(p.into());
    }
    let sibling = Path::new(EC).with_file_name("ecd");
    sibling.exists().then_some(sibling)
}

fn find_cc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("EKACACHE_TEST_GCC") {
        return Some(p.into());
    }
    which("cc")
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn start_ecd(ecd: &Path, root: &Path) -> Daemon {
    let sock = root.join("sock");
    std::fs::create_dir_all(root.join("cache")).unwrap();
    let child = Command::new(ecd)
        .arg(&sock)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env_remove("EKACACHED_CONFIG")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while UnixStream::connect(&sock).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10), "ecd did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    Daemon { child, sock }
}

/// Run `cmd` to completion, asserting success; time it from spawn to exit.
fn run_ok(cmd: &mut Command) {
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Run `cmd` once with `EKACACHE_LOG` and check the outcome it logs, so a benchmark meant to
/// time a hit cannot silently time a miss.
fn expect_outcome(cmd: &mut Command, scratch: &Path, outcome: &str, what: &str) {
    let log = scratch.join("outcome.log");
    let _ = std::fs::remove_file(&log);
    run_ok(cmd.env("EKACACHE_LOG", &log));
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let got = text.split('\t').nth(1).unwrap_or("");
    assert_eq!(
        got, outcome,
        "{what}: expected a {outcome} run, ec logged {text:?}"
    );
}

/// The store roots (`<store>/<hash>-<name>`) of the files `cc` reads for a trivial C file.
fn store_roots(cc: &Path, dir: &Path) -> String {
    let o = Command::new(cc)
        .args(["-M", "-x", "c", "-"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            c.stdin.take().unwrap().write_all(b"#include <stdio.h>\n")?;
            c.wait_with_output()
        })
        .unwrap();
    let store = std::str::from_utf8(ekacache_core::store_path::STORE_DIR).unwrap();
    let mut roots: Vec<String> = ekacache_core::manifest::parse_depfile(&o.stdout)
        .iter()
        .filter_map(|p| {
            let p = std::str::from_utf8(p).ok()?;
            let rest = p.strip_prefix(store)?.strip_prefix('/')?;
            Some(format!("{store}/{}", rest.split('/').next()?))
        })
        .collect();
    roots.sort();
    roots.dedup();
    roots.join(" ")
}

fn e2e(b: &mut Bench) {
    if !b.wants_group("e2e/") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    // `true` is the floor: what any process spawn costs on this machine
    if let Some(t) = which("true") {
        b.run("e2e/baseline/spawn-true", 0, || {
            run_ok(&mut Command::new(&t));
        });
    }
    let ec = std::env::var_os("EC_RUST_EC").map_or_else(|| PathBuf::from(EC), PathBuf::from);
    b.run("e2e/ec/help", 0, || {
        run_ok(Command::new(&ec).arg("--help").stdout(Stdio::null()));
    });
    let Some(ecd) = find_ecd() else {
        eprintln!(
            "bench: e2e skipped: no ecd (set EC_RUST_ECD or cargo build --release -p ekacached)"
        );
        return;
    };
    let d = start_ecd(&ecd, &root.join("ecd"));
    let Some(cc) = find_cc() else {
        eprintln!("bench: e2e/cc skipped: no C compiler (EKACACHE_TEST_GCC or cc on PATH)");
        return;
    };
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&ec, bin.join("cc")).unwrap();
    std::os::unix::fs::symlink(&ec, bin.join("rustcwrap")).unwrap();
    let src = root.join("src");
    std::fs::create_dir_all(src.join("include")).unwrap();
    std::fs::write(src.join("t.c"), "int main(void) { return 0; }\n").unwrap();
    // a TU including 300 build-tree headers
    let mut big = String::new();
    for i in 0..300 {
        std::fs::write(
            src.join(format!("include/h{i}.h")),
            format!("#pragma once\nstatic inline int f{i}(int x) {{ return x * {i}; }}\n"),
        )
        .unwrap();
        let _ = writeln!(big, "#include \"h{i}.h\"");
    }
    big.push_str("int main(void) { return f7(1); }\n");
    std::fs::write(src.join("big.c"), &big).unwrap();

    // content mode resolves masked store paths through the build's input roots: the store
    // roots of what the compiler reads, as a stdenv setup hook would list them
    let roots = store_roots(&cc, &src);
    let ec_cc = |args: &[&str], content: bool| {
        let mut c = Command::new(bin.join("cc"));
        c.args(args)
            .current_dir(&src)
            .env("EKACACHE_CC", &cc)
            .env("EKACACHE_SOCK", &d.sock)
            .env_remove("EKACACHE_LOG")
            .stdout(Stdio::null());
        if content {
            c.env("EKACACHE_STORE_IDENTITY", "content").env(
                "out",
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-bench-1.0",
            );
            c.env("EKACACHE_STORE_ROOTS", &roots);
        } else {
            c.env_remove("EKACACHE_STORE_IDENTITY");
        }
        c
    };
    let trivial = ["-c", "t.c", "-o", "t.o"];
    let headers = [
        "-Iinclude",
        "-MD",
        "-MF",
        "big.d",
        "-c",
        "big.c",
        "-o",
        "big.o",
    ];
    for (name, args, content) in [
        ("e2e/cc/hit/trivial", &trivial[..], false),
        ("e2e/cc/hit/300-headers", &headers[..], false),
        ("e2e/cc/hit/trivial-content-mode", &trivial[..], true),
    ] {
        if !b.wants(name) {
            continue;
        }
        run_ok(&mut ec_cc(args, content)); // the miss that fills the cache
        expect_outcome(&mut ec_cc(args, content), &root, "cached", name);
        b.run(name, 0, || run_ok(&mut ec_cc(args, content)));
    }
    // a miss: a new source each time; compare with the compiler alone
    let mut n = 0;
    if b.wants("e2e/cc/miss") {
        b.run_with_setup(
            "e2e/cc/miss/trivial-direct-compiler",
            0,
            || {
                n += 1;
                std::fs::write(
                    src.join("m.c"),
                    format!("int main(void) {{ return {n}; }}\n"),
                )
                .unwrap();
            },
            |()| {
                run_ok(
                    Command::new(&cc)
                        .args(["-c", "m.c", "-o", "m.o"])
                        .current_dir(&src),
                );
            },
        );
        b.run_with_setup(
            "e2e/cc/miss/trivial-through-ec",
            0,
            || {
                n += 1;
                std::fs::write(
                    src.join("m.c"),
                    format!("int main(void) {{ return {n}; }}\n"),
                )
                .unwrap();
            },
            |()| run_ok(&mut ec_cc(&["-c", "m.c", "-o", "m.o"], false)),
        );
    }
    rustc_e2e(b, &bin, &src, &d);
}

fn rustc_e2e(b: &mut Bench, bin: &Path, src: &Path, d: &Daemon) {
    if !b.wants_group("e2e/rustc") {
        return;
    }
    let Some(rustc) = which("rustc") else {
        eprintln!("bench: e2e/rustc skipped: no rustc on PATH");
        return;
    };
    // a library big enough that its rlib is a few MB, and a crate that depends on it
    let mut lib = String::new();
    for i in 0..3000 {
        let _ = writeln!(
            lib,
            "pub fn f{i}(x: u64) -> u64 {{ x.wrapping_mul({i}).rotate_left({}) ^ {i} }}",
            i % 63
        );
    }
    std::fs::write(src.join("big.rs"), lib).unwrap();
    std::fs::write(
        src.join("user.rs"),
        "pub fn g(x: u64) -> u64 { big::f7(x) }\n",
    )
    .unwrap();
    let out = src.join("rout");
    std::fs::create_dir_all(&out).unwrap();
    let wrap = |crate_name: &str, file: &str, extern_: bool| {
        let mut c = Command::new(bin.join("rustcwrap"));
        c.arg(&rustc)
            .args(["--crate-name", crate_name, "--edition=2021", file])
            .args(["--crate-type", "lib", "--emit=dep-info,metadata,link"])
            .args([
                "-C",
                "opt-level=1",
                "-C",
                &format!("metadata={crate_name}01"),
            ])
            .args([
                "-C",
                &format!("extra-filename=-{crate_name}01"),
                "--out-dir",
            ])
            .arg(&out)
            .current_dir(src)
            .env("EKACACHE_SOCK", &d.sock)
            .env_remove("EKACACHE_LOG")
            .env_remove("EKACACHE_STORE_IDENTITY");
        if extern_ {
            c.arg("--extern")
                .arg(format!("big={}", out.join("libbig-big01.rlib").display()));
        }
        c
    };
    run_ok(&mut wrap("big", "big.rs", false));
    expect_outcome(
        &mut wrap("big", "big.rs", false),
        src,
        "cached",
        "e2e/rustc/hit/lib",
    );
    let rlib = std::fs::metadata(out.join("libbig-big01.rlib")).map_or(0, |m| m.len());
    eprintln!("bench: e2e/rustc: libbig rlib is {} KiB", rlib >> 10);
    b.run("e2e/rustc/hit/lib", rlib, || {
        run_ok(&mut wrap("big", "big.rs", false));
    });
    run_ok(&mut wrap("user", "user.rs", true));
    expect_outcome(
        &mut wrap("user", "user.rs", true),
        src,
        "cached",
        "e2e/rustc/hit/lib-with-extern",
    );
    b.run("e2e/rustc/hit/lib-with-extern", 0, || {
        run_ok(&mut wrap("user", "user.rs", true));
        expect_outcome(
            &mut wrap("user", "user.rs", true),
            src,
            "cached",
            "e2e/rustc/hit/lib-with-extern",
        );
    });
}

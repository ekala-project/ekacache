//! The family of every object a logged build compiled, for the delta simulator
//! (`implementation/17-delta-compression.md` §Families, phase C0).
//!
//! ```console
//! $ cargo run --release -p ekacache --example families -- [--with-output | --spelled | --none] <run>...
//! ```
//!
//! Each `<run>` is a directory written by `scripts/delta-harness.sh`: `argv`, the compile log,
//! and `objs/`, the objects the build left, at their paths under the build directory. A log
//! record is NUL-terminated fields: the working directory, `$NIX_BUILD_TOP`, `$pname`, the
//! argument count, then the arguments as cc-wrapper passes them to the compiler.
//!
//! For each run it prints `#<run>`, then `<family hex>\t<object>` for each object in the order
//! the build compiled them (the first compile of an output wins), then `\t<object>` for each
//! object no logged compile wrote (no family). Compiles are classified by ec's own parser
//! (`ekacache::cc::parse_invocation`); the family is `ekacache::family::cc_family_of`.
//! `--with-output` adds the output path, as the proposal first had it; `--spelled` hashes the
//! source as written in the argv instead of normalised; and `--none`
//! gives every object an empty family. A summary per run goes to stderr.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ekacache::cc::parse_invocation;
use ekacache::family::{cc_family_of, family_path};
use ekacache::process::ProcEnv;
use ekacache_core::env::Env;
use ekacache_core::hasher::Hasher;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normalised,
    Spelled,
    WithOutput,
    None,
}

struct Record<'a> {
    cwd: &'a [u8],
    top: &'a [u8],
    pname: &'a [u8],
    args: Vec<&'a [u8]>,
}

/// The log's records, and how many bytes at the end did not parse as one (a build killed
/// mid-write, or a log that is not this format).
fn records(log: &[u8]) -> (Vec<Record<'_>>, usize) {
    let mut out = Vec::new();
    let mut rest = log;
    loop {
        let mut fields = rest.split(|&c| c == 0);
        let (Some(cwd), Some(top), Some(pname), Some(n)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        let Some(n) = std::str::from_utf8(n)
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
        else {
            break;
        };
        let args: Vec<&[u8]> = fields.by_ref().take(n).collect();
        if args.len() != n {
            break;
        }
        // each field is followed by a NUL; a record without its last one is incomplete
        let used = cwd.len()
            + top.len()
            + pname.len()
            + 4
            + n.to_string().len()
            + args.iter().map(|a| a.len() + 1).sum::<usize>();
        if used > rest.len() {
            break;
        }
        rest = &rest[used..];
        out.push(Record {
            cwd,
            top,
            pname,
            args,
        });
    }
    (out, rest.len())
}

fn objects(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            objects(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn run(dir: &Path, mode: Mode, out: &mut impl Write) -> std::io::Result<()> {
    let log = std::fs::read(dir.join("argv")).unwrap_or_default();
    let objs = dir.join("objs");
    writeln!(
        out,
        "#{}",
        dir.file_name().unwrap_or(dir.as_os_str()).display()
    )?;
    let mut done: HashSet<PathBuf> = HashSet::new();
    let (mut compiles, mut matched) = (0usize, 0usize);
    let (records, unparsed) = records(&log);
    if unparsed > 0 {
        eprintln!(
            "{}: the last {unparsed} bytes of the compile log are not a record",
            dir.display()
        );
    }
    for r in records {
        let mut env = Env::from_pairs::<&[u8], &[u8]>(&[]);
        if !r.top.is_empty() {
            env.set("NIX_BUILD_TOP", r.top);
        }
        if !r.pname.is_empty() {
            env.set("pname", r.pname);
        }
        let env = ProcEnv::new(env);
        let inv = parse_invocation(&r.args, &env);
        let Some(family) = cc_family_of(b"o/", &inv, r.cwd, &env) else {
            continue;
        };
        compiles += 1;
        // where the harness copied the output: its path under the build directory
        let abs =
            ekacache_core::fspath::normalize(&ekacache_core::fspath::join(r.cwd, &inv.output));
        let top = r.top.strip_suffix(b"/").unwrap_or(r.top);
        let Some(rel) = abs.strip_prefix(top).and_then(|r| r.strip_prefix(b"/")) else {
            continue;
        };
        let path = objs.join(OsStr::from_bytes(rel));
        if !path.is_file() || !done.insert(path.clone()) {
            continue;
        }
        matched += 1;
        let hex = match mode {
            Mode::Normalised => String::from_utf8_lossy(&family.hex()).into_owned(),
            Mode::Spelled => {
                let d = Hasher::new()
                    .field(b"cc")
                    .field(b"o/")
                    .field(&inv.source)
                    .field(r.pname)
                    .finish();
                String::from_utf8_lossy(&d.hex()).into_owned()
            }
            Mode::WithOutput => {
                let top = (!r.top.is_empty()).then_some(r.top);
                let d = Hasher::new()
                    .field(b"cc")
                    .field(b"o/")
                    .field(&family_path(&inv.source, r.cwd, top))
                    .field(&family_path(&inv.output, r.cwd, top))
                    .field(r.pname)
                    .finish();
                String::from_utf8_lossy(&d.hex()).into_owned()
            }
            Mode::None => String::new(),
        };
        out.write_all(hex.as_bytes())?;
        out.write_all(b"\t")?;
        out.write_all(path.as_os_str().as_bytes())?;
        out.write_all(b"\n")?;
    }
    let mut all = Vec::new();
    objects(&objs, &mut all);
    let mut orphans = 0usize;
    for p in all {
        if !done.contains(&p) {
            orphans += 1;
            out.write_all(b"\t")?;
            out.write_all(p.as_os_str().as_bytes())?;
            out.write_all(b"\n")?;
        }
    }
    eprintln!(
        "{}: {compiles} compiles, {matched} objects with a family, {orphans} without",
        dir.display()
    );
    Ok(())
}

fn main() -> std::io::Result<()> {
    let mut mode = Mode::Normalised;
    let mut dirs = Vec::new();
    for a in std::env::args_os().skip(1) {
        match a.as_bytes() {
            b"--spelled" => mode = Mode::Spelled,
            b"--with-output" => mode = Mode::WithOutput,
            b"--none" => mode = Mode::None,
            _ => dirs.push(PathBuf::from(a)),
        }
    }
    if dirs.is_empty() {
        eprintln!("usage: families [--with-output | --spelled | --none] <run>...");
        std::process::exit(2);
    }
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for d in &dirs {
        run(d, mode, &mut out)?;
    }
    out.flush()
}

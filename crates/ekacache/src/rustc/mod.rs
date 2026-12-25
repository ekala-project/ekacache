//! rustc mode: `ec rustcwrap <rustc> <args…>` (cargo's `RUSTC_WRAPPER`) and the launcher for a
//! program named `rustc` (`behaviors/ec-rustc-mode.md`, `rustc_mode.cc`,
//! `implementation/07-ec-rustc.md`).
//!
//! Library crates are cached with the two-key scheme of `behaviors/ec-keys.md §Manifest`: k1 is
//! `rs/<hex>` over the fields of `key` (§Request key (k1)), the crate root is the primary
//! source, the dep-info's first rule gives the manifest inputs (`depinfo`, §Dep-info parsing),
//! and every output it names is stored as one blob (`pack`, §Output blob). `run` follows
//! §Invocation, §Uncached runs, §Lookup and §Compile and store.
//!
//! Adopted changes: Q-RS-3 (`# env-dep:` variables are `$env:` manifest lines, `rs-schema=8`),
//! Q-RS-5 (`--crate-type` values split on `,`, `parse`), Q-CC-2 / Q-CLIENT-2 (the slot is
//! released after the PUTs, and every PUT reply is checked), Q-KEY-3 (an input without an
//! identity makes the result unstorable), Q-RS-11 (restore is confined to the out-dir, `pack`),
//! the hit's `GET o/` and `GET e/` pipelined in one round trip (§Lookup), and relocatable keys
//! (§Relocatable keys, 2026-12-14: `--extern` keyed by name, and inside a Nix build the build
//! directory spelled `/build` in the key, the manifest, env-dep values and the stored dep-info).
//! 2026-12-24: a proc-macro `.so` is keyed by `ElfDylibId` without its `$out` run path
//! (Q-RS-12, `key`), and `NIX_RUSTFLAGS` is a key field (Q-RS-13); `rs-schema=10`.
//! Also on a miss rustc's stderr is forwarded as it is written, not after the compile
//! (Q-RS-14), so cargo's pipelining keeps working.
//! 2026-12-25: crates that link are cached too (Q-RS-15, §Linking crates, `link`): their key
//! adds what the linker reads, and the build's output paths are same-width placeholders in the
//! key, the env-dep values, the stored files and stderr.
//! Kept quirks: Q-RS-1 (failures are never cached), Q-RS-2 (no `MaskOut`), Q-RS-4 (an empty
//! blob is stored and replayed), Q-RS-6 (a glued `-L` is in the key), Q-RS-7 (out-dir and
//! metadata are not), Q-RS-8 (`@` rewriting on restore).

pub mod depinfo;
mod dylib_id;
pub mod key;
pub mod link;
pub mod pack;
pub mod parse;

use std::borrow::Cow;
use std::io::Write;

use ekacache_core::build_top::BuildTop;
use ekacache_core::env::Env;
use ekacache_core::fspath;
use ekacache_core::keys::{RequestKey, slot};
use ekacache_core::manifest::{Unstorable, env_line};

use crate::Ctx;
use crate::client::Client;
use crate::log::{self, Outcome, Stopwatch};
use crate::process::{self, Capture};
use crate::slot as slot_guard;
use crate::twokey;
use crate::util::{on_path, read_file};

use self::key::KeyInputs;
use self::link::{LinkInputs, Outputs};
use self::parse::{RustInvocation, parse_rust_invocation};

/// The `$EKACACHE_LOG` tool name.
const TOOL: &str = "rustc";

/// `RunRustcMode(args, socket)` (`rustc_mode.cc:277-358`); `args` = `[<rustc>, <rustc args…>]`.
pub fn run(args: &[Vec<u8>], ctx: &mut Ctx) -> i32 {
    let clock = Stopwatch::start();
    let Some((rustc, rest)) = args.split_first() else {
        write_stderr(b"rustcwrap: usage: rustcwrap <rustc> args...\n");
        return 1;
    };
    let inv = parse_rust_invocation(rest);
    // ADOPTED 2026-12-14 (§Relocatable keys)
    ctx.store.set_build_top(BuildTop::from_env(ctx.env.env()));
    let label = if inv.crate_name.is_empty() {
        inv.source.clone()
    } else {
        concat(&inv.crate_name, &inv.extra_filename)
    };

    let mut client = Client::new();
    let source = if inv.cacheable {
        read_file(&inv.source)
    } else {
        None
    };
    let have_source = source.is_some();
    let source = match source {
        Some(s) if client.connect(&ctx.socket) => s,
        _ => return run_uncached(&mut client, ctx, rustc, &inv, have_source, &label, &clock),
    };

    let tool_path = on_path(rustc, &ctx.env);
    let stdlib = key::stdlib_ids(&mut client, &ctx.store, &tool_path, &inv.sysroot);
    let Ok(cwd) = std::env::current_dir() else {
        // `fs::current_path()` throws and nothing catches it: legacy terminates
        std::process::abort()
    };
    let cwd = cwd.into_os_string().into_encoded_bytes();
    // ADOPTED Q-RS-15: what a link's key adds; a library has no output placeholders
    let outputs = if inv.links {
        Outputs::from_env(ctx.env.env())
    } else {
        Outputs::default()
    };
    let linker: &[u8] = if inv.linker.is_empty() {
        b"cc"
    } else {
        &inv.linker
    };
    let linker_path = if inv.links {
        on_path(linker, &ctx.env)
    } else {
        Vec::new()
    };
    let link_inputs = LinkInputs {
        outputs: &outputs,
        linker_path: &linker_path,
    };
    let fields = key::key_fields(
        &ctx.store,
        &inv,
        &KeyInputs {
            tool_path: &tool_path,
            stdlib: &stdlib,
            cwd: &cwd,
            env: ctx.env.env(),
            source: &source,
            link: inv.links.then_some(&link_inputs),
        },
    );
    let k1 = key::request_key(&fields);

    // the log's subject says how far a miss got
    let env = ctx.env.env();
    let build_top = ctx.store.build_top();
    let result = twokey::find_result_with_env(&mut client, &ctx.store, &k1, &|name: &[u8]| {
        masked_env(build_top, &outputs, getenv(env, name))
    });
    let mut missed = label.clone();
    missed.push(b' ');
    match &result {
        Ok(_) => missed.extend_from_slice(b"object-gone"),
        Err(why) => missed.extend_from_slice(why),
    }
    // ADOPTED (§Lookup, 2026-11-21): `o/` and `e/` in one round trip, `e/` read even when the
    // blob then misses
    let hit = result.as_ref().ok().and_then(|k2| {
        let mut got = client
            .get_many(&[slot::object(k2), slot::stderr(k2)])
            .into_iter();
        let blob = got.next().flatten()?;
        let stderr = got.next().flatten().unwrap_or_default();
        // ADOPTED Q-RS-15: this build's output paths back in place of the placeholders
        let stderr = outputs.unmask(&stderr).into_owned();
        let blob = if outputs.is_empty() {
            blob
        } else {
            pack::map_bodies(&blob, &mut |_, body| outputs.unmask(body).into_owned())
        };
        let blob = match build_top {
            // ADOPTED 2026-12-14: the dep-info names this build's directory
            Some(bt) => pack::rewrite_dep_info(&blob, &|t| bt.unmask(t).into_owned()),
            None => blob,
        };
        pack::unpack_files(&blob, &inv.out_dir, &inv.extra_filename).then_some(stderr)
    });
    if let Some(stderr) = hit {
        write_stderr(&stderr);
        log::outcome(&ctx.env, TOOL, Outcome::Hit, &label, &clock);
        return 0;
    }
    // a partial unpack leaves its files; rustc overwrites them
    let (status, outcome, subject) = compile_and_store(
        &mut client,
        ctx,
        rustc,
        &inv,
        &Lookup {
            k1: &k1,
            cwd: &cwd,
            label: &label,
            outputs: &outputs,
            missed,
        },
    );
    log::outcome(&ctx.env, TOOL, outcome, &subject, &clock);
    status
}

/// `RunUncached` (`rustc_mode.cc:185-205`): under a slot unless there is no source (a probe),
/// stdio inherited, logged with why it was not cached.
fn run_uncached(
    client: &mut Client,
    ctx: &mut Ctx,
    rustc: &[u8],
    inv: &RustInvocation,
    have_source: bool,
    label: &[u8],
    clock: &Stopwatch,
) -> i32 {
    let status = if inv.source.is_empty() {
        process::run(rustc, &inv.args, Capture::Inherit, &ctx.env).status
    } else {
        slot_guard::hold(client, &ctx.socket, &mut ctx.env, |_, env| {
            process::run(rustc, &inv.args, Capture::Inherit, env).status
        })
    };
    let outcome = if inv.query {
        Outcome::PlainQuery
    } else if !inv.cacheable {
        if inv.links {
            Outcome::PlainLink
        } else {
            Outcome::PlainCompile
        }
    } else if !have_source {
        Outcome::PlainNoSource
    } else {
        Outcome::PlainNoSocket
    };
    log::outcome(&ctx.env, TOOL, outcome, label, clock);
    status
}

/// What the lookup left for the compile.
struct Lookup<'a> {
    k1: &'a RequestKey,
    cwd: &'a [u8],
    label: &'a [u8],
    /// A link's output paths (ADOPTED Q-RS-15); none for a library.
    outputs: &'a Outputs,
    /// `<label> <why>`.
    missed: Vec<u8>,
}

/// The compile and the store (`rustc_mode.cc:332-357`): status, outcome and log subject.
///
/// ADOPTED Q-CC-2 / Q-CLIENT-2: the slot covers the compile and the three PUTs, and DONE goes
/// out after them (legacy releases it before storing). Each PUT reply is checked; at the first
/// refused one `ec: cache put <key> failed` is printed, the remaining PUTs are skipped, and
/// the outcome is `compiled-unstored`. ADOPTED Q-RS-14: stderr is forwarded as rustc writes
/// it (legacy writes it after the compile).
fn compile_and_store(
    client: &mut Client,
    ctx: &mut Ctx,
    rustc: &[u8],
    inv: &RustInvocation,
    l: &Lookup<'_>,
) -> (i32, Outcome, Vec<u8>) {
    let store = &ctx.store;
    slot_guard::hold(client, b"", &mut ctx.env, |client, env| {
        // ADOPTED Q-RS-14: stderr reaches cargo while rustc runs (the `.rmeta` artifact
        // notification starts the dependents early); the copy is what is stored
        let run = process::run(rustc, &inv.args, Capture::TeeStderr, env);
        if run.status != 0 {
            // Q-RS-1: failures are never cached
            return (run.status, Outcome::MissFail, l.missed.clone());
        }
        // with cargo the dep-info is exactly <out-dir>/<crate><extra>.d; scanning would race
        // sibling variants
        let mut dep_name = concat(&inv.crate_name, &inv.extra_filename);
        dep_name.extend_from_slice(b".d");
        let Some(dep_text) = read_file(&fspath::join(&inv.out_dir, &dep_name)) else {
            return (0, Outcome::MissUnstored, l.missed.clone());
        };
        let info = depinfo::parse_dep_info(&dep_text, l.cwd);
        let primary = fspath::absolute_in(&inv.source, l.cwd)
            .map(|p| fspath::normalize(&p))
            .unwrap_or_default();
        // ADOPTED Q-RS-3: the values in the environment rustc inherited
        let env_lines: Vec<Vec<u8>> = info
            .env_deps
            .iter()
            .map(|name| {
                let value = masked_env(store.build_top(), l.outputs, getenv(env.env(), name));
                env_line(name, value.as_deref())
            })
            .collect();
        let manifest = match twokey::build_manifest_with_env(
            client,
            store,
            l.k1,
            &info.inputs,
            &primary,
            &[] as &[&[u8]],
            &env_lines,
        ) {
            Ok(m) => m,
            Err(Unstorable::Unreadable(path_key)) => {
                // ADOPTED Q-KEY-3: nothing is stored
                let mut subject = concat(l.label, b" not-cached:unreadable:");
                subject.extend_from_slice(&path_key);
                return (0, Outcome::MissUnstored, subject);
            }
        };
        let k2 = &manifest.result_key;
        let mut blob = pack::pack_files(&info.outputs, &inv.extra_filename);
        if let Some(bt) = store.build_top() {
            // ADOPTED 2026-12-14: stored as `/build`, put back by the hit
            blob = pack::rewrite_dep_info(&blob, &|t| bt.mask(t).into_owned());
        }
        // ADOPTED Q-RS-15: output paths stored as placeholders; a file with a GNU build ID
        // that named one would come back with the other build's ID
        let mut build_id = false;
        if !l.outputs.is_empty() {
            blob = pack::map_bodies(&blob, &mut |_, body| {
                let masked = l.outputs.mask(body);
                if matches!(masked, Cow::Owned(_)) && link::has_gnu_build_id(body) {
                    build_id = true;
                }
                masked.into_owned()
            });
        }
        if build_id {
            return (
                0,
                Outcome::MissUnstored,
                concat(l.label, b" not-cached:build-id"),
            );
        }
        let stderr = l.outputs.mask(&run.captured);
        // ADOPTED 2026-12-08: one pipelined PutMany; Q-RS-2: stderr is stored raw, apart from a
        // link's output paths (ADOPTED Q-RS-15)
        let stored = twokey::store(
            client,
            &[
                (slot::manifest(l.k1), &manifest.text[..]),
                (slot::object(k2), &blob[..]),
                (slot::stderr(k2), &stderr[..]),
            ],
        );
        let outcome = if stored {
            Outcome::MissStored
        } else {
            Outcome::MissUnstored
        };
        (0, outcome, l.missed.clone())
    })
}

/// `getenv(name)` for a byte-string name.
fn getenv(env: &Env, name: &[u8]) -> Option<Vec<u8>> {
    env.pairs()
        .iter()
        .find(|(k, _)| k.as_slice() == name)
        .map(|(_, v)| v.clone())
}

/// ADOPTED 2026-12-14 (§Relocatable keys): an env-dep value (`OUT_DIR`) with the build
/// directory spelled `/build`, at store and at lookup alike. ADOPTED Q-RS-15: and a link's
/// output paths as placeholders.
fn masked_env(
    build_top: Option<&BuildTop>,
    outputs: &Outputs,
    value: Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let v = match (build_top, value) {
        (Some(bt), Some(v)) => bt.mask(&v).into_owned(),
        (_, v) => v?,
    };
    Some(outputs.mask(&v).into_owned())
}

fn concat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(a.len() + b.len());
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    v
}

fn write_stderr(bytes: &[u8]) {
    let _ = std::io::stderr().write_all(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getenv_is_first_match_and_distinguishes_empty() {
        let env = Env::from_pairs(&[("A", "1"), ("B", ""), ("A", "2")]);
        assert_eq!(getenv(&env, b"A"), Some(b"1".to_vec()));
        assert_eq!(getenv(&env, b"B"), Some(Vec::new()));
        assert_eq!(getenv(&env, b"C"), None);
    }
}

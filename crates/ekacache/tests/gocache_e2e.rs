//! End to end: a real `go build` twice in launcher mode (`ec <go> build`, which sets
//! `GOCACHEPROG="<ec> gocacheprog"`), on a real ecd (`implementation/08-ec-gocache-and-
//! cache-cmds.md §Part 2 §Tests`).
//!
//! Needs `go` on `PATH` and an ecd (`$EC_RUST_ECD`); skipped without. The cgo test also needs
//! `gcc`. The second build, with
//! an empty `GOCACHE` and DiskPath directory, must get every package from ecd (`go\tcached`
//! rows, no compiler run under `-x`) and link an identical binary.
#![allow(clippy::unwrap_used, clippy::too_many_lines)]

mod common;
mod gocache_support;

use std::path::PathBuf;
use std::process::Command;

use gocache_support::{EC, log_rows};

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

const MAIN: &str = r#"package main

import (
	"fmt"
	"os"

	"example.com/m/greet"
)

func main() {
	fmt.Fprintln(os.Stdout, greet.Hello(len(os.Args)))
}
"#;

const GREET: &str = r#"package greet

import "strings"

// Hello greets n times.
func Hello(n int) string { return strings.Repeat("hello ", n) }
"#;

#[test]
fn go_build_twice_hits() {
    let Some(go) = on_path("go") else {
        eprintln!("go is not on PATH: skipped");
        return;
    };
    let Some(daemon) = common::daemon("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD is unset: skipped");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let module = t.join("mod");
    std::fs::create_dir_all(module.join("greet")).unwrap();
    std::fs::write(module.join("go.mod"), "module example.com/m\n\ngo 1.21\n").unwrap();
    std::fs::write(module.join("main.go"), MAIN).unwrap();
    std::fs::write(module.join("greet/greet.go"), GREET).unwrap();

    // one build (`-x`) with a fresh GOCACHE, DiskPath directory and EKACACHE_LOG: the log rows, and
    // the tools go ran
    let build = |n: u32| -> (Vec<String>, Vec<String>) {
        let dir = |name: &str| t.join(format!("{name}{n}"));
        let log = dir("log");
        let mut cmd = Command::new(EC);
        cmd.arg(&go)
            .args(["build", "-x", "-o"])
            .arg(dir("out"))
            .arg(".")
            .current_dir(&module)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", t)
            .env("GOCACHE", dir("gocache"))
            .env("GOPATH", t.join("gopath"))
            .env("GOTOOLCHAIN", "local")
            .env("GOENV", "off")
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .env("CGO_ENABLED", "0")
            .env("EKACACHE_SOCK", &daemon.sock)
            .env("GOCACHEPROG_DIR", dir("dp"))
            .env("EKACACHE_LOG", &log);
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "build {n}: {stderr}");
        let tools = stderr
            .lines()
            // `[ENV=… ]<goroot>/pkg/tool/<os_arch>/<tool> args…`
            .filter_map(|l| {
                let word = l.split(' ').find(|w| w.contains("/pkg/tool/"))?;
                Some(word.rsplit('/').next()?.to_owned())
            })
            .collect();
        (log_rows(&log), tools)
    };
    let compiled = |rows: &[String]| -> Vec<String> {
        let mut v: Vec<String> = rows
            .iter()
            .filter(|r| r.starts_with("go\tcompiled\t"))
            .cloned()
            .collect();
        v.sort();
        v
    };
    let cached = |rows: &[String]| {
        rows.iter()
            .filter(|r| r.starts_with("go\tcached\t"))
            .count()
    };
    let bin = |n: u32| std::fs::read(t.join(format!("out{n}"))).unwrap();

    let (first, tools) = build(1);
    assert!(first.iter().all(|r| r.starts_with("go\t")), "{first:?}");
    assert!(tools.iter().any(|t| t == "compile"), "{tools:?}");
    assert!(compiled(&first).len() > 10, "{first:?}");

    // warm: no compiler runs and every package comes from ecd. cmd/go itself still puts a
    // few entries on every build: the link step always runs (go build does not cache
    // executables) and `updateBuildID` re-puts the linker's `link-stdout`, and two small
    // index entries are keyed differently from build to build (go 1.25). Those are the only
    // compiled rows.
    let (second, tools) = build(2);
    assert!(
        !tools.iter().any(|t| t == "compile" || t == "asm"),
        "{tools:?}"
    );
    assert!(tools.iter().any(|t| t == "link"), "{tools:?}");
    assert!(cached(&second) > 10, "{second:?}");
    assert!(compiled(&second).len() <= 3, "{second:?}");
    assert_eq!(bin(1), bin(2));
    // the hits wrote DiskPath files for go to read
    assert!(std::fs::read_dir(t.join("dp2")).unwrap().count() > 10);
}

const CGO_MAIN: &str = r#"package main

/*
#include "val.h"
static int val(void) { return VAL; }
*/
import "C"

import "fmt"

func main() { fmt.Println(int(C.val())) }
"#;

/// ADOPTED Q-GO-9 (`behaviors/ec-gocacheprog.md §Adopted: the C environment in keys`): a cgo
/// program whose header comes from `C_INCLUDE_PATH`, which Go's ActionID does not hash, built
/// against one header directory and then another with fresh Go caches. The second build must
/// compile its cgo packages again and print its own value; keyed on the ActionID alone it would
/// link the first build's object and print the first value. A third build, back in the first
/// environment, gets every cgo package from ecd.
#[test]
fn cgo_build_follows_the_c_environment() {
    let Some(go) = on_path("go") else {
        eprintln!("go is not on PATH: skipped");
        return;
    };
    if on_path("gcc").is_none() {
        eprintln!("gcc is not on PATH: skipped");
        return;
    }
    let Some(daemon) = common::daemon("EC_RUST_ECD") else {
        eprintln!("EC_RUST_ECD is unset: skipped");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let module = t.join("mod");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("go.mod"), "module example.com/c\n\ngo 1.21\n").unwrap();
    std::fs::write(module.join("main.go"), CGO_MAIN).unwrap();
    for v in [1, 2] {
        let inc = t.join(format!("inc{v}"));
        std::fs::create_dir_all(&inc).unwrap();
        std::fs::write(inc.join("val.h"), format!("#define VAL {v}\n")).unwrap();
    }

    // build n against header directory `inc`: what the program prints, and the log rows
    let build = |n: u32, inc: u32| -> (String, Vec<String>) {
        let dir = |name: &str| t.join(format!("{name}{n}"));
        let log = dir("log");
        let mut cmd = Command::new(EC);
        cmd.env_clear();
        // the compiler wrapper's environment (on macOS the Nix clang wrapper finds the SDK's
        // libraries, -lresolv among them, through NIX_*); the same for every build
        for (k, v) in std::env::vars_os() {
            let name = k.as_encoded_bytes();
            if name.starts_with(b"NIX_")
                || [
                    &b"SDKROOT"[..],
                    b"DEVELOPER_DIR",
                    b"MACOSX_DEPLOYMENT_TARGET",
                ]
                .contains(&name)
            {
                cmd.env(k, v);
            }
        }
        let out = cmd
            .arg(&go)
            .args(["build", "-trimpath", "-o"])
            .arg(dir("out"))
            .arg(".")
            .current_dir(&module)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", t)
            .env("GOCACHE", dir("gocache"))
            .env("GOPATH", t.join("gopath"))
            .env("GOTOOLCHAIN", "local")
            .env("GOENV", "off")
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .env("CGO_ENABLED", "1")
            .env("C_INCLUDE_PATH", t.join(format!("inc{inc}")))
            .env("EKACACHE_SOCK", &daemon.sock)
            .env("GOCACHEPROG_DIR", dir("dp"))
            .env("EKACACHE_LOG", &log)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "build {n}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let run = Command::new(dir("out")).output().unwrap();
        (
            String::from_utf8(run.stdout).unwrap().trim().to_owned(),
            log_rows(&log),
        )
    };
    let count = |rows: &[String], what: &str| {
        rows.iter()
            .filter(|r| r.starts_with(&format!("go\t{what}\t")))
            .count()
    };

    let (v1, first) = build(1, 1);
    assert_eq!(v1, "1");
    let (v2, second) = build(2, 2);
    assert_eq!(v2, "2", "a cgo object built against inc1 was reused");
    // pure-Go packages still hit; the cgo ones (runtime/cgo, main) were compiled again
    assert!(count(&second, "cached") > 10, "{second:?}");
    assert!(count(&second, "compiled") > 3, "{second:?}");
    let (v3, third) = build(3, 1);
    assert_eq!(v3, "1");
    assert!(
        count(&third, "compiled") < count(&second, "compiled"),
        "{first:?}\n{third:?}"
    );
}

//! Running the real compiler (`behaviors/ec-dispatch.md §Process execution`, `process.cc`), and
//! ec's own environment as its children see it (`behaviors/environment.md §Reading rules`).
//!
//! `run` is a direct port of `Run`: `pipe`, `fork`, `dup2`, `execvp`, `_exit(127)`, read the pipe
//! to EOF in 4096-byte reads, `waitpid`. It does not use `std::process::Command`, which differs
//! from legacy in three observable ways (`implementation/05-ec-foundation.md §Signal
//! disposition`):
//!
//! - it resets `SIGPIPE` to `SIG_DFL` in the child; legacy passes on the disposition ec
//!   inherited (ec is `#![no_main]`, so ec itself keeps it too);
//! - when any variable changes it rebuilds the child's environment sorted and de-duplicated
//!   (last duplicate wins); legacy `setenv`s its own environment, which keeps the order and lets
//!   the first duplicate win;
//! - it folds a failed `fork` and a failed `exec` into one `io::Error`; `run` keeps the two
//!   apart: `127` + `ec: fork failed\n` for the first, `127` +
//!   `ec: cannot execute <program>: <strerror>\n` for the second.
//!
//! Adopted 2026-12-31 (`behaviors/ec-dispatch.md` §Run, Q-DISPATCH-4, Q-DISPATCH-5): the
//! `fork failed` text is written to ec's stderr whenever the child's stderr is inherited, and a
//! failed `execvp` is reported where the child's stderr goes. The child does not format the
//! message itself: it writes `errno` (four bytes) into a close-on-exec pipe and `_exit`s, and the
//! parent, which reads that pipe to EOF before anything else, formats it with `strerror` as
//! launcher `Exec` does. A successful `exec` closes the pipe with nothing written.
//!
//! Adopted 2026-12-28 (`behaviors/ec-dispatch.md` §Process execution, `ec-keys.md` §Compile
//! cost): the wait is `wait4`, which also returns the child's resource use, and `run` reports
//! the child's CPU time (its waited-for descendants included) and its wall-clock time from
//! before `fork` to after the wait. Nothing observable changes.
//!
//! Between `fork` and `exec` the child calls only `dup2`, `execvp`, `write` and `_exit`, and
//! stores the prepared environment pointer: everything it needs is allocated before `fork`, so
//! this is sound in a multi-threaded test process as well.

use std::ffi::{CString, c_char};
use std::os::fd::{AsRawFd, OwnedFd};

use std::time::{Duration, Instant};

use ekacache_core::cost::Cost;
use ekacache_core::env::Env;

use crate::sys;

/// Exit status of a failed `fork` or `exec` (`kExecFailedStatus`).
pub const EXEC_FAILED: i32 = 127;

/// Death by signal `n` reports as `128 + n` (`kSignalStatusBase`).
pub const SIGNAL_BASE: i32 = 128;

/// ec's environment: what `getenv` returns, and what every child inherits.
///
/// Legacy changes its own environment with `setenv`/`unsetenv` (`EKACACHE_SLOT`, `EKACACHE_ABSENT_LOG`,
/// `GOCACHEPROG`) so that children inherit the change, and reads it back with `getenv`. This
/// keeps the same model without touching the real process environment (unsound with threads in
/// Rust 2024): `set` is `setenv(name, value, 1)` (replace the first entry, else append), `remove`
/// is `unsetenv` (every entry), and a child gets these entries as its `environ` once anything
/// changed. Before any change the child inherits `environ` untouched.
#[derive(Clone, Debug)]
pub struct ProcEnv {
    env: Env,
    changed: bool,
}

impl ProcEnv {
    #[must_use]
    pub fn new(env: Env) -> Self {
        Self {
            env,
            changed: false,
        }
    }

    /// The current view.
    #[must_use]
    pub fn env(&self) -> &Env {
        &self.env
    }

    /// `getenv(name)`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.env.get(name)
    }

    /// `Env(name, fallback)`: the fallback only when unset.
    #[must_use]
    pub fn get_or<'a>(&'a self, name: &str, fallback: &'a [u8]) -> &'a [u8] {
        self.env.get_or(name, fallback)
    }

    /// Set and not empty.
    #[must_use]
    pub fn non_empty(&self, name: &str) -> Option<&[u8]> {
        self.env.non_empty(name)
    }

    /// `setenv(name, value, 1)`.
    pub fn set(&mut self, name: &str, value: impl Into<Vec<u8>>) {
        self.env.set(name, value);
        self.changed = true;
    }

    /// `unsetenv(name)`.
    pub fn remove(&mut self, name: &str) {
        self.env.remove(name);
        self.changed = true;
    }

    /// The `NAME=value` strings for a child, or `None` to inherit `environ` as it is.
    fn envp(&self) -> Option<Vec<CString>> {
        self.changed
            .then(|| self.env.raw_entries().map(|e| sys::cstring(&e)).collect())
    }
}

/// Which output of the child `run` collects (`StderrMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Inherit,
    Stderr,
    Stdout,
    /// ADOPTED 2026-12-24 (`behaviors/ec-dispatch.md` §Run, `ec-rustc-mode.md` Q-RS-14): as
    /// `Stderr`, and each chunk is also written to ec's stderr as soon as it is read, so a
    /// reader of the stream (cargo's pipelining) sees it while the child runs. A failed `fork`
    /// writes its `ec: fork failed` text there too.
    TeeStderr,
}

/// `RunResult`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RunResult {
    /// `WEXITSTATUS`, `128 + signal`, `127` when `fork` or `exec` failed, `1` when `waitpid`
    /// failed (Q-DISPATCH-6).
    pub status: i32,
    /// The captured stream. After a failed `fork` it is `ec: fork failed\n` when stderr is
    /// captured, and empty otherwise (ADOPTED Q-DISPATCH-4: the text went to ec's stderr).
    /// After a failed `exec` with stderr captured it is `ec: cannot execute …` (ADOPTED
    /// Q-DISPATCH-5).
    pub captured: Vec<u8>,
    /// Adopted 2026-12-28: what the child cost. Zero CPU time when `fork` or `waitpid` failed.
    pub cost: Cost,
}

/// `pipe2(O_CLOEXEC)`.
#[cfg(not(target_vendor = "apple"))]
fn cloexec_pipe() -> Option<(OwnedFd, OwnedFd)> {
    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()
}

/// macOS has no `pipe2` (`11-macos.md`): `pipe`, then `FD_CLOEXEC` on both ends. ec forks from
/// one thread, so no child can inherit the ends between the calls.
#[cfg(target_vendor = "apple")]
fn cloexec_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let (r, w) = rustix::pipe::pipe().ok()?;
    rustix::io::fcntl_setfd(&r, rustix::io::FdFlags::CLOEXEC).ok()?;
    rustix::io::fcntl_setfd(&w, rustix::io::FdFlags::CLOEXEC).ok()?;
    Some((r, w))
}

/// `Run(program, args, mode)`: `execvp(program, [program, args...])` with a `PATH` search when
/// `program` has no `/`, and wait.
pub fn run<A: AsRef<[u8]>>(
    program: &[u8],
    args: &[A],
    capture: Capture,
    env: &ProcEnv,
) -> RunResult {
    // everything the child touches is allocated here, before fork
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(sys::cstring(program));
    argv.extend(args.iter().map(|a| sys::cstring(a.as_ref())));
    let argv_ptrs = sys::ptr_array(&argv);
    let envp = env.envp();
    let envp_ptrs: Option<Vec<*const c_char>> = envp.as_deref().map(sys::ptr_array);
    let target_fd = if capture == Capture::Stdout { 1 } else { 2 };
    let tee = capture == Capture::TeeStderr;
    // a pipe that cannot be made means inheriting (`process.cc:55-57`); CLOEXEC closes both
    // originals in the child at exec, as legacy closes them by hand
    let pipe = match capture {
        Capture::Inherit => None,
        Capture::Stderr | Capture::Stdout | Capture::TeeStderr => cloexec_pipe(),
    };

    // ADOPTED Q-DISPATCH-5: the child reports a failed exec's errno here; exec closes it. If it
    // cannot be made (out of descriptors), a failed exec stays silent.
    let errno_pipe = cloexec_pipe();
    // where the child's stderr goes: the capture pipe, or ec's own stderr
    let stderr_captured = pipe.is_some() && matches!(capture, Capture::Stderr | Capture::TeeStderr);

    let started = Instant::now();
    // SAFETY: fork has no preconditions; the child below only calls async-signal-safe
    // functions on memory prepared above.
    #[allow(unsafe_code)]
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let text: &[u8] = b"ec: fork failed\n";
        let captured = if capture == Capture::Stderr {
            // the caller writes the captured text to stderr (cc mode's store)
            text.to_vec()
        } else {
            // ADOPTED Q-DISPATCH-4: inherited stderr (and `TeeStderr`) gets the text now
            forward(text);
            if tee { text.to_vec() } else { Vec::new() }
        };
        return RunResult {
            status: EXEC_FAILED,
            captured,
            cost: Cost::default(),
        };
    }
    if pid == 0 {
        // SAFETY: the child of fork: dup2, the environ store, execvp, write and _exit only. The
        // argv and envp arrays point into CStrings that live until exec replaces the image.
        #[allow(unsafe_code)]
        unsafe {
            if let Some((_, write_end)) = &pipe {
                libc::dup2(write_end.as_raw_fd(), target_fd);
            }
            if let Some(envp) = &envp_ptrs {
                sys::set_environ(envp.as_ptr());
            }
            libc::execvp(argv_ptrs[0], argv_ptrs.as_ptr());
            if let Some((_, report)) = &errno_pipe {
                // ADOPTED Q-DISPATCH-5: four bytes into a pipe, no allocation; the parent
                // formats the message
                let errno = sys::errno().to_ne_bytes();
                libc::write(report.as_raw_fd(), errno.as_ptr().cast(), errno.len());
            }
            libc::_exit(EXEC_FAILED);
        }
    }

    let exec_errno = errno_pipe.and_then(|(read_end, write_end)| {
        drop(write_end);
        read_exec_errno(&read_end)
    });
    let mut captured = Vec::new();
    if let Some((read_end, write_end)) = pipe {
        drop(write_end);
        let mut buf = [0u8; 4096];
        // legacy stops at the first read that returns <= 0, EINTR included
        while let Ok(n @ 1..) = rustix::io::read(&read_end, &mut buf) {
            if tee {
                forward(&buf[..n]);
            }
            captured.extend_from_slice(&buf[..n]);
        }
    }
    if let Some(errno) = exec_errno {
        // ADOPTED Q-DISPATCH-5: where the child's stderr went
        let text = cannot_execute(program, errno);
        if stderr_captured {
            if tee {
                forward(&text);
            }
            captured.extend_from_slice(&text);
        } else {
            forward(&text);
        }
    }
    let mut wstatus: libc::c_int = 0;
    // SAFETY: rusage is plain old data; all zeroes is a valid value.
    #[allow(unsafe_code)]
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: wait4 on our own child with valid status and rusage pointers. It is waitpid
        // that also fills in the child's resource use (adopted 2026-12-28).
        #[allow(unsafe_code)]
        let rc = unsafe { libc::wait4(pid, &raw mut wstatus, 0, &raw mut usage) };
        if rc >= 0 {
            break;
        }
        if sys::errno() != libc::EINTR {
            // Q-DISPATCH-6: the default status
            return RunResult {
                status: 1,
                captured,
                cost: Cost::new(Duration::ZERO, started.elapsed()),
            };
        }
    }
    let cost = Cost::new(
        timeval(usage.ru_utime) + timeval(usage.ru_stime),
        started.elapsed(),
    );
    let status = if libc::WIFEXITED(wstatus) {
        libc::WEXITSTATUS(wstatus)
    } else {
        SIGNAL_BASE + libc::WTERMSIG(wstatus)
    };
    RunResult {
        status,
        captured,
        cost,
    }
}

/// The child's report from the errno pipe: four bytes after a failed exec, EOF after a
/// successful one.
fn read_exec_errno(read_end: &OwnedFd) -> Option<i32> {
    let mut buf = [0u8; 4];
    let mut got = 0;
    while got < buf.len() {
        match rustix::io::read(read_end, &mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => break,
        }
    }
    (got == buf.len()).then(|| i32::from_ne_bytes(buf))
}

/// `ec: cannot execute <program>: <strerror(errno)>\n`, as launcher `Exec` prints it.
fn cannot_execute(program: &[u8], errno: i32) -> Vec<u8> {
    let mut msg = b"ec: cannot execute ".to_vec();
    msg.extend_from_slice(program);
    msg.extend_from_slice(b": ");
    msg.extend_from_slice(&sys::strerror(errno));
    msg.push(b'\n');
    msg
}

/// A `timeval` of resource use as a duration; a negative field counts as zero.
fn timeval(t: libc::timeval) -> Duration {
    let secs = u64::try_from(t.tv_sec).unwrap_or(0);
    let micros = u64::try_from(t.tv_usec).unwrap_or(0);
    Duration::from_secs(secs) + Duration::from_micros(micros)
}

/// `TeeStderr`: write `bytes` to ec's stderr now, ignoring errors (as the callers that write
/// the captured text after the run do). Rust's stderr is unbuffered.
fn forward(bytes: &[u8]) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(bytes);
}

/// ADOPTED Q-CC-5 (`behaviors/ec-cc-mode.md`): resource errors that say nothing about the
/// inputs. A failure whose stderr mentions one is not stored.
const TRANSIENT: [&[u8]; 9] = [
    b"No space left on device",
    b"Disk quota exceeded",
    b"Cannot allocate memory",
    b"virtual memory exhausted",
    b"out of memory",
    b"Too many open files",
    b"Input/output error",
    b"Read-only file system",
    b"Resource temporarily unavailable",
];

/// `Deterministic(run)`: not killed by a signal, the driver does not report a crashed child,
/// and (ADOPTED Q-CC-5) no resource error is mentioned.
#[must_use]
pub fn deterministic(r: &RunResult) -> bool {
    use ekacache_core::bytes::contains;
    r.status < SIGNAL_BASE
        && !contains(&r.captured, b"unable to execute command")
        && !contains(&r.captured, b"PLEASE submit a bug report")
        && !TRANSIENT.iter().any(|t| contains(&r.captured, t))
}

/// Launcher `Exec` (`launcher.cc:43-55`): `execv(program, [program, args...])`, no `PATH`
/// search, with ec's environment. Returns only on failure, after printing
/// `ec: cannot execute <program>: <strerror>`; the caller exits with the returned 127.
pub fn exec<A: AsRef<[u8]>>(program: &[u8], args: &[A], env: &ProcEnv) -> i32 {
    use std::io::Write;
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(sys::cstring(program));
    argv.extend(args.iter().map(|a| sys::cstring(a.as_ref())));
    let argv_ptrs = sys::ptr_array(&argv);
    let envp = env.envp();
    // SAFETY: NULL-terminated arrays of C strings that outlive the call.
    #[allow(unsafe_code)]
    unsafe {
        match &envp {
            Some(envp) => {
                let envp_ptrs = sys::ptr_array(envp);
                libc::execve(argv_ptrs[0], argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            }
            None => {
                libc::execv(argv_ptrs[0], argv_ptrs.as_ptr());
            }
        }
    }
    let _ = std::io::stderr().write_all(&cannot_execute(program, sys::errno()));
    EXEC_FAILED
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    fn env() -> ProcEnv {
        ProcEnv::new(Env::capture())
    }

    fn sh(script: &str, capture: Capture, env: &ProcEnv) -> RunResult {
        run(b"/bin/sh", &[&b"-c"[..], script.as_bytes()], capture, env)
    }

    #[test]
    fn status_mapping() {
        let e = env();
        assert_eq!(sh("exit 3", Capture::Inherit, &e).status, 3);
        assert_eq!(sh("exit 0", Capture::Inherit, &e).status, 0);
        assert_eq!(sh("kill -KILL $$", Capture::Inherit, &e).status, 137);
        assert_eq!(sh("kill -TERM $$", Capture::Inherit, &e).status, 143);
    }

    #[test]
    fn capture_streams() {
        let e = env();
        let r = sh("echo out; echo err >&2; exit 2", Capture::Stderr, &e);
        assert_eq!((r.status, &r.captured[..]), (2, &b"err\n"[..]));
        let r = sh("echo out; echo err >&2", Capture::Stdout, &e);
        assert_eq!((r.status, &r.captured[..]), (0, &b"out\n"[..]));
        let r = sh("echo out", Capture::Inherit, &e);
        assert!(r.captured.is_empty());
    }

    /// Adopted 2026-12-28: the child's CPU time, its descendants' included, and its wall time.
    #[test]
    fn cost_is_measured() {
        let e = env();
        // a busy grandchild: sh waits for it, so its CPU time is in sh's resource use
        let r = sh(
            "sh -c 'i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done'",
            Capture::Inherit,
            &e,
        );
        assert_eq!(r.status, 0);
        assert!(r.cost.cpu_us > 0, "{:?}", r.cost);
        assert!(r.cost.wall_us > 0, "{:?}", r.cost);
        let idle = sh("sleep 0.2", Capture::Inherit, &e);
        assert!(idle.cost.wall_us >= 200_000, "{:?}", idle.cost);
        assert!(idle.cost.cpu_us < idle.cost.wall_us, "{:?}", idle.cost);
    }

    #[test]
    fn large_capture() {
        let e = env();
        let r = sh("head -c 1000000 /dev/zero >&2", Capture::Stderr, &e);
        assert_eq!(r.status, 0);
        assert_eq!(r.captured.len(), 1_000_000);
    }

    /// ADOPTED Q-RS-14: `TeeStderr` captures what `Stderr` does (the forwarding to ec's own
    /// stderr is checked end to end, `tests/rustc_mode.rs` `miss_streams_stderr`).
    #[test]
    fn tee_captures_like_stderr() {
        let e = env();
        for script in [
            "echo out; echo err >&2; exit 2",
            "head -c 100000 /dev/zero >&2",
        ] {
            let tee = sh(script, Capture::TeeStderr, &e);
            let plain = sh(script, Capture::Stderr, &e);
            assert_eq!(
                (tee.status, tee.captured),
                (plain.status, plain.captured),
                "{script}"
            );
        }
    }

    /// ADOPTED Q-DISPATCH-5: a failed `execvp` is 127 with `ec: cannot execute …` where the
    /// child's stderr goes: the captured text when stderr is captured, ec's stderr otherwise.
    #[test]
    fn exec_failure_is_reported() {
        let e = env();
        for capture in [Capture::Stderr, Capture::TeeStderr] {
            let r = run(b"/nonexistent/prog", &[b"x"], capture, &e);
            assert_eq!(
                (r.status, r.captured),
                (
                    127,
                    b"ec: cannot execute /nonexistent/prog: No such file or directory\n".to_vec()
                ),
                "{capture:?}"
            );
        }
        // the PATH search reports the name as given
        let r = run(
            b"ec-no-such-program-on-path",
            &[] as &[&[u8]],
            Capture::Stderr,
            &e,
        );
        assert_eq!(
            (r.status, r.captured),
            (
                127,
                b"ec: cannot execute ec-no-such-program-on-path: No such file or directory\n"
                    .to_vec()
            )
        );
        // stderr inherited: nothing is captured (the message is on ec's stderr, checked end to
        // end in `tests/cache_cmd.rs` and `tests/binary.rs`)
        for capture in [Capture::Stdout, Capture::Inherit] {
            let r = run(b"/nonexistent/prog", &[b"x"], capture, &e);
            assert_eq!((r.status, r.captured), (127, Vec::new()), "{capture:?}");
        }
        // a program that runs and exits 127 itself is not reported
        let r = sh("exit 127", Capture::Stderr, &e);
        assert_eq!((r.status, r.captured), (127, Vec::new()));
        // permission denied: a directory is not executable
        let r = run(b"/", &[] as &[&[u8]], Capture::Stderr, &e);
        assert_eq!(
            (r.status, r.captured),
            (127, b"ec: cannot execute /: Permission denied\n".to_vec())
        );
    }

    #[test]
    fn path_search_and_argv0() {
        let e = env();
        // `sh` found through PATH, `$0` is the name as given
        let r = run(b"sh", &[&b"-c"[..], b"echo $0"], Capture::Stdout, &e);
        assert_eq!((r.status, r.captured), (0, b"sh\n".to_vec()));
    }

    #[test]
    fn environment_changes_reach_the_child() {
        let mut e = ProcEnv::new(Env::from_pairs(&[
            ("PATH", "/usr/bin:/bin"),
            ("A", "first"),
            ("A", "second"),
            ("B", "b"),
        ]));
        e.set("EKACACHE_SLOT", "1");
        e.set("A", "new");
        e.remove("B");
        // env(1) prints `environ` as it is: order kept, the first duplicate replaced. Found
        // through the test's own PATH (the Nix build sandbox has no /usr/bin/env).
        let Some(env_bin) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("env"))
                .find(|p| p.is_file())
        }) else {
            eprintln!("no env(1) on PATH: skipped");
            return;
        };
        let r = run(
            env_bin.as_os_str().as_bytes(),
            &[] as &[&[u8]],
            Capture::Stdout,
            &e,
        );
        let out = String::from_utf8(r.captured).unwrap();
        // macOS adds `__CF_USER_TEXT_ENCODING` to every process it starts
        let lines: Vec<&str> = out
            .lines()
            .filter(|l| {
                !(cfg!(target_vendor = "apple") && l.starts_with("__CF_USER_TEXT_ENCODING="))
            })
            .collect();
        assert_eq!(
            lines,
            ["PATH=/usr/bin:/bin", "A=new", "A=second", "EKACACHE_SLOT=1"]
        );
        assert_eq!(e.get("A"), Some(&b"new"[..]));
        assert_eq!(e.get("B"), None);
    }

    #[test]
    fn sigpipe_disposition_is_inherited() {
        // the test harness runs with SIGPIPE ignored (std's runtime); a child must see the same,
        // where std::process::Command would reset it to SIG_DFL
        let e = env();
        let r = sh("kill -PIPE $$; echo alive", Capture::Stdout, &e);
        assert_eq!((r.status, r.captured), (0, b"alive\n".to_vec()));
    }

    #[test]
    fn deterministic_markers() {
        let ok = |status, text: &[u8]| {
            deterministic(&RunResult {
                status,
                captured: text.to_vec(),
                ..RunResult::default()
            })
        };
        assert!(ok(1, b"error: x"));
        assert!(!ok(128, b""));
        assert!(!ok(139, b""));
        assert!(ok(127, b""));
        assert!(!ok(
            1,
            b"clang: error: unable to execute command: Segmentation fault"
        ));
        assert!(!ok(1, b"PLEASE submit a bug report to ..."));
        // ADOPTED Q-CC-5
        for t in TRANSIENT {
            let mut text = b"a.c:1: fatal error: ".to_vec();
            text.extend_from_slice(t);
            assert!(!ok(1, &text));
        }
        assert!(!ok(1, b"cc1: out of memory allocating 65536 bytes"));
        assert!(ok(1, b"error: Out Of Memory is not a type"));
    }
}

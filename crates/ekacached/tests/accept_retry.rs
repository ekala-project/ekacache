//! ADOPTED Q-DAEMON-5 (`behaviors/ecd-remote.md` §Accept errors): running out of file
//! descriptors makes accept fail, and the loop logs the error and retries instead of ending.
//!
//! The test exhausts this process's descriptors, so it is alone in its own test binary.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

mod common;

use std::fs::File;

use common::{InProc, eventually, show};

#[test]
fn accept_errors_are_retried() {
    let srv = InProc::start(1);
    let mut first = srv.connect();
    assert!(first.stats().starts_with("gets=0 "));
    // a low soft limit, so that running out takes a few hundred opens, not millions
    let lim = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit {
            current: Some(512),
            maximum: lim.maximum,
        },
    )
    .unwrap();
    // take every free descriptor, then give one back for the client's socket: the server's
    // accept4 then has none left for the connection
    let mut hog = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(f) => hog.push(f),
            Err(e) => {
                assert_eq!(e.raw_os_error(), Some(libc::EMFILE), "{e}");
                break;
            }
        }
    }
    hog.pop();
    let stream = std::os::unix::net::UnixStream::connect(&srv.sock).unwrap();
    #[cfg(target_os = "linux")]
    let call = "accept4";
    #[cfg(target_vendor = "apple")]
    let call = "accept";
    let want = format!(
        "accept: accept unix {}: {call}: too many open files; retrying in 5ms",
        srv.sock.display()
    );
    let logged = eventually(|| srv.logs.lines().iter().any(|l| show(l) == want));
    // free the descriptors: the retried accept gets the waiting connection
    drop(hog);
    assert!(
        logged,
        "{:?}",
        srv.logs.lines().iter().map(|l| show(l)).collect::<Vec<_>>()
    );
    drop(stream);
    let mut c = srv.connect();
    assert!(c.stats().starts_with("gets=0 "), "the daemon still serves");
    // the connection made before the errors is still served too
    assert!(first.stats().starts_with("gets=0 "));
}

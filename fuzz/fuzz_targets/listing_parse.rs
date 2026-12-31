//! `cache get-dir`'s listing parser and path check: no panic; never more entries than lines;
//! every `l` or `f` path the check accepts is relative, without `..` or NUL (ADOPTED Q-DIR-5).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &[u8]| {
    let entries = ekacache::cache_cmd::parse_listing(text);
    assert!(entries.len() <= text.iter().filter(|&&c| c == b'\n').count() + 1);
    if ekacache::cache_cmd::unsafe_entry(&entries).is_none() {
        for e in entries.iter().filter(|e| e.kind() == b'l' || e.kind() == b'f') {
            let rel = e.rel();
            assert!(!rel.is_empty() && !rel.starts_with(b"/") && !rel.contains(&0));
            assert!(rel.split(|&c| c == b'/').all(|c| c != b".."));
        }
    }
});

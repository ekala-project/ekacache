# Changelog

## Unreleased

## 0.2.0 (2026-12-10)

First release: the Rust rewrite of jig and jigd.

- `ec`: caches C/C++ compiles, configure probes, links, rustc library crates and Go builds.
- `ecd`: per-machine daemon with compiler slots and a content-addressed block store.
- Central cache over TCP + TLS 1.3, with identities, namespaces, rate limits and metrics.
- Upstreams: read-through and background uploads to central servers.
- NixOS module (`services.ekacache`).
- Linux and macOS.
- Not compatible with jig: new names for the environment, socket, store and messages.

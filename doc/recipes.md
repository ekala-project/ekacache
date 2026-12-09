# Recipes

## Fix a mismatch with the spec

1. Find the behaviour doc section and any `Q-…` quirk that covers the case.
2. If the doc doesn't cover the case, stop and report. Don't guess.
3. Reproduce the case as a test: a vector or a unit or integration test.
4. Fix the code and mark quirk lines with `// Q-AREA-n`.

## Add or change intended behaviour

Behaviour changes need sign-off. Once a change is adopted:

1. Add a row to [behaviors/README.md §Adopted changes](../behaviors/README.md) and update the
   doc that specifies the behaviour.
2. Write the tests, and mark the lines that implement the change with `ADOPTED Q-…`.

## Add a test vector

Vectors from a behaviour doc go in `tests/vectors/<doc>.toml`. Each entry's `section` names
the doc heading it comes from. `scripts/check-vectors.sh` checks the coverage.

## Touch concurrent code (slots, store, protocol, two-key, gocache, builder RPC, upstream)

1. Check the Quint model in [`spec/`](../spec/README.md).
2. If the model changes, regenerate traces with `scripts/gen-itf.sh` and run the `*_itf.rs`
   replays.
3. A replay that finds no traces passes but says so. CI treats that as a failure.
4. `spec/remote.qnt` (the upstream) has no replay: CI checks its invariants by simulation.

## Change the config file, the network protocol or a metric

1. Specify it in [behaviors/ecd-remote.md](../behaviors/ecd-remote.md) first: the config
   field table and its validation message, the verb and its replies, or the metric's name,
   type and labels. Add a dated row under §Adopted changes for a new behaviour.
2. Implement it in `config.rs`, `net/` or `metrics.rs`, and test it in
   `crates/ekacached/tests/remote.rs` (config messages in the `config.rs` unit tests).
3. If it is something an operator sets, update the book (`setup/central-cache.md`,
   `monitoring.md`). A new config field gets a typed option in `nixos/module.nix` (the
   `settingsType` submodules, `null` by default so ecd keeps its default) and a row in the
   `settings` table of `book/src/setup/nixos.md`; add a writable directory or a firewall port
   there too if it needs one. Run `nix-build -A tests.nixos` after touching the module.
4. A reloadable setting must be handled in `daemon.rs` `reload()` and listed in ecd-remote.md
   §Reload; anything else belongs in the "need a restart" check, and in the module's
   `restartSettings`.

## Platform-specific behaviour

- Use `cfg(target_os = "linux")` or `cfg(target_vendor = "apple")`, and cite the quirk or doc
  section that says the platforms differ.
- Run `scripts/check-macos.sh` from Linux. It type-checks and lints both Apple targets,
  including the tests, but does not run them. The macOS CI jobs run them.

## Where to look when stuck

- [implementation/STATUS.md](../implementation/STATUS.md): known differences, decisions and
  results.
- The original jig/jigd source: behaviour docs cite it as `jig/src/x.cc:line`. It was removed
  from this repository; the last commit with it under `legacy/` is `86ea083`.
- [behaviors/environment.md](../behaviors/environment.md): every environment variable.
- [behaviors/ecosystems.md](../behaviors/ecosystems.md): how other toolchains interact with the
  cache.

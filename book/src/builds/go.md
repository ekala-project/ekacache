# Go

Go has its own build cache with a plug-in interface,
[`GOCACHEPROG`](https://pkg.go.dev/cmd/go/internal/cacheprog). `ec gocacheprog` implements
that interface on top of `ecd`, so Go build actions are shared across sandboxes.

**Go 1.24 or newer is required.**

## Setting it up

Either set `GOCACHEPROG` yourself:

```console
$ export GOCACHEPROG=$ekacache/libexec/ekacache/gocacheprog
$ go build ./...
```

or run `go` through the launcher:

```console
$ ec /nix/store/…-go/bin/go build ./...
```

The launcher sets `GOCACHEPROG="<path to ec> gocacheprog"` when `GOCACHEPROG` is unset or
empty **and** the socket file exists. It only checks that the file exists and does not try to
connect.

## Behaviour

- Go stays in charge of correctness. Go computes its own action IDs, and `ec` stores and
  returns what Go gives it, without the input checks it does for C and Rust.
- Files Go asks to read are written under `$GOCACHEPROG_DIR`, else `$TMPDIR/gocacheprog`,
  else `/tmp/gocacheprog`. `ec` never cleans this directory. In a Nix sandbox it goes away
  with the build.
- With no daemon, `ec gocacheprog` acts as a cache that always misses. Builds still work.
- cgo's C compiles run in a temporary `go-build…` directory and never hit, so `ec` does not
  cache them one by one. Go's own compile actions are cached through `GOCACHEPROG`.

## cgo packages

Go's action ID for a cgo package covers `CC`, `CGO_CFLAGS` and friends, the C compiler's
version and the package's own files. It does not cover headers found through `pkg-config`,
`C_INCLUDE_PATH` or the `NIX_*` flags of a Nix compiler wrapper. Go's local cache lives with
that; a cache shared between derivations would not, because a build with a different
library version would link the objects built against the old one.

So `ec gocacheprog` keys every output holding native code (a cgo package's archive, or an
executable) on a fingerprint of the C environment too: the compiler `CC`, `CXX` and `FC`
resolve to, and the `NIX_*`, `PKG_CONFIG*` and compiler search path variables. The build's
own output paths and build directory are masked. Pure-Go packages are keyed as before, so
they are still shared between builds whose C environments differ, and a cgo package hits in
any build with the same C environment.

In a Nix build the fingerprint includes the stdenv's `-frandom-seed`, so where that seed comes
from the package name, cgo packages are shared between builds of one package, not between
packages.

What it does not cover:

- **Headers elsewhere in your own source tree.** A cgo package in the main module that
  includes a header from another directory of the module (`-I${SRCDIR}/../include`, or
  `#include "../x.h"`) gets the same key when only that header changes, for example from one
  version of the package to the next. Dependencies are keyed by module version, so this only
  concerns your own module. Check for it before turning `GOCACHEPROG` on for cgo builds.
- **Headers outside `/nix/store`**, such as `/usr/include`, whose paths do not change with
  their contents.

Entries an older `ec` stored for cgo packages are not used.

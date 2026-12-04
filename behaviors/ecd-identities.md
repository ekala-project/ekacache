# ecd file identities (IDS)

The `IDS` command returns the content identity of files under the Nix store. ec uses these
identities to revalidate cache manifests. A cache hit checks about 100 headers, and hashing
them in every compiler process cost about 4 ms per hit. Store files are immutable once their
build has finished, so the daemon memoises identities by path and guards each entry with
(inode, size, mtime) for paths that are garbage-collected and rebuilt. Any sandboxed build can
reach the socket, so the daemon answers only for regular files that really lie inside the
store. Otherwise `IDS` would be a way to read host files. This document specifies what an
identity is, which paths get one, and how the memo behaves. A path Nix has registered is
answered from the memo without opening it again ([§Trusted store roots](#trusted-store-roots),
Q-ID-7). Wire framing is in [ecd-protocol.md §IDS](ecd-protocol.md#ids).

Sources: `jigd/identity.go` (`NewIdentities`, `stampOf`, `Identities.Of`, `Identities.Len`),
`jigd/peer_linux.go:fdUnder`, `jigd/peer_other.go:fdUnder`, `jigd/main.go` (`ids`, `NIX_STORE_DIR`,
STATS), `jigd/identity_test.go` (`TestIdentityMatchesJigAndTracksRewrites`,
`TestIdentityOnlyUnderStore`), `jigd/serve_test.go:TestServeIdsAndPipelinedGets`.
There is no dedicated Quint model. IDS framing is part of
[`spec/ecd_protocol.qnt`](../spec/ecd_protocol.qnt) (`Ids(n)` gives `RIds(n)`).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119. Where this
document says "current behavior", that behavior is normative. The Rust implementation MUST
reproduce it unless the maintainer accepts the recommendation in the matching Quirk entry.

---

## The identity value

```
identity = "C:" + lowercase_hex(BLAKE3-256(file contents)[0..16])
```

- The hash is BLAKE3 in its default (unkeyed) hash mode, over the exact file bytes, truncated
  to the first 16 bytes (128 bits). That gives 32 lowercase hex digits, so an identity is
  always 34 bytes (`identity.go:83-84`, `lukechampine.com/blake3`).
- ec computes the same form itself (`"C:" + Digest(HashOf(...)).hex()`), so daemon and client
  identities can be compared directly.
- When there is no identity, the result is the empty string `""`, which goes on the wire as a
  bare `\n`.

Test vectors:

| Contents | Identity | Source |
|---|---|---|
| `abc` | `C:6437b3ac38465133ffb63b75273a8db5` | `identity_test.go:16`, `serve_test.go:64` |
| empty file | `C:af1349b9f5f9a1a6a0404dea36dcc949` | BLAKE3 of the empty input (derived) |

## Configuration

`NewIdentities(storeDir)` (`identity.go:38-44`) is called once at startup with `NIX_STORE_DIR`,
or with `/nix/store` if that is unset or empty (`main.go:210-214`). It computes:

- `store = Clean(storeDir) + "/"`, the prefix as configured;
- `realStore = Clean(EvalSymlinks(storeDir)) + "/"`, the prefix with symlinks resolved. If
  `EvalSymlinks` fails (for example, because the directory does not exist), the daemon uses
  `storeDir` unresolved. It resolves this **only once**: later changes to the symlinks are not
  seen.

## Algorithm: `Of(path)`

`path` is the raw IDS line minus its `\n`, with no trimming (`identity.go:52-89`):

```
1. if not path.starts_with(store) or Clean(path) != path: return ""
2. real = EvalSymlinks(path)                       # error -> return ""
   if not real.starts_with(realStore): return ""
3. f = open(real, O_RDONLY|O_NONBLOCK|O_NOCTTY|O_CLOEXEC)  # error -> return "" (Q-ID-6)
4. info = fstat(f)                                 # error -> return ""
   if not info.is_regular_file: return ""
   if not fdUnder(f, realStore): return ""         # readlink(/proc/self/fd/N) must start with realStore
5. stamp = (st_ino, st_size, mtime in unix ns)     # taken from the fstat of the opened fd
6. if memo[path] exists and memo[path].stamp == stamp: return memo[path].id
7. data = read exactly st_size bytes from f        # short read / error -> return ""
                                                   # (streamed into the hasher: Q-ID-2, adopted)
8. id = "C:" + hex(blake3(data)[:16])
9. memo[path] = (stamp, id)                        # overwrites any older entry for this path
10. return id
```

Details a reimplementation MUST keep:

- **Lexical check first** (step 1). Go's `filepath.Clean` rejects `//`, `/./`, `/../`, a
  trailing `/` and the store directory itself (`/nix/store/` cleans to `/nix/store`). A path
  must not be relative, and it must begin with the configured prefix, including its trailing
  `/`, so `/nix/storex/...` is rejected (`TestIdentityOnlyUnderStore`).
- **Symlinks are followed** (step 2). A link inside the store that points to another file inside
  the store is answered: `inside -> h.h` gets the identity of `h.h`. A link that points out
  of the store, or through a directory symlink that leaves the store, gets `""`
  (`TestIdentityOnlyUnderStore`: `link -> ~/id_ed25519`, `dir/id_ed25519`).
- **TOCTOU guard** (steps 3 and 4). The daemon checks type and location on the **opened
  descriptor**: `fstat` and `/proc/self/fd/N`. A build that swaps a directory for a symlink
  between the path lookups cannot redirect the read. On non-Linux builds `fdUnder` always
  returns true (`peer_other.go:13`).
- **Non-blocking open** (step 3, adopted 2026-11-21, Q-ID-6). The open uses `O_NONBLOCK`, so
  a FIFO with no writer opens at once and is then refused by the `fstat` check like any other
  non-regular file. `O_NONBLOCK` has no effect on reads of a regular file.
- **Memo key** is the path as requested, not the resolved path. Two paths that resolve to the
  same file get two entries.
- **Stamp** is (inode, size, mtime in ns) of the file actually opened. Device number, ctime
  and mode are not part of it (Q-ID-3).
- **Read size** is the size from `fstat`. If the file grew after the stat, only the first
  `st_size` bytes are hashed. If it shrank, the read is short and the result is `""`.
- **Failures are not memoised**: every request for an unanswerable path repeats steps 1 to 4.
- **Errors give `""` and are never logged.**
- ec asks only about paths outside its own `$out` (`identity.go:5`), but the daemon does not
  enforce that. Any store path that passes the checks is answered.

## The memo

- It is a `map[string]{stamp, id}` behind an RWMutex. Lookups take the read lock and inserts
  the write lock. The file is hashed with no lock held.
- **It is never pruned.** Entries are only ever added or overwritten (for the same path).
  Nothing removes the entries of paths that were garbage-collected (Q-ID-1).
- `Len()` returns the number of entries, and **STATS reports it as `ids=`**
  (`main.go:149`). `TestIdentityMatchesJigAndTracksRewrites` pins that a repeated lookup
  does not add an entry (`ids.Len() == 1`) and that rewriting the file is noticed (a new size
  gives a new stamp, so the file is hashed again and the entry overwritten).
- When two connections miss on the same path at the same time, both hash the file, and the
  last write wins (Q-ID-4).
- An entry may also record the trusted store roots its answer depends on (§Trusted store
  roots). Such an entry is still one entry for `ids=`.

## Trusted store roots

Adopted 2026-12-04 (Q-ID-7). A store path Nix has registered never changes: before
registering it, Nix canonicalises the tree (owner root, no write bits, mtime 1), and a build
user cannot make a root-owned tree. So an answer that depends only on registered paths can be
memoised against those paths' roots and given again without walking the path or opening the
file.

- The **root** of a path under the store (configured or real prefix) is the prefix plus the
  first component: `/nix/store/<hash>-<name>`. A file directly in the store is its own root.
- A root is **trusted** when `lstat` shows it is not a symlink, is owned by uid 0, and has no
  write bits (`mode & 0222 == 0`). Its **root stamp** is (device, inode, ctime ns) from that
  `lstat`. Nix sets the ctime when it canonicalises, so a path collected and rebuilt gets a
  new stamp even on a reused inode. An output still being built (owned by its build user,
  writable) and every root of a single-user store are not trusted.

`Of(path)` becomes:

```
1.  lexical check, as before                             # fail -> return ""
1a. if memo[path] has trusted roots R, and every root in R is trusted now with the stamp
    recorded for it: return memo[path].id                # one lstat per root; no open, no read
2.  real = EvalSymlinks(path), recording each symlink it reads; real under realStore, as before
2a. R = the roots of path, of each symlink read and of real, without repeats, each with its
    stamp; R is empty if one of them is not under the store or not trusted
3-8 open, fstat, fdUnder, stamp, memo check by stamp or read and hash, as before
8a. keep R only if the opened file is itself owned by uid 0 with no write bits, and path still
    resolves to real through the same roots with the same stamps (a second EvalSymlinks)
9.  memo[path] = (stamp, id, R)                          # not written when nothing changed
10. return id
```

- Step 1a gives exactly the answer step 2-10 would give, as long as the roots are unchanged:
  every byte the answer depends on (the symlinks followed and the file) lies in a trusted
  root.
- A symlink that leaves the store is still refused at step 2: an entry is only ever recorded
  for an answer the full algorithm gave. A resolution that passes through a symlink outside
  the store (for example `/nix/store/a/x -> /tmp/y -> /nix/store/b/f`) is answered as before
  and never trusted.
- Root stamps are taken before the open (2a) and checked again after the read (8a), so a root
  replaced while the file is read leaves an entry that step 1a refuses.
- The daemon must be able to `lstat` the store roots; nothing else changes for paths that are
  not trusted.

---

## Quirks

### Q-ID-1: The identity memo is never pruned

**Current behavior**: Every distinct path that was ever answered stays in memory (path, about
24 bytes of stamp, and a 34-byte id) until the daemon exits. Garbage-collected store paths
are never removed. `ids=` in STATS grows without bound.

**Impact**: Memory grows slowly with the number of distinct headers seen. On a long-running
build host this can reach millions of entries, a few hundred MB.

**Recommendation**: keep as-is. A bound (LRU, or pruning entries whose path no longer
exists) changes `ids=` semantics and needs sign-off.

### Q-ID-2: The whole file is read into memory (adopted 2026-11-30)

**Current behavior**: On a miss the daemon allocates `st_size` bytes and reads the whole file
before hashing it. Nothing limits the size.

**Impact**: Any sandboxed build can ask for the identity of a multi-GB store file and make
the daemon allocate that much, many times over in parallel.

**Adopted behavior** (2026-11-30): step 7 reads the file in 64 KiB pieces and feeds each to
the hasher, stopping after `st_size` bytes. A read error, or EOF before `st_size` bytes, is
still `""`. The identity is unchanged; memory per request is bounded.

**Tests**: `crates/ekacached/tests/identity.rs` `large_file_hashes_while_streaming`.

### Q-ID-3: The stamp ignores the device and ctime

**Current behavior**: The memo stays valid while (inode, size, mtime ns) is unchanged.
A file replaced by another with the same inode number (on a different device, or an inode
reused after GC), the same size and the same mtime gets the stale identity. Nix normalises
store mtimes to 1 (epoch + 1 s), so the mtime rarely tells files apart. Inode reuse after GC
plus an equal size is enough.

**Impact**: Possible stale identity after a store path is collected and a different file is
rebuilt at the same path. Store paths are input-addressed or content-addressed, so the same
path usually means the same content.

**Recommendation**: keep as-is. Since Q-ID-7 (adopted 2026-12-04) it applies only to paths
that are not under a trusted root; entries under one are guarded by the root's device, inode
and ctime.

### Q-ID-4: Concurrent misses hash twice

**Current behavior**: A miss computes the hash with no lock held. Concurrent misses for one
path each hash the file, and the last write wins.

**Impact**: Wasted CPU only.

**Recommendation**: keep as-is.

### Q-ID-5: Edge cases in the store directory

**Current behavior**: `NIX_STORE_DIR=/` gives the prefix `//`, which no cleaned path can start
with, so every IDS answer is `""`. A relative `NIX_STORE_DIR` gives a relative prefix, so only
relative request paths can match. The real path is resolved once at startup.

**Impact**: Configuration surprises only.

**Recommendation**: keep as-is.

### Q-ID-6: A FIFO with no writer blocks the open (adopted 2026-11-21)

**Current behavior** (jigd): step 3 opens the resolved path with plain `O_RDONLY` before the
type check. A FIFO in the store with no writer blocks that open forever and holds a worker.
Any build can create FIFOs under its `$out` and ask about them, and the daemon's blocking
pool is bounded, so a few hundred such requests wedge every connection.

**Adopted behavior**: open with `O_NONBLOCK` (plus `O_NOCTTY` and `O_CLOEXEC`). A FIFO opens
at once and gets `""` from the `fstat` check, as sockets, devices and directories already do.
Identities of regular files are unchanged.

**Tests**: `crates/ekacached/tests/identity.rs` `fifo_without_writer_is_refused_promptly`.

### Q-ID-7: A memoised path is walked and opened again on every lookup (adopted 2026-12-04)

**Current behavior** (jigd): every lookup runs steps 1 to 6, `EvalSymlinks` (an `lstat` per
component), `open`, `fstat` and `readlink(/proc/self/fd/N)`, before it can use the memo. A
hit in content mode asks about every header of the translation unit, a few hundred for C++,
so about 7 µs per path made `IDS` the largest part of a hit (about 2 ms of 4 for 287
headers).

**Impact**: Slower hits in content mode only; path mode does not ask.

**Adopted behavior**: §Trusted store roots. A path whose answer depends only on registered
store paths is answered from the memo after one `lstat` per root. Answers are unchanged: the
full algorithm still gives every first answer, and anything not under a trusted root takes it
every time. `IDS` for 100 memoised headers went from 0.37 ms to 0.055 ms, a content-mode hit
with 287 headers from 3.9 ms to 2.0 ms.

**Tests**: `crates/ekacached/tests/identity.rs` `trusted_root_answers_from_the_memo`,
`trusted_file_root`, `rebuilt_root_is_noticed`, `untrusted_roots_take_the_full_path`,
`trusted_roots_and_symlinks` (trusting the test user's uid, as tests cannot make root-owned
files).

## Open questions

1. Should identities be answered for paths inside the asking build's own `$out`? The daemon
   cannot know which build is asking, and the comment says ec never asks. Nothing enforces
   it.
2. Is the 128-bit truncation part of the manifest format (normative), or an internal choice?
   It must match ec's own `Digest`, which is outside this document's scope.

# bough-db

A copy-on-write B-tree storage engine with deterministic crash tests, written
in Rust with no external dependencies.

`bough-db` is a small ordered `u64 -> u64` map backed by 512-byte pages. It
exists to make the durability side of a storage engine easy to inspect and
test: every commit writes fresh pages, flips between two checksummed meta
slots behind explicit fsync barriers, and can be crashed at any individual
write in the test harness.

## What it does

- Ordered B-tree with copy-on-write inserts: nodes on the root-to-leaf path
  are copied into freshly allocated pages, committed pages are never edited in
  place.
- Leaf and internal node splits that propagate up to a new root.
- Two alternating meta slots (`page 0` and `page 1`) recording generation,
  root page and page high-water mark.
- Per-page FNV-1a checksums and structural validation on decode.
- Commit protocol: write new data pages in ascending page-id order, sync,
  write the inactive meta slot, sync.
- Lazy ordered `scan()` / `range(lower, upper)` iterators over `(key, value)`
  pairs, plus `verify()` to walk the reachable tree and check ordering,
  separator and balance invariants.
- Crash tests that replay **every prefix** of the device write log and assert
  that recovery lands on a previously committed snapshot.

## What it does not do (yet)

- No delete or rebalancing; only inserts and overwrites.
- No free-page reuse: superseded pages stay in the file (append-only growth).
- Fixed-width `u64` keys and values.
- Single writer per database; reads and writes take `&mut self` on one handle.

## Install

Requires a Rust toolchain (edition 2021).

```sh
cargo build
cargo test
```

## Usage

Library:

```rust
use std::ops::Bound;
use bough_db::{Db, FileDevice};

let mut db = Db::open(FileDevice::open("app.db")?)?;
db.insert(42, 4200)?;          // returns the previous value, if any
db.commit()?;                  // durable once this returns
assert_eq!(db.get(42)?, Some(4200));

// Ordered iteration, including uncommitted working-tree changes.
let all: Vec<(u64, u64)> = db.scan()?.collect::<Result<_, _>>()?;
let window: Vec<(u64, u64)> = db
    .range(Bound::Included(40), Bound::Excluded(50))?
    .collect::<Result<_, _>>()?;
assert_eq!(window, vec![(42, 4200)]);

// Walk the reachable tree and check structural invariants.
let report = db.verify()?;
assert_eq!(report.entries, all.len());
```

A small CLI example is included:

```sh
cargo run --example demo -- /tmp/demo.db put 42 4200
cargo run --example demo -- /tmp/demo.db get 42
```

## Durability, concurrency and crash behavior

**Page layout.** Page 0 and page 1 are meta slots. Data pages start at page 2.
Every page ends up either fully written and checksummed, or rejected on read.
A leaf holds up to 30 `(key, value)` pairs with a 24-byte header; an internal
node holds up to 30 separators and 31 child page ids.

**Commit protocol.** `commit()` performs, in order:

1. Write all dirty data pages (ascending page id).
2. `sync` the device.
3. Write the meta page with `generation + 1`, the new root and `next_page`
   into the meta slot that is *not* currently active.
4. `sync` the device.

The active meta slot is never overwritten in place during the next commit, so
a crash before step 4 completes leaves the previous meta slot intact and
valid. A crash after step 4 means the new pages were already durable (step 2).
Recovery reads both meta slots, validates magic, checksum and pointer sanity,
and picks the valid slot with the highest generation. A torn or corrupted
newest slot falls back to the previous generation.

**Invariants** (also documented in `src/btree.rs`):

- Committed pages are immutable; an insert allocates new ids for every node
  it touches.
- Internal separators are lower bounds of their right child: keys in
  `children[i]` are `< keys[i]`, keys in `children[i + 1]` are `>= keys[i]`.
- Keys are strictly increasing inside every leaf and internal node.
- The meta page never points at pages that are not yet durable.

**Concurrency.** One writer at a time. Inserts are buffered in the working
tree and are visible to `get()` on the same handle; `abort()` restores the
committed root and `next_page`. Because committed pages are never modified,
a future snapshot reader can keep using an older root/generation while the
writer commits newer ones; this crate does not yet expose a reader API.

**Crash tests.** `tests/crash.rs` runs a multi-commit workload on
`MemDevice`, which records every `Write` and `Sync` as a `WriteOp`. It then
replays every prefix of that log into a fresh device, reopens the database
and checks that recovered generation and contents match one of the committed
snapshots. Separate tests cover a corrupted newest meta slot, a torn meta
write, checksum detection on a reachable page, a 1000-key tree with internal
splits, and persistence/abort semantics on a real file.

## Layout

```
Cargo.toml          crate manifest (no dependencies)
src/lib.rs          public API, Error type, re-exports
src/page.rs         page/meta/node encoding, checksums, decode validation
src/device.rs       BlockDevice trait, FileDevice, MemDevice + WriteOp log
src/btree.rs        Db: copy-on-write B-tree, commit protocol, recovery
src/scan/mod.rs     lazy ordered scan/range iterator over the working tree
src/scan/verify.rs  reachable-tree verification and VerifyReport
examples/demo.rs    small file-backed CLI (put/get)
tests/crash.rs      crash-prefix, torn-meta and reopen tests
```

## License

MIT, see `LICENSE` (Copyright 2026 Sven Lund).

# minilsm: design notes

This is a retrospective design doc, written after the implementation and
test suite already existed. The goal here isn't to restate the README
(`README.md` already covers what's implemented and what isn't, in detail)
— it's to explain *why* the engine is shaped the way it is, what else was
on the table, and what actually went wrong during development.

## Problem statement

The goal was a single-threaded, from-scratch LSM-tree key-value engine in
Rust that is honestly correct — not a toy that merely compiles and a demo
runs against, but one with crash-recovery guarantees that are actually
tested by killing the process mid-operation and reopening. The explicit
motivation (stated in the README) was to have a *second* storage-engine
credibility piece next to a plain hash-table KV store (`tinykv`): an LSM
tree demonstrates a fundamentally different point on the write/read
tradeoff curve — turn random writes into sequential WAL + memtable
writes, pay for it later on reads by merging across sorted files. The
point of the project was to make that tradeoff *visible*, not just
implement it; the benchmark suite exists specifically to show read
amplification before and after compaction (176 SSTables: ~29µs lookup;
1 SSTable: ~8µs — see the README's benchmark table) rather than to
report a number with no narrative attached.

## Key design decisions and alternatives considered

### WAL + memtable + immutable SSTables, not an append-only single file

The canonical alternative to an LSM tree's three-tier write path is a
single append-only log with periodic compaction in place (what a
B-tree-with-a-journal or a bitcask-style store does). That was rejected
because it doesn't actually demonstrate the LSM-specific tradeoffs this
project exists to show: without a distinct memtable (sorted, in-RAM) and
immutable on-disk SSTables, there's no sparse index, no bloom filter, and
no multi-file read amplification to benchmark. The three-tier structure
(`src/wal.rs`, `src/memtable.rs`, `src/sstable.rs`, tied together by
`src/engine.rs`) is what RocksDB/LevelDB/Cassandra/Bigtable actually do,
in simplified form, and was chosen because the whole point of the
exercise was to build *that* shape, not an easier one with similar
on-disk durability.

### BTreeMap memtable, not a skip list

A production LSM engine typically uses a skip list or similar
concurrent-friendly structure for the memtable, because it needs lock-free
or fine-grained-locked concurrent reads/writes. `minilsm` uses
`BTreeMap<Vec<u8>, Option<Vec<u8>>>` (`src/memtable.rs`) instead, which is
the right choice given the project is explicitly single-threaded
(`LsmEngine` takes `&mut self` for writes — see `src/engine.rs`): a
`BTreeMap` gets the same sorted-iteration property a skip list would
provide, with none of the complexity, since there's no concurrent access
to defend against. This is a case where the "harder" production answer
would have been pure overhead here.

### Tombstones as `Option<Vec<u8>>`, not a separate delete-set

Deletes are represented as `None` in the same `BTreeMap<Key,
Option<Value>>` the memtable and SSTable entries both use, rather than a
separate tombstone set or a sentinel byte value. This was chosen because
it makes the "newest wins" read path (`LsmEngine::get` in `src/engine.rs`)
uniform: every layer (memtable, each SSTable newest-to-oldest) returns the
same `Option<Option<Vec<u8>>>` shape, and the first layer with *any*
record — tombstone or value — wins. A sentinel byte value would have
required reserving a value, which is wrong for a generic byte-string KV
store; a separate delete-set would have doubled the number of structures
every read path has to check.

### Full-merge (single-tier) compaction, not leveled or tiered

`compact()` in `src/engine.rs` merges every live SSTable into exactly one
new SSTable in a single synchronous call. The real alternatives —
leveled compaction (RocksDB/LevelDB-style, picking overlapping files
across size-bounded levels) and tiered/size-tiered compaction
(Cassandra-style) — were deliberately not built. The README is explicit
about this being a scope decision, not an oversight: building a correct,
tested *single* compaction strategy end-to-end (with the manifest/WAL
ordering invariants actually proven by crash-recovery tests) was judged
more valuable for a portfolio-scale project than a half-tested attempt at
multiple strategies. The cost is visible directly in the benchmark table:
full-merge compaction is all-or-nothing — there's no way to compact only
the oldest, most-overlapping tables while leaving recent ones alone.

### Block-based SSTables with a sparse index + footer, decided after a real bug (see below)

The SSTable format — data blocks (~4KB target, `BLOCK_SIZE_TARGET` in
`src/sstable.rs`), a sparse index (one `(first_key, offset, length)` per
block, not per key), a bloom filter section, and a fixed-size footer with
a magic number — was not the original design. It replaced a simpler
layout specifically to fix the bug described below: it makes
`SSTable::open()` cheap (reads only the footer + index + bloom, never the
data blocks, so reopening an existing table on restart is `O(blocks)`
rather than `O(keys)`) and makes the file self-describing, which a flat
unindexed layout would not have supported at all.

## Tradeoffs explicitly accepted

- **In-memory merge during compaction** (`read_all_entries()` in
  `src/sstable.rs`, `BTreeMap` accumulation in `compact()`) materializes
  every live SSTable's full contents into memory, rather than a streaming
  k-way merge iterator. Correct and simple at the data sizes this project
  is tested and benchmarked at (the README is explicit this is fine "at
  this data sizes"); at real production sizes, a single compaction pass
  would need as much free RAM as the sum of input table sizes, which is a
  hard ceiling, not just a performance regression.
- **Detect, don't repair.** Since 0.2 every SSTable block, the index and
  the bloom filter are CRC32-checked (format v2), so corruption surfaces as
  an error naming the file and offset. There is no quarantine-and-continue
  mode: one bad block makes reads that touch it fail.
- **Single-owner access (`&mut self` for writes), no `Arc<RwLock<>>`
  wrapper, no multi-reader/multi-writer story.** This buys away all
  concurrency-correctness complexity (no need to reason about a reader
  observing a half-written SSTable during compaction, no lock contention
  tuning) at the direct cost that `LsmEngine` cannot be shared across
  threads as-is — a real deployment needing concurrent access would need
  to either wrap the whole engine behind a lock (serializing everything,
  including reads) or do a substantially more invasive rewrite.
- **Compaction is synchronous and explicit** (`db.compact()?` is a direct
  call, not triggered automatically by a background thread watching
  SSTable count/size). This means an application using `minilsm` as-is
  will accumulate SSTables indefinitely and degrade in read latency
  (exactly as shown in the benchmark table) unless *it* remembers to call
  `compact()` on some policy — the engine itself enforces no bound on
  SSTable count.

## What would change at 10x/100x scale

At 10x data volume, the first thing to break is lookup latency on
un-compacted data: more writes between compactions means more SSTables
accumulate (the benchmark's 176-table case is already showing ~3.6–83×
read amplification versus one table), and nothing in the engine
automatically triggers compaction, so the degradation is silent until
someone benchmarks it or notices slow reads. At 100x — enough data that a
single compaction's "merge everything into memory" step no longer fits in
available RAM — full-merge compaction stops being merely slow and starts
being impossible; this is the single hardest ceiling in the current
design, not a tunable tradeoff.

What would actually need to change:

- **Leveled compaction** would bound how much data any one compaction
  pass touches (compact only overlapping files between adjacent levels,
  not everything at once), turning an O(total data) operation into
  something closer to O(level size). This is the single highest-value
  change at scale, and it's also the most invasive — it changes the
  manifest format (needs per-level bookkeeping, not just an ordered file
  list), the read path (needs level-aware file selection instead of a
  flat newest-to-oldest scan), and the compaction trigger logic.
- **Streaming/multi-way-merge compaction** (replacing
  `read_all_entries()` + `BTreeMap` accumulation with a k-way merge
  iterator over block readers) removes the "needs RAM proportional to
  input size" ceiling regardless of which compaction strategy is used —
  this is a prerequisite for leveled compaction at real scale, not an
  independent nice-to-have.
- **A background compaction thread** (watching SSTable count/size and
  triggering compaction automatically, with concurrent-access support)
  would be necessary for anything resembling a real deployment — the
  current explicit, synchronous, single-owner model is fine for an
  embedded single-threaded use case and nowhere near sufficient past that.
- **Scrubbing.** Checksums only fire when a block is read. At scale a
  background scrub that reads every block periodically would find rot in
  cold data before a compaction or a rare query trips over it.

## What I'd do differently now

The most instructive thing in this project's history is `4e3ef76`, a fix
commit titled "persist SSTable manifest and truncate WAL after
flush/compaction." The original implementation had two independent bugs
that masked each other completely: `LsmEngine::open()` always initialized
`sstables` to an empty `Vec` (SSTable files were written to disk but
never reloaded), and `flush_memtable()` reopened the WAL in append mode
instead of truncating it. The result: data survived a restart, but only
because the never-truncated WAL kept replaying *every* historical write
into the memtable on every open — the actual SSTable files on disk were
silently orphaned and never read again. Every basic "does data survive a
restart" smoke test would have passed. The bug was only catchable by a
test that specifically checked a *structural* invariant — "after a flush
and restart, is `sstable_count()` greater than zero, and is the WAL file
actually small" — not just "is the data still readable."

That's exactly the test added in the very next commit (`fc059c2`):
`tests/correctness.rs`'s restart-after-flush test explicitly asserts the
manifest was reloaded and the WAL was truncated, not just that `get()`
still returns the right value. The honest lesson, stated directly in the
README ("this was a real bug caught and fixed during development; see the
git history"): a test suite that only checks externally-observable
behavior (get/put/delete return the right thing) can pass for the wrong
reason. What would have caught this sooner is writing the
structural/invariant assertions (table count, WAL size, manifest
contents) *before* or *alongside* the first correctness test, not as a
follow-up once the bug was already found by code review. The fix is now
load-bearing in the design — it's the reason the SSTable format grew a
self-describing footer and the engine grew a MANIFEST file at all; the
block-based sparse-index format wasn't the original plan, it was the
mechanism chosen to make `SSTable::open()` cheap once reloading on
restart actually had to work.

## The 0.2 durability pass

A review of the crash story against what the code actually did found four
gaps, each now fixed with a test that fails on 0.1:

1. **A torn WAL tail bricked the database.** A crash halfway through
   `append` leaves a partial record. 0.1's replay hit EOF mid-record and
   returned an error, so `open()` failed forever. Worse, a torn 4-byte
   length could ask for a 4GB allocation. Replay now treats an incomplete
   or bad *final* record as a write that never happened (it was never
   acknowledged), truncates it off the file before appending again, and
   still errors on a bad record that has valid records after it.
2. **"fsync'd via flush()" was not an fsync.** The flush path claimed the
   SSTable was durable before the manifest switched, but `BufWriter::flush`
   only reaches the page cache. On power loss the manifest rename could
   persist while the table or manifest contents did not, after the WAL had
   already been truncated: silent loss of every flushed key. The table,
   the manifest temp file and the directory are now fsynced in order.
3. **No integrity check on SSTables.** See "Detect, don't repair" above.
   The test that flips every byte of a table found that even before
   checksums, damaged footers could drive huge allocations and a damaged
   bloom header could divide by zero; all on-disk lengths are now
   bounds-checked before use.
4. **Crash leftovers were never cleaned up.** Tables from an interrupted
   flush or compaction stayed on disk forever. `open()` now removes any
   `NNNNNN.sst` not in the manifest and a stale `MANIFEST.tmp`; this is safe
   because such a table's data is always also in a live table or the WAL.

## Failure modes

- **Process killed mid-flush, after the SSTable is written but before the
  manifest is updated.** On restart, the manifest doesn't know about the
  new SSTable file, so `open()` deletes it, and the WAL (not yet truncated)
  replays the same writes back into the memtable. Outcome: no data loss;
  the same data gets flushed again on the next flush. This is the specific ordering the doc
  comment on `flush_memtable` calls out as deliberately safe.
- **Process killed mid-compaction, after the new merged SSTable is written
  and the manifest updated, but before the old files are deleted.** Same
  shape: the manifest already points only at the new table, so the old
  files are unreferenced and `open()` deletes them.
- **A corrupted byte inside an SSTable.** Since format v2, a damaged data
  block fails its CRC32 when read and the read returns an error naming the
  file and offset; a damaged index, bloom filter or footer fails at
  `open()`. Tables still in the v1 format (written by 0.1, until the next
  compaction rewrites them) have no checksums and keep the old behaviour:
  wrong bytes or a decode error.
- **Concurrent access from two threads (not supported, but easy to
  accidentally attempt).** Nothing in the type system currently prevents
  wrapping `LsmEngine` in something like `Arc<Mutex<_>>` externally and
  calling it from multiple threads — it would technically work under a
  single coarse lock, serializing everything including reads, which is a
  silent performance cliff a caller could hit without any indication from
  the engine itself that this wasn't the intended usage pattern.
- **`memtable_threshold` set too high relative to available RAM.** The
  memtable has no hard memory ceiling independent of the configured flush
  threshold (`set_flush_threshold`); a caller that sets this far too high
  (or writes values much larger than typical before a flush triggers)
  can grow the in-RAM memtable arbitrarily, with out-of-memory as the
  eventual failure mode rather than a graceful backpressure signal.

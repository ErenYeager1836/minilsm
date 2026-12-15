# minilsm

[![CI](https://github.com/ErenYeager1836/minilsm/actions/workflows/ci.yml/badge.svg)](https://github.com/ErenYeager1836/minilsm/actions/workflows/ci.yml)

A from-scratch, single-threaded **LSM-tree (Log-Structured Merge-tree)** key-value storage engine in Rust — the write-optimized storage design used (in much more elaborate form) by RocksDB, LevelDB, Cassandra, and Bigtable. Built as a credibility piece for a different storage design than a plain hash-table KV store: an LSM tree turns random writes into sequential, append-only I/O and pays for it with read-side complexity (merging across multiple sorted files), which is exactly what this project implements and tests honestly.

This is a teaching/portfolio-scale implementation, not a production database. See [What this does *not* implement](#what-this-does-not-implement) before assuming otherwise.

## Architecture

```text
                        WRITE PATH
                        ──────────
   put(k, v) / delete(k)
            │
            ▼
   ┌──────────────────┐        append-only, CRC32-checked
   │ Write-Ahead Log   │◄────── records: every write hits the
   │ (current.wal)     │        WAL before the in-memory state,
   └──────────────────┘        so a crash can always replay it.
            │
            ▼
   ┌──────────────────┐
   │ MemTable          │        BTreeMap<Key, Option<Value>>
   │ (sorted, in-RAM)  │        None = tombstone (delete marker)
   └──────────────────┘
            │  size >= flush_threshold
            ▼
   ┌───────────────────────────────────────────┐
   │ Flush: write memtable to a new SSTable,    │
   │ persist MANIFEST, truncate the WAL         │
   └───────────────────────────────────────────┘
            │
            ▼
   ┌──────────────────┐   ┌──────────────────┐   ┌──────────────────┐
   │ SSTable #1 (old)  │   │ SSTable #2        │   │ SSTable #N (new) │   ...on disk
   └──────────────────┘   └──────────────────┘   └──────────────────┘


                        READ PATH
                        ─────────
   get(k)
     │
     ├─► 1. MemTable.get(k)  — if present (value or tombstone), return it.
     │
     └─► 2. SSTables, newest → oldest:
             for each table: bloom filter check (cheap, in-memory)
                                  │ "maybe present"
                                  ▼
                        binary-search sparse index → one candidate block
                                  │
                                  ▼
                        read that block, linear-scan for the key
             → first table with *any* record for k (value or tombstone) wins.


                        SSTABLE FILE FORMAT
                        ───────────────────
   [ Data Block 0 ][ Data Block 1 ] ... [ Data Block N-1 ]   (~4KB target each,
                                                               entries sorted,
                                                               never split mid-entry)
   [ Sparse Index  ]   — one (first_key, offset, length, crc32) per block
   [ Bloom Filter   ]  — bit-packed, ~1% target false-positive rate
   [ Footer         ]  — fixed-size: offsets/lengths of the two sections above,
                         crc32 over them + magic "MLS2", read first (from EOF)


                        COMPACTION
                        ──────────
   compact(): read_all_entries() from every live SSTable, merge
   oldest→newest into one BTreeMap (later entries overwrite earlier
   ones for the same key), drop every tombstoned key, write the result
   as one new SSTable, persist the MANIFEST, delete the old files.
```

## What's implemented

- **MemTable** — an in-memory `BTreeMap<Vec<u8>, Option<Vec<u8>>>` (`src/memtable.rs`). `None` is a tombstone, so a delete of a key not yet flushed is remembered correctly instead of just vanishing.
- **Write-ahead log** — every `put`/`delete` is serialized (`bincode`) and appended to `current.wal` with a length prefix and a CRC32 checksum *before* the in-memory state is updated (`src/wal.rs`). On `LsmEngine::open`, the WAL is replayed to reconstruct any writes that happened after the last flush — this is what survives a crash with no flush.
- **Block-based SSTables with a sparse index** — immutable, sorted on-disk files. Data is grouped into ~4KB blocks; the sparse index stores one (first-key, offset, length) entry per block, not per key, so index memory is `O(blocks)`. A lookup binary-searches the sparse index to find the one candidate block, then linear-scans just that block (`src/sstable.rs`). SSTables are self-describing: a fixed-size footer at the end of the file records where the index and bloom sections live, so reopening an existing file on restart only reads the footer + index + bloom — never the data blocks — making restart cheap regardless of table size.
- **Bloom filters** — one bit-packed Bloom filter per SSTable (~1% target false-positive rate), checked before touching the index/disk at all, to cheaply reject point lookups for keys that definitely aren't in a given table.
- **Checksums everywhere** — WAL records, every SSTable data block, and the SSTable index + bloom sections carry CRC32s. A damaged table is reported as an error; it is never decoded into wrong bytes or a panic. A test flips every byte of a table, one at a time, and checks exactly that. Tables written by 0.1 (no checksums) are still readable and are rewritten in the new format by compaction.
- **Torn-write recovery** — a crash in the middle of a WAL append leaves a partial last record. Replay drops it and cuts it off the file (0.1 refused to open the database at all). A bad record *followed by* valid ones is real corruption and is reported, not skipped.
- **Manifest + crash-consistent flush/compaction** — a `MANIFEST` file (write-tmp, fsync, rename, fsync the directory, so it's never partially written or lost on power failure) records the ordered list of live SSTable filenames. `open()` reads it to reopen exactly the right tables; `flush_memtable`/`compact` rewrite it after the new SSTable is durably on disk and *before* the WAL is truncated or old files are deleted, so a crash mid-operation can at worst cause harmless redundant work on the next restart, never data loss. (See the ordering comments in `src/engine.rs` for the exact argument.)
- **Read path: newest-wins, including tombstones** — `get()` checks the memtable, then SSTables newest-to-oldest; the first table with *any* record of the key (a value **or** a tombstone) wins, so a delete correctly shadows older values without having to touch them.
- **Compaction (single-tier, full merge)** — `compact()` merges every currently-live SSTable into exactly one new SSTable, keeping only the newest version of each key and dropping tombstones entirely (there's nothing older left for them to shadow once compaction is done). This bounds disk usage and collapses read amplification, at the cost of being an all-at-once operation rather than incremental.

## What this does *not* implement

Scoped out deliberately, not silently missing:

- **Leveled or tiered multi-level compaction.** There is exactly one compaction strategy: merge *all* live SSTables into one. No level-based size tiers, no partial/incremental compaction, no compaction picking a subset of tables by overlap or size.
- **Background/async or multi-threaded compaction.** `compact()` is a synchronous, blocking call the caller invokes explicitly; there's no background thread watching SSTable count/size and triggering compaction automatically, and no concurrent-access support (no `Arc<RwLock<...>>` wrapper, no multi-reader/multi-writer story).
- **Concurrent access from multiple threads/processes.** `LsmEngine` is `&mut self` for writes and single-owner; nothing here is safe to share across threads as-is.
- **Transactions / atomic multi-key batches / snapshots / MVCC.** Each `put`/`delete` is its own WAL record and its own atomic unit; there's no `begin`/`commit`, no multi-key atomicity, no point-in-time snapshot isolation for readers.
- **Streaming range iterators or range-delete.** Ordered range reads exist (`scan(start, end)` and `scan_limit(start, end, limit)`, added for [raftsql](https://github.com/ErenYeager1836/raftsql)), but they materialize the result: each SSTable contributes only the blocks that overlap the range (via the sparse index) and the pieces are merged into a map. There is no lazy iterator, no prefix-bloom, and no range tombstones.
- **fsync on every write.** `put`/`delete` flush the WAL to the OS only (they survive a process crash, not a power cut); call `sync()` to fsync it. Flushes and compactions *are* fully fsynced (SSTable, manifest, directory) before the WAL is truncated, so a power cut can lose at most the unsynced tail of the WAL, never flushed data.
- **Streaming/iterator-based compaction merge.** `compact()` and `read_all_entries()` materialize a whole SSTable (and the whole merged result) into memory via a `BTreeMap`. Fine at the data sizes this project is tested at; a real system would merge via a k-way streaming iterator instead of loading everything.
- **WAL compaction/checkpointing beyond flush-time truncation.** The WAL is only ever truncated as a side effect of a memtable flush — there's no separate WAL rotation/archival policy.
- **Repairing a corrupt table.** Corruption is detected and reported; there is no "skip the bad block and keep serving the rest" mode or repair tool.
- **Unsafe code.** The whole crate is `#![forbid(unsafe_code)]` — there are no `unsafe` blocks anywhere, so there's nothing for Miri to check.

## Quick start

```toml
[dependencies]
minilsm = { path = "../minilsm" }
```

```rust
use minilsm::LsmEngine;

fn main() -> anyhow::Result<()> {
    let mut db = LsmEngine::open("./data")?;

    db.put(b"user:101", b"alice")?;
    db.put(b"user:102", b"bob")?;

    assert_eq!(db.get(b"user:101")?, Some(b"alice".to_vec()));

    db.delete(b"user:101")?;
    assert_eq!(db.get(b"user:101")?, None);

    // Explicit, synchronous compaction (see "What this does not implement").
    db.compact()?;
    Ok(())
}
```

## Running tests

```bash
cargo test
```

Covers (see `src/lib.rs`, `tests/correctness.rs`, `tests/property_test.rs`):
- Basic put/get/delete correctness.
- WAL crash recovery (write without flushing, drop, reopen, verify data survives).
- Restart after a flush actually reloads SSTables from the manifest, and the WAL was really truncated (not just "happens to still work" — this was a real bug caught and fixed during development; see the git history).
- Restart after compaction preserves the single merged table.
- Newest-wins reads across the memtable and multiple on-disk SSTables, including deletes that must shadow several older tables.
- Compaction correctness: exactly one version per key survives, and tombstoned keys are physically removed from the on-disk bytes (checked by scanning the raw compacted file, not just by querying the engine).
- A sparse-index-spanning dataset (thousands of keys, multiple 4KB blocks) read back end-to-end.
- Durability (`tests/durability.rs`): every single-byte corruption of an SSTable is detected (never misread); absurd footer lengths fail without allocating; a torn WAL tail at every possible cut point is recovered and later writes survive the next restart; orphaned tables and `MANIFEST.tmp` left by an interrupted flush or compaction are removed on open; a v1 table from 0.1 reads correctly and compacts to v2.
- A randomized model-based test: thousands of random put/delete/get/compact/reopen operations per fixed seed, checked against a plain `HashMap` reference model, across several seeds plus a variant that interleaves simulated restarts mid-sequence.

## Running benchmarks

```bash
cargo bench
```

Uses [Criterion](https://docs.rs/criterion); HTML reports land in `target/criterion/report/index.html`. Representative numbers from a local run (your hardware will vary — these are illustrative, not a formal claim):

| Benchmark | 0.1 | 0.2 |
|---|---|---|
| Sequential writes (1KB values, 64KB flush threshold) | ~5.0 µs/put | ~10.9 µs/put |
| Point lookup, key exists, **176 un-compacted SSTables** | ~9.0 µs | ~9.4 µs |
| Point lookup, key missing, **176 un-compacted SSTables** | ~16.4 µs | ~16.3 µs |
| Point lookup, key exists, **after compacting to 1 SSTable** | ~2.5 µs | ~2.9 µs |
| Point lookup, key missing, **after compacting to 1 SSTable** | ~0.18 µs | ~0.19 µs |

Both columns were measured back to back on the same machine (a Linux container; numbers on a laptop SSD will differ). The write cost doubled because each flush now does three fsyncs (table, manifest, directory) that 0.1 skipped; at a 64KB threshold that is one flush every ~64 puts. That is the price of not losing flushed data on power failure, and a larger flush threshold amortizes it. Lookups pay for one CRC32 per block read (about 0.4 µs on a 4KB block); misses that the bloom filter rejects pay nothing.

That gap is the actual point of the benchmark, not an afterthought: it's read amplification made visible. 50,000 sequential writes at a small flush threshold produce 176 small SSTables; every lookup has to probe a bloom filter per table (and occasionally a real block) until it finds the key or exhausts every table. A missing key *always* exhausts every table, which is why it's the slowest case pre-compaction — and why it benefits most from compaction (down to one bloom filter check, one block read).

## License

MIT — see [LICENSE](LICENSE).

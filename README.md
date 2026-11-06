# minilsm

A high-performance Log-Structured Merge-tree (LSM) Key-Value Storage Engine written from scratch in **Rust**.

`minilsm` implements the modern storage architecture used by industry-standard databases like **RocksDB**, **LevelDB**, **Apache Cassandra**, and **Google Bigtable**. It optimizes write throughput by turning random writes into sequential append-only disk I/O.

---

## Architecture

```text
[ Client Writes (PUT / DELETE) ]
               │
       ┌───────┴────────────────────────┐
       ▼                                ▼
[ Write-Ahead Log (WAL) ]       [ Active MemTable ]
 (Sequential disk persistence,    (In-memory sorted BTreeMap)
  CRC32 checksum verified)              │
                                        ▼ (When capacity >= threshold)
                                [ Immutable SSTable Flushed to Disk ]
                                  ├── Data Block (Sorted Key-Values)
                                  ├── Block Index (Sparse binary search offsets)
                                  └── Bloom Filter (O(1) negative read filter)
                                        │
                                        ▼
                                [ Background Compaction ]
                                  └── Merges multiple SSTables,
                                      purges overwritten versions & tombstones
```

---

## Features

- **Sequential Write Path**:
  - All writes append to an in-memory **MemTable** and a **Write-Ahead Log (WAL)** protected with CRC32 checksums, ensuring durability before acknowledging writes.
- **SSTable & Binary Index**:
  - Flushed tables are immutable on disk (`.sst`), enabling lock-free concurrent reads without thread contention.
- **Bloom Filter Optimization**:
  - Each SSTable embeds an in-memory Bloom filter. Point lookups for non-existent keys return immediately in $O(1)$ without accessing the filesystem.
- **Compaction Engine**:
  - Merges multiple SSTables into unified tables, discarding superseded keys and tombstone records to bound disk usage and eliminate read amplification.
- **Crash Recovery**:
  - Upon restart, `LsmEngine::open()` transparently replays the uncorrupted WAL to restore volatile memory state.

---

## Quick Start

### 1. Add Dependency
```toml
[dependencies]
minilsm = { path = "../minilsm" }
```

### 2. Code Example
```rust
use minilsm::LsmEngine;

fn main() -> anyhow::Result<()> {
    let mut db = LsmEngine::open("./data")?;

    // Put key-value pairs
    db.put(b"user:101", b"alice")?;
    db.put(b"user:102", b"bob")?;

    // Fast point lookups
    if let Some(val) = db.get(b"user:101")? {
        println!("Found: {}", String::from_utf8_lossy(&val));
    }

    // Deletion with tombstone masking
    db.delete(b"user:101")?;
    assert_eq!(db.get(b"user:101")?, None);

    // Trigger compaction
    db.compact()?;
    Ok(())
}
```

### 3. Run Tests
```bash
cargo test
```

---

## License
MIT

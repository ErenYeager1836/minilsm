//! Criterion benchmarks for the two numbers that actually matter for an
//! LSM-tree pitch: write throughput (sequential-write-optimized by design)
//! and point-lookup latency (the cost an LSM pays in exchange for that
//! write throughput, since a read may have to check several SSTables).
//!
//! Run with: `cargo bench`
//! HTML reports land in `target/criterion/report/index.html`.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use minilsm::LsmEngine;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tempfile::tempdir;

/// Write throughput: how many sequential random-value puts per second the
/// engine can sustain, including WAL fsync-equivalent flush() calls and
/// periodic memtable flushes to SSTables.
fn bench_write_throughput(c: &mut Criterion) {
    let mut group = c.benchmark_group("write_throughput");
    group.throughput(Throughput::Elements(1));

    // One long-lived engine across all measurement iterations, fed a
    // monotonically increasing key per put — this mirrors the sequential
    // append-mostly write pattern an LSM-tree is specifically optimized
    // for, including periodic memtable flushes as the data grows.
    group.bench_function("put_1kb_value_sequential", |b| {
        let dir = tempdir().unwrap();
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.set_flush_threshold(64 * 1024);
        let value = vec![0xABu8; 1024];
        let mut counter: u64 = 0;
        b.iter(|| {
            let key = format!("key-{counter:010}");
            db.put(key.as_bytes(), &value).unwrap();
            counter += 1;
            std::hint::black_box(&db);
        });
    });

    group.finish();
}

const LOOKUP_DATASET_SIZE: usize = 50_000;

fn build_lookup_dataset(dir: &std::path::Path, flush_threshold: usize) -> LsmEngine {
    let mut db = LsmEngine::open(dir).unwrap();
    db.set_flush_threshold(flush_threshold);
    for i in 0..LOOKUP_DATASET_SIZE {
        let key = format!("key-{i:08}");
        let value = format!("value-for-key-number-{i:08}-padding-xxxxxxxx");
        db.put(key.as_bytes(), value.as_bytes()).unwrap();
    }
    db
}

/// Point-lookup latency across a dataset large enough to span many
/// SSTables and many blocks per table, so the benchmark reflects real
/// multi-table/multi-block lookups rather than a single in-memory
/// memtable hit.
///
/// This group deliberately benchmarks the *same* dataset in two states —
/// freshly flushed into many small SSTables, and after compaction into
/// one — to make LSM read amplification visible rather than hiding it:
/// without compaction a lookup may have to probe one bloom filter (and
/// occasionally a data block) per SSTable; after compaction there is only
/// ever one table to check.
fn bench_point_lookup(c: &mut Criterion) {
    let uncompacted_dir = tempdir().unwrap();
    let db_uncompacted = build_lookup_dataset(uncompacted_dir.path(), 16 * 1024);
    let uncompacted_sstables = db_uncompacted.sstable_count();

    let compacted_dir = tempdir().unwrap();
    let mut db_compacted = build_lookup_dataset(compacted_dir.path(), 16 * 1024);
    db_compacted.compact().unwrap();
    assert_eq!(db_compacted.sstable_count(), 1);

    eprintln!(
        "[bench] point_lookup dataset: {uncompacted_sstables} SSTables before compaction, 1 after"
    );

    let mut rng = StdRng::seed_from_u64(0xC0FFEE);
    let mut group = c.benchmark_group("point_lookup");
    group.throughput(Throughput::Elements(1));

    group.bench_function("get_existing_key_before_compaction", |b| {
        b.iter(|| {
            let i = rng.gen_range(0..LOOKUP_DATASET_SIZE);
            let key = format!("key-{i:08}");
            std::hint::black_box(db_uncompacted.get(key.as_bytes()).unwrap());
        });
    });
    group.bench_function("get_missing_key_before_compaction", |b| {
        b.iter(|| {
            let i = rng.gen_range(0..LOOKUP_DATASET_SIZE);
            let key = format!("missing-{i:08}");
            std::hint::black_box(db_uncompacted.get(key.as_bytes()).unwrap());
        });
    });
    group.bench_function("get_existing_key_after_compaction", |b| {
        b.iter(|| {
            let i = rng.gen_range(0..LOOKUP_DATASET_SIZE);
            let key = format!("key-{i:08}");
            std::hint::black_box(db_compacted.get(key.as_bytes()).unwrap());
        });
    });
    group.bench_function("get_missing_key_after_compaction", |b| {
        b.iter(|| {
            let i = rng.gen_range(0..LOOKUP_DATASET_SIZE);
            let key = format!("missing-{i:08}");
            std::hint::black_box(db_compacted.get(key.as_bytes()).unwrap());
        });
    });
    group.finish();
}

criterion_group!(benches, bench_write_throughput, bench_point_lookup);
criterion_main!(benches);

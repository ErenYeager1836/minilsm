//! Integration tests exercising the engine the way a caller actually
//! would: through a temp directory on disk, across process-like restarts
//! (drop the engine, reopen the same directory), and across multiple
//! SSTables and compactions.

use minilsm::LsmEngine;
use std::fs;
use tempfile::tempdir;

#[test]
fn restart_after_flush_reloads_sstables_and_truncates_wal() {
    let dir = tempdir().unwrap();

    {
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.set_flush_threshold(16); // force several flushes
        for i in 0..40 {
            db.put(format!("k{i:03}").as_bytes(), b"value").unwrap();
        }
        assert!(
            db.sstable_count() >= 2,
            "expected multiple flushes to have happened"
        );
    }

    // The WAL should now be small: only the last (partially-filled,
    // unflushed) batch of writes should remain in it, not the entire
    // history. This is the behavior that was broken before the manifest
    // fix (the WAL used to grow forever and replay the full history).
    let wal_len = fs::metadata(dir.path().join("current.wal")).unwrap().len();
    assert!(
        wal_len < 400,
        "WAL should have been truncated on each flush, got {wal_len} bytes"
    );

    // Reopen and verify the SSTables were actually reloaded from the
    // manifest (not rebuilt from an ever-growing WAL).
    let db = LsmEngine::open(dir.path()).unwrap();
    assert!(
        db.sstable_count() >= 2,
        "SSTables should have been reloaded from the manifest on reopen"
    );
    for i in 0..40 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap(),
            Some(b"value".to_vec())
        );
    }
}

#[test]
fn restart_after_compaction_preserves_single_merged_table() {
    let dir = tempdir().unwrap();

    {
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.set_flush_threshold(16);
        for i in 0..40 {
            db.put(format!("k{i:03}").as_bytes(), b"v1").unwrap();
        }
        // Overwrite half the keys so compaction has real work to do.
        for i in 0..20 {
            db.put(format!("k{i:03}").as_bytes(), b"v2").unwrap();
        }
        assert!(db.sstable_count() >= 2);
        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 1);
    }

    let db = LsmEngine::open(dir.path()).unwrap();
    assert_eq!(
        db.sstable_count(),
        1,
        "compacted state should survive restart"
    );
    for i in 0..20 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap(),
            Some(b"v2".to_vec())
        );
    }
    for i in 20..40 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap(),
            Some(b"v1".to_vec())
        );
    }
}

#[test]
fn wal_recovery_survives_simulated_crash_before_any_flush() {
    let dir = tempdir().unwrap();

    {
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.delete(b"a").unwrap();
        // Dropped here without an explicit flush — simulates a crash right
        // after the writes hit the WAL but before any SSTable exists.
    }

    let db = LsmEngine::open(dir.path()).unwrap();
    assert_eq!(
        db.sstable_count(),
        0,
        "nothing should have been flushed yet"
    );
    assert_eq!(db.get(b"a").unwrap(), None, "delete must survive recovery");
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
}

/// Newest-wins across the memtable and several on-disk SSTables, including
/// a delete that happens after a key was already flushed to an older
/// table.
#[test]
fn newest_wins_across_memtable_and_multiple_sstables() {
    let dir = tempdir().unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    db.set_flush_threshold(8);

    db.put(b"k", b"version-1").unwrap();
    db.flush_memtable().unwrap(); // sstable #1: k=version-1

    db.put(b"k", b"version-2").unwrap();
    db.flush_memtable().unwrap(); // sstable #2: k=version-2 (shadows #1)

    db.put(b"k", b"version-3").unwrap(); // still in memtable
    assert!(db.sstable_count() >= 2);
    assert_eq!(db.get(b"k").unwrap(), Some(b"version-3".to_vec()));

    db.flush_memtable().unwrap(); // sstable #3: k=version-3
    assert_eq!(db.get(b"k").unwrap(), Some(b"version-3".to_vec()));

    // A delete after the key is spread across three flushed tables must
    // shadow all of them.
    db.delete(b"k").unwrap();
    assert_eq!(db.get(b"k").unwrap(), None);
    db.flush_memtable().unwrap();
    assert_eq!(db.get(b"k").unwrap(), None);
}

/// Compaction must merge down to exactly one version per key (no
/// duplicates across the old tables) and must make deleted keys actually
/// disappear, not just mask them with a tombstone forever.
#[test]
fn compaction_dedupes_and_drops_tombstones() {
    let dir = tempdir().unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    db.set_flush_threshold(8);

    db.put(b"alive", b"v1").unwrap();
    db.flush_memtable().unwrap();
    db.put(b"alive", b"v2").unwrap();
    db.flush_memtable().unwrap();
    db.put(b"doomed", b"temp").unwrap();
    db.flush_memtable().unwrap();
    db.delete(b"doomed").unwrap();
    db.flush_memtable().unwrap();

    assert!(db.sstable_count() >= 3);
    db.compact().unwrap();
    assert_eq!(db.sstable_count(), 1);

    // Only one physical copy of "alive" should remain, holding the newest
    // value.
    assert_eq!(db.get(b"alive").unwrap(), Some(b"v2".to_vec()));

    // The tombstone for "doomed" is gone, and so is the key itself.
    assert_eq!(db.get(b"doomed").unwrap(), None);

    // Reach into the single compacted SSTable file directly to confirm
    // "doomed" was physically dropped, not just masked.
    let sst_path = dir
        .path()
        .read_dir()
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "sst"))
        .expect("expected exactly one compacted sstable file");
    let raw = fs::read(&sst_path).unwrap();
    let needle = b"doomed";
    assert!(
        !raw.windows(needle.len()).any(|w| w == needle),
        "tombstoned key bytes should not survive compaction on disk"
    );
}

#[test]
fn block_based_sparse_index_spans_multiple_blocks() {
    let dir = tempdir().unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    // Threshold far larger than the per-flush memtable, so this all lands
    // in one flush but should still span multiple on-disk blocks given
    // the 4KB block target in the SSTable writer.
    db.set_flush_threshold(1024 * 1024);
    for i in 0..2000 {
        let k = format!("key-{i:06}");
        let v = format!("value-payload-{i:06}");
        db.put(k.as_bytes(), v.as_bytes()).unwrap();
    }
    db.flush_memtable().unwrap();
    assert!(
        db.total_block_count() > 1,
        "2000 entries should span more than one 4KB data block"
    );

    for i in 0..2000 {
        let k = format!("key-{i:06}");
        let v = format!("value-payload-{i:06}");
        assert_eq!(db.get(k.as_bytes()).unwrap(), Some(v.into_bytes()));
    }
    assert_eq!(db.get(b"not-a-real-key").unwrap(), None);
}

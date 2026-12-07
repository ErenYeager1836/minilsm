//! minilsm: a from-scratch, single-threaded LSM-tree key-value storage
//! engine. See the crate README for the design overview (write path, read
//! path, compaction) and explicitly out-of-scope items.
#![forbid(unsafe_code)]

pub mod engine;
pub mod memtable;
pub mod sstable;
pub mod wal;

pub use engine::LsmEngine;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_basic_put_get_delete() {
        let dir = tempdir().unwrap();
        let mut db = LsmEngine::open(dir.path()).unwrap();

        db.put(b"user:101", b"alice").unwrap();
        db.put(b"user:102", b"bob").unwrap();

        assert_eq!(db.get(b"user:101").unwrap(), Some(b"alice".to_vec()));
        assert_eq!(db.get(b"user:102").unwrap(), Some(b"bob".to_vec()));
        assert_eq!(db.get(b"user:103").unwrap(), None);

        db.delete(b"user:101").unwrap();
        assert_eq!(db.get(b"user:101").unwrap(), None);
    }

    #[test]
    fn test_flush_and_sstable_read() {
        let dir = tempdir().unwrap();
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.set_flush_threshold(64); // Low threshold to force flush

        for i in 0..100 {
            let k = format!("key_{:04}", i);
            let v = format!("val_{:04}", i);
            db.put(k.as_bytes(), v.as_bytes()).unwrap();
        }

        // Verify that multiple SSTables were created
        assert!(db.sstable_count() > 0);

        // Verify all keys can be read from disk SSTables
        for i in 0..100 {
            let k = format!("key_{:04}", i);
            let expected_v = format!("val_{:04}", i);
            let val = db.get(k.as_bytes()).unwrap();
            assert_eq!(val, Some(expected_v.into_bytes()));
        }
    }

    #[test]
    fn test_wal_crash_recovery() {
        let dir = tempdir().unwrap();

        // 1. Write without flushing to SSTable, then close
        {
            let mut db = LsmEngine::open(dir.path()).unwrap();
            db.put(b"persistent_key", b"durable_value").unwrap();
        }

        // 2. Re-open engine, verify WAL recovery
        {
            let db = LsmEngine::open(dir.path()).unwrap();
            let val = db.get(b"persistent_key").unwrap();
            assert_eq!(val, Some(b"durable_value".to_vec()));
        }
    }

    #[test]
    fn test_compaction() {
        let dir = tempdir().unwrap();
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.set_flush_threshold(32);

        // Multiple flushes creating several SSTables
        for i in 0..50 {
            let k = format!("k_{:02}", i);
            db.put(k.as_bytes(), b"initial_val").unwrap();
        }

        assert!(db.sstable_count() >= 2);

        // Compact into single SSTable
        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 1);

        // Verify data integrity after compaction
        for i in 0..50 {
            let k = format!("k_{:02}", i);
            assert_eq!(db.get(k.as_bytes()).unwrap(), Some(b"initial_val".to_vec()));
        }
    }
}

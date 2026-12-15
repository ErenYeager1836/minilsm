//! Crash-recovery and corruption tests: torn WAL tails, orphaned files left
//! by an interrupted flush/compaction, damaged SSTables, and reading the v1
//! on-disk format written by minilsm 0.1.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use minilsm::sstable::SSTable;
use minilsm::LsmEngine;

fn sample_entries(n: u32) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
    (0..n)
        .map(|i| {
            let k = format!("key{i:05}").into_bytes();
            let v = (i % 7 != 0).then(|| format!("value-{i}").into_bytes());
            (k, v)
        })
        .collect()
}

#[test]
fn every_single_byte_corruption_is_detected_never_misread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.sst");
    let entries = sample_entries(400);
    SSTable::create(&path, &entries).unwrap();
    let pristine = fs::read(&path).unwrap();
    assert!(SSTable::open(&path).unwrap().block_count() > 1);

    let probe: Vec<_> = entries.iter().step_by(13).collect();
    let mut detected_at_open = 0;
    let mut detected_at_read = 0;
    for i in 0..pristine.len() {
        let mut bytes = pristine.clone();
        bytes[i] ^= 0x5A;
        fs::write(&path, &bytes).unwrap();
        let table = match SSTable::open(&path) {
            Err(_) => {
                detected_at_open += 1;
                continue;
            }
            Ok(t) => t,
        };
        // If the damage was not caught at open it is inside a data block, so
        // the block checksum must catch it on read. A lookup may only return
        // the right answer or an error, never different bytes.
        let mut saw_error = false;
        for (k, v) in &probe {
            match table.get(k) {
                Ok(Some(got)) => assert_eq!(&got, *v, "byte {i}: wrong value for {k:?}"),
                Ok(None) => {} // bloom/sparse-index miss on an unaffected block
                Err(_) => saw_error = true,
            }
        }
        match table.read_all_entries() {
            Ok(all) => assert_eq!(all, entries, "byte {i}: full read returned wrong data"),
            Err(_) => saw_error = true,
        }
        assert!(saw_error, "byte {i}: corruption went unnoticed");
        detected_at_read += 1;
    }
    assert_eq!(detected_at_open + detected_at_read, pristine.len());
}

#[test]
fn absurd_footer_lengths_fail_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.sst");
    SSTable::create(&path, &sample_entries(10)).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let n = bytes.len();
    // index_len field of the v2 footer -> u64::MAX
    bytes[n - 40 + 8..n - 40 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    let err = SSTable::open(&path).err().unwrap().to_string();
    assert!(err.contains("footer is corrupt"), "{err}");
}

#[test]
fn v1_tables_from_0_1_are_still_readable_and_compact_to_v2() {
    // tests/fixtures/v1.sst was written by minilsm 0.1 (no checksums).
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1.sst");
    let expected = sample_entries(500);
    let t = SSTable::open(&fixture).unwrap();
    assert_eq!(t.format_version(), 1);
    assert_eq!(t.read_all_entries().unwrap(), expected);

    let dir = tempfile::tempdir().unwrap();
    fs::copy(&fixture, dir.path().join("000001.sst")).unwrap();
    fs::write(dir.path().join("MANIFEST"), "000001.sst\n").unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    assert_eq!(db.get(b"key00001").unwrap(), Some(b"value-1".to_vec()));
    assert_eq!(db.get(b"key00007").unwrap(), None); // tombstone
    db.put(b"key00001", b"new").unwrap();
    db.flush_memtable().unwrap();
    db.compact().unwrap();
    drop(db);

    let manifest = fs::read_to_string(dir.path().join("MANIFEST")).unwrap();
    let live = SSTable::open(dir.path().join(manifest.trim())).unwrap();
    assert_eq!(live.format_version(), 2);
    let db = LsmEngine::open(dir.path()).unwrap();
    assert_eq!(db.get(b"key00001").unwrap(), Some(b"new".to_vec()));
    assert_eq!(db.get(b"key00499").unwrap(), Some(b"value-499".to_vec()));
}

#[test]
fn torn_wal_tail_does_not_brick_the_database() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
    }
    // Crash in the middle of the next append: a header promising 100 bytes
    // followed by only 3 of them.
    let wal = dir.path().join("current.wal");
    let mut bytes = fs::read(&wal).unwrap();
    let good_len = bytes.len();
    bytes.extend_from_slice(&100u32.to_le_bytes());
    bytes.extend_from_slice(&[0xAB; 7]);
    fs::write(&wal, &bytes).unwrap();

    {
        let mut db = LsmEngine::open(dir.path()).expect("0.1 failed to open here");
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(fs::metadata(&wal).unwrap().len() as usize, good_len);
        db.put(b"c", b"3").unwrap();
    }
    // Writes after recovery must survive the next restart too, which only
    // works if the torn bytes were cut off instead of appended after.
    let db = LsmEngine::open(dir.path()).unwrap();
    for (k, v) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
        assert_eq!(db.get(k).unwrap(), Some(v.to_vec()));
    }
}

#[test]
fn crash_leftovers_are_removed_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = LsmEngine::open(dir.path()).unwrap();
        db.put(b"k", b"v").unwrap();
        db.flush_memtable().unwrap();
        db.put(b"k2", b"v2").unwrap();
    }
    // A flush that crashed before switching the manifest, a compaction that
    // crashed before deleting its input, and a half-written manifest.
    SSTable::create(dir.path().join("000002.sst"), &sample_entries(5)).unwrap();
    SSTable::create(dir.path().join("000000.sst"), &sample_entries(5)).unwrap();
    fs::write(dir.path().join("MANIFEST.tmp"), "garbage").unwrap();
    fs::write(dir.path().join("notes.txt"), "user file").unwrap();

    let mut db = LsmEngine::open(dir.path()).unwrap();
    let mut names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["000001.sst", "MANIFEST", "current.wal", "notes.txt"]
    );
    assert_eq!(
        db.get(b"key00001").unwrap(),
        None,
        "orphan data must not leak in"
    );
    assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
    db.flush_memtable().unwrap(); // reuses id 2 without colliding
    assert_eq!(db.sstable_count(), 2);
}

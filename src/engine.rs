use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::memtable::MemTable;
use crate::sstable::SSTable;
use crate::wal::{WalOp, WalReader, WalWriter};

const MANIFEST_FILE: &str = "MANIFEST";
const MANIFEST_TMP_FILE: &str = "MANIFEST.tmp";
const WAL_FILE: &str = "current.wal";

pub struct LsmEngine {
    dir: PathBuf,
    memtable: MemTable,
    wal: WalWriter,
    sstables: Vec<SSTable>,
    next_sst_id: usize,
    memtable_threshold: usize,
}

impl LsmEngine {
    /// Open (or create) an LSM engine rooted at `dir`.
    ///
    /// Startup sequence:
    /// 1. Read the MANIFEST (if any) to learn which SSTable files are
    ///    currently live, in oldest-to-newest order, and reopen each one
    ///    (cheaply — this only reads footers/index/bloom, see
    ///    [`SSTable::open`]).
    /// 2. Replay the WAL into a fresh memtable. Because every successful
    ///    flush truncates the WAL (see [`Self::flush_memtable`]), the WAL
    ///    at this point only ever contains writes that happened *after*
    ///    the last flush — i.e. exactly the writes that are not yet
    ///    represented by any SSTable. This is what makes WAL replay and
    ///    SSTable reload consistent with each other after a crash.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let (sstables, next_sst_id) = Self::load_from_manifest(&dir)?;
        Self::remove_orphans(&dir, &sstables)?;

        let wal_path = dir.join(WAL_FILE);
        let mut memtable = MemTable::new();
        if wal_path.exists() {
            let replay = WalReader::replay_detailed(&wal_path)?;
            for op in replay.ops {
                match op {
                    WalOp::Put { key, value } => memtable.put(key, value),
                    WalOp::Delete { key } => memtable.delete(key),
                }
            }
            if replay.torn_bytes > 0 {
                // Cut the torn record off before appending again. Otherwise
                // the next record would land after the garbage, and the
                // following open would see "bad record followed by data",
                // which is (correctly) treated as corruption.
                let f = fs::OpenOptions::new().write(true).open(&wal_path)?;
                f.set_len(replay.valid_len)?;
                f.sync_all()?;
            }
        }
        let wal = WalWriter::open(&wal_path)?;

        Ok(Self {
            dir,
            memtable,
            wal,
            sstables,
            next_sst_id,
            memtable_threshold: 64 * 1024, // 64 KB flush threshold
        })
    }

    /// Load the manifest (an ordered, newline-separated list of SSTable
    /// filenames relative to `dir`) and reopen every listed table. Returns
    /// the reopened tables (oldest-to-newest, matching manifest order) and
    /// the next SSTable id to hand out (one greater than the highest id
    /// seen on disk, or `1` if the manifest is empty/missing).
    fn load_from_manifest(dir: &Path) -> Result<(Vec<SSTable>, usize)> {
        let manifest_path = dir.join(MANIFEST_FILE);
        if !manifest_path.exists() {
            return Ok((Vec::new(), 1));
        }

        let contents = fs::read_to_string(&manifest_path)
            .with_context(|| format!("Failed to read manifest at {:?}", manifest_path))?;

        let mut sstables = Vec::new();
        let mut max_id = 0usize;
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let path = dir.join(line);
            let sst = SSTable::open(&path)
                .with_context(|| format!("Failed to reopen SSTable {:?} from manifest", path))?;
            if let Some(id) = parse_sst_id(line) {
                max_id = max_id.max(id);
            }
            sstables.push(sst);
        }

        Ok((sstables, max_id + 1))
    }

    /// Delete files a crash left behind: SSTables that are not in the
    /// manifest (a flush or compaction that died before the manifest was
    /// switched, or a compaction that died before deleting its inputs) and a
    /// stale `MANIFEST.tmp`. None of them can hold data that is not also in
    /// the live tables or the WAL, so removing them only reclaims space; it
    /// also guarantees a new table id never collides with a stale file.
    fn remove_orphans(dir: &Path, live: &[SSTable]) -> Result<()> {
        let live: HashSet<&std::ffi::OsStr> =
            live.iter().filter_map(|s| s.path().file_name()).collect();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let is_sst = name.to_str().and_then(parse_sst_id).is_some();
            if (is_sst && !live.contains(name.as_os_str())) || name == MANIFEST_TMP_FILE {
                fs::remove_file(entry.path())
                    .with_context(|| format!("Failed to remove orphaned {:?}", entry.path()))?;
            }
        }
        Ok(())
    }

    /// Atomically and durably persist the current, ordered list of SSTable
    /// filenames so the next `open()` knows exactly what's live on disk.
    ///
    /// Written as tmp file + fsync + rename + directory fsync. Without the
    /// two fsyncs a power cut can leave the rename durable but the contents
    /// not (an empty MANIFEST), after the WAL was already truncated: every
    /// flushed key would be lost.
    fn write_manifest(&self) -> Result<()> {
        let tmp_path = self.dir.join(MANIFEST_TMP_FILE);
        {
            let mut f = fs::File::create(&tmp_path)?;
            for sst in &self.sstables {
                let name = sst
                    .path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("SSTable path has no valid file name")?;
                writeln!(f, "{name}")?;
            }
            f.flush()?;
            f.sync_all()?;
        }
        fs::rename(&tmp_path, self.dir.join(MANIFEST_FILE))?;
        sync_dir(&self.dir)?;
        Ok(())
    }

    pub fn set_flush_threshold(&mut self, bytes: usize) {
        self.memtable_threshold = bytes;
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let op = WalOp::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        };
        self.wal.append(&op)?;
        self.memtable.put(key.to_vec(), value.to_vec());

        if self.memtable.approx_size() >= self.memtable_threshold {
            self.flush_memtable()?;
        }

        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        let op = WalOp::Delete { key: key.to_vec() };
        self.wal.append(&op)?;
        self.memtable.delete(key.to_vec());

        if self.memtable.approx_size() >= self.memtable_threshold {
            self.flush_memtable()?;
        }

        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // 1. Check MemTable (always the most recent view of the world).
        if let Some(val_opt) = self.memtable.get(key) {
            return Ok(val_opt);
        }

        // 2. Check SSTables newest-to-oldest. The first table that has any
        //    record of the key — even a tombstone — wins, since it is
        //    strictly more recent than every table before it.
        for sst in self.sstables.iter().rev() {
            if let Some(val_opt) = sst.get(key)? {
                return Ok(val_opt);
            }
        }

        Ok(None)
    }

    /// fsync the WAL. `put`/`delete` only flush to the OS (surviving a
    /// process crash); call this to also survive an OS crash / power loss.
    pub fn sync(&mut self) -> Result<()> {
        self.wal.sync()
    }

    /// Ordered range scan over live (non-tombstoned) keys in `[start, end)`;
    /// `end = None` means unbounded above. Results are sorted by key and the
    /// newest version of each key wins (memtable > newer SSTables > older).
    ///
    /// Implementation note: each SSTable contributes only the blocks that
    /// overlap the range (via its sparse index), merged into a map. A true
    /// streaming k-way merge would be the next step.
    pub fn scan(&self, start: &[u8], end: Option<&[u8]>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut merged: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        for sst in &self.sstables {
            for (k, v) in sst.scan_range(start, end)? {
                merged.insert(k, v);
            }
        }
        for (k, v) in self.memtable.range(start, end) {
            merged.insert(k.clone(), v.clone());
        }
        Ok(merged
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect())
    }

    /// Like [`Self::scan`] but returns at most `limit` live entries (the
    /// smallest keys), reading only as much of each SSTable as needed.
    pub fn scan_limit(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut per_source = limit.saturating_add(8);
        loop {
            let mut merged: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
            // Smallest "last key returned" over sources that were cut short;
            // nothing beyond it can be trusted yet.
            let mut frontier: Option<Vec<u8>> = None;
            let mut note_trunc = |last: Option<&Vec<u8>>| {
                if let Some(l) = last {
                    if frontier.as_ref().is_none_or(|f| l < f) {
                        frontier = Some(l.clone());
                    }
                }
            };
            for sst in &self.sstables {
                let (m, trunc) = sst.scan_range_limited(start, end, per_source)?;
                if trunc {
                    note_trunc(m.keys().next_back());
                }
                merged.extend(m);
            }
            let mut mem_trunc = false;
            let mut last_mem = None;
            for (n, (k, v)) in self.memtable.range(start, end).enumerate() {
                if n >= per_source {
                    mem_trunc = true;
                    break;
                }
                last_mem = Some(k.clone());
                merged.insert(k.clone(), v.clone());
            }
            if mem_trunc {
                note_trunc(last_mem.as_ref());
            }
            let live: Vec<(Vec<u8>, Vec<u8>)> = merged
                .into_iter()
                .filter(|(k, _)| frontier.as_ref().is_none_or(|f| k <= f))
                .filter_map(|(k, v)| v.map(|v| (k, v)))
                .collect();
            if live.len() >= limit || frontier.is_none() {
                return Ok(live.into_iter().take(limit).collect());
            }
            per_source = per_source.saturating_mul(2);
        }
    }

    /// Flush the active memtable to a new immutable SSTable, then persist
    /// the manifest and truncate the WAL.
    ///
    /// Ordering matters for crash safety: the new SSTable file is written
    /// and fsync'd *before* the manifest is durably updated, and
    /// the manifest is updated *before* the WAL is truncated. If the
    /// process crashes between the manifest update and the WAL truncation,
    /// the next startup will reload the new SSTable from the manifest
    /// *and* replay the same records again from the still-intact WAL —
    /// redundant but harmless, since re-inserting the same key/value pairs
    /// into the memtable is idempotent and the newest-wins read path masks
    /// any duplication. What must never happen is the WAL being truncated
    /// before the SSTable + manifest are durably written, since that would
    /// lose data; this ordering guarantees that can't happen.
    pub fn flush_memtable(&mut self) -> Result<()> {
        if self.memtable.is_empty() {
            return Ok(());
        }

        let sst_path = self.dir.join(format!("{:06}.sst", self.next_sst_id));
        self.next_sst_id += 1;

        let entries: BTreeMap<Vec<u8>, Option<Vec<u8>>> = self
            .memtable
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let sst = SSTable::create(&sst_path, &entries)?;
        self.sstables.push(sst);
        self.write_manifest()?;

        // Reset the memtable and truncate the WAL now that every record in
        // it is durably represented by the SSTable we just wrote.
        self.memtable = MemTable::new();
        let wal_path = self.dir.join(WAL_FILE);
        self.wal = WalWriter::create_new(wal_path)?;

        Ok(())
    }

    /// Simple full compaction: merge every current SSTable into a single
    /// new SSTable, keeping only the newest version of each key and
    /// dropping tombstoned keys entirely (since there is nothing older
    /// left for them to shadow once this is the only table). This is a
    /// deliberately simple "merge everything" strategy — see the README
    /// for what this leaves out (tiered/leveled compaction, size
    /// thresholds, background scheduling).
    pub fn compact(&mut self) -> Result<()> {
        if self.sstables.len() < 2 {
            return Ok(());
        }

        let mut merged = BTreeMap::new();
        let old_files: Vec<PathBuf> = self
            .sstables
            .iter()
            .map(|s| s.path().to_path_buf())
            .collect();

        // Merge oldest to newest so that later inserts (newer tables)
        // overwrite earlier ones for the same key.
        for sst in &self.sstables {
            let entries = sst.read_all_entries()?;
            for (k, v) in entries {
                merged.insert(k, v);
            }
        }

        // Drop tombstones: once merged into the single remaining table,
        // a deleted key has no older value left to shadow.
        merged.retain(|_, v| v.is_some());

        let compacted_path = self.dir.join(format!("{:06}.sst", self.next_sst_id));
        self.next_sst_id += 1;

        let compacted_sst = SSTable::create(&compacted_path, &merged)?;
        self.sstables.clear();
        self.sstables.push(compacted_sst);
        self.write_manifest()?;

        // Only remove old files after the manifest points at the new
        // table, so a crash mid-cleanup can't orphan the engine with a
        // manifest referencing deleted files.
        for f in old_files {
            let _ = fs::remove_file(f);
        }

        Ok(())
    }

    pub fn sstable_count(&self) -> usize {
        self.sstables.len()
    }

    /// Total number of data blocks across all live SSTables. Exposed for
    /// tests/benchmarks that want to sanity-check the block-based format.
    pub fn total_block_count(&self) -> usize {
        self.sstables.iter().map(|s| s.block_count()).sum()
    }
}

/// fsync a directory so a rename or a new file inside it is durable.
/// Directories cannot be opened for fsync on Windows; NTFS journals the
/// metadata change instead, so this is a no-op there.
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?
        .sync_all()
        .with_context(|| format!("Failed to fsync directory {:?}", dir))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Parse the numeric id out of a `"{:06}.sst"`-style filename.
fn parse_sst_id(filename: &str) -> Option<usize> {
    filename.strip_suffix(".sst")?.parse().ok()
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn scan_merges_memtable_and_sstables_with_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = LsmEngine::open(dir.path()).unwrap();
        for i in 0..10u8 {
            db.put(&[b'k', i], &[i]).unwrap();
        }
        db.flush_memtable().unwrap();
        db.put(&[b'k', 3], b"new").unwrap();
        db.delete(&[b'k', 4]).unwrap();
        db.flush_memtable().unwrap();
        db.put(&[b'k', 5], b"newer").unwrap();
        db.delete(&[b'k', 6]).unwrap();
        let all = db.scan(b"k", None).unwrap();
        let keys: Vec<u8> = all.iter().map(|(k, _)| k[1]).collect();
        assert_eq!(keys, vec![0, 1, 2, 3, 5, 7, 8, 9]);
        assert_eq!(all[3].1, b"new");
        assert_eq!(all[4].1, b"newer");
        let r = db.scan(&[b'k', 2], Some(&[b'k', 8])).unwrap();
        assert_eq!(r.len(), 4);
        for lim in 0..10 {
            assert_eq!(
                db.scan_limit(b"k", None, lim).unwrap(),
                all[..lim.min(all.len())].to_vec()
            );
        }
        db.sync().unwrap();
        db.compact().unwrap();
        assert_eq!(db.scan(b"k", None).unwrap(), all);
    }
}

use anyhow::{Context, Result};
use std::collections::BTreeMap;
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

        let wal_path = dir.join(WAL_FILE);
        let mut memtable = MemTable::new();
        if wal_path.exists() {
            let replayed_ops = WalReader::replay(&wal_path)?;
            for op in replayed_ops {
                match op {
                    WalOp::Put { key, value } => memtable.put(key, value),
                    WalOp::Delete { key } => memtable.delete(key),
                }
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

    /// Atomically persist the current, ordered list of SSTable filenames
    /// so the next `open()` knows exactly what's live on disk. Written via
    /// write-tmp-then-rename so a crash mid-write never leaves a
    /// half-written manifest behind.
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
        }
        fs::rename(&tmp_path, self.dir.join(MANIFEST_FILE))?;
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

    /// Flush the active memtable to a new immutable SSTable, then persist
    /// the manifest and truncate the WAL.
    ///
    /// Ordering matters for crash safety: the new SSTable file is written
    /// and fsync'd (via `flush()`) *before* the manifest is updated, and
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

/// Parse the numeric id out of a `"{:06}.sst"`-style filename.
fn parse_sst_id(filename: &str) -> Option<usize> {
    filename.strip_suffix(".sst")?.parse().ok()
}

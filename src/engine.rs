use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::memtable::MemTable;
use crate::sstable::SSTable;
use crate::wal::{WalOp, WalReader, WalWriter};

pub struct LsmEngine {
    dir: PathBuf,
    memtable: MemTable,
    wal: WalWriter,
    sstables: Vec<SSTable>,
    next_sst_id: usize,
    memtable_threshold: usize,
}

impl LsmEngine {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let wal_path = dir.join("current.wal");
        let mut memtable = MemTable::new();

        // Replay WAL on startup for crash recovery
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
            sstables: Vec::new(),
            next_sst_id: 1,
            memtable_threshold: 64 * 1024, // 64 KB flush threshold
        })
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
        // 1. Check MemTable
        if let Some(val_opt) = self.memtable.get(key) {
            return Ok(val_opt);
        }

        // 2. Check SSTables (newest to oldest)
        for sst in self.sstables.iter().rev() {
            if let Some(val_opt) = sst.get(key)? {
                return Ok(val_opt);
            }
        }

        Ok(None)
    }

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

        // Reset MemTable & truncate WAL
        self.memtable = MemTable::new();
        let wal_path = self.dir.join("current.wal");
        self.wal = WalWriter::open(wal_path)?;

        Ok(())
    }

    pub fn compact(&mut self) -> Result<()> {
        if self.sstables.len() < 2 {
            return Ok(());
        }

        let mut merged = BTreeMap::new();
        let old_files: Vec<PathBuf> = self.sstables.iter().map(|s| s.path().to_path_buf()).collect();

        // Merge older to newer so newest overwrites older
        for sst in &self.sstables {
            let entries = sst.read_all_entries()?;
            for (k, v) in entries {
                merged.insert(k, v);
            }
        }

        // Filter out tombstones during compaction
        merged.retain(|_, v| v.is_some());

        let compacted_path = self.dir.join(format!("{:06}.sst", self.next_sst_id));
        self.next_sst_id += 1;

        let compacted_sst = SSTable::create(&compacted_path, &merged)?;
        self.sstables.clear();
        self.sstables.push(compacted_sst);

        // Clean up old SSTable files from disk
        for f in old_files {
            let _ = fs::remove_file(f);
        }

        Ok(())
    }

    pub fn sstable_count(&self) -> usize {
        self.sstables.len()
    }
}

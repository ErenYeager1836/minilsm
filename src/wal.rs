use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub enum WalOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

pub struct WalWriter {
    file: BufWriter<File>,
    path: PathBuf,
}

impl WalWriter {
    /// Open (or create) the WAL in append mode. Existing contents, if any,
    /// are preserved — used when resuming a WAL that still has unflushed
    /// records that were already replayed into the memtable.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("Failed to open WAL at {:?}", path))?;

        Ok(Self {
            file: BufWriter::new(file),
            path,
        })
    }

    /// Create a fresh, empty WAL at `path`, truncating any previous
    /// contents. Must be called right after a successful memtable flush so
    /// that already-persisted (SSTable-backed) records are never replayed
    /// again on the next restart.
    pub fn create_new(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .with_context(|| format!("Failed to truncate WAL at {:?}", path))?;

        Ok(Self {
            file: BufWriter::new(file),
            path,
        })
    }

    pub fn append(&mut self, op: &WalOp) -> Result<()> {
        let serialized = bincode::serialize(op).context("Failed to serialize WAL op")?;
        let len = serialized.len() as u32;
        let checksum = crc32fast::hash(&serialized);

        // Write [len (4B)][checksum (4B)][payload]
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&checksum.to_le_bytes())?;
        self.file.write_all(&serialized)?;
        self.file.flush()?;
        Ok(())
    }

    /// fsync the WAL file (data + metadata) so appended records survive an
    /// OS crash / power loss, not just a process crash.
    pub fn sync(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub struct WalReader;

impl WalReader {
    pub fn replay(path: impl AsRef<Path>) -> Result<Vec<WalOp>> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Vec::new());
        }

        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut ops = Vec::new();

        let mut len_buf = [0u8; 4];
        let mut crc_buf = [0u8; 4];

        while reader.read_exact(&mut len_buf).is_ok() {
            let len = u32::from_le_bytes(len_buf) as usize;
            reader.read_exact(&mut crc_buf)?;
            let expected_crc = u32::from_le_bytes(crc_buf);

            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload)?;

            let actual_crc = crc32fast::hash(&payload);
            if actual_crc != expected_crc {
                anyhow::bail!("WAL checksum mismatch! Corrupted record detected.");
            }

            let op: WalOp = bincode::deserialize(&payload)?;
            ops.push(op);
        }

        Ok(ops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_wal_roundtrip() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");

        {
            let mut writer = WalWriter::open(&wal_path).unwrap();
            writer
                .append(&WalOp::Put {
                    key: b"k1".to_vec(),
                    value: b"v1".to_vec(),
                })
                .unwrap();
            writer
                .append(&WalOp::Delete {
                    key: b"k1".to_vec(),
                })
                .unwrap();
        }

        let ops = WalReader::replay(&wal_path).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(
            ops[0],
            WalOp::Put {
                key: b"k1".to_vec(),
                value: b"v1".to_vec()
            }
        );
        assert_eq!(
            ops[1],
            WalOp::Delete {
                key: b"k1".to_vec()
            }
        );
    }
}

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

/// Largest WAL payload accepted on replay. A length prefix above this can
/// only come from a torn or corrupted header, and must not drive a
/// multi-gigabyte allocation.
pub const MAX_RECORD_LEN: usize = 256 * 1024 * 1024;
const HEADER_LEN: usize = 8;

/// Result of replaying a WAL.
#[derive(Debug, Default)]
pub struct Replay {
    /// Every complete, checksum-valid record, in order.
    pub ops: Vec<WalOp>,
    /// Byte length of the valid prefix of the file.
    pub valid_len: u64,
    /// Bytes after `valid_len` that belonged to a torn final record.
    pub torn_bytes: u64,
}

impl WalReader {
    /// Replay the WAL, returning only the records.
    ///
    /// See [`WalReader::replay_detailed`] for how a torn tail is handled.
    pub fn replay(path: impl AsRef<Path>) -> Result<Vec<WalOp>> {
        Ok(Self::replay_detailed(path)?.ops)
    }

    /// Replay the WAL and report where its valid prefix ends.
    ///
    /// A crash in the middle of `append` leaves a partial record at the end
    /// of the file: a short header, a short payload, or a full-length
    /// payload whose checksum does not match because only part of it reached
    /// the disk. That record was never acknowledged to the caller, so it is
    /// dropped and reported in `torn_bytes` (LevelDB and RocksDB do the same
    /// in their default recovery mode).
    ///
    /// A bad record that is *followed by more data* is different: it cannot
    /// be a torn write, so it is real corruption and replay fails rather
    /// than silently dropping acknowledged writes after it.
    pub fn replay_detailed(path: impl AsRef<Path>) -> Result<Replay> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Replay::default());
        }

        let mut buf = Vec::new();
        File::open(path)
            .and_then(|f| BufReader::new(f).read_to_end(&mut buf))
            .with_context(|| format!("Failed to read WAL at {:?}", path))?;

        let mut ops = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let rest = buf.len() - pos;
            if rest < HEADER_LEN {
                break; // torn header
            }
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
            if len > MAX_RECORD_LEN || len > rest - HEADER_LEN {
                // The payload runs past end of file: a torn final record.
                // (A huge length in the middle of the file is caught too: it
                // would also run past the end.)
                break;
            }
            let end = pos + HEADER_LEN + len;
            let payload = &buf[pos + HEADER_LEN..end];
            if crc32fast::hash(payload) != expected_crc {
                if end == buf.len() {
                    break; // last record, partially written
                }
                anyhow::bail!(
                    "WAL {:?}: checksum mismatch in record at byte {} with {} bytes after it (corruption, not a torn write)",
                    path,
                    pos,
                    buf.len() - end
                );
            }
            let op: WalOp = bincode::deserialize(payload)
                .with_context(|| format!("WAL {:?}: undecodable record at byte {}", path, pos))?;
            ops.push(op);
            pos = end;
        }

        Ok(Replay {
            ops,
            valid_len: pos as u64,
            torn_bytes: (buf.len() - pos) as u64,
        })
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

    fn write_two(path: &Path) -> u64 {
        let mut w = WalWriter::open(path).unwrap();
        w.append(&WalOp::Put {
            key: b"a".to_vec(),
            value: b"1".to_vec(),
        })
        .unwrap();
        w.append(&WalOp::Put {
            key: b"b".to_vec(),
            value: b"2".to_vec(),
        })
        .unwrap();
        std::fs::metadata(path).unwrap().len()
    }

    #[test]
    fn torn_tail_at_every_cut_point_is_dropped_not_fatal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("w.wal");
        let full = write_two(&path);
        let bytes = std::fs::read(&path).unwrap();
        let first_len = {
            let len = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as u64;
            8 + len
        };
        // Simulate a crash after every possible prefix of the second record.
        for cut in first_len..full {
            std::fs::write(&path, &bytes[..cut as usize]).unwrap();
            let r = WalReader::replay_detailed(&path).unwrap();
            assert_eq!(r.ops.len(), 1, "cut at {cut}");
            assert_eq!(r.valid_len, first_len);
            assert_eq!(r.torn_bytes, cut - first_len);
        }
    }

    #[test]
    fn torn_tail_with_garbage_payload_is_dropped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("w.wal");
        let full = write_two(&path) as usize;
        let mut bytes = std::fs::read(&path).unwrap();
        // Full-length final record whose payload only partly hit the disk.
        bytes[full - 1] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let r = WalReader::replay_detailed(&path).unwrap();
        assert_eq!(r.ops.len(), 1);
        assert!(r.torn_bytes > 0);
    }

    #[test]
    fn corruption_before_valid_records_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("w.wal");
        write_two(&path);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[9] ^= 0xFF; // inside the first payload; the second record follows
        std::fs::write(&path, &bytes).unwrap();
        let err = WalReader::replay_detailed(&path).unwrap_err().to_string();
        assert!(err.contains("corruption"), "{err}");
    }

    #[test]
    fn huge_length_prefix_does_not_allocate() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("w.wal");
        let mut bytes = u32::MAX.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0u8; 12]);
        std::fs::write(&path, &bytes).unwrap();
        let r = WalReader::replay_detailed(&path).unwrap();
        assert!(r.ops.is_empty());
        assert_eq!(r.torn_bytes, 16);
    }
}

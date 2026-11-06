use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub struct BloomFilter {
    bits: Vec<bool>,
    num_hashes: usize,
}

impl BloomFilter {
    pub fn new(capacity: usize, fp_rate: f64) -> Self {
        let size = (-(capacity as f64) * fp_rate.ln() / (2.0f64.ln().powi(2))).ceil() as usize;
        let num_hashes = ((size as f64 / capacity as f64) * 2.0f64.ln()).round() as usize;
        let bits_len = size.max(64);
        Self {
            bits: vec![false; bits_len],
            num_hashes: num_hashes.max(1),
        }
    }

    pub fn insert(&mut self, key: &[u8]) {
        for seed in 0..self.num_hashes {
            let h = crc32fast::hash(&[key, &(seed as u32).to_le_bytes()].concat()) as usize;
            let idx = h % self.bits.len();
            self.bits[idx] = true;
        }
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        for seed in 0..self.num_hashes {
            let h = crc32fast::hash(&[key, &(seed as u32).to_le_bytes()].concat()) as usize;
            let idx = h % self.bits.len();
            if !self.bits[idx] {
                return false;
            }
        }
        true
    }
}

pub struct SSTable {
    path: PathBuf,
    index: BTreeMap<Vec<u8>, u64>,
    bloom: BloomFilter,
}

impl SSTable {
    pub fn create(
        path: impl AsRef<Path>,
        entries: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path)
            .with_context(|| format!("Failed to create SSTable at {:?}", path))?;
        let mut writer = BufWriter::new(file);

        let mut index = BTreeMap::new();
        let mut bloom = BloomFilter::new(entries.len().max(10), 0.01);
        let mut offset = 0u64;

        for (key, val_opt) in entries {
            bloom.insert(key);
            index.insert(key.clone(), offset);

            let k_bytes = key.as_slice();
            let (v_len, v_bytes): (u32, &[u8]) = match val_opt {
                Some(v) => (v.len() as u32, v.as_slice()),
                None => (u32::MAX, &[]), // Tombstone
            };

            let k_len = k_bytes.len() as u32;

            writer.write_all(&k_len.to_le_bytes())?;
            writer.write_all(&v_len.to_le_bytes())?;
            writer.write_all(k_bytes)?;
            if v_len != u32::MAX {
                writer.write_all(v_bytes)?;
            }

            offset += 8 + k_len as u64 + (if v_len == u32::MAX { 0 } else { v_len as u64 });
        }

        writer.flush()?;

        Ok(Self { path, index, bloom })
    }

    pub fn get(&self, target_key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        // Fast path: Bloom filter check
        if !self.bloom.contains(target_key) {
            return Ok(None);
        }

        // Check index
        let offset = match self.index.get(target_key) {
            Some(&off) => off,
            None => return Ok(None),
        };

        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);

        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let k_len = u32::from_le_bytes(len_buf) as usize;

        reader.read_exact(&mut len_buf)?;
        let v_len = u32::from_le_bytes(len_buf);

        let mut k_buf = vec![0u8; k_len];
        reader.read_exact(&mut k_buf)?;

        if k_buf != target_key {
            return Ok(None);
        }

        if v_len == u32::MAX {
            // Tombstone
            return Ok(Some(None));
        }

        let mut v_buf = vec![0u8; v_len as usize];
        reader.read_exact(&mut v_buf)?;

        Ok(Some(Some(v_buf)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_all_entries(&self) -> Result<BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
        let mut entries = BTreeMap::new();
        let file = File::open(&self.path)?;
        let mut reader = BufReader::new(file);

        let mut len_buf = [0u8; 4];
        while reader.read_exact(&mut len_buf).is_ok() {
            let k_len = u32::from_le_bytes(len_buf) as usize;
            reader.read_exact(&mut len_buf)?;
            let v_len = u32::from_le_bytes(len_buf);

            let mut k_buf = vec![0u8; k_len];
            reader.read_exact(&mut k_buf)?;

            let v_opt = if v_len == u32::MAX {
                None
            } else {
                let mut v_buf = vec![0u8; v_len as usize];
                reader.read_exact(&mut v_buf)?;
                Some(v_buf)
            };

            entries.insert(k_buf, v_opt);
        }

        Ok(entries)
    }
}

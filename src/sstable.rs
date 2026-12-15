//! On-disk SSTable format.
//!
//! An SSTable file is laid out as:
//!
//! ```text
//! [ Data Block 0 ] [ Data Block 1 ] ... [ Data Block N-1 ]
//! [ Sparse Index  ]
//! [ Bloom Filter  ]
//! [ Footer (fixed size) ]
//! ```
//!
//! Each data block is a sequence of entries, each encoded as:
//! `key_len: u32 | val_len: u32 (u32::MAX = tombstone) | key bytes | value bytes`.
//! Entries are appended to the current block until the block reaches
//! `BLOCK_SIZE_TARGET` bytes, at which point the block is closed and a new
//! one started. Blocks are never split in the middle of an entry.
//!
//! The sparse index holds one entry per block: the block's first key, its
//! byte offset in the file, and its length. A point lookup binary-searches
//! the sparse index to find the single candidate block, then does a short
//! linear scan inside that block — this is the classic "sparse index +
//! block scan" SSTable read path, and it is why index memory is `O(blocks)`
//! rather than `O(keys)`.
//!
//! The footer is a fixed-size trailer at the end of the file recording the
//! byte offsets/lengths of the index and bloom sections plus a magic
//! number, so `SSTable::open` can find everything by seeking from the end
//! of the file without re-parsing the data blocks.
//!
//! ## Format versions
//!
//! * **v2** (magic `MLS2`, written by this version): every sparse-index entry
//!   carries the CRC32 of its data block, and the footer carries a CRC32 over
//!   the index and bloom sections. Any corruption of a data block, the index
//!   or the bloom filter is reported as an error instead of being decoded
//!   into wrong data or a panic. Footer:
//!   `index_off u64 | index_len u64 | bloom_off u64 | bloom_len u64 | meta_crc u32 | magic u32`.
//! * **v1** (magic `MLST`, written by minilsm 0.1): same layout without any
//!   checksums. Still readable; compaction rewrites v1 tables as v2.
//!
//! Every length and offset read from disk is bounds-checked against the file
//! size before it is used to allocate or seek, so a damaged file cannot make
//! the engine allocate gigabytes or index out of bounds.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Soft target size (in bytes) for a single data block before it is closed
/// and a new one is started. Entries are never split across blocks, so
/// individual blocks may exceed this slightly for a large final entry.
const BLOCK_SIZE_TARGET: usize = 4 * 1024;

const MAGIC_V1: u32 = 0x4D4C_5354; // "MLST"
const MAGIC_V2: u32 = 0x4D4C_5332; // "MLS2"
/// v1: index_offset(8) + index_len(8) + bloom_offset(8) + bloom_len(8) + magic(4)
const FOOTER_SIZE_V1: u64 = 8 + 8 + 8 + 8 + 4;
/// v2: the v1 fields plus a CRC32 over the index and bloom sections.
const FOOTER_SIZE_V2: u64 = 8 + 8 + 8 + 8 + 4 + 4;
/// Upper bound on bloom filter hash functions; anything above is corruption.
const MAX_BLOOM_HASHES: usize = 64;

/// A simple bit-packed Bloom filter used to cheaply reject point lookups
/// for keys that are definitely not in a given SSTable.
pub struct BloomFilter {
    bits: Vec<u8>,
    num_bits: usize,
    num_hashes: usize,
}

impl BloomFilter {
    pub fn new(expected_items: usize, fp_rate: f64) -> Self {
        let capacity = expected_items.max(1);
        let num_bits = (-(capacity as f64) * fp_rate.ln() / (2.0f64.ln().powi(2)))
            .ceil()
            .max(64.0) as usize;
        let num_hashes = (((num_bits as f64) / (capacity as f64)) * 2.0f64.ln())
            .round()
            .max(1.0) as usize;
        let num_bytes = num_bits.div_ceil(8);
        Self {
            bits: vec![0u8; num_bytes],
            num_bits,
            num_hashes,
        }
    }

    fn bit_index(&self, key: &[u8], seed: u32) -> usize {
        let h = crc32fast::hash(&[key, &seed.to_le_bytes()].concat()) as usize;
        h % self.num_bits
    }

    pub fn insert(&mut self, key: &[u8]) {
        for seed in 0..self.num_hashes as u32 {
            let idx = self.bit_index(key, seed);
            self.bits[idx / 8] |= 1 << (idx % 8);
        }
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        for seed in 0..self.num_hashes as u32 {
            let idx = self.bit_index(key, seed);
            if self.bits[idx / 8] & (1 << (idx % 8)) == 0 {
                return false;
            }
        }
        true
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 8 + self.bits.len());
        out.extend_from_slice(&(self.num_hashes as u32).to_le_bytes());
        out.extend_from_slice(&(self.num_bits as u64).to_le_bytes());
        out.extend_from_slice(&self.bits);
        out
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < 12 {
            bail!("bloom filter section truncated");
        }
        let num_hashes = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        let num_bits = u64::from_le_bytes(buf[4..12].try_into().unwrap()) as usize;
        let bits = buf[12..].to_vec();
        // num_bits == 0 would divide by zero in bit_index, and more bits than
        // stored bytes would index out of bounds: both mean corruption.
        if num_bits == 0 || num_bits.div_ceil(8) != bits.len() {
            bail!(
                "bloom filter section corrupt: {num_bits} bits in {} bytes",
                bits.len()
            );
        }
        if num_hashes == 0 || num_hashes > MAX_BLOOM_HASHES {
            bail!("bloom filter section corrupt: {num_hashes} hash functions");
        }
        Ok(Self {
            bits,
            num_bits,
            num_hashes,
        })
    }
}

/// One entry in the sparse index: the first key of a block plus where that
/// block lives in the file.
#[derive(Clone)]
struct IndexEntry {
    first_key: Vec<u8>,
    offset: u64,
    length: u32,
    /// CRC32 of the block's bytes. `None` for v1 tables, which have none.
    crc: Option<u32>,
}

/// Sorted key -> value-or-tombstone map.
pub type Entries = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

pub struct SSTable {
    path: PathBuf,
    index: Vec<IndexEntry>,
    bloom: BloomFilter,
    version: u8,
}

/// Read a little-endian u64 out of an 8-byte slice.
fn le_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b.try_into().unwrap())
}

fn encode_entry(buf: &mut Vec<u8>, key: &[u8], val: Option<&[u8]>) {
    let k_len = key.len() as u32;
    let v_len = match val {
        Some(v) => v.len() as u32,
        None => u32::MAX,
    };
    buf.extend_from_slice(&k_len.to_le_bytes());
    buf.extend_from_slice(&v_len.to_le_bytes());
    buf.extend_from_slice(key);
    if let Some(v) = val {
        buf.extend_from_slice(v);
    }
}

/// Parse one `(key, value_or_tombstone)` entry out of `buf` starting at
/// `pos`, returning the entry and the offset of the next entry.
fn decode_entry_at(buf: &[u8], pos: usize) -> Result<(Vec<u8>, Option<Vec<u8>>, usize)> {
    if pos + 8 > buf.len() {
        bail!("corrupt block: truncated entry header");
    }
    let k_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
    let v_len = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
    let mut p = pos + 8;
    if p + k_len > buf.len() {
        bail!("corrupt block: truncated key");
    }
    let key = buf[p..p + k_len].to_vec();
    p += k_len;
    let value = if v_len == u32::MAX {
        None
    } else {
        let v_len = v_len as usize;
        if p + v_len > buf.len() {
            bail!("corrupt block: truncated value");
        }
        let v = buf[p..p + v_len].to_vec();
        p += v_len;
        Some(v)
    };
    Ok((key, value, p))
}

impl SSTable {
    /// Write a brand-new, immutable SSTable from a fully-sorted set of
    /// entries (as produced by draining a memtable or merging during
    /// compaction). `None` values represent tombstones and are written out
    /// so that this SSTable can correctly shadow older, already-flushed
    /// SSTables that still contain the pre-delete value.
    pub fn create(
        path: impl AsRef<Path>,
        entries: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path)
            .with_context(|| format!("Failed to create SSTable at {:?}", path))?;
        let mut writer = BufWriter::new(file);

        let mut bloom = BloomFilter::new(entries.len(), 0.01);
        let mut index: Vec<IndexEntry> = Vec::new();

        let mut block_buf: Vec<u8> = Vec::with_capacity(BLOCK_SIZE_TARGET);
        let mut block_first_key: Option<Vec<u8>> = None;
        let mut file_offset: u64 = 0;

        for (key, val) in entries {
            bloom.insert(key);
            if block_first_key.is_none() {
                block_first_key = Some(key.clone());
            }
            encode_entry(&mut block_buf, key, val.as_deref());

            if block_buf.len() >= BLOCK_SIZE_TARGET {
                writer.write_all(&block_buf)?;
                index.push(IndexEntry {
                    first_key: block_first_key.take().unwrap(),
                    offset: file_offset,
                    length: block_buf.len() as u32,
                    crc: Some(crc32fast::hash(&block_buf)),
                });
                file_offset += block_buf.len() as u64;
                block_buf.clear();
            }
        }
        if !block_buf.is_empty() {
            writer.write_all(&block_buf)?;
            index.push(IndexEntry {
                first_key: block_first_key.take().unwrap(),
                offset: file_offset,
                length: block_buf.len() as u32,
                crc: Some(crc32fast::hash(&block_buf)),
            });
            file_offset += block_buf.len() as u64;
        }

        // --- Sparse index section ---
        let index_offset = file_offset;
        let mut index_buf: Vec<u8> = Vec::new();
        index_buf.extend_from_slice(&(index.len() as u32).to_le_bytes());
        for e in &index {
            index_buf.extend_from_slice(&(e.first_key.len() as u32).to_le_bytes());
            index_buf.extend_from_slice(&e.first_key);
            index_buf.extend_from_slice(&e.offset.to_le_bytes());
            index_buf.extend_from_slice(&e.length.to_le_bytes());
            index_buf.extend_from_slice(&e.crc.unwrap_or(0).to_le_bytes());
        }
        writer.write_all(&index_buf)?;
        let index_len = index_buf.len() as u64;

        // --- Bloom filter section ---
        let bloom_offset = index_offset + index_len;
        let bloom_buf = bloom.encode();
        writer.write_all(&bloom_buf)?;
        let bloom_len = bloom_buf.len() as u64;

        // --- Footer ---
        writer.write_all(&index_offset.to_le_bytes())?;
        writer.write_all(&index_len.to_le_bytes())?;
        writer.write_all(&bloom_offset.to_le_bytes())?;
        writer.write_all(&bloom_len.to_le_bytes())?;
        let mut meta = crc32fast::Hasher::new();
        meta.update(&index_buf);
        meta.update(&bloom_buf);
        writer.write_all(&meta.finalize().to_le_bytes())?;
        writer.write_all(&MAGIC_V2.to_le_bytes())?;

        // fsync before returning: the caller is about to reference this file
        // from the MANIFEST and then truncate the WAL, so the bytes must be on
        // stable storage first, not just in the page cache.
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()
            .with_context(|| format!("Failed to fsync SSTable {:?}", path))?;

        Ok(Self {
            path,
            index,
            bloom,
            version: 2,
        })
    }

    /// Reopen an existing, already-written SSTable file from disk by
    /// reading just its footer + sparse index + bloom filter sections —
    /// the (potentially large) data blocks are never scanned. This is what
    /// makes engine restart cheap: `O(blocks)`, not `O(keys)`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file =
            File::open(&path).with_context(|| format!("Failed to open SSTable at {:?}", path))?;
        let file_len = file.metadata()?.len();
        if file_len < FOOTER_SIZE_V1 {
            bail!("SSTable {:?} is too small to contain a valid footer", path);
        }

        file.seek(SeekFrom::Start(file_len - 4))?;
        let mut magic_buf = [0u8; 4];
        file.read_exact(&mut magic_buf)?;
        let (version, footer_size) = match u32::from_le_bytes(magic_buf) {
            MAGIC_V2 if file_len >= FOOTER_SIZE_V2 => (2u8, FOOTER_SIZE_V2),
            MAGIC_V1 => (1u8, FOOTER_SIZE_V1),
            _ => bail!("SSTable {:?} has an invalid footer magic number", path),
        };

        file.seek(SeekFrom::Start(file_len - footer_size))?;
        let mut footer = vec![0u8; footer_size as usize];
        file.read_exact(&mut footer)?;
        let index_offset = le_u64(&footer[0..8]);
        let index_len = le_u64(&footer[8..16]);
        let bloom_offset = le_u64(&footer[16..24]);
        let bloom_len = le_u64(&footer[24..32]);

        // The sections must sit back to back, right before the footer. This
        // rejects damaged offsets before they drive an allocation or a seek.
        let body_end = file_len - footer_size;
        let laid_out = index_offset
            .checked_add(index_len)
            .filter(|&e| e == bloom_offset)
            .and_then(|_| bloom_offset.checked_add(bloom_len))
            .is_some_and(|e| e == body_end);
        if !laid_out {
            bail!(
                "SSTable {:?} footer is corrupt (section offsets do not match the file)",
                path
            );
        }

        file.seek(SeekFrom::Start(index_offset))?;
        let mut index_buf = vec![0u8; index_len as usize];
        file.read_exact(&mut index_buf)?;
        let mut bloom_buf = vec![0u8; bloom_len as usize];
        file.read_exact(&mut bloom_buf)?;

        if version == 2 {
            let stored = u32::from_le_bytes(footer[32..36].try_into().unwrap());
            let mut h = crc32fast::Hasher::new();
            h.update(&index_buf);
            h.update(&bloom_buf);
            if h.finalize() != stored {
                bail!(
                    "SSTable {:?}: index/bloom checksum mismatch (file is corrupt)",
                    path
                );
            }
        }

        let index = Self::decode_index(&index_buf, version, index_offset)
            .with_context(|| format!("SSTable {:?}", path))?;
        let bloom =
            BloomFilter::decode(&bloom_buf).with_context(|| format!("SSTable {:?}", path))?;

        Ok(Self {
            path,
            index,
            bloom,
            version,
        })
    }

    /// On-disk format version of this table (1 or 2).
    pub fn format_version(&self) -> u8 {
        self.version
    }

    /// Decode the sparse index. `data_end` is where the data blocks stop;
    /// every block must lie inside `[0, data_end)`, in order, without gaps.
    fn decode_index(buf: &[u8], version: u8, data_end: u64) -> Result<Vec<IndexEntry>> {
        if buf.len() < 4 {
            bail!("sparse index section truncated");
        }
        let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        let tail = if version >= 2 { 16 } else { 12 };
        let mut pos = 4;
        // Each entry needs at least `4 + tail` bytes, which bounds `count`
        // before it is trusted for an allocation.
        if count > (buf.len() - 4) / (4 + tail) {
            bail!("sparse index section corrupt: {count} entries cannot fit");
        }
        let mut out: Vec<IndexEntry> = Vec::with_capacity(count);
        let mut expected_offset = 0u64;
        for _ in 0..count {
            if pos + 4 > buf.len() {
                bail!("sparse index section truncated");
            }
            let key_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if key_len > buf.len() || pos + key_len + tail > buf.len() {
                bail!("sparse index section truncated");
            }
            let first_key = buf[pos..pos + key_len].to_vec();
            pos += key_len;
            let offset = le_u64(&buf[pos..pos + 8]);
            pos += 8;
            let length = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            pos += 4;
            let crc = if version >= 2 {
                let c = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                pos += 4;
                Some(c)
            } else {
                None
            };
            if offset != expected_offset || length == 0 {
                bail!(
                    "sparse index corrupt: block at offset {offset} (expected {expected_offset})"
                );
            }
            if out.last().is_some_and(|prev| prev.first_key >= first_key) {
                bail!("sparse index corrupt: block keys out of order");
            }
            expected_offset = offset + u64::from(length);
            out.push(IndexEntry {
                first_key,
                offset,
                length,
                crc,
            });
        }
        if pos != buf.len() || expected_offset != data_end {
            bail!("sparse index corrupt: blocks do not cover the data section");
        }
        Ok(out)
    }

    /// Binary search the sparse index for the (at most one) block that
    /// could contain `key`: the last block whose first key is `<= key`.
    fn find_block(&self, key: &[u8]) -> Option<&IndexEntry> {
        if self.index.is_empty() || key < self.index[0].first_key.as_slice() {
            return None;
        }
        // Partition point: find the index of the first block whose
        // first_key > key, then step back one.
        let mut lo = 0usize;
        let mut hi = self.index.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.index[mid].first_key.as_slice() <= key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(&self.index[lo - 1])
    }

    fn read_block(&self, entry: &IndexEntry) -> Result<Vec<u8>> {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut buf = vec![0u8; entry.length as usize];
        file.read_exact(&mut buf)?;
        if let Some(expected) = entry.crc {
            if crc32fast::hash(&buf) != expected {
                bail!(
                    "SSTable {:?}: checksum mismatch in block at offset {} (file is corrupt)",
                    self.path,
                    entry.offset
                );
            }
        }
        Ok(buf)
    }

    /// Look up `key`. Returns:
    /// - `Ok(None)` if the key is not present in this table at all.
    /// - `Ok(Some(None))` if the key is present but tombstoned (deleted).
    /// - `Ok(Some(Some(value)))` if the key is present with a value.
    pub fn get(&self, target_key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        if !self.bloom.contains(target_key) {
            return Ok(None);
        }

        let Some(entry) = self.find_block(target_key) else {
            return Ok(None);
        };

        let block = self.read_block(entry)?;
        let mut pos = 0usize;
        while pos < block.len() {
            let (key, value, next) = decode_entry_at(&block, pos)?;
            if key.as_slice() == target_key {
                return Ok(Some(value));
            }
            if key.as_slice() > target_key {
                // Blocks are sorted internally; once we pass the target we
                // know it isn't in this block.
                break;
            }
            pos = next;
        }
        Ok(None)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Materialize every entry in this table, in sorted order. Used by
    /// compaction. Note this loads the whole table into memory at once —
    /// deliberately simple, see README for the scope this leaves out
    /// (a streaming/iterator-based merge).
    pub fn read_all_entries(&self) -> Result<BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
        let mut out = BTreeMap::new();
        for entry in &self.index {
            let block = self.read_block(entry)?;
            let mut pos = 0usize;
            while pos < block.len() {
                let (key, value, next) = decode_entry_at(&block, pos)?;
                out.insert(key, value);
                pos = next;
            }
        }
        Ok(out)
    }

    /// Entries (including tombstones) with `start <= key < end` (`end = None`
    /// is unbounded), in sorted order. Uses the sparse index to read only the
    /// blocks that can overlap the range.
    pub fn scan_range(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> Result<BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
        Ok(self.scan_range_limited(start, end, usize::MAX)?.0)
    }

    /// Like [`Self::scan_range`] but stops after `limit` entries. The bool is
    /// `true` when the scan was cut short (more entries exist in the range).
    pub fn scan_range_limited(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<(Entries, bool)> {
        let mut out = BTreeMap::new();
        let first = self
            .index
            .partition_point(|e| e.first_key.as_slice() <= start)
            .saturating_sub(1);
        for entry in self.index.iter().skip(first) {
            if end.is_some_and(|e| entry.first_key.as_slice() >= e) {
                break;
            }
            let block = self.read_block(entry)?;
            let mut pos = 0usize;
            while pos < block.len() {
                let (key, value, next) = decode_entry_at(&block, pos)?;
                pos = next;
                if key.as_slice() < start {
                    continue;
                }
                if end.is_some_and(|e| key.as_slice() >= e) {
                    return Ok((out, false));
                }
                if out.len() >= limit {
                    return Ok((out, true));
                }
                out.insert(key, value);
            }
        }
        Ok((out, false))
    }

    /// Number of data blocks (sparse index entries) in this table.
    pub fn block_count(&self) -> usize {
        self.index.len()
    }
}

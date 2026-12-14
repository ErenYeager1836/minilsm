use std::collections::BTreeMap;

#[derive(Default, Debug)]
pub struct MemTable {
    map: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    approx_size_bytes: usize,
}

impl MemTable {
    pub fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            approx_size_bytes: 0,
        }
    }

    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.approx_size_bytes += key.len() + value.len();
        self.map.insert(key, Some(value));
    }

    pub fn delete(&mut self, key: Vec<u8>) {
        self.approx_size_bytes += key.len();
        self.map.insert(key, None);
    }

    pub fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        self.map.get(key).cloned()
    }

    pub fn approx_size(&self) -> usize {
        self.approx_size_bytes
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Vec<u8>, &Option<Vec<u8>>)> {
        self.map.iter()
    }

    /// Ordered iteration over `[start, end)` (`end = None` means unbounded).
    pub fn range<'a>(
        &'a self,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a Vec<u8>, &'a Option<Vec<u8>>)> + 'a {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let hi = match end {
            Some(e) => Excluded(e.to_vec()),
            None => Unbounded,
        };
        self.map.range((Included(start.to_vec()), hi))
    }
}

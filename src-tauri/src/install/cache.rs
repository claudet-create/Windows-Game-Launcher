//! In-memory cache of decoded chunks, keyed by whatever identifies a chunk in the store's format.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

/// Decoded chunks waiting for later use, oldest dropped first once over `cap` bytes.
pub struct ChunkCache<K: Hash + Eq + Copy> {
    cap: usize,
    bytes: usize,
    map: HashMap<K, Arc<Vec<u8>>>,
    order: VecDeque<K>,
}

impl<K: Hash + Eq + Copy> ChunkCache<K> {
    pub fn new(cap: usize) -> Self {
        ChunkCache { cap, bytes: 0, map: HashMap::new(), order: Default::default() }
    }

    pub fn get(&self, k: &K) -> Option<Arc<Vec<u8>>> {
        self.map.get(k).cloned()
    }

    pub fn insert(&mut self, k: K, data: Arc<Vec<u8>>) {
        if self.map.contains_key(&k) {
            return;
        }
        self.bytes += data.len();
        self.map.insert(k, data);
        self.order.push_back(k);
        while self.bytes > self.cap {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(d) = self.map.remove(&old) {
                self.bytes -= d.len();
            }
        }
    }

    pub fn remove(&mut self, k: &K) {
        if let Some(d) = self.map.remove(k) {
            self.bytes -= d.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_over_cap_and_works_with_any_copy_key() {
        let mut c: ChunkCache<u32> = ChunkCache::new(10);
        c.insert(1, Arc::new(vec![0; 6]));
        c.insert(2, Arc::new(vec![0; 6]));
        assert!(c.get(&1).is_none() && c.get(&2).is_some());
        c.remove(&2);
        assert!(c.get(&2).is_none());
        let mut s: ChunkCache<&'static str> = ChunkCache::new(100);
        s.insert("k", Arc::new(vec![1]));
        assert!(s.get(&"k").is_some());
    }
}

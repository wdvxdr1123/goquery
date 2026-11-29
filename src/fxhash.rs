//! Zero-dependency deterministic FxHash for internal compiler/analysis tables.
//!
//! Intended strictly for request-local and internal analysis maps/sets whose
//! keys are compiler-internal IDs, spans, AST nodes, or already-bounded source
//! slices. Do not use for untrusted network/protocol key tables where HashDoS
//! resistance is required.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

const K: u64 = 0x517cc1b727220a95;
const ROTATE: u32 = 5;

/// Fast, non-cryptographic, deterministic hasher modelled after `rustc-hash`.
#[derive(Clone, Default)]
pub(crate) struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_to_hash(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(ROTATE) ^ word).wrapping_mul(K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while let Some((chunk, rest)) = bytes.split_first_chunk::<8>() {
            self.add_to_hash(u64::from_ne_bytes(*chunk));
            bytes = rest;
        }
        if let Some((chunk, rest)) = bytes.split_first_chunk::<4>() {
            self.add_to_hash(u64::from(u32::from_ne_bytes(*chunk)));
            bytes = rest;
        }
        if let Some((chunk, rest)) = bytes.split_first_chunk::<2>() {
            self.add_to_hash(u64::from(u16::from_ne_bytes(*chunk)));
            bytes = rest;
        }
        if let Some((&byte, _)) = bytes.split_first() {
            self.add_to_hash(u64::from(byte));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_to_hash(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        self.add_to_hash(i as u64);
        self.add_to_hash((i >> 64) as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // Rotate high mixed bits down into the low bucket-index bits while
        // keeping high bits well-mixed for hashbrown's top-7-bit H2 tags,
        // avoiding low-bit clustering on aligned pointer/offset keys.
        self.hash.rotate_left(26)
    }
}

pub(crate) type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub(crate) type FxHashSet<T> = HashSet<T, FxBuildHasher>;

#[cfg(test)]
mod tests {
    use super::{FxBuildHasher, FxHashMap, FxHashSet};
    use std::hash::{BuildHasher, Hash};

    fn hash_of<T: Hash>(value: T) -> u64 {
        FxBuildHasher::default().hash_one(value)
    }

    #[test]
    fn deterministic_and_prefix_free() {
        assert_eq!(hash_of("fmt.Println"), hash_of("fmt.Println"));
        assert_ne!(hash_of(("ab", "c")), hash_of(("a", "bc")));
        assert_ne!(hash_of(0u32), hash_of(1u32));
        assert_ne!(hash_of(1u128), hash_of(1u128 << 64));

        // Exercise every remainder path (0..=25 bytes) in `write`.
        let mut seen = FxHashSet::default();
        for len in 0..=25 {
            let bytes: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_add(1)).collect();
            assert!(seen.insert(hash_of(bytes.as_slice())));
        }
    }

    #[test]
    fn distributes_sequential_and_aligned_keys() {
        let mut seq_buckets = [0usize; 16];
        let mut aligned_buckets = [0usize; 16];
        let mut aligned_h2 = [0usize; 16];
        for i in 0..1024u64 {
            seq_buckets[(hash_of(i as u32) & 0xf) as usize] += 1;
            let aligned_hash = hash_of(i * 8);
            aligned_buckets[(aligned_hash & 0xf) as usize] += 1;
            aligned_h2[((aligned_hash >> 60) & 0xf) as usize] += 1;
        }
        assert!(seq_buckets.iter().all(|&count| count > 0));
        assert!(aligned_buckets.iter().all(|&count| count > 0));
        assert!(aligned_h2.iter().all(|&count| count > 0));

        let mut map: FxHashMap<u32, usize> = FxHashMap::default();
        for i in 0..128u32 {
            map.insert(i, i as usize * 3);
        }
        for i in 0..128u32 {
            assert_eq!(map.get(&i), Some(&(i as usize * 3)));
        }
    }
}

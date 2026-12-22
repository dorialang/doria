//! The compiler's hash tables.
//!
//! Keys are spans, identifiers and types the compiler derived itself, so the
//! tables use a fast fixed hash. A fixed hash also gives every run the same
//! iteration order, which keeps repeated compilations reproducible.
//!
//! A fixed hash gives no protection against source written to make its names
//! collide. A service that compiles source it does not trust must limit the
//! time of each compilation.

use std::hash::{BuildHasherDefault, Hasher};

pub(crate) type FastBuildHasher = BuildHasherDefault<FastHasher>;
pub type HashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
pub type HashSet<T> = std::collections::HashSet<T, FastBuildHasher>;

#[derive(Debug, Default, Clone, Copy)]
pub struct FastHasher(u64);

impl FastHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.wrapping_add(word)).wrapping_mul(0xf135_7aea_2e62_a9c5);
    }
}

impl Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut words = bytes.chunks_exact(8);
        for word in &mut words {
            self.add(u64::from_le_bytes(word.try_into().expect("eight bytes")));
            self.0 ^= self.0 >> 29;
        }
        let rest = words.remainder();
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word) ^ ((rest.len() as u64) << 56));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.add(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }

    fn finish(&self) -> u64 {
        // Evenly spaced keys leave a pattern in the product, and the table
        // reads its bucket from the low bits and its tag from the high ones.
        let mixed = (self.0 ^ (self.0 >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        mixed ^ (mixed >> 32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::hash::BuildHasher;

    /// The buckets of a table of 1024 that `keys` fill.
    fn buckets<T: std::hash::Hash>(keys: impl Iterator<Item = T>) -> usize {
        let hasher = FastBuildHasher::default();
        keys.map(|key| hasher.hash_one(key) % 1024)
            .collect::<BTreeSet<_>>()
            .len()
    }

    #[test]
    fn regular_keys_spread_over_a_table() {
        // 1024 random keys fill about 647 of 1024 buckets.
        let steps = (1..200).chain((8..31).map(|bit| 1 << bit));
        for step in steps {
            let filled = buckets((0..1024_usize).map(|key| key * step));
            assert!(filled > 500, "keys {step} apart fill {filled} buckets");
        }
        assert!(buckets((0..1024).map(|key| format!("name{key}"))) > 500);
        assert!(buckets((0..1024).map(|key| format!("Doria\\Std\\Io\\Name{key}"))) > 500);
        assert!(buckets((0..1024_usize).map(|start| (start * 7, start * 7 + 5, 0_u32))) > 500);
    }

    #[test]
    fn a_table_filled_the_same_way_has_the_same_order() {
        let table = || HashSet::from_iter((0..100).map(|key| format!("name{key}")));
        assert!(table().iter().eq(table().iter()));
    }
}

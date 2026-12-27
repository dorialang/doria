//! The bindings a body may still use.

use crate::symbols::BindingId;

/// Bindings of one body. Their numbers lie close together, so a long function
/// needs a few words for each of its places.
#[derive(Debug, Clone, Default)]
pub(super) struct BindingSet {
    /// The word of the first binding.
    first: usize,
    words: Vec<u64>,
}

const BITS: usize = u64::BITS as usize;

impl BindingSet {
    /// Whether the set did not have `id` before.
    pub(super) fn insert(&mut self, id: BindingId) -> bool {
        let (word, bit) = (id.0 / BITS, 1 << (id.0 % BITS));
        self.cover(word, word + 1);
        let word = &mut self.words[word - self.first];
        let new = *word & bit == 0;
        *word |= bit;
        new
    }

    pub(super) fn remove(&mut self, id: BindingId) {
        if let Some(word) = (id.0 / BITS)
            .checked_sub(self.first)
            .and_then(|word| self.words.get_mut(word))
        {
            *word &= !(1 << (id.0 % BITS));
        }
    }

    pub(super) fn contains(&self, id: BindingId) -> bool {
        (id.0 / BITS)
            .checked_sub(self.first)
            .and_then(|word| self.words.get(word))
            .is_some_and(|word| word & (1 << (id.0 % BITS)) != 0)
    }

    pub(super) fn add_all(&mut self, other: &Self) {
        if other.words.is_empty() {
            return;
        }
        self.cover(other.first, other.first + other.words.len());
        for (word, other) in self.words[other.first - self.first..]
            .iter_mut()
            .zip(&other.words)
        {
            *word |= other;
        }
    }

    /// The number of bindings.
    pub(super) fn len(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// Makes room for the words from `start` to `end`.
    fn cover(&mut self, start: usize, end: usize) {
        if self.words.is_empty() {
            self.first = start;
        }
        if start < self.first {
            self.words
                .splice(0..0, std::iter::repeat_n(0, self.first - start));
            self.first = start;
        }
        if self.words.len() < end - self.first {
            self.words.resize(end - self.first, 0);
        }
    }
}

impl Extend<BindingId> for BindingSet {
    fn extend<T: IntoIterator<Item = BindingId>>(&mut self, ids: T) {
        for id in ids {
            self.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[usize]) -> BindingSet {
        let mut set = BindingSet::default();
        set.extend(ids.iter().copied().map(BindingId));
        set
    }

    fn members(set: &BindingSet) -> Vec<usize> {
        (0..1000)
            .filter(|id| set.contains(BindingId(*id)))
            .collect()
    }

    #[test]
    fn a_set_grows_to_both_sides() {
        let mut set = set(&[700, 130, 900, 131]);
        assert_eq!(members(&set), [130, 131, 700, 900]);
        assert!(set.insert(BindingId(5)));
        assert!(!set.insert(BindingId(5)));
        set.remove(BindingId(130));
        set.remove(BindingId(1));
        set.remove(BindingId(999));
        assert_eq!(members(&set), [5, 131, 700, 900]);
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn sets_join() {
        let mut joined = set(&[]);
        joined.add_all(&set(&[]));
        joined.add_all(&set(&[300]));
        joined.add_all(&set(&[2, 301]));
        joined.add_all(&set(&[640]));
        assert_eq!(members(&joined), [2, 300, 301, 640]);
    }
}

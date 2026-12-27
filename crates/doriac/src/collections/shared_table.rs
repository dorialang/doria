//! A table whose copies share what they do not change.

use std::borrow::Borrow;
use std::hash::Hash;
use std::sync::Arc;

use super::HashMap;

/// Values by key, in the order the keys were added. No key leaves the table.
///
/// The checks copy the state a branch starts from and compare the copies
/// where branches meet. Copies share their values in blocks, so a copy costs
/// nothing, a change costs one block, and equal parts are recognized without
/// a look at their values.
#[derive(Debug, Clone)]
pub(crate) struct SharedTable<K, V>(Option<Arc<Table<K, V>>>);

#[derive(Debug, Clone)]
struct Table<K, V> {
    positions: Arc<HashMap<K, usize>>,
    blocks: Vec<Arc<Vec<(K, V)>>>,
}

/// The values one change copies when another table shares them.
const BLOCK: usize = 16;

impl<K, V> Default for SharedTable<K, V> {
    fn default() -> Self {
        Self(None)
    }
}

impl<K: Clone + Eq + Hash, V: Clone> SharedTable<K, V> {
    /// Adds `key`, or replaces its value.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        if let Some(position) = self.position(&key) {
            *self.at_mut(position) = value;
            return;
        }
        let table = Arc::make_mut(self.0.get_or_insert_with(|| {
            Arc::new(Table {
                positions: Arc::default(),
                blocks: Vec::new(),
            })
        }));
        let position = table.positions.len();
        Arc::make_mut(&mut table.positions).insert(key.clone(), position);
        if position.is_multiple_of(BLOCK) {
            table.blocks.push(Arc::default());
        }
        let block = table.blocks.last_mut().expect("a block for the value");
        Arc::make_mut(block).push((key, value));
    }

    /// Where `key` stands in the order of the keys.
    pub(crate) fn position<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
    {
        self.0.as_ref()?.positions.get(key).copied()
    }

    pub(crate) fn contains<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.position(key).is_some()
    }

    pub(crate) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.position(key).map(|position| self.at(position).1)
    }

    pub(crate) fn at(&self, position: usize) -> (&K, &V) {
        let table = self.0.as_ref().expect("a position of the table");
        let (key, value) = &table.blocks[position / BLOCK][position % BLOCK];
        (key, value)
    }

    pub(crate) fn at_mut(&mut self, position: usize) -> &mut V {
        let table = Arc::make_mut(self.0.as_mut().expect("a position of the table"));
        &mut Arc::make_mut(&mut table.blocks[position / BLOCK])[position % BLOCK].1
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = (&K, &V)> {
        self.0
            .iter()
            .flat_map(|table| &table.blocks)
            .flat_map(|block| block.iter())
            .map(|(key, value)| (key, value))
    }

    /// The positions whose values `other` may not share. It shares them all
    /// when one table is an unchanged copy of the other.
    pub(crate) fn unshared<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = usize> + 'a {
        let same = match (&self.0, &other.0) {
            (Some(own), Some(other)) => Arc::ptr_eq(own, other),
            (None, _) => true,
            (Some(_), None) => false,
        };
        let others = other.0.as_deref().map_or(&[][..], |table| &table.blocks);
        self.0
            .iter()
            .filter(move |_| !same)
            .flat_map(|table| &table.blocks)
            .enumerate()
            .filter(|(index, block)| {
                others
                    .get(*index)
                    .is_none_or(|other| !Arc::ptr_eq(block, other))
            })
            .flat_map(|(index, block)| (0..block.len()).map(move |value| index * BLOCK + value))
    }
}

impl<K: Clone + Eq + Hash, V: Clone + PartialEq> PartialEq for SharedTable<K, V> {
    fn eq(&self, other: &Self) -> bool {
        let count = |table: &Self| table.0.as_ref().map_or(0, |table| table.positions.len());
        count(self) == count(other)
            && self
                .unshared(other)
                .all(|position| self.at(position) == other.at(position))
    }
}

impl<K: Clone + Eq + Hash, V: Clone + Eq> Eq for SharedTable<K, V> {}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(count: usize) -> SharedTable<Arc<str>, usize> {
        let mut table = SharedTable::default();
        for value in 0..count {
            table.insert(format!("name{value}").into(), value);
        }
        table
    }

    #[test]
    fn values_keep_the_order_of_their_keys() {
        let mut table = table(100);
        table.insert("name40".into(), 7);
        assert_eq!(table.position("name40"), Some(40));
        assert_eq!(table.get("name40"), Some(&7));
        assert_eq!(table.get("name100"), None);
        assert!(!table.contains("name100"));
        let expected = (0..100).map(|value| if value == 40 { 7 } else { value });
        assert!(table.iter().map(|(_, value)| *value).eq(expected));
        assert_eq!(table.at(99), (&"name99".into(), &99));
    }

    #[test]
    fn a_change_to_a_copy_stays_in_the_copy() {
        let original = table(100);
        let mut copy = original.clone();
        assert_eq!(copy.unshared(&original).count(), 0);
        *copy.at_mut(50) = 1;
        copy.insert("other".into(), 2);
        assert_eq!(original.at(50).1, &50);
        assert!(!original.contains("other"));
        assert_ne!(copy, original);
        // The block of the change, and the last one with the new name.
        assert_eq!(
            copy.unshared(&original).collect::<Vec<_>>(),
            (48..64).chain(96..101).collect::<Vec<_>>()
        );
    }

    #[test]
    fn tables_with_the_same_values_are_equal() {
        assert_eq!(table(40), table(40));
        assert_ne!(table(40), table(41));
        assert_eq!(SharedTable::<Arc<str>, usize>::default(), table(0));
        let mut copy = table(40);
        *copy.at_mut(3) = 3;
        assert_eq!(copy, table(40));
    }
}

//! Tables that several checkers read while each adds findings of its own.
//!
//! A table starts out owned by one checker and behaves like a map. Settling
//! it makes its facts shared and read-only. Every checker that shares them
//! then keeps what it finds to itself, so what one body's check sees never
//! depends on which other bodies were checked, or when. The findings join the
//! owner's table afterwards, one body after another.

use crate::collections::{HashMap, HashSet};
use std::borrow::Borrow;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::sync::Arc;

/// Emptying a table walks all its room, so one large body must not make every
/// later small one pay for it.
fn is_oversized(capacity: usize, len: usize) -> bool {
    capacity > 1_024 && capacity / 16 > len
}

pub(crate) struct Table<K, V> {
    /// Facts settled for every checker. Without any, `found` is the table.
    settled: Option<Arc<HashMap<K, V>>>,
    found: HashMap<K, V>,
}

impl<K, V> Default for Table<K, V> {
    fn default() -> Self {
        Self {
            settled: None,
            found: HashMap::default(),
        }
    }
}

impl<K, V> From<HashMap<K, V>> for Table<K, V> {
    fn from(found: HashMap<K, V>) -> Self {
        Self {
            settled: None,
            found,
        }
    }
}

impl<K: Eq + Hash, V> FromIterator<(K, V)> for Table<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Self {
        entries.into_iter().collect::<HashMap<_, _>>().into()
    }
}

impl<K: Eq + Hash, V> Table<K, V> {
    pub(crate) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.found
            .get(key)
            .or_else(|| self.settled.as_ref()?.get(key))
    }

    pub(crate) fn contains_key<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.get(key).is_some()
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.found.insert(key, value);
    }

    pub(crate) fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            table: self,
            found: self.found.iter(),
            settled: self.settled.as_ref().map(|settled| settled.iter()),
        }
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> + Clone {
        self.iter().map(|(key, _)| key)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> + Clone {
        self.iter().map(|(_, value)| value)
    }

    pub(crate) fn len(&self) -> usize {
        match &self.settled {
            Some(_) => self.iter().count(),
            None => self.found.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.found.is_empty()
            && self
                .settled
                .as_ref()
                .is_none_or(|settled| settled.is_empty())
    }

    /// Takes back an entry this checker added. A settled fact stays, because
    /// other checkers may have read it.
    pub(crate) fn remove<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        debug_assert!(
            self.settled
                .as_ref()
                .is_none_or(|settled| !settled.contains_key(key)),
            "a settled fact cannot be removed"
        );
        self.found.remove(key)
    }

    /// What this checker found itself: every fact about the body it checks, or
    /// the whole table when it shares no settled facts.
    pub(crate) fn found(&self) -> &HashMap<K, V> {
        &self.found
    }

    /// The whole table, which no other checker may share.
    pub(crate) fn owned(&self) -> &HashMap<K, V> {
        assert!(self.settled.is_none(), "the table is shared");
        &self.found
    }

    /// The whole table to change, which no other checker may share.
    pub(crate) fn owned_mut(&mut self) -> &mut HashMap<K, V> {
        assert!(self.settled.is_none(), "the table is shared");
        &mut self.found
    }

    pub(crate) fn into_owned(self) -> HashMap<K, V> {
        assert!(self.settled.is_none(), "the table is shared");
        self.found
    }

    /// Makes every fact read-only, for checkers to share.
    pub(crate) fn settle(&mut self) {
        assert!(self.settled.is_none(), "the table is shared");
        self.settled = Some(Arc::new(std::mem::take(&mut self.found)));
    }

    /// The settled facts, with nothing found yet.
    pub(crate) fn share(&self) -> Self {
        Self {
            settled: self.settled.clone(),
            found: HashMap::default(),
        }
    }

    /// Owns the facts again, once no other checker shares them.
    pub(crate) fn unsettle(&mut self) {
        if let Some(settled) = self.settled.take() {
            let settled = Arc::into_inner(settled).expect("no other checker shares the table");
            let found = std::mem::replace(&mut self.found, settled);
            self.found.extend(found);
        }
    }

    /// What this checker found, leaving only the settled facts.
    pub(crate) fn take_found(&mut self) -> HashMap<K, V> {
        std::mem::take(&mut self.found)
    }

    /// Moves what this checker found to `facts` and keeps the room for more.
    pub(crate) fn drain_found(&mut self, facts: &mut Vec<(K, V)>) {
        let oversized = is_oversized(self.found.capacity(), self.found.len());
        facts.extend(self.found.drain());
        if oversized {
            self.found = HashMap::default();
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Table<K, V> {
    /// The entry to change. This checker changes its own copy of a settled
    /// fact.
    pub(crate) fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        self.copy_settled(&key);
        self.found.entry(key)
    }

    pub(crate) fn get_mut<Q: Eq + Hash + ToOwned<Owned = K> + ?Sized>(
        &mut self,
        key: &Q,
    ) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        self.copy_settled(key);
        self.found.get_mut(key)
    }

    fn copy_settled<Q: Eq + Hash + ToOwned<Owned = K> + ?Sized>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
    {
        if let Some(value) = self.settled.as_ref().and_then(|settled| settled.get(key)) {
            if !self.found.contains_key(key) {
                self.found.insert(key.to_owned(), value.clone());
            }
        }
    }
}

impl<K, V, Q> std::ops::Index<&Q> for Table<K, V>
where
    K: Eq + Hash + Borrow<Q>,
    Q: Eq + Hash + ?Sized,
{
    type Output = V;

    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("the table has no such entry")
    }
}

/// Every fact once, where a checker's own findings replace settled ones.
pub(crate) struct Iter<'a, K, V> {
    table: &'a Table<K, V>,
    found: std::collections::hash_map::Iter<'a, K, V>,
    settled: Option<std::collections::hash_map::Iter<'a, K, V>>,
}

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            table: self.table,
            found: self.found.clone(),
            settled: self.settled.clone(),
        }
    }
}

impl<'a, K: Eq + Hash, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        self.found.next().or_else(|| {
            self.settled
                .as_mut()?
                .find(|(key, _)| !self.table.found.contains_key(key))
        })
    }
}

impl<'a, K: Eq + Hash, V> IntoIterator for &'a Table<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// A table of keys alone.
pub(crate) struct Set<K> {
    settled: Option<Arc<HashSet<K>>>,
    found: HashSet<K>,
}

impl<K> Default for Set<K> {
    fn default() -> Self {
        Self {
            settled: None,
            found: HashSet::default(),
        }
    }
}

impl<K: Eq + Hash> Set<K> {
    pub(crate) fn contains<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.found.contains(key) || self.is_settled(key)
    }

    fn is_settled<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.settled
            .as_ref()
            .is_some_and(|settled| settled.contains(key))
    }

    /// Whether the key is new to this checker.
    pub(crate) fn insert(&mut self, key: K) -> bool {
        !self.is_settled(&key) && self.found.insert(key)
    }

    /// Takes back a key this checker added.
    pub(crate) fn remove(&mut self, key: &K) -> bool {
        debug_assert!(!self.is_settled(key), "a settled fact cannot be removed");
        self.found.remove(key)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &K> + Clone {
        let settled = self.settled.iter().flat_map(|settled| settled.iter());
        self.found.iter().chain(settled)
    }

    pub(crate) fn len(&self) -> usize {
        self.found.len() + self.settled.as_ref().map_or(0, |settled| settled.len())
    }

    /// The whole set, which no other checker may share.
    pub(crate) fn owned(&self) -> &HashSet<K> {
        assert!(self.settled.is_none(), "the set is shared");
        &self.found
    }

    pub(crate) fn into_owned(self) -> HashSet<K> {
        assert!(self.settled.is_none(), "the set is shared");
        self.found
    }

    /// Makes every key read-only, for checkers to share.
    pub(crate) fn settle(&mut self) {
        assert!(self.settled.is_none(), "the set is shared");
        self.settled = Some(Arc::new(std::mem::take(&mut self.found)));
    }

    /// The settled keys, with nothing found yet.
    pub(crate) fn share(&self) -> Self {
        Self {
            settled: self.settled.clone(),
            found: HashSet::default(),
        }
    }

    /// Owns the keys again, once no other checker shares them.
    pub(crate) fn unsettle(&mut self) {
        if let Some(settled) = self.settled.take() {
            let settled = Arc::into_inner(settled).expect("no other checker shares the set");
            let found = std::mem::replace(&mut self.found, settled);
            self.found.extend(found);
        }
    }

    /// What this checker found, leaving only the settled keys.
    pub(crate) fn take_found(&mut self) -> HashSet<K> {
        std::mem::take(&mut self.found)
    }

    /// Moves what this checker found to `facts` and keeps the room for more.
    pub(crate) fn drain_found(&mut self, facts: &mut Vec<K>) {
        let oversized = is_oversized(self.found.capacity(), self.found.len());
        facts.extend(self.found.drain());
        if oversized {
            self.found = HashSet::default();
        }
    }
}

impl<K: Eq + Hash> Extend<K> for Set<K> {
    fn extend<I: IntoIterator<Item = K>>(&mut self, keys: I) {
        for key in keys {
            self.insert(key);
        }
    }
}

/// A list that checkers only add to.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Log<T> {
    settled: Option<Arc<Vec<T>>>,
    found: Vec<T>,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl<T> From<Vec<T>> for Log<T> {
    fn from(found: Vec<T>) -> Self {
        Self {
            settled: None,
            found,
        }
    }
}

impl<T> Log<T> {
    fn settled(&self) -> &[T] {
        self.settled.as_ref().map_or(&[], |settled| settled)
    }

    pub(crate) fn push(&mut self, value: T) {
        self.found.push(value);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> + Clone {
        self.settled().iter().chain(&self.found)
    }

    pub(crate) fn len(&self) -> usize {
        self.settled().len() + self.found.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Takes back what this checker added after the list had `len` values.
    pub(crate) fn truncate(&mut self, len: usize) {
        let settled = self.settled().len();
        debug_assert!(len >= settled, "a settled fact cannot be removed");
        self.found.truncate(len.saturating_sub(settled));
    }

    /// The whole list, which no other checker may share.
    pub(crate) fn owned(&self) -> &Vec<T> {
        assert!(self.settled.is_none(), "the list is shared");
        &self.found
    }

    /// The whole list to change, which no other checker may share.
    pub(crate) fn owned_mut(&mut self) -> &mut Vec<T> {
        assert!(self.settled.is_none(), "the list is shared");
        &mut self.found
    }

    pub(crate) fn into_owned(self) -> Vec<T> {
        assert!(self.settled.is_none(), "the list is shared");
        self.found
    }

    /// Makes every value read-only, for checkers to share.
    pub(crate) fn settle(&mut self) {
        assert!(self.settled.is_none(), "the list is shared");
        self.settled = Some(Arc::new(std::mem::take(&mut self.found)));
    }

    /// The settled values, with nothing found yet.
    pub(crate) fn share(&self) -> Self {
        Self {
            settled: self.settled.clone(),
            found: Vec::new(),
        }
    }

    /// Owns the values again, once no other checker shares them.
    pub(crate) fn unsettle(&mut self) {
        if let Some(settled) = self.settled.take() {
            let mut settled = Arc::into_inner(settled).expect("no other checker shares the list");
            settled.append(&mut self.found);
            self.found = settled;
        }
    }

    /// Moves what this checker found to `values`, leaving the settled ones.
    pub(crate) fn drain_found(&mut self, values: &mut Vec<T>) {
        values.append(&mut self.found);
    }
}

impl<T: PartialEq> Log<T> {
    pub(crate) fn contains(&self, value: &T) -> bool {
        self.settled().contains(value) || self.found.contains(value)
    }
}

impl<T> Extend<T> for Log<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, values: I) {
        self.found.extend(values);
    }
}

/// Facts that only their one owner changes. Checkers that share them read them.
pub(crate) struct Fixed<T>(Arc<T>);

impl<T: Default> Default for Fixed<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T> From<T> for Fixed<T> {
    fn from(facts: T) -> Self {
        Self(Arc::new(facts))
    }
}

impl<T> Fixed<T> {
    pub(crate) fn share(&self) -> Self {
        Self(self.0.clone())
    }

    pub(crate) fn into_owned(self) -> T {
        Arc::into_inner(self.0).expect("the facts are shared")
    }
}

impl<T> std::ops::Deref for Fixed<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Fixed<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::get_mut(&mut self.0).expect("the facts are shared")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checker_sees_settled_facts_and_only_its_own_findings() {
        let mut table = Table::<String, Vec<u8>>::default();
        table.insert("a".into(), vec![1]);
        table.insert("b".into(), vec![2]);
        table.settle();
        let (mut one, mut two) = (table.share(), table.share());
        one.entry("a".into()).or_default().push(9);
        one.insert("c".into(), vec![3]);
        two.get_mut("b").unwrap().push(8);

        assert_eq!(one.get("a"), Some(&vec![1, 9]));
        assert_eq!(two.get("a"), Some(&vec![1]));
        assert_eq!((one.len(), two.len()), (3, 2));
        assert!(one.contains_key("c") && !two.contains_key("c"));
        let mut seen = one
            .iter()
            .map(|(k, v)| (k.as_str(), v.len()))
            .collect::<Vec<_>>();
        seen.sort_unstable();
        assert_eq!(seen, [("a", 2), ("b", 1), ("c", 1)]);

        let found = (one.take_found(), two.take_found());
        assert_eq!(one.get("a"), Some(&vec![1]), "only settled facts remain");
        drop((one, two));
        table.unsettle();
        table.owned_mut().extend(found.0);
        table.owned_mut().extend(found.1);
        assert_eq!(table.owned().len(), 3);
        assert_eq!(table.owned()["b"], [2, 8]);
    }

    #[test]
    fn a_log_keeps_settled_values_first() {
        let mut log = Log::from(vec![1, 2]);
        log.settle();
        let mut shared = log.share();
        shared.extend([3, 4]);
        shared.truncate(3);
        assert_eq!(shared.iter().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert!(shared.contains(&1) && !shared.contains(&4));
        let mut found = Vec::new();
        shared.drain_found(&mut found);
        assert_eq!((found, shared.len()), (vec![3], 2));
        drop(shared);
        log.unsettle();
        assert_eq!(log.into_owned(), [1, 2]);
    }

    #[test]
    fn a_set_tells_whether_a_key_is_new() {
        let mut set = Set::default();
        assert!(set.insert(1) && !set.insert(1));
        set.settle();
        let mut shared = set.share();
        assert!(!shared.insert(1) && shared.insert(2));
        assert!(shared.remove(&2) && !shared.contains(&2));
    }
}

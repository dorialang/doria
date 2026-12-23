//! A map whose copies share every part neither copy has changed.
//!
//! Flow analyses keep one state per program point, and neighboring states
//! differ in a few entries. Copying, comparing and joining those states must
//! cost what changed between them, never the number of entries they hold.

use std::hash::{BuildHasher, Hash};
use std::sync::Arc;

use crate::collections::FastBuildHasher;

const BITS: u32 = 4;
const WIDTH: usize = 1 << BITS;

#[derive(Debug, Clone)]
enum Node<K, V> {
    /// Entries whose keys share one hash; more than one only on a collision.
    Leaf(u64, Vec<(K, V)>),
    Branch([Option<Arc<Node<K, V>>>; WIDTH]),
}

type Child<K, V> = Option<Arc<Node<K, V>>>;

/// The tree's shape depends only on the keys present: a leaf sits at the
/// shallowest depth that separates its hash from the others.
#[derive(Debug, Clone)]
pub(crate) struct SharedMap<K, V> {
    root: Child<K, V>,
}

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> Self {
        Self { root: None }
    }
}

fn slot(hash: u64, depth: u32) -> usize {
    ((hash >> (depth * BITS)) as usize) & (WIDTH - 1)
}

fn same<K, V>(left: &Child<K, V>, right: &Child<K, V>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        _ => false,
    }
}

impl<K: Clone + Eq + Hash, V: Clone> SharedMap<K, V> {
    fn hash(key: &K) -> u64 {
        FastBuildHasher::default().hash_one(key)
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        find(&self.root, Self::hash(key), 0, key)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        let hash = Self::hash(&key);
        insert(&mut self.root, hash, 0, key, value);
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let hash = Self::hash(key);
        // Leaving a shared path untouched keeps later comparisons cheap.
        find(&self.root, hash, 0, key)?;
        remove(&mut self.root, hash, 0, key)
    }

    /// Entries both maps hold, combined by `join`. `join` must return its
    /// argument unchanged when both sides are equal, so shared parts are kept
    /// without being visited.
    pub(crate) fn intersect_with(&self, other: &Self, join: &impl Fn(&V, &V) -> Option<V>) -> Self
    where
        V: PartialEq,
    {
        Self {
            root: intersect(&self.root, &other.root, 0, join),
        }
    }
}

fn find<'a, K: Eq, V>(
    mut node: &'a Child<K, V>,
    hash: u64,
    mut depth: u32,
    key: &K,
) -> Option<&'a V> {
    loop {
        match node.as_deref()? {
            Node::Leaf(present, entries) => {
                return (*present == hash)
                    .then(|| entries.iter().find(|(candidate, _)| candidate == key))
                    .flatten()
                    .map(|(_, value)| value);
            }
            Node::Branch(children) => {
                node = &children[slot(hash, depth)];
                depth += 1;
            }
        }
    }
}

fn insert<K: Clone + Eq, V: Clone>(
    node: &mut Child<K, V>,
    hash: u64,
    depth: u32,
    key: K,
    value: V,
) {
    let Some(shared) = node else {
        *node = Some(Arc::new(Node::Leaf(hash, vec![(key, value)])));
        return;
    };
    if let Node::Leaf(present, _) = &**shared {
        if *present != hash {
            // Push the existing leaf one level down and try again there.
            let mut children: [Child<K, V>; WIDTH] = Default::default();
            children[slot(*present, depth)] = Some(shared.clone());
            *shared = Arc::new(Node::Branch(children));
        }
    }
    match Arc::make_mut(shared) {
        Node::Leaf(_, entries) => {
            match entries.iter_mut().find(|(candidate, _)| *candidate == key) {
                Some((_, existing)) => *existing = value,
                None => entries.push((key, value)),
            }
        }
        Node::Branch(children) => insert(
            &mut children[slot(hash, depth)],
            hash,
            depth + 1,
            key,
            value,
        ),
    }
}

/// Removes a key `find` reported present.
fn remove<K: Clone + Eq, V: Clone>(
    node: &mut Child<K, V>,
    hash: u64,
    depth: u32,
    key: &K,
) -> Option<V> {
    let shared = node.as_mut()?;
    let (removed, replacement) = match Arc::make_mut(shared) {
        Node::Leaf(_, entries) => {
            let index = entries.iter().position(|(candidate, _)| candidate == key)?;
            let (_, value) = entries.swap_remove(index);
            (value, entries.is_empty().then_some(None))
        }
        Node::Branch(children) => {
            let value = remove(&mut children[slot(hash, depth)], hash, depth + 1, key)?;
            (value, collapsed(children))
        }
    };
    if let Some(replacement) = replacement {
        *node = replacement;
    }
    Some(removed)
}

/// What a branch becomes when at most one leaf is left under it.
fn collapsed<K, V>(children: &[Child<K, V>; WIDTH]) -> Option<Child<K, V>> {
    let mut present = children.iter().flatten();
    match (present.next(), present.next()) {
        (None, _) => Some(None),
        (Some(only), None) if matches!(**only, Node::Leaf(..)) => Some(Some(only.clone())),
        _ => None,
    }
}

fn intersect<K: Clone + Eq, V: Clone + PartialEq>(
    left: &Child<K, V>,
    right: &Child<K, V>,
    depth: u32,
    join: &impl Fn(&V, &V) -> Option<V>,
) -> Child<K, V> {
    if same(left, right) {
        return left.clone();
    }
    let (Some(first), Some(second)) = (left, right) else {
        return None;
    };
    match (&**first, &**second) {
        (Node::Branch(ours), Node::Branch(theirs)) => {
            let children: [Child<K, V>; WIDTH] = std::array::from_fn(|index| {
                intersect(&ours[index], &theirs[index], depth + 1, join)
            });
            if children.iter().zip(ours).all(|(new, old)| same(new, old)) {
                return left.clone();
            }
            collapsed(&children).unwrap_or_else(|| Some(Arc::new(Node::Branch(children))))
        }
        (Node::Leaf(hash, entries), _) => {
            let kept = entries
                .iter()
                .filter_map(|(key, value)| {
                    Some((key.clone(), join(value, find(right, *hash, depth, key)?)?))
                })
                .collect::<Vec<_>>();
            if kept == *entries {
                return left.clone();
            }
            (!kept.is_empty()).then(|| Arc::new(Node::Leaf(*hash, kept)))
        }
        (Node::Branch(_), Node::Leaf(hash, entries)) => {
            let kept = entries
                .iter()
                .filter_map(|(key, value)| {
                    Some((key.clone(), join(find(left, *hash, depth, key)?, value)?))
                })
                .collect::<Vec<_>>();
            (!kept.is_empty()).then(|| Arc::new(Node::Leaf(*hash, kept)))
        }
    }
}

fn equal<K: Eq, V: PartialEq>(left: &Child<K, V>, right: &Child<K, V>) -> bool {
    if same(left, right) {
        return true;
    }
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    match (&**left, &**right) {
        (Node::Leaf(first, ours), Node::Leaf(second, theirs)) => {
            first == second
                && ours.len() == theirs.len()
                && ours.iter().all(|entry| theirs.contains(entry))
        }
        (Node::Branch(ours), Node::Branch(theirs)) => ours
            .iter()
            .zip(theirs)
            .all(|(left, right)| equal(left, right)),
        _ => false,
    }
}

impl<K: Eq, V: PartialEq> PartialEq for SharedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        equal(&self.root, &other.root)
    }
}

impl<K: Eq, V: Eq> Eq for SharedMap<K, V> {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn agrees_with_an_ordinary_map_through_edits_copies_and_joins() {
        let mut seed = 7u64;
        let mut next = move |bound: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % bound
        };
        let join = |left: &u64, right: &u64| (left == right).then_some(*left);
        let mut states = vec![(SharedMap::default(), BTreeMap::new())];
        for _ in 0..20_000 {
            let (mut shared, mut plain) = states[next(states.len() as u64) as usize].clone();
            let (key, value) = (next(300), next(4));
            match next(4) {
                0 => assert_eq!(shared.remove(&key), plain.remove(&key)),
                1 => {
                    let (other, expected) = &states[next(states.len() as u64) as usize];
                    let joined = shared.intersect_with(other, &join);
                    plain.retain(|key, value| expected.get(key) == Some(value));
                    assert_eq!(shared == joined, plain.len() == size(&shared));
                    shared = joined;
                }
                _ => {
                    shared.insert(key, value);
                    plain.insert(key, value);
                }
            }
            assert_eq!(size(&shared), plain.len());
            assert!(plain
                .iter()
                .all(|(key, value)| shared.get(key) == Some(value)));
            let mut rebuilt = SharedMap::default();
            for (key, value) in plain.iter().rev() {
                rebuilt.insert(*key, *value);
            }
            assert!(rebuilt == shared);
            if states.len() < 40 {
                states.push((shared, plain));
            } else {
                states[next(40) as usize] = (shared, plain);
            }
        }
    }

    fn size(map: &SharedMap<u64, u64>) -> usize {
        fn count(node: &Child<u64, u64>) -> usize {
            match node.as_deref() {
                None => 0,
                Some(Node::Leaf(_, entries)) => entries.len(),
                Some(Node::Branch(children)) => children.iter().map(count).sum(),
            }
        }
        count(&map.root)
    }
}

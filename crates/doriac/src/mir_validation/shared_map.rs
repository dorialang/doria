//! A map whose copies share everything they have not changed.
//!
//! A proof copies what storage holds at every branch and call, and one step
//! changes a few entries. Entries stand in a tree by the hash of their key,
//! and equal contents always form the same tree. A copy costs one reference
//! count, and a join or a comparison visits only the parts that differ.

use crate::collections::FastHasher;
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Bits of a hash that choose the child of a branch.
const BITS: u32 = 4;

/// What a join needs to know about one entry.
pub(super) trait SharedEntry: Clone + PartialEq {
    /// Whether joining the entry with itself across a back edge leaves it as
    /// it is.
    fn is_settled(&self) -> bool;

    /// Whether joining the entry into nothing gives the entry itself.
    fn is_plain(&self) -> bool;

    /// Whether both are one copy, so that nothing inside needs comparing.
    fn is_same(&self, other: &Self) -> bool;
}

/// The two summaries are found when first asked for and forgotten when the
/// node changes.
struct Node<K, V> {
    slots: Slots<K, V>,
    count: usize,
    settled: Cell<Option<bool>>,
    plain: Cell<Option<bool>>,
}

enum Slots<K, V> {
    /// The entries of one hash.
    Leaf(u64, Vec<(K, V)>),
    /// The children that hold something, in order, and which ones they are.
    /// There are entries of at least two hashes below a branch.
    Branch(u16, Vec<Rc<Node<K, V>>>),
}

impl<K: Clone, V: Clone> Clone for Node<K, V> {
    fn clone(&self) -> Self {
        Self {
            slots: match &self.slots {
                Slots::Leaf(hash, entries) => Slots::Leaf(*hash, entries.clone()),
                Slots::Branch(taken, nodes) => Slots::Branch(*taken, nodes.clone()),
            },
            count: self.count,
            settled: self.settled.clone(),
            plain: self.plain.clone(),
        }
    }
}

pub(super) struct SharedMap<K, V> {
    root: Option<Rc<Node<K, V>>>,
}

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> Self {
        Self { root: None }
    }
}

impl<K, V> Clone for SharedMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
        }
    }
}

impl<K: std::fmt::Debug, V: std::fmt::Debug> std::fmt::Debug for SharedMap<K, V> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

/// The child bit of `hash` below `depth` branches.
fn bit(hash: u64, depth: u32) -> u16 {
    1 << (hash << (depth * BITS) >> (u64::BITS - BITS))
}

/// Where the child of `bit` stands among those `taken`.
fn slot(taken: u16, bit: u16) -> usize {
    (taken & (bit - 1)).count_ones() as usize
}

fn hash_of(key: &impl Hash) -> u64 {
    let mut hasher = FastHasher::default();
    key.hash(&mut hasher);
    hasher.finish()
}

impl<K, V> SharedMap<K, V> {
    pub(super) fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |root| root.count)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub(super) fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            pending: self.root.iter().collect(),
            entries: [].iter(),
        }
    }
}

impl<K: Hash + Eq + Clone, V: SharedEntry> SharedMap<K, V> {
    pub(super) fn get(&self, key: &K) -> Option<&V> {
        Node::find(self.root.as_ref()?, hash_of(key), key)
    }

    pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        // A key that is missing must not unshare the way to it.
        self.get(key)?;
        self.root
            .as_mut()
            .map(|root| Node::entry(root, hash_of(key), key, 0, None))
    }

    /// The entry of `key`, which is `V::default()` if there was none.
    pub(super) fn entry(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        let hash = hash_of(&key);
        let missing = self.get(&key).is_none().then(V::default);
        let root = self
            .root
            .get_or_insert_with(|| Node::leaf(hash, Vec::new()));
        Node::entry(root, hash, &key, 0, missing)
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&K) -> bool) {
        if let Some(root) = self.root.take() {
            self.root = Node::retained(&root, &keep);
        }
    }

    /// Joins `other` into this map and reports whether that adds anything.
    /// `join` gives the joined entry of a key both hold, or nothing when it
    /// stays as it is. `import` joins an entry into nothing. What ends up
    /// equal to its part of `other` is shared with it, so joining a successor
    /// of `other` later visits only what changed since.
    pub(super) fn join(
        &mut self,
        other: &Self,
        cyclic: bool,
        join: impl Fn(&V, &V) -> Option<V>,
        import: impl Fn(&V) -> V,
    ) -> bool {
        let Some(incoming) = &other.root else {
            return false;
        };
        let rules = Rules {
            cyclic,
            changed: Cell::new(false),
            join,
            import,
        };
        let joined = match &self.root {
            Some(root) => rules.nodes(root, incoming, 0),
            None => Some(rules.imported(incoming)),
        };
        if joined.is_some() {
            self.root = joined;
        }
        rules.changed.get()
    }

    /// Takes over the parts of `other` that hold the same as this map does,
    /// so that a later join recognizes them without comparing.
    pub(super) fn share_equal(&mut self, other: &Self) {
        if let (Some(root), Some(other)) = (&self.root, &other.root) {
            if let Some(shared) = Node::sharing(root, other) {
                self.root = Some(shared);
            }
        }
    }
}

impl<K: Eq, V: PartialEq> PartialEq for SharedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        fn same<K: Eq, V: PartialEq>(node: &Rc<Node<K, V>>, other: &Rc<Node<K, V>>) -> bool {
            Rc::ptr_eq(node, other)
                || node.count == other.count
                    && match (&node.slots, &other.slots) {
                        (Slots::Leaf(hash, entries), Slots::Leaf(other, others)) => {
                            hash == other && entries.iter().all(|entry| others.contains(entry))
                        }
                        (Slots::Branch(taken, nodes), Slots::Branch(other, others)) => {
                            taken == other
                                && nodes
                                    .iter()
                                    .zip(others)
                                    .all(|(node, other)| same(node, other))
                        }
                        _ => false,
                    }
        }
        match (&self.root, &other.root) {
            (Some(root), Some(other)) => same(root, other),
            (root, other) => root.is_none() && other.is_none(),
        }
    }
}

impl<K: Eq, V: Eq> Eq for SharedMap<K, V> {}

type Link<K, V> = Rc<Node<K, V>>;

impl<K, V> Node<K, V> {
    fn new(slots: Slots<K, V>) -> Rc<Self> {
        let count = match &slots {
            Slots::Leaf(_, entries) => entries.len(),
            Slots::Branch(_, nodes) => nodes.iter().map(|node| node.count).sum(),
        };
        Rc::new(Self {
            slots,
            count,
            settled: Cell::new(None),
            plain: Cell::new(None),
        })
    }

    fn leaf(hash: u64, entries: Vec<(K, V)>) -> Rc<Self> {
        Self::new(Slots::Leaf(hash, entries))
    }

    /// The children of this node, as a branch below `depth` others.
    fn children(self: &Rc<Self>, depth: u32) -> (u16, &[Rc<Self>]) {
        match &self.slots {
            Slots::Leaf(hash, _) => (bit(*hash, depth), std::slice::from_ref(self)),
            Slots::Branch(taken, nodes) => (*taken, nodes),
        }
    }
}

impl<K: Eq + Clone, V: SharedEntry> Node<K, V> {
    fn is_settled(&self) -> bool {
        self.summary(&self.settled, V::is_settled, Self::is_settled)
    }

    fn is_plain(&self) -> bool {
        self.summary(&self.plain, V::is_plain, Self::is_plain)
    }

    fn summary(
        &self,
        known: &Cell<Option<bool>>,
        entry: impl Fn(&V) -> bool,
        node: impl Fn(&Self) -> bool,
    ) -> bool {
        known.get().unwrap_or_else(|| {
            let found = match &self.slots {
                Slots::Leaf(_, entries) => entries.iter().all(|(_, value)| entry(value)),
                Slots::Branch(_, nodes) => nodes.iter().all(|child| node(child)),
            };
            known.set(Some(found));
            found
        })
    }

    /// The entry of `key`, which is `missing` if there is none.
    fn entry<'a>(
        node: &'a mut Rc<Self>,
        hash: u64,
        key: &K,
        depth: u32,
        missing: Option<V>,
    ) -> &'a mut V {
        if matches!(node.slots, Slots::Leaf(own, _) if own != hash) {
            let (taken, children) = node.children(depth);
            *node = Self::new(Slots::Branch(taken, children.to_vec()));
        }
        let node = Rc::make_mut(node);
        node.settled.set(None);
        node.plain.set(None);
        node.count += usize::from(missing.is_some());
        match &mut node.slots {
            Slots::Leaf(_, entries) => {
                if let Some(value) = missing {
                    entries.push((key.clone(), value));
                }
                let entry = entries.iter_mut().find(|(own, _)| own == key);
                &mut entry.expect("the entry was found or added").1
            }
            Slots::Branch(taken, nodes) => {
                let bit = bit(hash, depth);
                let slot = slot(*taken, bit);
                if *taken & bit == 0 {
                    *taken |= bit;
                    nodes.insert(slot, Self::leaf(hash, Vec::new()));
                }
                Self::entry(&mut nodes[slot], hash, key, depth + 1, missing)
            }
        }
    }

    fn find<'a>(mut node: &'a Rc<Self>, hash: u64, key: &K) -> Option<&'a V> {
        let mut depth = 0;
        loop {
            match &node.slots {
                Slots::Leaf(own, entries) => {
                    let mut entries = entries.iter().filter(|_| *own == hash);
                    return entries.find(|(own, _)| own == key).map(|(_, value)| value);
                }
                Slots::Branch(taken, nodes) => {
                    let bit = bit(hash, depth);
                    if taken & bit == 0 {
                        return None;
                    }
                    node = &nodes[slot(*taken, bit)];
                    depth += 1;
                }
            }
        }
    }

    fn retained(node: &Rc<Self>, keep: &impl Fn(&K) -> bool) -> Option<Rc<Self>> {
        match &node.slots {
            Slots::Leaf(hash, entries) => {
                let kept = entries.iter().filter(|(key, _)| keep(key)).count();
                if kept == entries.len() {
                    return Some(Rc::clone(node));
                }
                (kept > 0).then(|| {
                    let entries = entries.iter().filter(|(key, _)| keep(key));
                    Self::leaf(*hash, entries.cloned().collect())
                })
            }
            Slots::Branch(taken, nodes) => {
                let mut left = 0;
                let mut kept = Vec::new();
                for (bit, child) in bits(*taken).zip(nodes) {
                    if let Some(child) = Self::retained(child, keep) {
                        left |= bit;
                        kept.push(child);
                    }
                }
                if left == *taken
                    && kept
                        .iter()
                        .zip(nodes)
                        .all(|(kept, node)| Rc::ptr_eq(kept, node))
                {
                    return Some(Rc::clone(node));
                }
                match kept.as_slice() {
                    [] => None,
                    [only] if matches!(only.slots, Slots::Leaf(..)) => kept.pop(),
                    _ => Some(Self::new(Slots::Branch(left, kept))),
                }
            }
        }
    }

    /// `node` with the parts of `other` that equal its own, or nothing when
    /// there are none it does not share already.
    fn sharing(node: &Rc<Self>, other: &Rc<Self>) -> Option<Rc<Self>> {
        if Rc::ptr_eq(node, other) {
            return None;
        }
        match (&node.slots, &other.slots) {
            (Slots::Leaf(..), Slots::Leaf(..)) => {
                let same = SharedMap {
                    root: Some(Rc::clone(node)),
                } == SharedMap {
                    root: Some(Rc::clone(other)),
                };
                same.then(|| Rc::clone(other))
            }
            (Slots::Branch(taken, nodes), Slots::Branch(others, other_nodes)) => {
                let mut shared = None::<Vec<Rc<Self>>>;
                for (index, bit) in bits(*taken).enumerate() {
                    if others & bit == 0 {
                        continue;
                    }
                    if let Some(child) =
                        Self::sharing(&nodes[index], &other_nodes[slot(*others, bit)])
                    {
                        shared.get_or_insert_with(|| nodes.clone())[index] = child;
                    }
                }
                let current = shared.as_ref().unwrap_or(nodes);
                if taken == others
                    && current
                        .iter()
                        .zip(other_nodes)
                        .all(|(node, other)| Rc::ptr_eq(node, other))
                {
                    return Some(Rc::clone(other));
                }
                shared.map(|nodes| Self::new(Slots::Branch(*taken, nodes)))
            }
            _ => None,
        }
    }
}

/// The set bits of `taken`, lowest first.
fn bits(taken: u16) -> impl Iterator<Item = u16> {
    (0..u16::BITS)
        .map(|index| 1 << index)
        .filter(move |bit| taken & bit != 0)
}

struct Rules<J, I> {
    cyclic: bool,
    /// Whether the join has added anything.
    changed: Cell<bool>,
    join: J,
    import: I,
}

impl<J, I> Rules<J, I> {
    /// What `node` becomes, or nothing when it stays as it is.
    fn nodes<K, V>(&self, node: &Link<K, V>, other: &Link<K, V>, depth: u32) -> Option<Link<K, V>>
    where
        K: Eq + Clone,
        V: SharedEntry,
        J: Fn(&V, &V) -> Option<V>,
        I: Fn(&V) -> V,
    {
        if Rc::ptr_eq(node, other) && (!self.cyclic || node.is_settled()) {
            return None;
        }
        if let (Slots::Leaf(hash, entries), Slots::Leaf(incoming, others)) =
            (&node.slots, &other.slots)
        {
            if hash == incoming {
                let mut joined = None::<Vec<(K, V)>>;
                for (key, theirs) in others {
                    let Some(index) = entries.iter().position(|(own, _)| own == key) else {
                        self.changed.set(true);
                        joined
                            .get_or_insert_with(|| entries.clone())
                            .push((key.clone(), (self.import)(theirs)));
                        continue;
                    };
                    let own = &entries[index].1;
                    let mut value = (self.join)(own, theirs);
                    self.changed.set(self.changed.get() || value.is_some());
                    if !own.is_same(theirs) && value.as_ref().unwrap_or(own) == theirs {
                        value = Some(theirs.clone());
                    }
                    if let Some(value) = value {
                        joined.get_or_insert_with(|| entries.clone())[index].1 = value;
                    }
                }
                let current = joined.as_ref().unwrap_or(entries);
                let shared = current.len() == others.len()
                    && others.iter().all(|(key, theirs)| {
                        let mut entries = current.iter();
                        entries.any(|(own, value)| own == key && value.is_same(theirs))
                    });
                return if shared {
                    Some(Rc::clone(other))
                } else {
                    joined.map(|entries| Node::leaf(*hash, entries))
                };
            }
        }
        let (taken, nodes) = node.children(depth);
        let (incoming, theirs) = other.children(depth);
        let mut joined = None::<Vec<Link<K, V>>>;
        let mut now = taken;
        for (bit, other) in bits(incoming).zip(theirs) {
            let at = slot(now, bit);
            let child = if now & bit == 0 {
                Some(self.imported(other))
            } else {
                self.nodes(&nodes[slot(taken, bit)], other, depth + 1)
            };
            let Some(child) = child else { continue };
            let joined = joined.get_or_insert_with(|| nodes.to_vec());
            if now & bit == 0 {
                now |= bit;
                joined.insert(at, child);
            } else {
                joined[at] = child;
            }
        }
        let mut pairs = joined.as_deref().unwrap_or(nodes).iter().zip(theirs);
        if now == incoming && pairs.all(|(node, other)| Rc::ptr_eq(node, other)) {
            return Some(Rc::clone(other));
        }
        joined.map(|nodes| Node::new(Slots::Branch(now, nodes)))
    }

    fn imported<K, V>(&self, node: &Link<K, V>) -> Link<K, V>
    where
        K: Eq + Clone,
        V: SharedEntry,
        I: Fn(&V) -> V,
    {
        self.changed.set(true);
        if !self.cyclic && node.is_plain() {
            return Rc::clone(node);
        }
        Node::new(match &node.slots {
            Slots::Leaf(hash, entries) => {
                let entries = entries.iter();
                let entries = entries.map(|(key, value)| (key.clone(), (self.import)(value)));
                Slots::Leaf(*hash, entries.collect())
            }
            Slots::Branch(taken, nodes) => Slots::Branch(
                *taken,
                nodes.iter().map(|node| self.imported(node)).collect(),
            ),
        })
    }
}

pub(super) struct Iter<'a, K, V> {
    pending: Vec<&'a Link<K, V>>,
    entries: std::slice::Iter<'a, (K, V)>,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((key, value)) = self.entries.next() {
                return Some((key, value));
            }
            match &self.pending.pop()?.slots {
                Slots::Leaf(_, entries) => self.entries = entries.iter(),
                Slots::Branch(_, nodes) => self.pending.extend(nodes),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Keys that share a hash, or its first bits, with many others.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Key(u64);

    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            state.write_u64(self.0 / 3);
        }
    }

    /// A set of facts, as bits. The highest one marks an unsettled entry.
    impl SharedEntry for u8 {
        fn is_settled(&self) -> bool {
            *self < 128
        }

        fn is_plain(&self) -> bool {
            *self != 0
        }

        fn is_same(&self, other: &Self) -> bool {
            self == other
        }
    }

    type Model = BTreeMap<Key, u8>;

    fn assert_same(map: &SharedMap<Key, u8>, model: &Model) {
        let found = map.iter().map(|(key, value)| (*key, *value));
        assert_eq!(found.collect::<Model>(), *model);
        assert_eq!(map.len(), model.len());
        assert_eq!(map.is_empty(), model.is_empty());
        for key in (0..400).map(Key) {
            assert_eq!(map.get(&key), model.get(&key));
        }
        // The same contents form the same tree, however they came about.
        let mut fresh = SharedMap::default();
        for (key, value) in model.iter().rev() {
            *fresh.entry(*key) = *value;
        }
        assert!(fresh == *map);
        if let Some(key) = model.keys().next() {
            *fresh.entry(*key) ^= 1;
            assert!(fresh != *map);
        }
    }

    #[test]
    fn a_shared_map_holds_what_an_ordinary_map_would() {
        let mut state = 7_u64;
        let mut random = |limit: u64| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) % limit
        };
        let mut copies = vec![(SharedMap::<Key, u8>::default(), Model::new()); 4];
        for step in 0..3_000 {
            let own = random(4) as usize;
            let other = random(4) as usize;
            let (incoming, incoming_model) = copies[other].clone();
            let (map, model) = &mut copies[own];
            match random(8) {
                0..=3 => {
                    let (key, value) = (Key(random(400)), 1 << random(7));
                    *map.entry(key) |= value;
                    *model.entry(key).or_default() |= value;
                }
                4 => {
                    let key = Key(random(400));
                    let found = map.get_mut(&key).map(|value| {
                        *value |= 1;
                        *value
                    });
                    let expected = model.get_mut(&key).map(|value| {
                        *value |= 1;
                        *value
                    });
                    assert_eq!(found, expected);
                }
                5 if step % 5 == 0 => {
                    let left = random(4);
                    map.retain(|key| key.0 % 4 != left);
                    model.retain(|key, _| key.0 % 4 != left);
                }
                5 | 6 => {
                    let before = model.clone();
                    for (key, value) in &incoming_model {
                        *model.entry(*key).or_default() |= value;
                    }
                    let changed = map.join(
                        &incoming,
                        step % 2 == 0,
                        |own, other| (own | other != *own).then_some(own | other),
                        |value| *value,
                    );
                    assert_eq!(changed, *model != before);
                }
                _ => map.share_equal(&incoming),
            }
            if step % 20 == 0 {
                copies
                    .iter()
                    .for_each(|(map, model)| assert_same(map, model));
            }
        }
    }

    #[test]
    fn a_join_asks_only_about_what_differs() {
        let mut map = SharedMap::<Key, u8>::default();
        for key in 0..300 {
            *map.entry(Key(3 * key)) = 1;
        }
        let asked = Cell::new(0);
        let join = |map: &mut SharedMap<Key, u8>, other: &SharedMap<Key, u8>, cyclic| {
            asked.set(0);
            let join = |own: &u8, other: &u8| {
                asked.set(asked.get() + 1);
                (own | other != *own).then_some(own | other)
            };
            let changed = map.join(other, cyclic, join, |value| *value);
            (changed, asked.get())
        };
        let mut other = map.clone();
        assert_eq!(join(&mut map, &other, true), (false, 0));
        *other.entry(Key(30)) = 3;
        let (changed, visited) = join(&mut map, &other, true);
        assert!(changed && visited < 10, "{visited}");
        // An entry that a loop can still change is joined with itself.
        *map.entry(Key(60)) = 129;
        let other = map.clone();
        assert_eq!(join(&mut map, &other, false), (false, 0));
        let (changed, visited) = join(&mut map, &other, true);
        assert!(!changed && (1..10).contains(&visited), "{visited}");
        // A rebuilt part that holds the same is shared again.
        *map.entry(Key(90)) = 1;
        let mut joined = map.clone();
        assert!(map == other);
        assert!(!Rc::ptr_eq(
            map.root.as_ref().unwrap(),
            other.root.as_ref().unwrap()
        ));
        map.share_equal(&other);
        assert!(Rc::ptr_eq(
            map.root.as_ref().unwrap(),
            other.root.as_ref().unwrap()
        ));
        // A join shares it too, and so finds a later copy by itself.
        assert!(!join(&mut joined, &other, false).0);
        assert!(Rc::ptr_eq(
            joined.root.as_ref().unwrap(),
            other.root.as_ref().unwrap()
        ));
    }
}

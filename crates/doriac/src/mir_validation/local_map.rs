//! One entry for each local of a function, for proofs that keep a copy of
//! their state at every block.
//!
//! A block changes a handful of locals. Copies share everything they have not
//! changed, so a copy costs one reference count, and a join or a comparison
//! visits only the parts that differ. A scan visits only locals that hold
//! something. The work of a proof then follows what a function does instead of
//! its blocks times its locals.

use crate::collections::HashSet;
use crate::mir;
use std::cell::Cell;
use std::rc::Rc;

/// Entries of a leaf and children of a branch.
const WIDTH: usize = 8;

/// What a proof knows about one local.
pub(super) trait LocalEntry: Clone + PartialEq {
    /// Whether joining an idle entry into another one adds nothing to it.
    const IDLE_ADDS_NOTHING: bool = true;

    /// Whether the entry holds nothing: a scan of what locals hold can pass it.
    fn is_idle(&self, local: usize) -> bool;

    /// Whether joining the entry with itself leaves it as it is.
    fn is_settled(&self) -> bool {
        true
    }

    /// Whether joining the entry into an idle one gives the entry itself.
    fn is_plain(&self) -> bool {
        Self::IDLE_ADDS_NOTHING
    }
}

enum Slots<T> {
    Entries(Vec<Rc<T>>),
    Nodes(Vec<Rc<Node<T>>>),
}

impl<T> Clone for Slots<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Entries(entries) => Self::Entries(entries.clone()),
            Self::Nodes(nodes) => Self::Nodes(nodes.clone()),
        }
    }
}

/// A run of locals. The summaries are found when first asked for and
/// forgotten when the node changes.
pub(super) struct Node<T> {
    slots: Slots<T>,
    idle: Cell<Option<bool>>,
    settled: Cell<Option<bool>>,
    plain: Cell<Option<bool>>,
}

impl<T> Clone for Node<T> {
    fn clone(&self) -> Self {
        Self::new(self.slots.clone())
    }
}

impl<T> Node<T> {
    fn new(slots: Slots<T>) -> Self {
        Self {
            slots,
            idle: Cell::new(None),
            settled: Cell::new(None),
            plain: Cell::new(None),
        }
    }
}

impl<T: LocalEntry> Node<T> {
    /// Whether every local from `base` on in this node is idle.
    fn is_idle(&self, base: usize, span: usize) -> bool {
        summary(&self.idle, || match &self.slots {
            Slots::Entries(entries) => entries
                .iter()
                .enumerate()
                .all(|(index, entry)| entry.is_idle(base + index)),
            Slots::Nodes(nodes) => nodes
                .iter()
                .enumerate()
                .all(|(index, node)| node.is_idle(base + index * (span / WIDTH), span / WIDTH)),
        })
    }

    fn is_settled(&self) -> bool {
        summary(&self.settled, || match &self.slots {
            Slots::Entries(entries) => entries.iter().all(|entry| entry.is_settled()),
            Slots::Nodes(nodes) => nodes.iter().all(|node| node.is_settled()),
        })
    }

    fn is_plain(&self) -> bool {
        summary(&self.plain, || match &self.slots {
            Slots::Entries(entries) => entries.iter().all(|entry| entry.is_plain()),
            Slots::Nodes(nodes) => nodes.iter().all(|node| node.is_plain()),
        })
    }
}

fn summary(cell: &Cell<Option<bool>>, find: impl FnOnce() -> bool) -> bool {
    cell.get().unwrap_or_else(|| {
        let found = find();
        cell.set(Some(found));
        found
    })
}

pub(super) struct LocalMap<T> {
    root: Rc<Node<T>>,
    /// The locals the root has room for.
    span: usize,
}

impl<T> Clone for LocalMap<T> {
    fn clone(&self) -> Self {
        Self {
            root: Rc::clone(&self.root),
            span: self.span,
        }
    }
}

impl<T: LocalEntry> LocalMap<T> {
    /// `count` locals that start with the same entry.
    pub(super) fn new(count: usize, entry: T) -> Self {
        let entry = Rc::new(entry);
        (0..count).map(|_| Rc::clone(&entry)).collect()
    }

    /// The locals that hold something, in order.
    pub(super) fn active(&self) -> Active<'_, T> {
        Active {
            pending: vec![(&self.root, 0, self.span)],
            entries: None,
        }
    }

    /// Replaces the entry of `local` with `entry` unless it is that already.
    pub(super) fn set(&mut self, local: usize, entry: T) {
        if self[local] != entry {
            self[local] = entry;
        }
    }

    /// Joins `other` into this map. `join` gives the joined entry of one
    /// local, or nothing when the entry stays as it is. It is not asked about
    /// a run of locals for which `skip` holds, nor about an idle run that
    /// becomes its part of `other`. What ends up equal to its part
    /// of `other` is shared with it, so joining a successor of `other` later
    /// visits only what changed since. Reports whether any entry changed.
    pub(super) fn join(
        &mut self,
        other: &Self,
        skip: impl Fn(Run<'_, T>, Run<'_, T>) -> bool,
        mut join: impl FnMut(usize, &T, &T) -> Option<T>,
    ) -> bool {
        debug_assert_eq!(self.span, other.span);
        let changed = Cell::new(false);
        let mut join = |local, own: &Rc<T>, other: &Rc<T>| {
            let joined = join(local, own, other);
            changed.set(changed.get() || joined.is_some());
            if joined.as_ref().unwrap_or(own) == &**other {
                return (!Rc::ptr_eq(own, other)).then(|| Rc::clone(other));
            }
            joined.map(Rc::new)
        };
        let filled = |own: Run<'_, T>, other: Run<'_, T>| {
            let filled = own.is_idle() && other.is_plain();
            changed.set(changed.get() || filled && !other.is_idle());
            filled
        };
        let rules = (&skip, &filled);
        if let Some(root) = join_nodes(&self.root, &other.root, 0, self.span, rules, &mut join) {
            self.root = root;
        }
        changed.get()
    }

    /// [`Self::join`] for entries that a join with themselves leaves as they
    /// are.
    pub(super) fn join_settled(
        &mut self,
        other: &Self,
        join: impl FnMut(usize, &T, &T) -> Option<T>,
    ) -> bool {
        self.join(
            other,
            |own, other| {
                own.is_same(&other) || other.is_idle() && (T::IDLE_ADDS_NOTHING || own.is_idle())
            },
            join,
        )
    }

    /// The run of locals `at` names.
    pub(super) fn run(&self, at: Position) -> Run<'_, T> {
        let mut node = &self.root;
        let mut span = self.span;
        while span > at.span {
            span /= WIDTH;
            let slot = at.base / span % WIDTH;
            match &node.slots {
                Slots::Nodes(nodes) => node = &nodes[slot],
                Slots::Entries(entries) => {
                    return Run {
                        part: Part::Entry(&entries[slot]),
                        at,
                    }
                }
            }
        }
        Run {
            part: Part::Node(node),
            at,
        }
    }

    #[cfg(test)]
    pub(super) fn shares(&self, other: &Self, local: usize) -> bool {
        std::ptr::eq(&self[local], &other[local])
    }
}

/// Where a run of locals stands in a map. It names the same locals in every
/// map of one function.
#[derive(Clone, Copy)]
pub(super) struct Position {
    base: usize,
    span: usize,
}

/// One local, or neighbouring locals, that a join can skip together.
pub(super) struct Run<'a, T> {
    part: Part<'a, T>,
    pub(super) at: Position,
}

enum Part<'a, T> {
    Entry(&'a Rc<T>),
    Node(&'a Rc<Node<T>>),
}

impl<T: LocalEntry> Run<'_, T> {
    pub(super) fn is_same(&self, other: &Self) -> bool {
        match (&self.part, &other.part) {
            (Part::Entry(entry), Part::Entry(other)) => Rc::ptr_eq(entry, other),
            (Part::Node(node), Part::Node(other)) => Rc::ptr_eq(node, other),
            _ => false,
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        match self.part {
            Part::Entry(entry) => entry.is_idle(self.at.base),
            Part::Node(node) => node.is_idle(self.at.base, self.at.span),
        }
    }

    pub(super) fn is_settled(&self) -> bool {
        match self.part {
            Part::Entry(entry) => entry.is_settled(),
            Part::Node(node) => node.is_settled(),
        }
    }

    fn is_plain(&self) -> bool {
        match self.part {
            Part::Entry(entry) => entry.is_plain(),
            Part::Node(node) => node.is_plain(),
        }
    }
}

/// What `node` becomes, or nothing when it stays as it is. The first rule
/// tells which runs stay, and the second which become those of `other`.
fn join_nodes<T: LocalEntry>(
    node: &Rc<Node<T>>,
    other: &Rc<Node<T>>,
    base: usize,
    span: usize,
    rules: (
        &impl Fn(Run<'_, T>, Run<'_, T>) -> bool,
        &impl Fn(Run<'_, T>, Run<'_, T>) -> bool,
    ),
    join: &mut impl FnMut(usize, &Rc<T>, &Rc<T>) -> Option<Rc<T>>,
) -> Option<Rc<Node<T>>> {
    let (skip, filled) = rules;
    let at = Position { base, span };
    let run = |node| Run {
        part: Part::Node(node),
        at,
    };
    if skip(run(node), run(other)) {
        return None;
    }
    if filled(run(node), run(other)) {
        return Some(Rc::clone(other));
    }
    let slots = match (&node.slots, &other.slots) {
        (Slots::Entries(entries), Slots::Entries(others)) => {
            let joined = joined(entries, others, |index, entry, other| {
                let at = Position {
                    base: base + index,
                    span: 1,
                };
                let run = |entry| Run {
                    part: Part::Entry(entry),
                    at,
                };
                if skip(run(entry), run(other)) {
                    return None;
                }
                if filled(run(entry), run(other)) {
                    return Some(Rc::clone(other));
                }
                join(at.base, entry, other)
            })?;
            joined.map(Slots::Entries)
        }
        (Slots::Nodes(nodes), Slots::Nodes(others)) => {
            let span = span / WIDTH;
            let joined = joined(nodes, others, |index, node, other| {
                join_nodes(node, other, base + index * span, span, rules, join)
            })?;
            joined.map(Slots::Nodes)
        }
        _ => unreachable!("maps of one function have one shape"),
    };
    Some(slots.map_or_else(|| Rc::clone(other), |slots| Rc::new(Node::new(slots))))
}

/// `slots` with what `join` gives for each, or nothing when it gives nothing.
/// The inner value is missing when every slot is then the one of `others`.
fn joined<S>(
    slots: &[Rc<S>],
    others: &[Rc<S>],
    mut join: impl FnMut(usize, &Rc<S>, &Rc<S>) -> Option<Rc<S>>,
) -> Option<Option<Vec<Rc<S>>>> {
    let mut changed = None::<Vec<Rc<S>>>;
    for (index, (slot, other)) in slots.iter().zip(others).enumerate() {
        if let Some(joined) = join(index, slot, other) {
            changed.get_or_insert_with(|| slots.to_vec())[index] = joined;
        }
    }
    let mut pairs = changed.as_deref().unwrap_or(slots).iter().zip(others);
    if pairs.all(|(slot, other)| Rc::ptr_eq(slot, other)) {
        return Some(None);
    }
    changed.map(Some)
}

/// The locals of a map that hold something.
pub(super) struct Active<'a, T> {
    pending: Vec<(&'a Rc<Node<T>>, usize, usize)>,
    entries: Option<(std::slice::Iter<'a, Rc<T>>, usize)>,
}

impl<'a, T: LocalEntry> Iterator for Active<'a, T> {
    type Item = (usize, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((entries, local)) = &mut self.entries {
                for entry in entries {
                    let index = *local;
                    *local += 1;
                    if !entry.is_idle(index) {
                        return Some((index, entry));
                    }
                }
                self.entries = None;
            }
            let (node, base, span) = self.pending.pop()?;
            if node.is_idle(base, span) {
                continue;
            }
            match &node.slots {
                Slots::Entries(entries) => self.entries = Some((entries.iter(), base)),
                Slots::Nodes(nodes) => {
                    let span = span / WIDTH;
                    self.pending.extend(
                        nodes
                            .iter()
                            .enumerate()
                            .rev()
                            .map(|(index, node)| (node, base + index * span, span)),
                    );
                }
            }
        }
    }
}

impl<T> FromIterator<Rc<T>> for LocalMap<T> {
    fn from_iter<I: IntoIterator<Item = Rc<T>>>(entries: I) -> Self {
        fn level<S, T>(slots: Vec<S>, node: impl Fn(Vec<S>) -> Slots<T>) -> Vec<Rc<Node<T>>> {
            let mut slots = slots.into_iter().peekable();
            let mut nodes = Vec::new();
            while slots.peek().is_some() || nodes.is_empty() {
                nodes.push(Rc::new(Node::new(node(
                    slots.by_ref().take(WIDTH).collect(),
                ))));
            }
            nodes
        }
        let mut span = WIDTH;
        let mut nodes = level(entries.into_iter().collect(), Slots::Entries);
        while nodes.len() > 1 {
            nodes = level(nodes, Slots::Nodes);
            span *= WIDTH;
        }
        Self {
            root: nodes.pop().expect("a map has a root"),
            span,
        }
    }
}

impl<T> FromIterator<T> for LocalMap<T> {
    fn from_iter<I: IntoIterator<Item = T>>(entries: I) -> Self {
        entries.into_iter().map(Rc::new).collect()
    }
}

impl<T> std::ops::Index<usize> for LocalMap<T> {
    type Output = T;

    fn index(&self, local: usize) -> &T {
        let mut node = &self.root;
        let mut span = self.span;
        loop {
            match &node.slots {
                Slots::Entries(entries) => return &entries[local % WIDTH],
                Slots::Nodes(nodes) => {
                    span /= WIDTH;
                    node = &nodes[local / span % WIDTH];
                }
            }
        }
    }
}

impl<T: Clone> std::ops::IndexMut<usize> for LocalMap<T> {
    fn index_mut(&mut self, local: usize) -> &mut T {
        let mut node = &mut self.root;
        let mut span = self.span;
        loop {
            let changed = Rc::make_mut(node);
            changed.idle.set(None);
            changed.settled.set(None);
            changed.plain.set(None);
            match &mut changed.slots {
                Slots::Entries(entries) => return Rc::make_mut(&mut entries[local % WIDTH]),
                Slots::Nodes(nodes) => {
                    span /= WIDTH;
                    node = &mut nodes[local / span % WIDTH];
                }
            }
        }
    }
}

impl<T: LocalEntry> PartialEq for LocalMap<T> {
    fn eq(&self, other: &Self) -> bool {
        fn same<T: PartialEq>(node: &Rc<Node<T>>, other: &Rc<Node<T>>) -> bool {
            Rc::ptr_eq(node, other)
                || match (&node.slots, &other.slots) {
                    (Slots::Entries(entries), Slots::Entries(others)) => {
                        entries.len() == others.len()
                            && entries
                                .iter()
                                .zip(others)
                                .all(|(entry, other)| Rc::ptr_eq(entry, other) || entry == other)
                    }
                    (Slots::Nodes(nodes), Slots::Nodes(others)) => {
                        nodes.len() == others.len()
                            && nodes
                                .iter()
                                .zip(others)
                                .all(|(node, other)| same(node, other))
                    }
                    _ => false,
                }
        }
        self.span == other.span && same(&self.root, &other.root)
    }
}

impl<T: LocalEntry + Eq> Eq for LocalMap<T> {}

/// The sets that proofs keep for a local start empty.
macro_rules! empty_set_entries {
    ($($item:ty),* $(,)?) => {$(
        impl $crate::mir_validation::local_map::LocalEntry for HashSet<$item> {
            fn is_idle(&self, _: usize) -> bool {
                self.is_empty()
            }
        }
    )*};
}
pub(super) use empty_set_entries;

impl<T: Clone + Eq + std::hash::Hash> LocalMap<HashSet<T>>
where
    HashSet<T>: LocalEntry,
{
    /// Adds what each local's set in `other` holds.
    pub(super) fn extend(&mut self, other: &Self) {
        self.join_settled(other, |_, own, other| {
            (!other.is_subset(own)).then(|| own.union(other).cloned().collect())
        });
    }
}

/// A set of locals.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct LocalSet(LocalMap<bool>);

impl LocalEntry for bool {
    fn is_idle(&self, _: usize) -> bool {
        !*self
    }
}

impl LocalSet {
    pub(super) fn new(count: usize, contains: impl Fn(usize) -> bool) -> Self {
        Self((0..count).map(contains).collect())
    }

    pub(super) fn contains(&self, local: &mir::LocalId) -> bool {
        self.0[local.0]
    }

    pub(super) fn insert(&mut self, local: mir::LocalId) {
        self.0.set(local.0, true);
    }

    pub(super) fn remove(&mut self, local: &mir::LocalId) {
        self.0.set(local.0, false);
    }

    /// Adds the locals of `other`, and tells whether that added any.
    pub(super) fn extend(&mut self, other: &Self) -> bool {
        self.0
            .join_settled(&other.0, |_, own, other| (*other && !*own).then_some(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Even numbers join with themselves unchanged. An odd number gains one.
    impl LocalEntry for u32 {
        fn is_idle(&self, _: usize) -> bool {
            *self == 0
        }

        fn is_settled(&self) -> bool {
            self.is_multiple_of(2)
        }

        fn is_plain(&self) -> bool {
            self.is_settled()
        }
    }

    fn joined(left: u32, right: u32) -> u32 {
        let greatest = left.max(right);
        greatest + greatest % 2
    }

    fn entries(map: &LocalMap<u32>, count: usize) -> Vec<u32> {
        (0..count).map(|local| map[local]).collect()
    }

    /// Every operation agrees with the same one on plain vectors.
    #[test]
    fn a_map_acts_as_a_vector_of_entries() {
        let mut seed = 0x9e37_79b9_u64;
        let mut random = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % limit
        };
        for count in [0, 1, 7, 8, 9, 63, 64, 65, 520] {
            let mut maps = vec![LocalMap::new(count, 0_u32)];
            let mut vectors = vec![vec![0_u32; count]];
            for _ in 0..400 {
                let at = random(maps.len());
                match random(4) {
                    0 if maps.len() < 6 => {
                        maps.push(maps[at].clone());
                        vectors.push(vectors[at].clone());
                    }
                    1 | 2 if count > 0 => {
                        let (local, value) = (random(count), random(5) as u32);
                        if random(2) == 0 {
                            maps[at][local] = value;
                        } else {
                            maps[at].set(local, value);
                        }
                        vectors[at][local] = value;
                    }
                    _ => {
                        let from = random(maps.len());
                        let (other, others) = (maps[from].clone(), vectors[from].clone());
                        let before = vectors[at].clone();
                        for (left, right) in vectors[at].iter_mut().zip(&others) {
                            *left = joined(*left, *right);
                        }
                        let changed = maps[at].join(
                            &other,
                            |left, right| {
                                left.is_settled() && (left.is_same(&right) || right.is_idle())
                            },
                            |local, left, right| {
                                assert_eq!((*left, *right), (before[local], others[local]));
                                Some(joined(*left, *right)).filter(|joined| joined != left)
                            },
                        );
                        assert_eq!(changed, vectors[at] != before);
                    }
                }
                assert_eq!(entries(&maps[at], count), vectors[at]);
                assert_eq!(
                    maps[at]
                        .active()
                        .map(|(local, value)| (local, *value))
                        .collect::<Vec<_>>(),
                    vectors[at]
                        .iter()
                        .copied()
                        .enumerate()
                        .filter(|(_, value)| *value != 0)
                        .collect::<Vec<_>>()
                );
                for (map, vector) in maps.iter().zip(&vectors) {
                    assert_eq!(maps[at] == *map, vectors[at] == *vector);
                }
            }
        }
    }

    #[test]
    fn a_join_shares_what_equals_the_other_map() {
        let greater = |_, left: &u32, right: &u32| (right > left).then_some(*right);
        let mut path = LocalMap::new(4_096, 0_u32);
        let mut meeting = path.clone();
        for local in 0..300 {
            path[local] = 2;
            meeting.join_settled(&path, greater);
        }
        assert!(meeting.shares(&path, 7));
        assert!(Rc::ptr_eq(&meeting.root, &path.root));

        // Each later path costs what it changed, however long it is.
        path[300] = 2;
        let mut visited = 0;
        assert!(meeting.join_settled(&path, |local, left, right| {
            visited += 1;
            greater(local, left, right)
        }));
        assert_eq!(visited, 0);
        path[7] = 4;
        assert!(meeting.join_settled(&path, |local, left, right| {
            visited += 1;
            greater(local, left, right)
        }));
        assert_eq!(visited, 1);

        // A map that lacks most of what the other one holds takes it whole.
        let mut start = LocalMap::new(4_096, 0_u32);
        start[7] = 6;
        assert!(start.join_settled(&path, |local, left, right| {
            visited += 1;
            greater(local, left, right)
        }));
        assert_eq!(visited, 2);
        assert_eq!((start[7], start[0], start[300], start[301]), (6, 2, 2, 0));

        // An equal entry of another origin is shared without a change.
        path[7] = 4;
        assert!(!meeting.shares(&path, 7));
        assert!(!meeting.join_settled(&path, greater));
        assert!(meeting.shares(&path, 7));
    }

    #[test]
    fn a_join_visits_only_what_differs() {
        let mut map = LocalMap::new(4_096, 0_u32);
        map[7] = 2;
        let mut copy = map.clone();
        copy[4_000] = 4;
        map[4_000] = 2;
        let mut visited = Vec::new();
        assert!(map.join(
            &copy,
            |left, right| left.is_same(&right),
            |local, left, right| {
                visited.push(local);
                (left != right).then_some(*right)
            },
        ));
        assert_eq!(visited, [4_000]);
        assert!(map == copy);
        assert!(map.shares(&copy, 7));
    }
}

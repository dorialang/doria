//! What the storage a flow can name holds.

use super::local_map::LocalEntry;
use super::{HashMap, Owner, Root, Shared, Value};

type Group = HashMap<Owner, Shared<Value>>;

/// Values by the storage that holds them, grouped by root. Two names can
/// denote the same storage only below one root, so every lookup and join
/// stays inside a group. Copies share a group until one of them changes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Stored(HashMap<Root, Shared<Group>>);

impl Stored {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn root_count(&self) -> usize {
        self.0.len()
    }

    pub(super) fn roots(&self) -> impl Iterator<Item = Root> + '_ {
        self.0.keys().copied()
    }

    /// Everything stored below one root.
    pub(super) fn below(&self, root: Root) -> impl Iterator<Item = (&Owner, &Shared<Value>)> {
        self.0.get(&root).into_iter().flat_map(|group| group.iter())
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Owner, &Shared<Value>)> {
        self.0.values().flat_map(|group| group.iter())
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Shared<Value>> {
        self.iter().map(|(_, value)| value)
    }

    /// The slot for `owner`, empty if nothing was stored there.
    pub(super) fn slot(&mut self, owner: Owner) -> &mut Shared<Value> {
        let group = self.0.entry(owner.root).or_default();
        group.entry(owner).or_default()
    }

    pub(super) fn insert(&mut self, owner: Owner, value: Shared<Value>) {
        let group = self.0.entry(owner.root).or_default();
        group.insert(owner, value);
    }

    /// Stores a value, together with what the same name already holds.
    pub(super) fn merge(&mut self, owner: Owner, value: Value) {
        let group = self.0.entry(owner.root).or_default();
        match group.entry(owner) {
            std::collections::hash_map::Entry::Occupied(mut stored) => {
                stored.get_mut().join(&value);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(value.into());
            }
        }
    }

    pub(super) fn retain_roots(&mut self, keep: impl Fn(Root) -> bool) {
        self.0.retain(|root, _| keep(*root));
    }

    /// The roots below which some value matches.
    pub(super) fn roots_where(&self, matches: impl Fn(&Value) -> bool) -> Vec<Root> {
        self.0
            .iter()
            .filter(|(_, group)| group.values().any(|value| matches(value)))
            .map(|(root, _)| *root)
            .collect()
    }

    pub(super) fn values_below_mut(
        &mut self,
        root: Root,
    ) -> impl Iterator<Item = &mut Shared<Value>> {
        self.0
            .get_mut(&root)
            .into_iter()
            .flat_map(|group| group.values_mut())
    }

    /// [`Stored::join`] without a back edge, for a flow that many records
    /// join in turn. A group the flow rebuilt with what an earlier visit
    /// recorded becomes that record's copy, so the next record that holds it
    /// recognizes it without comparing what is inside.
    pub(super) fn record(&mut self, flow: &mut Shared<Self>) -> bool {
        let Self(groups) = &**flow;
        let rebuilt = groups
            .iter()
            .filter_map(|(root, group)| {
                let recorded = self.0.get(root)?;
                (!recorded.same(group) && recorded == group).then(|| (*root, recorded.clone()))
            })
            .collect::<Vec<_>>();
        if !rebuilt.is_empty() {
            let Self(groups) = &mut **flow;
            groups.extend(rebuilt);
        }
        self.join(flow, false)
    }

    /// Adds everything `incoming` holds and reports whether that is new.
    /// Across a back edge, paths that a cycle lengthens are shortened.
    pub(super) fn join(&mut self, incoming: &Self, cyclic: bool) -> bool {
        let mut changed = false;
        for (root, incoming) in &incoming.0 {
            match self.0.entry(*root) {
                std::collections::hash_map::Entry::Occupied(mut group) => {
                    if cyclic || !holds(group.get(), incoming) {
                        changed |= join_group(group.get_mut(), incoming, cyclic);
                    }
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    changed = true;
                    if !cyclic && is_plain(incoming) {
                        slot.insert(incoming.clone());
                    } else {
                        join_group(slot.insert(Shared::default()), incoming, cyclic);
                    }
                }
            }
        }
        changed
    }
}

impl FromIterator<(Owner, Shared<Value>)> for Stored {
    fn from_iter<I: IntoIterator<Item = (Owner, Shared<Value>)>>(values: I) -> Self {
        let mut stored = Self::default();
        for (owner, value) in values {
            stored.insert(owner, value);
        }
        stored
    }
}

/// Whether joining `incoming` without a back edge adds nothing.
fn holds(group: &Shared<Group>, incoming: &Shared<Group>) -> bool {
    group.same(incoming)
        || incoming.iter().all(|(owner, value)| {
            group
                .get(owner)
                .is_some_and(|stored| stored.same(value) || stored.holds(value))
        })
}

/// Whether joining the group into nothing gives the group itself: no path
/// covers another, and no value has parts to combine.
fn is_plain(group: &Group) -> bool {
    group
        .iter()
        .all(|(owner, value)| !owner.opaque && value.is_settled())
}

fn join_group(destination: &mut Group, incoming: &Group, cyclic: bool) -> bool {
    let before = destination.len();
    let mut changed = false;
    // Only a shortened path covers others. There are few of them, so they are
    // looked up once instead of scanning everything stored for every field.
    let mut shortened: Option<Vec<Owner>> = None;
    for (field, value) in incoming {
        if let Some(stored) = destination.get_mut(field) {
            changed |= stored.join_on_cycle(value, cyclic);
            continue;
        }
        let mut field = field.clone();
        if cyclic {
            field.widen_on_cycle(destination.keys());
        }
        let shortened = shortened.get_or_insert_with(|| {
            let paths = destination.keys().filter(|path| path.opaque);
            paths.cloned().collect()
        });
        let field = field.summarized(shortened.iter());
        if field.opaque && !destination.contains_key(&field) {
            shortened.push(field.clone());
        }
        match destination.entry(field) {
            std::collections::hash_map::Entry::Occupied(mut stored) => {
                changed |= stored.get_mut().join_on_cycle(value, cyclic);
            }
            // One owner and one closure have nothing to combine with.
            std::collections::hash_map::Entry::Vacant(slot) if value.is_settled() => {
                slot.insert(value.clone());
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                changed |= slot.insert(Shared::default()).join_on_cycle(value, cyclic);
            }
        }
    }
    changed || destination.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::LocalId;

    #[test]
    fn a_flow_takes_over_the_equal_groups_a_record_holds() {
        let name = |local| Owner::new(Root::Local(0, Some(LocalId(local))));
        let holding = |locals: &[usize]| {
            let values = locals.iter().map(|local| {
                let owner = name(*local);
                (owner.clone(), Value::owner(owner.root).into())
            });
            Stored::from_iter(values)
        };
        let mut record = holding(&[0, 1]);
        let mut flow = Shared::from(holding(&[0, 2]));
        flow.slot(name(1)).join(&Value::owner(name(2).root));
        let kept = flow.clone();
        let mut expected = record.clone();
        expected.join(&flow, false);

        assert!(record.record(&mut flow));
        assert_eq!(record, expected);
        // The flow still holds what it did, and no copy of it has changed.
        assert_eq!(*flow, *kept);
        let Stored(flow_groups) = &*flow;
        for (local, shared) in [(0, true), (1, false), (2, true)] {
            let root = name(local).root;
            assert_eq!(record.0[&root].same(&flow_groups[&root]), shared);
        }
        assert!(!record.record(&mut flow));
        assert_eq!(record, expected);
    }
}

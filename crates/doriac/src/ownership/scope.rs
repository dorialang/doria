//! One lexical scope's bindings. Branches copy the scopes they start from, so
//! copies share every binding until one of them changes it.

use super::Binding;
use crate::collections::shared_table::SharedTable;
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub(super) struct Scope {
    bindings: SharedTable<Arc<str>, Arc<Binding>>,
    /// The positions of all bindings that depend on another place, in order.
    /// A binding that was changed stays until [`Self::settle`] looks at it.
    /// Most bindings depend on nothing, and the checks around every statement
    /// ask only about the others.
    dependent: Vec<usize>,
}

impl PartialEq for Scope {
    fn eq(&self, other: &Self) -> bool {
        self.bindings == other.bindings
    }
}

impl Eq for Scope {}

impl Scope {
    pub(super) fn insert(&mut self, name: String, binding: Binding) {
        let name = Arc::<str>::from(name);
        self.bindings.insert(name.clone(), Arc::new(binding));
        if let Some(position) = self.bindings.position(&*name) {
            self.note(position);
        }
    }

    /// `None` when this scope does not declare `name`.
    pub(super) fn get(&self, name: &str) -> Option<&Binding> {
        self.bindings.get(name).map(|binding| &**binding)
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.bindings.contains(name)
    }

    pub(super) fn get_mut(&mut self, name: &str) -> Option<&mut Binding> {
        self.bindings
            .position(name)
            .map(|position| self.at_mut(position))
    }

    fn at_mut(&mut self, position: usize) -> &mut Binding {
        self.note(position);
        Arc::make_mut(self.bindings.at_mut(position))
    }

    fn note(&mut self, position: usize) {
        if let Err(place) = self.dependent.binary_search(&position) {
            self.dependent.insert(place, position);
        }
    }

    /// Forgets the changed bindings that depend on nothing.
    fn settle(&mut self) {
        let bindings = &self.bindings;
        self.dependent
            .retain(|position| bindings.at(*position).1.is_dependent());
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &Binding)> {
        self.bindings
            .iter()
            .map(|(name, binding)| (&**name, &**binding))
    }

    pub(super) fn bindings(&self) -> impl Iterator<Item = &Binding> {
        self.iter().map(|(_, binding)| binding)
    }

    /// The bindings that borrow or hold something of another place, in the
    /// order of their declaration.
    pub(super) fn dependent(&self) -> impl Iterator<Item = (&str, &Binding)> {
        self.dependent
            .iter()
            .map(|position| self.bindings.at(*position))
            .filter(|(_, binding)| binding.is_dependent())
            .map(|(name, binding)| (&**name, &**binding))
    }

    /// The first binding `select` accepts, copied out of any sharing scope.
    pub(super) fn find_mut(
        &mut self,
        mut select: impl FnMut(&str, &Binding) -> bool,
    ) -> Option<&mut Binding> {
        let position = self
            .iter()
            .position(|(name, binding)| select(name, binding))?;
        Some(self.at_mut(position))
    }

    /// Changes only the dependent bindings `select` accepts.
    pub(super) fn update_dependent(
        &mut self,
        mut select: impl FnMut(&str, &Binding) -> bool,
        mut change: impl FnMut(&mut Binding),
    ) {
        self.settle();
        for index in 0..self.dependent.len() {
            let position = self.dependent[index];
            let (name, binding) = self.bindings.at(position);
            if select(name, binding) {
                change(Arc::make_mut(self.bindings.at_mut(position)));
            }
        }
    }

    /// Joins the bindings two branches both kept. A binding neither branch
    /// changed joins to itself and stays shared.
    pub(super) fn join(
        &mut self,
        left: &Self,
        right: &Self,
        mut join: impl FnMut(&mut Binding, &Binding, &Binding),
    ) {
        let mut changed = self
            .bindings
            .unshared(&left.bindings)
            .chain(self.bindings.unshared(&right.bindings))
            .collect::<Vec<_>>();
        changed.sort_unstable();
        changed.dedup();
        for position in changed {
            let (name, binding) = self.bindings.at(position);
            let (Some(first), Some(second)) =
                (left.bindings.get(&**name), right.bindings.get(&**name))
            else {
                continue;
            };
            if Arc::ptr_eq(binding, first) && Arc::ptr_eq(binding, second) {
                continue;
            }
            join(self.at_mut(position), first, second);
        }
    }
}

//! One lexical scope's bindings. Branches copy the scopes they start from, so
//! copies share every binding until one of them changes it.

use super::Binding;
use crate::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Scope(Arc<HashMap<Arc<str>, Option<Arc<Binding>>>>);

impl Scope {
    pub(super) fn insert(&mut self, name: String, binding: Binding) {
        Arc::make_mut(&mut self.0).insert(name.into(), Some(Arc::new(binding)));
    }

    /// `None` when this scope does not declare `name`.
    pub(super) fn get(&self, name: &str) -> Option<Option<&Binding>> {
        self.0.get(name).map(Option::as_deref)
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub(super) fn get_mut(&mut self, name: &str) -> Option<&mut Binding> {
        Arc::make_mut(&mut self.0)
            .get_mut(name)?
            .as_mut()
            .map(Arc::make_mut)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &Binding)> {
        self.0
            .iter()
            .filter_map(|(name, binding)| Some((&**name, binding.as_deref()?)))
    }

    pub(super) fn bindings(&self) -> impl Iterator<Item = &Binding> {
        self.iter().map(|(_, binding)| binding)
    }

    /// The first binding `select` accepts, copied out of any sharing scope.
    pub(super) fn find_mut(
        &mut self,
        mut select: impl FnMut(&str, &Binding) -> bool,
    ) -> Option<&mut Binding> {
        let name = self
            .0
            .iter()
            .find(|(name, binding)| {
                binding
                    .as_deref()
                    .is_some_and(|binding| select(name, binding))
            })
            .map(|(name, _)| name.clone())?;
        self.get_mut(&name)
    }

    /// Changes only the bindings `select` accepts.
    pub(super) fn update(
        &mut self,
        mut select: impl FnMut(&str, &Binding) -> bool,
        mut change: impl FnMut(&mut Binding),
    ) {
        let selected = self
            .iter()
            .filter(|(name, binding)| select(name, binding))
            .map(|(name, _)| Arc::<str>::from(name))
            .collect::<Vec<_>>();
        for name in selected {
            change(self.get_mut(&name).expect("selected binding"));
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
        let shared = |first: &Option<Arc<Binding>>, second: Option<&Option<Arc<Binding>>>| matches!((first, second), (Some(first), Some(Some(second))) if Arc::ptr_eq(first, second));
        if Arc::ptr_eq(&self.0, &left.0) && Arc::ptr_eq(&left.0, &right.0) {
            return;
        }
        let changed = self
            .0
            .iter()
            .filter(|(name, binding)| {
                binding.is_some()
                    && !(shared(binding, left.0.get(*name)) && shared(binding, right.0.get(*name)))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in changed {
            let (Some(Some(first)), Some(Some(second))) = (left.get(&name), right.get(&name))
            else {
                continue;
            };
            join(self.get_mut(&name).expect("joined binding"), first, second);
        }
    }
}

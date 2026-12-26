//! Facts the checks of callables hand to each other.
//!
//! Bodies that do not depend on each other are checked at the same time, each
//! by a checker of its own. Those checkers share the facts that were settled
//! before they started, and keep what they find to themselves until they are
//! joined. The summaries also record which callees an analysis read and which
//! it changed, so a body is analyzed again exactly when something it read has
//! changed.

use super::RetainedCallableInfo;
use crate::collections::{HashMap, HashSet};
use crate::source::Span;
use std::sync::Arc;

/// Facts by declaration: those settled for every checker, and over them the
/// ones this checker found.
pub(super) struct Layered<V> {
    settled: Arc<HashMap<Span, V>>,
    found: HashMap<Span, V>,
}

impl<V> Default for Layered<V> {
    fn default() -> Self {
        Self {
            settled: Arc::default(),
            found: HashMap::default(),
        }
    }
}

impl<V: Clone> Layered<V> {
    pub(super) fn get(&self, declaration: &Span) -> Option<&V> {
        self.found
            .get(declaration)
            .or_else(|| self.settled.get(declaration))
    }

    pub(super) fn insert(&mut self, declaration: Span, value: V) {
        self.found.insert(declaration, value);
    }

    /// Every fact, to change for the checkers that start from here on.
    pub(super) fn settled(&mut self) -> &mut HashMap<Span, V> {
        let settled = Arc::make_mut(&mut self.settled);
        settled.extend(self.found.drain());
        settled
    }

    /// The settled facts, with nothing found yet.
    pub(super) fn share(&self) -> Self {
        debug_assert!(self.found.is_empty(), "facts settle before they are shared");
        Self {
            settled: self.settled.clone(),
            found: HashMap::default(),
        }
    }

    /// What this checker found, leaving only the settled facts.
    pub(super) fn take_found(&mut self) -> HashMap<Span, V> {
        std::mem::take(&mut self.found)
    }
}

#[derive(Default)]
pub(super) struct Summaries {
    values: Layered<RetainedCallableInfo>,
    read: std::cell::RefCell<HashSet<Span>>,
    /// The values that writes since the last `take_changes` replaced.
    replaced: HashMap<Span, Option<RetainedCallableInfo>>,
}

impl Summaries {
    pub(super) fn get(&self, declaration: &Span) -> Option<&RetainedCallableInfo> {
        self.read.borrow_mut().insert(*declaration);
        self.values.get(declaration)
    }

    /// The caller's own summary, to add to.
    pub(super) fn update(&mut self, declaration: Span) -> &mut RetainedCallableInfo {
        let previous = self.values.get(&declaration).cloned();
        self.replaced
            .entry(declaration)
            .or_insert_with(|| previous.clone());
        self.values
            .found
            .entry(declaration)
            .or_insert_with(|| previous.unwrap_or_default())
    }

    pub(super) fn set(&mut self, declaration: Span, value: Option<RetainedCallableInfo>) {
        match value {
            Some(value) => self.values.settled().insert(declaration, value),
            None => self.values.settled().remove(&declaration),
        };
    }

    pub(super) fn remove(&mut self, declaration: &Span) -> Option<RetainedCallableInfo> {
        self.values.settled().remove(declaration)
    }

    pub(super) fn extend(&mut self, values: HashMap<Span, RetainedCallableInfo>) {
        self.values.settled().extend(values);
    }

    pub(super) fn values(&mut self) -> HashMap<Span, RetainedCallableInfo> {
        self.values.settled().clone()
    }

    pub(super) fn settle(&mut self) {
        self.values.settled();
    }

    pub(super) fn share(&self) -> Self {
        Self {
            values: self.values.share(),
            ..Self::default()
        }
    }

    pub(super) fn take_found(&mut self) -> HashMap<Span, RetainedCallableInfo> {
        self.values.take_found()
    }

    /// Settles what another checker found, and returns the declarations whose
    /// value now differs from the one readers saw.
    pub(super) fn join(&mut self, found: HashMap<Span, RetainedCallableInfo>) -> Vec<Span> {
        let settled = self.values.settled();
        let mut changes = Vec::new();
        for (declaration, value) in found {
            if settled.get(&declaration) != Some(&value) {
                settled.insert(declaration, value);
                changes.push(declaration);
            }
        }
        changes
    }

    pub(super) fn begin(&mut self) {
        self.read.get_mut().clear();
        self.replaced.clear();
    }

    pub(super) fn take_reads(&mut self) -> HashSet<Span> {
        std::mem::take(self.read.get_mut())
    }

    /// The summaries whose value now differs from the one readers saw.
    pub(super) fn take_changes(&mut self) -> Vec<Span> {
        std::mem::take(&mut self.replaced)
            .into_iter()
            .filter(|(declaration, previous)| self.values.get(declaration) != previous.as_ref())
            .map(|(declaration, _)| declaration)
            .collect()
    }
}

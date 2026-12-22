//! What callers learn from a callable's body. The table records which
//! summaries an analysis read and which it changed, so a body is analyzed
//! again exactly when something it read has changed.

use super::RetainedCallableInfo;
use crate::collections::{HashMap, HashSet};
use crate::source::Span;

#[derive(Default)]
pub(super) struct Summaries {
    values: HashMap<Span, RetainedCallableInfo>,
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
        self.replaced
            .entry(declaration)
            .or_insert_with(|| self.values.get(&declaration).cloned());
        self.values.entry(declaration).or_default()
    }

    pub(super) fn set(&mut self, declaration: Span, value: Option<RetainedCallableInfo>) {
        match value {
            Some(value) => self.values.insert(declaration, value),
            None => self.values.remove(&declaration),
        };
    }

    pub(super) fn remove(&mut self, declaration: &Span) -> Option<RetainedCallableInfo> {
        self.values.remove(declaration)
    }

    pub(super) fn extend(&mut self, values: HashMap<Span, RetainedCallableInfo>) {
        self.values.extend(values);
    }

    pub(super) fn values(&self) -> HashMap<Span, RetainedCallableInfo> {
        self.values.clone()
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

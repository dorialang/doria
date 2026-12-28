//! Cleanup facts produced while checking ownership, not by rescanning syntax.
//!
//! A binding and its owned value have different identities: a transfer can
//! empty a binding while a pending argument or return still owns that value.

use std::sync::Arc;

use crate::collections::{shared_table::SharedTable, HashMap, HashSet};

use crate::source::Span;
use crate::symbols::BindingId;
use crate::types::ResolvedType;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValueId(pub usize);

/// What a value stored in a collection becomes there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoredElement {
    Key,
    /// A set's element, which is its own key.
    Member,
    Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CollectionKey {
    Integer(i128),
    String(String),
    Bool(bool),
    Enum(crate::enums::EnumValue),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Expression(Span),
    Binding(BindingId),
    EnumPayload {
        scrutinee: Span,
        case: crate::enums::EnumCaseSource,
        field: usize,
    },
    CallbackReturn {
        callback: Span,
    },
    CollectionElement {
        collection: Span,
        key: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    pub owner: Span,
    pub source: Source,
    pub ty: ResolvedType,
    /// Values transferred into an aggregate or closure environment. Borrowed
    /// captures never enter this set.
    pub contents: HashSet<ValueId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    ScopeExit,
    StatementEnd,
    Replacement,
    CheckedError,
    SupersededReturn,
    EnvironmentRelease,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub owner: Span,
    pub site: Span,
    pub values: HashSet<ValueId>,
    pub cause: Cause,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Analysis {
    pub values: HashMap<ValueId, Value>,
    pub releases: Vec<Release>,
    pub value_flows: HashSet<(Span, Span)>,
    /// Value origins with their aggregate role intact. A Dictionary key drop
    /// must not inherit the origins of its stored values (or vice versa).
    pub source_flows: HashSet<(Source, Source)>,
    identities: HashMap<(Span, Source, ResolvedType), ValueId>,
    release_sites: HashMap<(Span, Span, Cause), usize>,
}

impl Analysis {
    pub fn acquire(
        &mut self,
        owner: Span,
        source: Source,
        ty: ResolvedType,
        contents: HashSet<ValueId>,
    ) -> ValueId {
        let key = (owner, source, ty.clone());
        if let Some(id) = self.identities.get(&key).copied() {
            self.values
                .get_mut(&id)
                .expect("registered cleanup value")
                .contents
                .extend(contents);
            return id;
        }
        let id = ValueId(self.values.len());
        self.values.insert(
            id,
            Value {
                owner,
                source,
                ty,
                contents,
            },
        );
        self.identities.insert(key, id);
        id
    }

    /// Adds what another analysis found. A value both know keeps one identity
    /// and holds the contents of both.
    pub(super) fn join(&mut self, other: Self) {
        let mut found = other.values.into_iter().collect::<Vec<_>>();
        found.sort_unstable_by_key(|(id, _)| id.0);
        let ids = found
            .iter()
            .map(|(id, value)| {
                let joined = self.acquire(
                    value.owner,
                    value.source,
                    value.ty.clone(),
                    HashSet::default(),
                );
                (*id, joined)
            })
            .collect::<HashMap<_, _>>();
        for (id, value) in found {
            self.values
                .get_mut(&ids[&id])
                .expect("registered cleanup value")
                .contents
                .extend(value.contents.iter().map(|content| ids[content]));
        }
        for release in other.releases {
            let values = release.values.iter().map(|value| ids[value]).collect();
            self.release(release.owner, release.site, values, release.cause);
        }
        self.value_flows.extend(other.value_flows);
        self.source_flows.extend(other.source_flows);
    }

    pub fn release(&mut self, owner: Span, site: Span, values: HashSet<ValueId>, cause: Cause) {
        if values.is_empty() {
            return;
        }
        let key = (owner, site, cause);
        if let Some(index) = self.release_sites.get(&key).copied() {
            self.releases[index].values.extend(values);
        } else {
            self.release_sites.insert(key, self.releases.len());
            self.releases.push(Release {
                owner,
                site,
                values,
                cause,
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    Binding(BindingId),
    Temporary(Span),
    PendingArgument { call: Span, index: usize },
    PendingCallee(Span),
    PendingReturn(Span),
    PendingYield(Span),
    PendingError(Span),
    CaughtError(Span),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    values: HashSet<ValueId>,
    borrows: Vec<super::ActiveBorrow>,
    depth: usize,
}

/// What ways out of a statement carry through its `finally`.
pub(super) struct Carried(Vec<(Slot, Entry)>);

impl Entry {
    fn new(values: HashSet<ValueId>, depth: usize) -> Self {
        Self {
            values,
            borrows: Vec::new(),
            depth,
        }
    }

    fn is_empty(&self) -> bool {
        self.values.is_empty() && self.borrows.is_empty()
    }

    /// Owns what either of two branches left here.
    fn join(&mut self, other: &Self) {
        self.values.extend(&other.values);
        for borrow in &other.borrows {
            if !self.borrows.contains(borrow) {
                self.borrows.push(borrow.clone());
            }
        }
        self.depth = self.depth.min(other.depth);
    }
}

/// The values each place of a body owns. A branch checks a copy, which shares
/// what the bindings own until it changes that.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// A binding that owns nothing any more keeps an empty entry.
    bindings: SharedTable<BindingId, Arc<Entry>>,
    /// The other places. Few of them own something at a time.
    slots: HashMap<Slot, Entry>,
}

impl PartialEq for State {
    fn eq(&self, other: &Self) -> bool {
        let owns_the_same = |first: &Self, second: &Self| {
            first.bindings.unshared(&second.bindings).all(|position| {
                let (binding, entry) = first.bindings.at(position);
                match second.bindings.get(binding) {
                    Some(other) => entry == other || entry.is_empty() && other.is_empty(),
                    None => entry.is_empty(),
                }
            })
        };
        self.slots == other.slots && owns_the_same(self, other) && owns_the_same(other, self)
    }
}

impl Eq for State {}

pub(super) struct CallableContext {
    owner: Option<Span>,
    exception_scopes: Vec<super::ExceptionScope>,
    yield_regions: Vec<(Span, usize)>,
    when_result_modes: Vec<super::UseMode>,
}

impl State {
    pub fn values(&self, slot: &Slot) -> HashSet<ValueId> {
        match slot {
            Slot::Binding(binding) => self.bindings.get(binding).map(|entry| &entry.values),
            slot => self.slots.get(slot).map(|entry| &entry.values),
        }
        .cloned()
        .unwrap_or_default()
    }

    pub fn take(&mut self, slot: &Slot) -> HashSet<ValueId> {
        if let Slot::Binding(binding) = slot {
            return match self.bindings.position(binding) {
                Some(position) => self.take_binding(position),
                None => HashSet::default(),
            };
        }
        self.slots
            .remove(slot)
            .map(|entry| entry.values)
            .unwrap_or_default()
    }

    fn take_binding(&mut self, position: usize) -> HashSet<ValueId> {
        let entry = self.bindings.at(position).1;
        if entry.is_empty() {
            return HashSet::default();
        }
        let emptied = Arc::new(Entry::new(HashSet::default(), entry.depth));
        std::mem::replace(self.bindings.at_mut(position), emptied)
            .values
            .clone()
    }

    pub fn put(&mut self, slot: Slot, values: HashSet<ValueId>, depth: usize) {
        if values.is_empty() {
            self.take(&slot);
        } else if let Slot::Binding(binding) = slot {
            self.bindings
                .insert(binding, Arc::new(Entry::new(values, depth)));
        } else {
            self.slots.insert(slot, Entry::new(values, depth));
        }
    }

    /// Adds borrows to what a place other than a binding owns.
    pub(super) fn put_borrows(
        &mut self,
        slot: Slot,
        borrows: Vec<super::ActiveBorrow>,
        depth: usize,
    ) {
        debug_assert!(!matches!(slot, Slot::Binding(_)));
        if borrows.is_empty() {
            return;
        }
        self.slots
            .entry(slot)
            .or_insert_with(|| Entry::new(HashSet::default(), depth))
            .borrows = borrows;
    }

    pub(super) fn take_borrows(&mut self, slot: &Slot) -> Vec<super::ActiveBorrow> {
        self.slots
            .get_mut(slot)
            .map(|entry| std::mem::take(&mut entry.borrows))
            .unwrap_or_default()
    }

    pub(super) fn borrows(&self) -> Vec<super::ActiveBorrow> {
        let mut borrows = self
            .slots
            .values()
            .flat_map(|entry| entry.borrows.iter().cloned())
            .collect::<Vec<_>>();
        borrows.sort_by_key(|borrow| borrow.span);
        borrows
    }

    fn borrows_outliving_depth(&self, depth: usize) -> Vec<super::ActiveBorrow> {
        let mut borrows = self
            .slots
            .values()
            .filter(|entry| entry.depth < depth)
            .flat_map(|entry| entry.borrows.iter().cloned())
            .collect::<Vec<_>>();
        borrows.sort_by_key(|borrow| borrow.span);
        borrows
    }

    pub fn merge_from(&mut self, left: &Self, right: &Self) {
        self.slots = left.slots.clone();
        for (slot, incoming) in &right.slots {
            self.slots
                .entry(*slot)
                .and_modify(|entry| entry.join(incoming))
                .or_insert_with(|| incoming.clone());
        }
        self.bindings = left.bindings.clone();
        for position in right.bindings.unshared(&left.bindings) {
            let (binding, incoming) = right.bindings.at(position);
            if incoming.is_empty() {
                continue;
            }
            let own = self
                .bindings
                .position(binding)
                .filter(|position| !self.bindings.at(*position).1.is_empty());
            match own {
                Some(own) if Arc::ptr_eq(self.bindings.at(own).1, incoming) => {}
                Some(own) => Arc::make_mut(self.bindings.at_mut(own)).join(incoming),
                None => self.bindings.insert(*binding, incoming.clone()),
            }
        }
    }

    pub fn drain_from_depth(&mut self, depth: usize) -> HashSet<ValueId> {
        let mut values = self.drain_bindings(|entry| entry.depth >= depth);
        values.extend(self.drain_matching(|_, entry| entry.depth >= depth));
        values
    }

    pub fn drain_for_exception(&mut self, handler_depth: usize) -> HashSet<ValueId> {
        let mut values = self.drain_bindings(|entry| entry.depth > handler_depth);
        values.extend(self.drain_matching(|slot, entry| {
            entry.depth > handler_depth
                || (handler_depth == 0
                    && matches!(slot, Slot::PendingReturn(_) | Slot::PendingError(_)))
        }));
        values
    }

    pub fn drain_temporaries(&mut self) -> HashSet<ValueId> {
        self.drain_temporaries_from_depth(0)
    }

    pub fn drain_temporaries_from_depth(&mut self, depth: usize) -> HashSet<ValueId> {
        self.drain_matching(|slot, entry| {
            matches!(slot, Slot::Temporary(_)) && entry.depth >= depth
        })
    }

    pub fn take_pending_returns(&mut self) -> HashSet<ValueId> {
        self.drain_matching(|slot, _| matches!(slot, Slot::PendingReturn(_)))
    }

    pub fn take_pending_errors(&mut self) -> HashSet<ValueId> {
        self.drain_matching(|slot, _| matches!(slot, Slot::PendingError(_)))
    }

    /// Takes the values that go on past a `finally`. Code in the block cannot
    /// reach them. A result that holds borrows stays, because those restrict
    /// what the block may do.
    pub(super) fn take_carried(&mut self) -> Carried {
        let mut carried = Vec::new();
        self.slots.retain(|slot, entry| {
            let goes_on = matches!(
                slot,
                Slot::PendingReturn(_) | Slot::PendingYield(_) | Slot::PendingError(_)
            ) && entry.borrows.is_empty();
            if goes_on {
                carried.push((*slot, entry.clone()));
            }
            !goes_on
        });
        Carried(carried)
    }

    pub(super) fn carry(&mut self, carried: &Carried) {
        for (slot, entry) in &carried.0 {
            self.slots
                .entry(*slot)
                .and_modify(|known| known.join(entry))
                .or_insert_with(|| entry.clone());
        }
    }

    fn drain_bindings(&mut self, mut predicate: impl FnMut(&Entry) -> bool) -> HashSet<ValueId> {
        let ended = self
            .bindings
            .iter()
            .enumerate()
            .filter(|(_, (_, entry))| !entry.is_empty() && predicate(entry))
            .map(|(position, _)| position)
            .collect::<Vec<_>>();
        ended
            .into_iter()
            .flat_map(|position| self.take_binding(position))
            .collect()
    }

    /// Takes the values of the places other than bindings that `predicate`
    /// accepts.
    fn drain_matching(
        &mut self,
        mut predicate: impl FnMut(&Slot, &Entry) -> bool,
    ) -> HashSet<ValueId> {
        let mut values = HashSet::default();
        self.slots.retain(|slot, entry| {
            if predicate(slot, entry) {
                values.extend(&entry.values);
                false
            } else {
                true
            }
        });
        values
    }
}

impl super::Checker<'_> {
    pub(super) fn cleanup_acquire_value(
        &mut self,
        source: Source,
        ty: ResolvedType,
        contents: HashSet<ValueId>,
    ) -> HashSet<ValueId> {
        let Some(owner) = self.cleanup_owner else {
            return HashSet::default();
        };
        if !super::resolved_type_is_move_type(&ty, &self.move_enum_names)
            && !super::resolved_type_requires_conservative_move(&ty)
        {
            return HashSet::default();
        }
        HashSet::from_iter([self.cleanup_analysis.acquire(owner, source, ty, contents)])
    }

    pub(super) fn cleanup_collection_roots(
        &self,
        expression: &crate::ast::Expr,
        scopes: &super::Scopes,
    ) -> HashSet<ValueId> {
        match super::ungroup_expr(expression) {
            crate::ast::Expr::Variable { name, .. } => scopes
                .get(name)
                .and_then(|binding| binding.canonical_id)
                .map(|binding| scopes.1.values(&Slot::Binding(binding)))
                .unwrap_or_default(),
            expression => scopes.1.values(&Slot::Temporary(expression.span())),
        }
    }

    pub(super) fn cleanup_begin_callable(&mut self, owner: Span) -> CallableContext {
        let context = CallableContext {
            owner: self.cleanup_owner.replace(owner),
            exception_scopes: std::mem::take(&mut self.exception_scopes),
            yield_regions: std::mem::take(&mut self.cleanup_yield_regions),
            when_result_modes: std::mem::take(&mut self.when_result_modes),
        };
        self.exception_scopes.push(super::ExceptionScope {
            lexical_depth: 0,
            exits: Vec::new(),
            places: HashMap::default(),
        });
        context
    }

    pub(super) fn cleanup_end_callable(
        &mut self,
        context: CallableContext,
        scopes: &mut super::Scopes,
        flow: &mut super::Flow,
        site: Span,
    ) {
        self.cleanup_finish_callable(scopes, flow, site);
        self.cleanup_owner = context.owner;
        self.exception_scopes = context.exception_scopes;
        self.cleanup_yield_regions = context.yield_regions;
        self.when_result_modes = context.when_result_modes;
    }

    pub(super) fn cleanup_release(&mut self, site: Span, values: HashSet<ValueId>, cause: Cause) {
        if let Some(owner) = self.cleanup_owner {
            self.cleanup_analysis.release(owner, site, values, cause);
        }
    }

    pub(super) fn cleanup_release_temporaries(&mut self, scopes: &mut super::Scopes, site: Span) {
        let values = scopes
            .1
            .drain_temporaries_from_depth(scopes.lexical_depth());
        self.cleanup_release(site, values, Cause::StatementEnd);
    }

    pub(super) fn cleanup_take_expr(
        &mut self,
        expression: &crate::ast::Expr,
        scopes: &mut super::Scopes,
    ) -> HashSet<ValueId> {
        scopes.1.take(&Slot::Temporary(expression.span()))
    }

    pub(super) fn cleanup_bind_result(
        &mut self,
        binding: BindingId,
        expression: &crate::ast::Expr,
        scopes: &mut super::Scopes,
        site: Span,
    ) {
        let values = self.cleanup_take_expr(expression, scopes);
        let previous = scopes.1.take(&Slot::Binding(binding));
        self.cleanup_release(site, previous, Cause::Replacement);
        let depth = scopes
            .get_by_canonical(binding)
            .map_or(scopes.lexical_depth(), |(_, binding)| binding.scope_depth);
        scopes.1.put(Slot::Binding(binding), values, depth);
    }

    /// Records that `collection` now owns `values`, what `expression` left.
    pub(super) fn cleanup_store_element(
        &mut self,
        collection: &crate::ast::Expr,
        expression: &crate::ast::Expr,
        element: StoredElement,
        values: HashSet<ValueId>,
        roots: &HashSet<ValueId>,
        site: Span,
    ) {
        self.cleanup_analysis
            .value_flows
            .insert((expression.span(), collection.span()));
        self.cleanup_analysis.source_flows.insert((
            Source::Expression(expression.span()),
            Source::CollectionElement {
                collection: collection.span(),
                key: element == StoredElement::Key,
            },
        ));
        for root in roots {
            if let Some(value) = self.cleanup_analysis.values.get_mut(root) {
                value.contents.extend(&values);
            }
        }
        if element != StoredElement::Value {
            // An equal key or member already there is kept, and the newly
            // supplied owner is dropped. These are conditional releases.
            self.cleanup_release(site, values, Cause::Replacement);
        }
    }

    pub(super) fn cleanup_store_place(
        &mut self,
        target: &crate::ast::Expr,
        expression: &crate::ast::Expr,
        scopes: &mut super::Scopes,
        site: Span,
        replaces: bool,
    ) {
        let contents = self.cleanup_take_expr(expression, scopes);
        self.cleanup_analysis
            .value_flows
            .insert((expression.span(), target.span()));
        if let crate::ast::Expr::PropertyAccess { object, .. }
        | crate::ast::Expr::Index {
            collection: object, ..
        } = super::ungroup_expr(target)
        {
            let roots = match super::ungroup_expr(object) {
                crate::ast::Expr::Variable { name, .. } => scopes
                    .get(name)
                    .and_then(|binding| binding.canonical_id)
                    .map(|binding| scopes.1.values(&Slot::Binding(binding)))
                    .unwrap_or_default(),
                _ => scopes.1.values(&Slot::Temporary(object.span())),
            };
            for root in roots {
                if let Some(value) = self.cleanup_analysis.values.get_mut(&root) {
                    value.contents.extend(&contents);
                }
            }
        }
        if !replaces {
            return;
        }
        if let (Some(owner), Some(ty)) = (self.cleanup_owner, self.resolved_type(target).cloned()) {
            if super::resolved_type_is_move_type(&ty, &self.move_enum_names)
                || super::resolved_type_requires_conservative_move(&ty)
            {
                let old = self.cleanup_analysis.acquire(
                    owner,
                    Source::Expression(target.span()),
                    ty,
                    HashSet::default(),
                );
                self.cleanup_release(site, HashSet::from_iter([old]), Cause::Replacement);
            }
        }
    }

    pub(super) fn cleanup_owned_parameter(
        &mut self,
        binding: BindingId,
        scopes: &mut super::Scopes,
    ) {
        let Some(owner) = self.cleanup_owner else {
            return;
        };
        let Some(ty) = self
            .binding_resolution
            .declarations_by_id
            .get(&binding)
            .and_then(|binding| binding.source_type.clone())
        else {
            return;
        };
        if !super::resolved_type_is_move_type(&ty, &self.move_enum_names)
            && !super::resolved_type_requires_conservative_move(&ty)
        {
            return;
        }
        let value =
            self.cleanup_analysis
                .acquire(owner, Source::Binding(binding), ty, HashSet::default());
        scopes.1.put(
            Slot::Binding(binding),
            HashSet::from_iter([value]),
            scopes.lexical_depth(),
        );
    }

    pub(super) fn cleanup_stage_return(
        &mut self,
        expression: Option<&crate::ast::Expr>,
        scopes: &mut super::Scopes,
        site: Span,
    ) {
        let borrows = expression
            .map(|expression| {
                self.pending_result_borrows(
                    expression,
                    self.current_return_borrow.unwrap_or(super::UseMode::Give),
                    scopes,
                )
            })
            .unwrap_or_default();
        let values = expression
            .map(|expression| self.cleanup_take_expr(expression, scopes))
            .unwrap_or_default();
        let previous = scopes.1.take_pending_returns();
        self.cleanup_release(site, previous, Cause::SupersededReturn);
        let previous_error = scopes.1.take_pending_errors();
        self.cleanup_release(site, previous_error, Cause::SupersededReturn);
        scopes.1.put(Slot::PendingReturn(site), values, 0);
        scopes.1.put_borrows(Slot::PendingReturn(site), borrows, 0);
    }

    pub(super) fn cleanup_superseded_control_exit(&mut self, flow: &mut super::Flow, site: Span) {
        for exit in flow.backedges.iter_mut().chain(&mut flow.breaks) {
            let mut values = exit.1.take_pending_returns();
            values.extend(exit.1.take_pending_errors());
            self.cleanup_release(site, values, Cause::SupersededReturn);
        }
    }

    pub(super) fn cleanup_stage_yield(
        &mut self,
        expression: &crate::ast::Expr,
        scopes: &mut super::Scopes,
    ) {
        let Some((region, depth)) = self.cleanup_yield_regions.last().copied() else {
            return;
        };
        let mode = *self.when_result_modes.last().expect("when result mode");
        let borrows = self.pending_result_borrows(expression, mode, scopes);
        let values = self.cleanup_take_expr(expression, scopes);
        scopes.1.put(Slot::PendingYield(region), values, depth);
        scopes
            .1
            .put_borrows(Slot::PendingYield(region), borrows, depth);
    }

    fn pending_result_borrows(
        &self,
        expression: &crate::ast::Expr,
        mode: super::UseMode,
        scopes: &mut super::Scopes,
    ) -> Vec<super::ActiveBorrow> {
        let mut borrows = scopes.1.take_borrows(&Slot::Temporary(expression.span()));
        if mode != super::UseMode::Give && self.expr_is_move_value(expression, scopes) {
            borrows.extend(
                self.borrow_root_keys(expression, scopes)
                    .into_iter()
                    .map(|root| super::ActiveBorrow {
                        root,
                        mode,
                        span: expression.span(),
                    }),
            );
        }
        if let Some(value) = self.retained_value_from_expr(expression, scopes) {
            for loan in value.leases {
                for (root, access) in loan.places() {
                    borrows.push(super::ActiveBorrow {
                        root: root.clone(),
                        mode: match access {
                            super::BorrowAccess::Readonly => super::UseMode::Read,
                            super::BorrowAccess::Writable => super::UseMode::Write,
                        },
                        span: loan.capture_span,
                    });
                }
            }
        }
        borrows
    }

    pub(super) fn cleanup_pop_scope(
        &mut self,
        scopes: &mut super::Scopes,
        site: Span,
        cause: Cause,
    ) {
        let pending = scopes.1.borrows_outliving_depth(scopes.lexical_depth());
        if let Some(scope) = scopes.0.last() {
            for (name, binding) in scope.iter() {
                let Some(id) = binding.canonical_id else {
                    continue;
                };
                if scopes.1.values(&Slot::Binding(id)).is_empty() {
                    continue;
                }
                let root = super::binding_identity_key(binding.id, name);
                if let Some(borrow) = pending.iter().find(|borrow| borrow.root.owner == root) {
                    self.diagnostics.push(crate::diagnostics::Diagnostic::new(
                        "E0478",
                        format!("borrowed result outlives its owner `${name}`"),
                        borrow.span,
                    ).with_help("keep the borrowed owner outside the result-producing scope, or return an independently owned value"));
                }
            }
        }
        let values = scopes.1.drain_from_depth(scopes.lexical_depth());
        self.cleanup_release(site, values, cause);
        scopes.pop();
    }

    pub(super) fn cleanup_pop_flow_scope(
        &mut self,
        scopes: &mut super::Scopes,
        flow: &mut super::Flow,
        site: Span,
    ) {
        if flow.falls_through {
            self.cleanup_pop_scope(scopes, site, Cause::ScopeExit);
        } else {
            scopes.pop();
        }
        for exit in flow
            .backedges
            .iter_mut()
            .chain(&mut flow.breaks)
            .chain(&mut flow.returns)
            .chain(&mut flow.yields)
        {
            self.cleanup_pop_scope(exit, site, Cause::ScopeExit);
        }
    }

    pub(super) fn cleanup_finish_callable(
        &mut self,
        scopes: &mut super::Scopes,
        flow: &mut super::Flow,
        site: Span,
    ) {
        if flow.falls_through {
            let values = scopes.1.drain_from_depth(1);
            self.cleanup_release(site, values, Cause::ScopeExit);
        }
        for exit in &mut flow.returns {
            // Only a completed return transfers the result to the caller.
            // Finalizers have already had their opportunity to supersede it.
            exit.1.take_pending_returns();
            let values = exit.1.drain_from_depth(1);
            self.cleanup_release(site, values, Cause::ScopeExit);
        }
    }
}

pub(super) fn statement_span(statement: &crate::ast::Stmt) -> Span {
    use crate::ast::Stmt;
    match statement {
        Stmt::Block(block) => block.span,
        Stmt::Unsafe(statement) => statement.span,
        Stmt::VarDecl(declaration) => declaration.span,
        Stmt::Assignment(assignment) => assignment.span,
        Stmt::Echo { span, .. } | Stmt::Return { span, .. } | Stmt::Expr { span, .. } => *span,
        Stmt::If(statement) => statement.span,
        Stmt::While(statement) => statement.span,
        Stmt::DoWhile(statement) => statement.span,
        Stmt::For(statement) => statement.span,
        Stmt::Foreach(statement) => statement.span,
        Stmt::Increment(statement) => statement.span,
        Stmt::Throw(statement) => statement.span,
        Stmt::Try(statement) => statement.span,
        Stmt::Break { span } | Stmt::Continue { span } => *span,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_value_remains_owned_by_its_pending_destination() {
        let mut state = State::default();
        let binding = Slot::Binding(BindingId(1));
        let pending = Slot::PendingArgument {
            call: Span::new(10, 20),
            index: 0,
        };
        state.put(binding, HashSet::from_iter([ValueId(0)]), 1);
        let transferred = state.take(&binding);
        state.put(pending, transferred, 1);
        assert!(state.values(&binding).is_empty());
        assert_eq!(state.drain_from_depth(1), HashSet::from_iter([ValueId(0)]));
    }

    #[test]
    fn branches_join_what_either_left_in_a_binding() {
        let binding = |id| Slot::Binding(BindingId(id));
        let values = |ids: &[usize]| ids.iter().copied().map(ValueId).collect::<HashSet<_>>();
        let mut before = State::default();
        for id in 0..40 {
            before.put(binding(id), values(&[id]), 1);
        }
        let (mut left, mut right) = (before.clone(), before.clone());
        left.take(&binding(3));
        right.take(&binding(3));
        right.take(&binding(4));
        left.put(binding(5), values(&[100]), 1);
        right.put(binding(50), values(&[50]), 2);
        assert_ne!(left, before);

        let mut joined = State::default();
        joined.merge_from(&left, &right);
        assert_eq!(joined.values(&binding(2)), values(&[2]));
        assert!(joined.values(&binding(3)).is_empty());
        assert_eq!(joined.values(&binding(4)), values(&[4]));
        assert_eq!(joined.values(&binding(5)), values(&[5, 100]));
        assert_eq!(joined.drain_from_depth(2), values(&[50]));
        assert_eq!(before.values(&binding(4)), values(&[4]));
    }

    #[test]
    fn an_emptied_binding_equals_one_that_never_owned_a_value() {
        let binding = Slot::Binding(BindingId(1));
        let mut emptied = State::default();
        emptied.put(binding, HashSet::from_iter([ValueId(0)]), 1);
        assert_ne!(emptied, State::default());
        emptied.take(&binding);
        assert_eq!(emptied, State::default());
        assert_eq!(State::default(), emptied);
    }

    #[test]
    fn pending_return_survives_lexical_exit_but_not_exceptional_unwind() {
        let mut state = State::default();
        state.put(
            Slot::PendingReturn(Span::new(10, 20)),
            HashSet::from_iter([ValueId(0)]),
            0,
        );
        state.put(
            Slot::Binding(BindingId(1)),
            HashSet::from_iter([ValueId(1)]),
            1,
        );
        assert_eq!(state.drain_from_depth(1), HashSet::from_iter([ValueId(1)]));
        assert_eq!(state.drain_from_depth(0), HashSet::from_iter([ValueId(0)]));
    }

    #[test]
    fn repeatable_environment_survives_an_invocation_error() {
        let capture = Slot::Binding(BindingId(1));
        let mut state = State::default();
        state.put(capture, HashSet::from_iter([ValueId(0)]), 0);
        state.put(
            Slot::Binding(BindingId(2)),
            HashSet::from_iter([ValueId(1)]),
            1,
        );
        state.put(
            Slot::PendingReturn(Span::new(10, 20)),
            HashSet::from_iter([ValueId(2)]),
            0,
        );
        assert_eq!(
            state.drain_for_exception(0),
            HashSet::from_iter([ValueId(1), ValueId(2)])
        );
        assert_eq!(state.values(&capture), HashSet::from_iter([ValueId(0)]));
    }

    #[test]
    fn branch_merge_keeps_only_possibly_remaining_owners() {
        let slot = Slot::Binding(BindingId(1));
        let mut left = State::default();
        left.put(slot, HashSet::from_iter([ValueId(0)]), 1);
        let right = State::default();
        let mut joined = State::default();
        joined.merge_from(&left, &right);
        assert_eq!(joined.take(&slot), HashSet::from_iter([ValueId(0)]));
        joined.merge_from(&right, &right);
        assert!(joined.take(&slot).is_empty());
    }
}

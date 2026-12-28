//! Preserve the owner or access lease behind borrowed nominal views, including
//! views materialized in separate locals for interface dispatch and narrowing.
use super::*;
use local_map::{empty_set_entries, LocalEntry, LocalMap, LocalSet};
use retained::{Loans, Place, Roots, Source};

#[path = "stored_owners.rs"]
mod stored_owners;

fn temporary_conflict(
    loans: &HashMap<Place, bool>,
    place: &Place,
    writable: bool,
) -> Result<(), BackendError> {
    if loans
        .iter()
        .any(|(source, exclusive)| place.overlaps(source) && (writable || *exclusive))
    {
        return Err(malformed_mir(
            "temporary value retains conflicting source access",
        ));
    }
    Ok(())
}

/// How a carrier still uses one of its stored fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FieldUse {
    Read,
    /// A pending property store: the field is an assignment destination.
    Store,
}

/// Decision 0136: lowering materializes stored property paths into synthetic
/// carriers before the operands that use them are evaluated. A carrier that is
/// still used only for field access claims only those fields, not its whole
/// object; any other use claims the whole object as before. A pending store
/// reserves its destination field: reading exactly that field is the
/// assignment's own read-modify-write, while any other overlapping access
/// (an ancestor used as a whole, a descendant, or a write) conflicts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Hold {
    Whole,
    Fields(HashMap<crate::class_layout::PropertyId, FieldUse>),
}

impl Hold {
    fn merge(&mut self, incoming: &Self) {
        match (&mut *self, incoming) {
            (Self::Whole, _) => {}
            (_, Self::Whole) => *self = Self::Whole,
            (Self::Fields(fields), Self::Fields(incoming)) => {
                for (field, used) in incoming {
                    let entry = fields.entry(*field).or_insert(*used);
                    if *used == FieldUse::Store {
                        *entry = FieldUse::Store;
                    }
                }
            }
        }
    }
}

/// The remaining uses of every tracked local that is live at one point.
pub(super) type Holds = LocalMap<Option<Hold>>;

impl LocalEntry for Option<Hold> {
    fn is_idle(&self, _: usize) -> bool {
        self.is_none()
    }
}

fn merge_holds(target: &mut Holds, incoming: &Holds) {
    target.join_settled(incoming, |_, own, other| merged_hold(own, other));
}

/// `own` with the uses of `other`, unless it has them already.
fn merged_hold(own: &Option<Hold>, other: &Option<Hold>) -> Option<Option<Hold>> {
    let merged = match (own, other) {
        (_, None) => return None,
        (None, Some(other)) => other.clone(),
        (Some(own), Some(other)) => {
            let mut merged = own.clone();
            merged.merge(other);
            merged
        }
    };
    (own.as_ref() != Some(&merged)).then_some(Some(merged))
}

/// A writable borrow of `written` can restructure storage below it but cannot
/// replace the object at `written` or any of its ancestors. An access object is
/// the exception: a writable borrow can give it another lease, which ends every
/// view of the object it lent before.
fn identity_survives_write(
    program: &mir::Program,
    function: &mir::Function,
    view: mir::Type,
    root: &Place,
    written: &Place,
) -> Result<bool, BackendError> {
    if root.opaque || root.local != written.local || !written.fields.starts_with(&root.fields) {
        return Ok(false);
    }
    Ok(written.fields.len() > root.fields.len()
        || !retained::views_access_payload(program, function, view, root)?)
}

type PayloadLoans = HashMap<(crate::enums::EnumCaseId, usize), PayloadFieldLoans>;

#[derive(Clone, Default, PartialEq, Eq)]
struct PayloadFieldLoans {
    contents: stored_owners::Contents,
    nested: Option<PayloadLoans>,
}

fn merge_payload_loans(target: &mut PayloadLoans, incoming: &PayloadLoans) {
    use std::collections::hash_map::Entry;
    for (field, incoming) in incoming {
        match target.entry(*field) {
            Entry::Vacant(entry) => {
                entry.insert(incoming.clone());
            }
            Entry::Occupied(mut entry) => {
                let field = entry.get_mut();
                field
                    .contents
                    .join(&incoming.contents, &HashSet::default(), &HashSet::default());
                if let (Some(left), Some(right)) = (&mut field.nested, &incoming.nested) {
                    merge_payload_loans(left, right);
                } else {
                    field.nested = None;
                }
            }
        }
    }
}

fn retain_payload_cleanup_loans(fields: &mut PayloadLoans) {
    for field in fields.values_mut() {
        field
            .contents
            .retain(|source| source.lifetime == mir::RetainedLifetime::Cleanup);
        if let Some(nested) = &mut field.nested {
            retain_payload_cleanup_loans(nested);
        }
    }
}

fn widen_sources_on_cycle(old: &HashSet<Source>, next: &mut HashSet<Source>) {
    *next = next
        .drain()
        .map(|mut source| {
            source
                .place
                .widen_on_cycle(old.iter().map(|loan| &loan.place));
            source.contract.owned_path = source.place.fields.clone();
            source
        })
        .collect();
}

fn widen_payload_loans_on_cycle(old: &HashSet<Source>, next: &mut PayloadLoans) {
    for field in next.values_mut() {
        for sources in field.contents.held_mut() {
            widen_sources_on_cycle(old, sources);
        }
        if let Some(nested) = &mut field.nested {
            widen_payload_loans_on_cycle(old, nested);
        }
    }
}

/// Whether this argument borrow is the receiver of a child pipe getter call.
/// The call's own access check covers the slot the getter lends, so the
/// argument must not claim the whole owner.
fn is_child_pipe_receiver(
    program: &mir::Program,
    accesses: &ClassLocalAccesses<'_>,
    position: usize,
    local: mir::LocalId,
) -> Result<bool, BackendError> {
    let Some(ClassLocalAccess::Call(CallTarget::Direct { function, .. }, args)) =
        accesses.iter().nth(position + 1)
    else {
        return Ok(false);
    };
    Ok(child_pipe_place(program, function)?.is_some()
        && args.first().and_then(mir::Rvalue::direct_place_local) == Some(local))
}

/// The places each local's value is or views, and which other locals view
/// each local, so that the end of one finds its views without a search.
#[derive(Clone, PartialEq, Eq)]
struct ViewedPlaces {
    places: Roots,
    viewers: LocalMap<HashSet<mir::LocalId>>,
}

impl ViewedPlaces {
    fn new(count: usize) -> Self {
        Self {
            places: retained::own_places(count),
            viewers: LocalMap::new(count, HashSet::default()),
        }
    }

    fn set(&mut self, local: mir::LocalId, places: HashSet<Place>) {
        let others = |places: &HashSet<Place>| {
            let locals = places.iter().map(|place| place.local);
            locals.filter(|other| *other != local).collect()
        };
        let before: HashSet<_> = others(&self.places[local.0]);
        let after: HashSet<_> = others(&places);
        for viewed in before.difference(&after) {
            self.viewers[viewed.0].remove(&local);
        }
        for viewed in after.difference(&before) {
            self.viewers[viewed.0].insert(local);
        }
        self.places.set(local.0, places);
    }

    fn extend(&mut self, other: &Self) {
        self.places.extend(&other.places);
        self.viewers.extend(&other.viewers);
    }

    /// The other locals with a place in `local`.
    fn viewers(&self, local: mir::LocalId) -> &HashSet<mir::LocalId> {
        &self.viewers[local.0]
    }
}

impl retained::LocalPlaces for ViewedPlaces {
    fn places_of(&self, local: mir::LocalId) -> std::borrow::Cow<'_, HashSet<Place>> {
        self.places.places_of(local)
    }
}

impl std::ops::Deref for ViewedPlaces {
    type Target = Roots;

    fn deref(&self) -> &Roots {
        &self.places
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct State {
    roots: ViewedPlaces,
    loans: Loans,
    payload_loans: HashMap<mir::LocalId, PayloadLoans>,
    parents: byte_regions::Parents,
    view_parents: LocalMap<HashSet<mir::LocalId>>,
    view_access: LocalMap<Option<bool>>,
    /// The remaining uses at the current point. A live synthetic carrier that
    /// is held for fields alone claims those; any other live view claims its
    /// whole object.
    holds: Holds,
    ended: LocalSet,
    storage: stored_owners::Storage,
}

empty_set_entries!(mir::LocalId);

impl LocalEntry for Option<bool> {
    fn is_idle(&self, _: usize) -> bool {
        self.is_none()
    }
}

impl State {
    pub(super) fn new(program: &mir::Program, function: &mir::Function) -> Self {
        Self {
            storage: stored_owners::Storage::new(program, function),
            payload_loans: HashMap::default(),
            roots: ViewedPlaces::new(function.locals.len()),
            loans: function
                .locals
                .iter()
                .map(|local| {
                    if (function.params.contains(&local.id)
                        || function.closure.as_ref().is_some_and(|closure| {
                            closure.capture_locals.iter().any(|(_, id)| *id == local.id)
                        }))
                        && retained::carries_source(program, local.ty)
                    {
                        HashSet::from_iter([Source::input(
                            local.id,
                            byte_regions::kind(local.ty).is_some_and(mir::RegionType::is_writable),
                            local.ty.retained_lifetime(),
                        )])
                    } else {
                        HashSet::default()
                    }
                })
                .collect(),
            parents: LocalMap::new(function.locals.len(), HashSet::default()),
            view_parents: LocalMap::new(function.locals.len(), HashSet::default()),
            view_access: LocalMap::new(function.locals.len(), None),
            holds: Holds::new(function.locals.len(), None),
            ended: LocalSet::new(function.locals.len(), |index| {
                let local = &function.locals[index];
                byte_regions::kind(local.ty).is_some()
                    && !function.params.contains(&local.id)
                    && !function.closure.as_ref().is_some_and(|closure| {
                        closure.capture_locals.iter().any(|(_, id)| *id == local.id)
                    })
            }),
        }
    }

    fn end_carrier(&mut self, local: mir::LocalId) {
        self.ended.insert(local);
        // Keep provenance available for a checked call's outgoing result edge.
        // Ended carriers no longer contribute live loans and cannot be read.
    }

    fn expire_dead_last_use_sources(
        &mut self,
        program: &mir::Program,
        function: &mir::Function,
        holds: &Holds,
    ) {
        let unused = self
            .view_access
            .active()
            .map(|(local, _)| local)
            .filter(|local| holds[*local].is_none())
            .collect::<Vec<_>>();
        for local in unused {
            self.view_access[local] = None;
        }
        self.holds = holds.clone();
        // An alias or borrowed capture can be the only later use of a carrier.
        // Follow the ownership graph before expiring its underlying loans,
        // rather than copying those loans into a different source contract.
        let held = |local: mir::LocalId| {
            holds[local.0].is_some()
                || !function.locals[local.0].owned && function.params.contains(&local)
        };
        // What is live beyond those.
        let mut live = HashSet::default();
        // What a cleanup still needs is live whether or not its holder is.
        for (local, loans) in self.loans.active() {
            if !self.ended.contains(&mir::LocalId(local)) {
                live.extend(loans.iter().filter_map(|source| {
                    (source.lifetime == mir::RetainedLifetime::Cleanup && source.local.0 != local)
                        .then_some(source.local)
                }));
            }
        }
        let mut pending = live.iter().copied().collect::<Vec<_>>();
        pending.extend(holds.active().map(|(local, _)| mir::LocalId(local)));
        pending.extend(function.params.iter().copied().filter(|local| held(*local)));
        while let Some(local) = pending.pop() {
            if self.ended.contains(&local) {
                continue;
            }
            pending.extend(
                self.roots[local.0]
                    .iter()
                    .map(|place| place.local)
                    .chain(self.parents[local.0].iter().map(|source| source.local))
                    .chain(self.loans[local.0].iter().map(|source| source.local))
                    .filter(|used| !held(*used) && live.insert(*used)),
            );
        }
        let is_live = |local: &mir::LocalId| held(*local) || live.contains(local);
        // Only these locals hold something that can expire.
        let mut holders = self
            .loans
            .active()
            .map(|(local, _)| mir::LocalId(local))
            .chain(self.storage.holders())
            .collect::<HashSet<_>>();
        holders.extend(self.payload_loans.keys());
        for local in holders {
            let ty = function.locals[local.0].ty;
            if LastUseLiveness::tracks(program, ty) && !is_live(&local) {
                let cleanup = |source: &Source| source.lifetime == mir::RetainedLifetime::Cleanup;
                if !self.loans[local.0].iter().all(cleanup) {
                    self.loans[local.0].retain(cleanup);
                }
                if let Some(fields) = self.payload_loans.get_mut(&local) {
                    retain_payload_cleanup_loans(fields);
                }
                self.storage.retain_cleanup_sources(local);
            }
        }
        for local in self.storage.region_locals() {
            if !is_live(local) && self.loans[local.0].is_empty() {
                self.ended.insert(*local);
            }
        }
    }

    fn end(&mut self, local: mir::LocalId) {
        self.ended.insert(local);
        for view in self.roots.viewers(local) {
            self.ended.insert(*view);
        }
        for (index, loans) in self.loans.active() {
            if loans
                .iter()
                .any(|loan| !loan.inherited && loan.local == local)
            {
                self.ended.insert(mir::LocalId(index));
            }
        }
    }

    fn assign(&mut self, function: &mir::Function, local: mir::LocalId, roots: HashSet<Place>) {
        self.end(local);
        self.loans.set(local.0, HashSet::default());
        self.payload_loans.remove(&local);
        self.parents.set(local.0, HashSet::default());
        self.view_parents.set(local.0, HashSet::default());
        self.view_access.set(local.0, None);
        self.storage.reset(local, function.locals[local.0].ty);
        // Owned and Copy locals have independent storage, including absent
        // nullable values and region descriptors. A borrowed Move carrier can
        // instead have no owner: preserve its neutral root set through aliases
        // and joins instead of inventing a temporary lifetime.
        let definition = &function.locals[local.0];
        let absent = roots.is_empty();
        let roots = if absent && (definition.owned || !definition.ty.has_move_ownership()) {
            HashSet::from_iter([Place::local(local)])
        } else {
            roots
        };
        self.roots.set(local, roots);
        self.ended.remove(&local);
        if !definition.owned
            && definition.ty.has_move_ownership()
            && byte_regions::kind(definition.ty).is_none()
            && !self.roots[local.0].is_empty()
        {
            self.view_access[local.0] = Some(definition.writable);
        }
    }

    fn ancestors(&self, through: impl IntoIterator<Item = mir::LocalId>) -> HashSet<mir::LocalId> {
        let mut pending: Vec<_> = through.into_iter().collect();
        let mut ancestors = HashSet::default();
        while let Some(local) = pending.pop() {
            if ancestors.insert(local) {
                pending.extend(self.view_parents[local.0].iter().copied());
            }
        }
        ancestors
    }

    fn value_parents(
        program: &mir::Program,
        value: &mir::Rvalue,
    ) -> Result<HashSet<mir::LocalId>, BackendError> {
        let mut parents = escaping_class_local_borrows(program, value)?;
        if value.borrows_move_value() {
            parents.extend(value.direct_place_local());
        }
        Ok(parents.into_iter().collect())
    }

    fn sources(
        &self,
        program: &mir::Program,
        value: &mir::Rvalue,
    ) -> Result<HashSet<Place>, BackendError> {
        let mut sources = escaping_class_local_borrows(program, value)?;
        if value.borrows_move_value() {
            sources.extend(value.direct_place_local());
        }
        if sources.is_empty() {
            return Ok(HashSet::default());
        }
        retained::source_roots(program, value, &self.roots)
    }

    fn conflicts(&self, local: mir::LocalId) -> Result<(), BackendError> {
        self.conflicting_access(local, true)
    }

    fn exact_payload_loans(
        &self,
        program: &mir::Program,
        value: &mir::Rvalue,
    ) -> Result<Option<PayloadLoans>, BackendError> {
        match value {
            mir::Rvalue::PayloadEnum(value) => self.exact_payload_expression(program, value),
            mir::Rvalue::NullablePayloadEnum(value) => self.exact_nullable_payload(program, value),
            mir::Rvalue::Mixed(mir::MixedExpression::BoxPayloadEnum { value }) => {
                self.exact_payload_expression(program, value)
            }
            mir::Rvalue::NullableMixed(mir::NullableMixedExpression::BoxNullablePayloadEnum(
                value,
            )) => self.exact_nullable_payload(program, value),
            mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Mixed(
                mir::MixedExpression::BoxPayloadEnum { value },
            )) => self.exact_payload_expression(program, value),
            mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Mixed(_)) => Ok(None),
            mir::Rvalue::Mixed(_) | mir::Rvalue::NullableMixed(_) => Ok(value
                .direct_place_local()
                .and_then(|local| self.payload_loans.get(&local).cloned())),
            _ => Ok(None),
        }
    }

    fn exact_payload_expression(
        &self,
        program: &mir::Program,
        value: &mir::PayloadEnumExpression,
    ) -> Result<Option<PayloadLoans>, BackendError> {
        use mir::PayloadEnumExpression as E;
        match value {
            E::Construct { case, fields, .. } => {
                let mut result = HashMap::default();
                for (index, field) in fields.iter().enumerate() {
                    let sources =
                        retained::value_sources(program, field, &self.roots, &self.loans)?;
                    let contents = self
                        .storage
                        .value(program, field, &self.roots, &self.loans)?
                        .into_contents(sources);
                    let nested = self.exact_payload_loans(program, field)?;
                    if !contents.sources().is_empty() || nested.is_some() {
                        result.insert((*case, index), PayloadFieldLoans { contents, nested });
                    }
                }
                Ok(Some(result))
            }
            E::Use { place, .. } => Ok(self.exact_payload_place(place)),
            E::Call { .. } => Ok(None),
        }
    }

    fn exact_nullable_payload(
        &self,
        program: &mir::Program,
        value: &mir::NullablePayloadEnumExpression,
    ) -> Result<Option<PayloadLoans>, BackendError> {
        use mir::NullablePayloadEnumExpression as E;
        match value {
            E::Null(_) => Ok(Some(HashMap::default())),
            E::Value(value) => self.exact_payload_expression(program, value),
            E::Use { place, .. } => Ok(self.exact_payload_place(place)),
            E::Call { .. } | E::CollectionGet { .. } => Ok(None),
        }
    }

    fn exact_payload_place(&self, place: &mir::PayloadEnumPlace) -> Option<PayloadLoans> {
        match place {
            mir::PayloadEnumPlace::Local(local)
            | mir::PayloadEnumPlace::NullableLocalAssumeNonNull(local)
            | mir::PayloadEnumPlace::MixedPayload { mixed: local } => {
                self.payload_loans.get(local).cloned()
            }
            _ => None,
        }
    }

    fn narrow_absent_payload(&mut self, condition: &mir::BoolExpression, mut selected: bool) {
        let mut condition = condition;
        while let mir::BoolExpression::Not(inner) = condition {
            condition = inner;
            selected = !selected;
        }
        if selected {
            return;
        }
        if let mir::BoolExpression::NullablePayloadEnumIsPresent(value) = condition {
            if let mir::NullablePayloadEnumExpression::Use {
                place: mir::PayloadEnumPlace::Local(local),
                ..
            } = value.as_ref()
            {
                self.loans[local.0].clear();
                self.storage.retain_sources(*local, |_| false);
                self.payload_loans.insert(*local, HashMap::default());
            }
        }
    }

    fn conflicting_definition(
        &self,
        function: &mir::Function,
        local: mir::LocalId,
    ) -> Result<(), BackendError> {
        // Redefining a view changes its carrier, not the borrowed referent.
        // A writable borrowed binding writes through its original home.
        if function.is_writable_borrowed_place(local) {
            self.conflicts(local)
        } else {
            self.conflicting_place(&Place::local(local), true, &HashSet::from_iter([local]))
        }
    }

    /// Whether an access of `place` conflicts with what live view `local`
    /// still claims (see [`Hold`]).
    fn view_conflicts(
        &self,
        local: mir::LocalId,
        writable: bool,
        place: &Place,
        exclusive: bool,
    ) -> bool {
        let roots = &self.roots[local.0];
        let Some(Hold::Fields(fields)) = &self.holds[local.0] else {
            return (exclusive || writable) && roots.iter().any(|root| root.overlaps(place));
        };
        roots.iter().any(|root| {
            fields.iter().any(|(field, used)| {
                let claimed = root.project(*field);
                claimed.overlaps(place)
                    && (exclusive
                        || *used == FieldUse::Store && (claimed.opaque || claimed != *place))
            })
        })
    }

    fn conflicting_access(&self, local: mir::LocalId, exclusive: bool) -> Result<(), BackendError> {
        for place in &self.roots[local.0] {
            self.conflicting_place(place, exclusive, &self.ancestors([local]))?;
        }
        Ok(())
    }

    fn conflicting_place(
        &self,
        place: &Place,
        exclusive: bool,
        through: &HashSet<mir::LocalId>,
    ) -> Result<(), BackendError> {
        if let Some((index, _)) = self.view_access.active().find(|(index, access)| {
            let local = mir::LocalId(*index);
            !through.contains(&local)
                && !self.ended.contains(&local)
                && access
                    .is_some_and(|writable| self.view_conflicts(local, writable, place, exclusive))
        }) {
            return Err(malformed_mir(format!(
                "source access conflicts with a live borrowed view: source {place:?}, view local{index}"
            )));
        }
        if self.parents.active().any(|(index, parents)| {
            !self.ended.contains(&mir::LocalId(index))
                && parents.iter().any(|parent| {
                    place.overlaps(&Place::local(parent.local)) && (exclusive || parent.writable)
                })
        }) {
            return Err(malformed_mir(
                "byte region parent is accessed while its reborrow is live",
            ));
        }
        if self.loans.active().any(|(index, loans)| {
            !self.ended.contains(&mir::LocalId(index))
                && loans.iter().any(|loan| {
                    !loan.inherited && place.overlaps(&loan.place) && (exclusive || loan.writable)
                })
        }) {
            return Err(malformed_mir(format!(
                "source local{} is mutated or ended while a live value retains it",
                place.local.0
            )));
        }
        Ok(())
    }

    fn accesses(
        &mut self,
        program: &mir::Program,
        function: &mir::Function,
        accesses: &ClassLocalAccesses<'_>,
        checking: bool,
    ) -> Result<(), BackendError> {
        let mut storage = accesses.storage_accesses.iter().peekable();
        let mut acquired = HashMap::<Place, bool>::default();
        let mut call_entries = Vec::new();
        let mut conditional_entries = Vec::new();
        for (position, access) in accesses.iter().map(Some).chain([None]).enumerate() {
            while let Some((at, _)) = storage.peek() {
                if *at != position {
                    break;
                }
                let (_, access) = storage.next().expect("borrowed storage access position");
                self.storage_access(program, function, *access, &mut acquired, checking)?;
            }
            let Some(access) = access else {
                continue;
            };
            match access {
                ClassLocalAccess::BeginConditional => {
                    conditional_entries.push((self.clone(), acquired.clone()));
                }
                ClassLocalAccess::EndConditional => {
                    let (state, loans) = conditional_entries.pop().ok_or_else(|| {
                        malformed_mir("conditional access markers are unbalanced")
                    })?;
                    self.join(state);
                    for (place, writable) in loans {
                        *acquired.entry(place).or_default() |= writable;
                    }
                }
                ClassLocalAccess::PropertyBorrow(local, property) => {
                    if checking && self.ended.contains(&local) {
                        return Err(malformed_mir(
                            "property view is used after its source ownership ended",
                        ));
                    }
                    let property = property_in(program, property.class, property)?;
                    if checking && !property.ty.has_move_ownership() {
                        for place in &self.roots[local.0] {
                            self.conflicting_place(
                                &place.project(property.id),
                                false,
                                &self.ancestors([local]),
                            )?;
                            temporary_conflict(&acquired, &place.project(property.id), false)?;
                        }
                    }
                }
                ClassLocalAccess::Borrow(local) | ClassLocalAccess::Transfer(local) => {
                    if checking && self.ended.contains(&local) {
                        return Err(malformed_mir(format!(
                            "view local{} is used after its source ownership ended",
                            local.0
                        )));
                    }
                    if matches!(access, ClassLocalAccess::Transfer(_)) {
                        if checking {
                            self.conflicts(local)?;
                            for place in &self.roots[local.0] {
                                temporary_conflict(&acquired, place, true)?;
                            }
                        }
                        self.end(local);
                    } else if checking
                        && !is_child_pipe_receiver(program, accesses, position, local)?
                    {
                        self.conflicting_access(local, false)?;
                    }
                }
                ClassLocalAccess::Call(callee, args) => {
                    let entry = call_entries
                        .pop()
                        .ok_or_else(|| malformed_mir("call access markers are unbalanced"))?;
                    let returned =
                        self.temporary_call_sources(program, accesses, position, callee, args)?;
                    if checking {
                        retained::validate_call_inputs(
                            program,
                            function,
                            callee,
                            args,
                            &self.roots,
                            &self.loans,
                        )?;
                    }
                    let mut borrows = Vec::<(Place, ClassBorrowMode)>::new();
                    let mut mutated = Vec::<Place>::new();
                    let mut direct_inputs = HashSet::default();
                    for (value, mode, retains_writable_place) in
                        borrowed_call_inputs(program, callee, args)?
                    {
                        let mut parents = Self::value_parents(program, value)?;
                        let places = if retains_writable_place {
                            parents.extend(value.direct_place_local());
                            parents.extend(
                                retained::source_property_place(value).map(|(object, _)| object),
                            );
                            retained::source_roots(program, value, &self.roots)?
                        } else {
                            self.sources(program, value)?
                        };
                        // A child pipe getter reaches only the slot it lends.
                        let places = match callee {
                            CallTarget::Direct { function, .. } => {
                                match child_pipe_place(program, function)? {
                                    Some(slot) => {
                                        places.iter().map(|place| place.project(slot)).collect()
                                    }
                                    None => places,
                                }
                            }
                            CallTarget::Indirect(_) => places,
                        };
                        let through = self.ancestors(parents);
                        direct_inputs.extend(through.iter().copied());
                        for place in &places {
                            if checking {
                                self.conflicting_place(
                                    place,
                                    matches!(mode, ClassBorrowMode::Writable),
                                    &through,
                                )?;
                                temporary_conflict(
                                    &entry,
                                    place,
                                    matches!(mode, ClassBorrowMode::Writable),
                                )?;
                                if borrows.iter().any(|(previous, previous_mode)| {
                                    place.overlaps(previous) && mode.conflicts_with(*previous_mode)
                                }) {
                                    return Err(class_access_error(
                                        "call through borrowed views",
                                        "takes overlapping writable borrows of",
                                        place.local,
                                    ));
                                }
                            }
                            if matches!(mode, ClassBorrowMode::Writable) {
                                mutated.push(place.clone());
                            }
                        }
                        // Alternative origins of one argument are not separate
                        // simultaneous borrows. Compare only prior arguments.
                        borrows.extend(places.into_iter().map(|place| (place, mode)));
                    }
                    // A writable argument may replace storage below it, ending
                    // views into that storage. Views of the argument's own
                    // object or its ancestors keep their object (Decision 0136).
                    let mut viewers = std::collections::BTreeSet::new();
                    for place in &mutated {
                        viewers.insert(place.local);
                        viewers.extend(self.roots.viewers(place.local));
                    }
                    for local in viewers.into_iter().map(|local| &function.locals[local.0]) {
                        if local.owned
                            || function.params.contains(&local.id)
                            || direct_inputs.contains(&local.id)
                        {
                            continue;
                        }
                        for root in &self.roots[local.id.0] {
                            for place in mutated.iter().filter(|place| root.overlaps(place)) {
                                if !identity_survives_write(
                                    program, function, local.ty, root, place,
                                )? {
                                    self.ended.insert(local.id);
                                }
                            }
                        }
                    }
                    if let Some((_, span)) = accesses
                        .immediate_calls
                        .iter()
                        .find(|(at, _)| *at == position)
                    {
                        self.stored_call(program, accesses, position, callee, args, *span)?;
                    }
                    // Argument-only loans retire with this call; loans carried
                    // by its result remain live through the containing call.
                    acquired = entry;
                    for (place, writable) in returned {
                        *acquired.entry(place).or_default() |= writable;
                    }
                }
                ClassLocalAccess::BeginCall => call_entries.push(acquired.clone()),
            }
        }
        if !conditional_entries.is_empty() {
            return Err(malformed_mir("conditional access markers are unbalanced"));
        }
        if !call_entries.is_empty() {
            return Err(malformed_mir("call access markers are unbalanced"));
        }
        Ok(())
    }

    fn storage_access(
        &mut self,
        program: &mir::Program,
        function: &mir::Function,
        access: StorageAccess<'_>,
        acquired: &mut HashMap<Place, bool>,
        checking: bool,
    ) -> Result<(), BackendError> {
        match access {
            StorageAccess::Read(local) | StorageAccess::Contents(local, _) => {
                if checking {
                    if self.ended.contains(&local) {
                        return Err(malformed_mir(
                            "resource view is used after its source ownership ended",
                        ));
                    }
                    let writable = matches!(access, StorageAccess::Contents(_, true));
                    self.conflicting_access(local, writable)?;
                    for place in &self.roots[local.0] {
                        temporary_conflict(acquired, place, writable)?;
                    }
                }
            }
            StorageAccess::ContentsValue(value) if checking => {
                let mut places = self.sources(program, value)?;
                if let Some(local) = value.direct_place_local() {
                    places.extend(self.roots[local.0].iter().cloned());
                }
                for place in places {
                    self.conflicting_place(
                        &place,
                        false,
                        &self.ancestors(Self::value_parents(program, value)?),
                    )?;
                    temporary_conflict(acquired, &place, false)?;
                }
            }
            StorageAccess::Acquire(value, writable) => {
                let places = retained::source_roots(program, value, &self.roots)?;
                for place in &places {
                    if checking {
                        self.conflicting_place(
                            place,
                            writable,
                            &self.ancestors(Self::value_parents(program, value)?),
                        )?;
                        temporary_conflict(acquired, place, writable)?;
                    }
                }
                for place in places {
                    *acquired.entry(place).or_default() |= writable;
                }
            }
            StorageAccess::Transfer(local) => {
                if checking {
                    self.conflicts(local)?;
                    for place in &self.roots[local.0] {
                        temporary_conflict(acquired, place, true)?;
                    }
                }
                if byte_regions::kind(local_in(function, local)?.ty).is_some() {
                    self.end_carrier(local);
                } else {
                    self.end(local);
                }
            }
            StorageAccess::Independent(value) if checking => {
                // Resolve the result's obligations before evaluating a call
                // which may retire its selected source's stored membership.
                self.independent_value(program, function, value)?;
            }
            StorageAccess::ContentsValue(_) | StorageAccess::Independent(_) => {}
        }
        Ok(())
    }

    fn independent_value(
        &self,
        program: &mir::Program,
        function: &mir::Function,
        value: &mir::Rvalue,
    ) -> Result<(), BackendError> {
        let stored = self
            .storage
            .value(program, value, &self.roots, &self.loans)?;
        let sources = match stored.normalized_sources() {
            Some(sources) => sources,
            None => retained::value_sources(program, value, &self.roots, &self.loans)?,
        };
        retained::validate_independent(function, &sources)
    }

    fn temporary_call_sources(
        &self,
        program: &mir::Program,
        accesses: &ClassLocalAccesses<'_>,
        position: usize,
        target: CallTarget,
        args: &[mir::Rvalue],
    ) -> Result<HashMap<Place, bool>, BackendError> {
        let mut result = HashMap::<Place, bool>::default();
        match target {
            CallTarget::Direct {
                function,
                parameter_offset,
            } => {
                let receiver = accesses
                    .method_receivers
                    .iter()
                    .find_map(|(at, _, receiver)| (*at == position).then_some(*receiver));
                let mut inputs = Vec::new();
                if let Some(receiver) = receiver {
                    inputs.push(mir::Rvalue::NullableClass(receiver.clone()));
                    inputs.extend_from_slice(args);
                }
                let args = if receiver.is_some() { &inputs } else { args };
                let constructing = parameter_offset == 1 && receiver.is_none();
                for source in retained::call_sources(
                    program,
                    function,
                    args,
                    constructing,
                    &self.roots,
                    &self.loans,
                )? {
                    *result.entry(source.place).or_default() |= source.writable;
                }
                if !constructing {
                    for callee in retained::possible_callees(
                        program,
                        function,
                        retained::receiver_class(args),
                    )? {
                        if let Some(borrow) = callee.return_borrow {
                            if borrow.kind == mir::ReturnBorrowKind::Value {
                                let source =
                                    borrowed_call_rvalue_source(program, callee.id, args, borrow)?;
                                let pipe = child_pipe_place(program, callee.id)?;
                                for place in retained::source_roots(program, source, &self.roots)? {
                                    let place =
                                        pipe.map_or(place.clone(), |slot| place.project(slot));
                                    *result.entry(place).or_default() |= borrow.writable;
                                }
                            }
                        }
                    }
                }
            }
            CallTarget::Indirect(function_type) => {
                if let Some(borrow) = function_type_in(program, function_type)?.return_borrow {
                    let mir::BorrowSource::Parameter(index) = borrow.source else {
                        return Err(malformed_mir(
                            "indirect returned borrow has no parameter source",
                        ));
                    };
                    let source = args.get(index).ok_or_else(|| {
                        malformed_mir("indirect returned borrow source is missing")
                    })?;
                    for place in retained::source_roots(program, source, &self.roots)? {
                        *result.entry(place).or_default() |= borrow.writable;
                    }
                }
            }
        }
        Ok(result)
    }

    fn stores(statement: &mir::Statement) -> bool {
        match statement {
            mir::Statement::CoreCollection { operation, .. } => operation.mutates(),
            mir::Statement::CollectionAdd { .. }
            | mir::Statement::CollectionSet { .. }
            | mir::Statement::AssignCollectionIndex { .. }
            | mir::Statement::CollectionClear { .. }
            | mir::Statement::AssignProperty { .. }
            | mir::Statement::AssignRegionIndex { .. }
            | mir::Statement::CopyWithinByteRegion { .. } => true,
            _ => false,
        }
    }

    /// The effect of a store, checked once its operands have been evaluated.
    fn store_conflicts(&self, statement: &mir::Statement) -> Result<(), BackendError> {
        match statement {
            mir::Statement::CoreCollection { collection, .. }
            | mir::Statement::CollectionAdd { collection, .. }
            | mir::Statement::CollectionSet { collection, .. }
            | mir::Statement::AssignCollectionIndex { collection, .. }
            | mir::Statement::CollectionClear { collection, .. } => self.conflicts(*collection),
            mir::Statement::AssignProperty {
                object, property, ..
            } => {
                for place in &self.roots[object.0] {
                    self.conflicting_place(
                        &place.project(*property),
                        true,
                        &self.ancestors([*object]),
                    )?;
                }
                Ok(())
            }
            mir::Statement::AssignRegionIndex { region, .. }
            | mir::Statement::CopyWithinByteRegion { region, .. } => self.conflicts(*region),
            _ => Ok(()),
        }
    }

    /// `after` holds the remaining uses once the statement completes. A store
    /// evaluates its operands before its effect, so the effect conflicts only
    /// with what remains live afterwards; without `after`, conservatively with
    /// everything live before the statement.
    pub(super) fn statement(
        &mut self,
        program: &mir::Program,
        function: &mir::Function,
        statement: &mir::Statement,
        checking: bool,
        after: Option<&Holds>,
    ) -> Result<(), BackendError> {
        if let mir::Statement::EndBorrow { local } = statement {
            self.end_carrier(*local);
            return Ok(());
        }
        if checking {
            if let mir::Statement::AssignLocal { value, .. } = statement {
                for local in escaping_class_local_borrows(program, value)? {
                    if self.ended.contains(&local) {
                        return Err(malformed_mir(format!(
                            "view local{} is used after its source ownership ended",
                            local.0
                        )));
                    }
                }
            }
        }
        let assignment = match statement {
            mir::Statement::AssignLocal { target, .. }
                if function.is_writable_borrowed_place(*target) =>
            {
                // Replacement changes the value, never the caller-owned home.
                Some((*target, self.roots[target.0].clone()))
            }
            mir::Statement::AssignLocal { target, value }
                if byte_regions::kind(value.ty()).is_some() =>
            {
                Some((*target, HashSet::from_iter([Place::local(*target)])))
            }
            mir::Statement::CoreCollection {
                collection,
                operation:
                    mir::CoreCollectionOperation::KeyAt { target, .. }
                    | mir::CoreCollectionOperation::ValueAt { target, .. },
            } => Some((*target, self.roots[collection.0].clone())),
            // A fixed-length array field's region views the aggregate that
            // holds the field (Decision 0148 section 6): a local, or the
            // object whose property holds it. A static's storage belongs to
            // no local, as for every other static place.
            mir::Statement::ForeignField {
                aggregate,
                access: mir::ForeignFieldAccess::Region { target, .. },
                ..
            } => Some((
                *target,
                aggregate_owner(*aggregate)
                    .map_or_else(HashSet::default, |owner| self.roots[owner.0].clone()),
            )),
            mir::Statement::AssignLocal { target, value }
                if !local_in(function, *target)?.owned =>
            {
                Some((*target, self.sources(program, value)?))
            }
            mir::Statement::AssignLocal { target, value } => {
                let mut roots = if value.mixed_ownership() == mir::MixedOwnership::ShellOnly {
                    self.sources(program, value)?
                } else if let Some(source) = value.direct_place_local() {
                    // Moving an owned shell changes its home, not the lifetime
                    // of any payload it borrows from another owner or lease.
                    self.roots[source.0]
                        .iter()
                        .filter(|root| root.local != source)
                        .cloned()
                        .collect()
                } else {
                    HashSet::default()
                };
                roots.insert(Place::local(*target));
                Some((*target, roots))
            }
            _ => None,
        };
        let assigned_loans = if let mir::Statement::AssignLocal { value, .. }
        | mir::Statement::AssignLocalGroup { value, .. } = statement
        {
            retained::value_sources(program, value, &self.roots, &self.loans)?
        } else {
            HashSet::default()
        };
        let assigned_payload = if let mir::Statement::AssignLocal { value, .. } = statement {
            self.exact_payload_loans(program, value)?
        } else {
            None
        };
        let assigned_parents = if let mir::Statement::AssignLocal { value, .. }
        | mir::Statement::AssignLocalGroup { value, .. } = statement
        {
            byte_regions::value_parents(program, function, value, &self.parents)?
        } else {
            HashSet::default()
        };
        let assigned_view_parents = match statement {
            mir::Statement::AssignLocal { value, .. } => Self::value_parents(program, value)?,
            mir::Statement::CoreCollection { collection, .. } => HashSet::from_iter([*collection]),
            mir::Statement::ForeignField {
                aggregate,
                access: mir::ForeignFieldAccess::Region { .. },
                ..
            } => aggregate_owner(*aggregate).into_iter().collect(),
            _ => HashSet::default(),
        };
        let assigned_storage = match statement {
            mir::Statement::AssignLocal { value, .. }
            | mir::Statement::AssignLocalGroup { value, .. } => {
                Some(
                    self.storage
                        .value(program, value, &self.roots, &self.loans)?,
                )
            }
            _ => None,
        };
        let collection_result = match statement {
            mir::Statement::CoreCollection {
                collection,
                operation:
                    mir::CoreCollectionOperation::KeyAt { .. }
                    | mir::CoreCollectionOperation::ValueAt { .. }
                    | mir::CoreCollectionOperation::Remove { .. }
                    | mir::CoreCollectionOperation::Exchange { .. },
            } => Some((
                self.loans[collection.0].clone(),
                self.storage
                    .collection_value(*collection, &self.roots, &self.loans),
            )),
            _ => None,
        };
        let stored_collection = match statement {
            mir::Statement::CollectionAdd {
                span,
                collection,
                value,
                op,
                ..
            } if *op != mir::CollectionMutationOp::Remove => {
                Some((*collection, Some(*span), vec![value], Vec::new()))
            }
            mir::Statement::CollectionSet {
                index_span,
                collection,
                key,
                value,
            } => Some((*collection, Some(*index_span), vec![key, value], Vec::new())),
            mir::Statement::AssignCollectionIndex {
                index_span,
                collection,
                value,
                ..
            } => Some((*collection, Some(*index_span), vec![value], Vec::new())),
            mir::Statement::CoreCollection {
                collection,
                operation,
            } => {
                let origin = match operation {
                    mir::CoreCollectionOperation::Insert { storage_origin, .. }
                    | mir::CoreCollectionOperation::Exchange { storage_origin, .. } => {
                        *storage_origin
                    }
                    _ => None,
                };
                let inputs = operation.transfers();
                (!inputs.is_empty()).then_some((*collection, origin, Vec::new(), inputs))
            }
            _ => None,
        }
        .map(|(collection, origin, values, locals)| {
            let incoming = self.storage.collection_inputs(
                program,
                &values,
                &locals,
                &self.roots,
                &self.loans,
            )?;
            let incoming = match statement {
                mir::Statement::AssignCollectionIndex {
                    positional: true,
                    value,
                    ..
                } => {
                    let sources = incoming.sources();
                    self.storage
                        .written_back(collection, value, incoming, sources)
                }
                _ => incoming,
            };
            Ok::<_, BackendError>((collection, origin, incoming))
        })
        .transpose()?;
        if checking {
            for source in &assigned_loans {
                if !source.inherited && self.ended.contains(&source.local) {
                    return Err(malformed_mir("iterator retains an ended source owner"));
                }
            }
            let stored = match statement {
                mir::Statement::AssignProperty {
                    object,
                    property,
                    value,
                    ..
                } if property_in(program, property.class, *property)?
                    .borrowed_source
                    .is_none() =>
                {
                    Some((Some(*object), value))
                }
                mir::Statement::AssignStatic { value, .. } => Some((None, value)),
                _ => None,
            };
            if let Some((object, value)) = stored {
                if let Some(object) = object {
                    let stored = self
                        .storage
                        .value(program, value, &self.roots, &self.loans)?;
                    let sources = match stored.normalized_sources() {
                        Some(sources) => sources,
                        None => retained::value_sources(program, value, &self.roots, &self.loans)?,
                    };
                    retained::validate_property_storage(program, function, object, &sources)?;
                } else {
                    self.independent_value(program, function, value)?;
                }
            }
        }
        self.accesses(
            program,
            function,
            &collect_statement_class_local_accesses(statement),
            checking,
        )?;
        if checking && Self::stores(statement) {
            let completed = after.map(|after| {
                let mut completed = self.clone();
                completed.expire_dead_last_use_sources(program, function, after);
                completed
            });
            completed
                .as_ref()
                .unwrap_or(self)
                .store_conflicts(statement)?;
        }
        if let Some((collection, origin, incoming)) = stored_collection {
            if checking
                && incoming
                    .sources()
                    .iter()
                    .any(|source| !source.inherited && self.ended.contains(&source.local))
            {
                return Err(malformed_mir("collection retains an ended source owner"));
            }
            self.store_collection_sources(collection, origin, incoming, program, function)?;
        }
        if let mir::Statement::CollectionClear { collection, .. } = statement {
            self.clear_collection_sources(*collection);
        }
        if let Some((target, roots)) = assignment {
            if checking {
                self.conflicting_definition(function, target)?;
            }
            let element = self.storage.copied_element(target, statement);
            self.assign(function, target, roots);
            self.view_parents[target.0] = assigned_view_parents;
            self.loans[target.0] = assigned_loans.clone();
            if let Some(payload) = assigned_payload {
                self.payload_loans.insert(target, payload);
            }
            self.parents[target.0] = assigned_parents.clone();
            if let Some(value) = &assigned_storage {
                self.storage
                    .assign(target, value, local_in(function, target)?.owned);
                if let Some(sources) = value.normalized_sources() {
                    self.loans[target.0] = sources;
                }
            }
            if let Some(element) = element {
                self.storage
                    .hold_element(target, element, &self.loans[target.0]);
            }
        }
        match statement {
            mir::Statement::CoreCollection { operation, .. } => {
                if !matches!(
                    operation,
                    mir::CoreCollectionOperation::KeyAt { .. }
                        | mir::CoreCollectionOperation::ValueAt { .. }
                ) {
                    for target in operation.outputs() {
                        if checking {
                            self.conflicting_definition(function, target)?;
                        }
                        let roots = if local_in(function, target)?.owned {
                            HashSet::from_iter([Place::local(target)])
                        } else {
                            HashSet::default()
                        };
                        self.assign(function, target, roots);
                        self.loans[target.0].clear();
                    }
                }
            }
            mir::Statement::AssignLocalGroup { targets, .. } => {
                for target in targets {
                    if checking {
                        self.conflicting_definition(function, *target)?;
                    }
                    self.assign(function, *target, HashSet::default());
                    self.loans[target.0] = assigned_loans.clone();
                    self.parents[target.0] = assigned_parents.clone();
                    if let Some(value) = &assigned_storage {
                        self.storage
                            .assign(*target, value, local_in(function, *target)?.owned);
                        if let Some(sources) = value.normalized_sources() {
                            self.loans[target.0] = sources;
                        }
                    }
                }
            }
            mir::Statement::ExtractErrorObject { target, .. } => {
                self.assign(function, *target, HashSet::default())
            }
            mir::Statement::TakeProperty {
                target,
                object,
                property,
                ..
            } => {
                let local = local_in(function, *target)?;
                let value = retained::carries_source(program, local.ty).then(|| {
                    self.storage.property_value(
                        *object,
                        *property,
                        local.ty,
                        &self.roots,
                        &self.loans,
                    )
                });
                self.assign(function, *target, HashSet::default());
                if let Some(value) = value {
                    self.loans[target.0] = value.sources();
                    self.storage.assign(*target, &value, local.owned);
                }
            }
            mir::Statement::BindPayloadEnumFields {
                source,
                case,
                mode,
                targets,
                ..
            } => {
                let source_loans = self.loans[source.0].clone();
                let source_roots = self.roots[source.0].clone();
                let borrows_payload = *mode != mir::MatchBindingMode::ConsumedArm;
                if checking && !borrows_payload {
                    self.conflicts(*source)?;
                }
                for (index, target) in targets.iter().enumerate() {
                    let definition = local_in(function, *target)?;
                    if checking {
                        self.conflicting_definition(function, *target)?;
                    }
                    let borrows_storage = borrows_payload && definition.ty.has_move_ownership();
                    let roots = if borrows_storage {
                        source_roots.clone()
                    } else {
                        HashSet::default()
                    };
                    self.assign(function, *target, roots);
                    let field = self.payload_loans.get(source).map_or_else(
                        || PayloadFieldLoans {
                            contents: stored_owners::Contents::unpartitioned(
                                if retained::carries_source(program, definition.ty) {
                                    source_loans.clone()
                                } else {
                                    HashSet::default()
                                },
                            ),
                            nested: None,
                        },
                        |fields| fields.get(&(*case, index)).cloned().unwrap_or_default(),
                    );
                    self.loans[target.0] = field.contents.sources();
                    self.storage.hold_payload(*target, field.contents);
                    if let Some(nested) = field.nested {
                        self.payload_loans.insert(*target, nested);
                    }
                    if borrows_storage {
                        self.view_parents[target.0].insert(*source);
                    }
                }
                if !borrows_payload {
                    let moved = targets
                        .iter()
                        .flat_map(|target| &self.loans[target.0])
                        .cloned()
                        .collect::<HashSet<_>>();
                    self.loans[source.0].retain(|loan| !moved.contains(loan));
                    self.payload_loans.remove(source);
                }
            }
            mir::Statement::CleanupConstructorPhase { object: local, .. }
            | mir::Statement::DropClass { local, .. }
            | mir::Statement::DropError { local }
            | mir::Statement::DropMixed { local }
            | mir::Statement::DropFunction { local, .. }
            | mir::Statement::DropCollection { local, .. }
            | mir::Statement::DropPayloadEnum { local, .. }
            | mir::Statement::DropSharedReference { local, .. }
            | mir::Statement::DropWeakReference { local, .. }
            | mir::Statement::DropWritableSharedReference { local, .. }
            | mir::Statement::DropWritableWeakReference { local, .. }
            | mir::Statement::DropSharedReferenceAccess { local, .. } => {
                if checking {
                    self.conflicts(*local)?;
                }
                self.end(*local);
            }
            _ => {}
        }
        if let (Some((sources, storage)), mir::Statement::CoreCollection { operation, .. }) =
            (collection_result, statement)
        {
            for target in operation.outputs() {
                let local = local_in(function, target)?;
                if retained::carries_source(program, local.ty) {
                    self.loans[target.0] = storage
                        .normalized_sources()
                        .unwrap_or_else(|| sources.clone());
                    self.storage.assign(target, &storage, local.owned);
                }
            }
        }
        Ok(())
    }

    pub(super) fn edge(
        &self,
        program: &mir::Program,
        function: &mir::Function,
        block: mir::BlockId,
        terminator: &mir::Terminator,
        target: mir::BlockId,
        callback_origins: &call_origins::CallbackOrigins,
    ) -> Result<Self, BackendError> {
        let mut state = self.clone();
        if let mir::Terminator::Branch {
            condition,
            then_block,
            else_block,
        } = terminator
        {
            if then_block != else_block {
                state.narrow_absent_payload(condition, target == *then_block);
            }
        }
        if let mir::Terminator::Branch {
            condition:
                mir::BoolExpression::PayloadEnumIsCase {
                    local, ty, case, ..
                },
            then_block,
            else_block,
        } = terminator
        {
            if then_block != else_block {
                let selected = target == *then_block;
                if let Some(fields) = state.payload_loans.get_mut(local) {
                    fields.retain(|(candidate, _), _| (*candidate == *case) == selected);
                    state.loans[local.0] = fields
                        .values()
                        .flat_map(|field| field.contents.sources())
                        .collect();
                    state
                        .storage
                        .retain_sources(*local, |source| state.loans[local.0].contains(source));
                } else if program.enums.get(ty.id.0).is_some_and(|definition| {
                    definition
                        .cases
                        .get(case.index)
                        .is_some_and(|tested| tested.id == *case)
                        && definition
                            .cases
                            .iter()
                            .filter(|candidate| (candidate.id == *case) == selected)
                            .all(|candidate| {
                                candidate
                                    .payload
                                    .iter()
                                    .all(|field| !retained::carries_source(program, field.ty))
                            })
                }) {
                    state.loans[local.0].clear();
                    state.storage.retain_sources(*local, |_| false);
                    state.payload_loans.insert(*local, HashMap::default());
                }
            }
        }
        let returned_storage = self.returned_storage_on_edge(
            program,
            terminator,
            target,
            callback_origins.get(&(function.id, block)),
        )?;
        let (result, borrow) = match terminator {
            mir::Terminator::CheckedCall {
                function: callee,
                args,
                result,
                success,
                ..
            } if *success == target => {
                let borrow = function_in(program, *callee)?
                    .return_borrow
                    .map(|borrow| borrowed_call_rvalue_source(program, *callee, args, borrow))
                    .transpose()?;
                (*result, borrow)
            }
            mir::Terminator::IndirectCall {
                function_type,
                args,
                result,
                continuation: success,
                ..
            }
            | mir::Terminator::CheckedIndirectCall {
                function_type,
                args,
                result,
                success,
                ..
            } if *success == target => {
                let borrow = match function_type_in(program, *function_type)?.return_borrow {
                    Some(mir::ReturnBorrow {
                        source: mir::BorrowSource::Parameter(index),
                        ..
                    }) => args.get(index),
                    _ => None,
                };
                (*result, borrow)
            }
            mir::Terminator::CheckedCall { error, failure, .. }
            | mir::Terminator::CheckedIndirectCall { error, failure, .. }
            | mir::Terminator::CheckedConstruct { error, failure, .. }
            | mir::Terminator::CheckedIo { error, failure, .. }
            | mir::Terminator::CheckedDeadlineFromNow { error, failure, .. }
            | mir::Terminator::CheckedCancellationRequest { error, failure, .. }
                if *failure == target =>
            {
                (Some(*error), None)
            }
            mir::Terminator::CheckedConstruct {
                result, success, ..
            } if *success == target => (Some(*result), None),
            mir::Terminator::CheckedIo {
                result, success, ..
            }
            | mir::Terminator::CheckedDeadlineFromNow {
                result, success, ..
            }
            | mir::Terminator::CheckedCancellationRequest {
                result, success, ..
            } if *success == target => (*result, None),
            _ => (None, None),
        };
        let readiness_source = match terminator {
            mir::Terminator::CheckedIo {
                operation: mir::CheckedIoOperation::BorrowReadinessStream { set, .. },
                success,
                ..
            } if *success == target => Some(*set),
            _ => None,
        };
        if let Some(result) = result {
            let roots = if byte_regions::kind(local_in(function, result)?.ty).is_some() {
                HashSet::from_iter([Place::local(result)])
            } else if !local_in(function, result)?.owned {
                if let Some(source) = readiness_source {
                    state.roots[source.0].clone()
                } else {
                    // A call can return any part of what it borrows.
                    borrow
                        .map(|value| state.sources(program, value))
                        .transpose()?
                        .unwrap_or_default()
                        .into_iter()
                        .map(|mut place| {
                            place.opaque = true;
                            place
                        })
                        .collect()
                }
            } else {
                HashSet::default()
            };
            let loans = match terminator {
                mir::Terminator::CheckedIo {
                    operation: mir::CheckedIoOperation::TransferGroupReadRegion { group, .. },
                    success,
                    ..
                } if *success == target => state.roots[group.0]
                    .iter()
                    .cloned()
                    .map(|place| Source::new(place, false, false, mir::RetainedLifetime::LastUse))
                    .collect(),
                mir::Terminator::CheckedIo {
                    operation: mir::CheckedIoOperation::BeginTransferGroup { set, plan, .. },
                    success,
                    ..
                } if *success == target => {
                    let mut sources = state.loans[plan.0].clone();
                    sources.extend(state.roots[set.0].iter().cloned().map(|place| {
                        Source::new(place, false, true, mir::RetainedLifetime::Cleanup)
                    }));
                    sources
                }
                mir::Terminator::CheckedIo {
                    operation:
                        mir::CheckedIoOperation::ConfigureTransferPlan {
                            previous, region, ..
                        },
                    success,
                    ..
                } if *success == target => {
                    let mut sources = previous
                        .map(|previous| state.loans[previous.0].clone())
                        .unwrap_or_default();
                    sources.extend(state.loans[region.0].iter().cloned().map(|mut source| {
                        source.lifetime = mir::RetainedLifetime::Cleanup;
                        source
                    }));
                    sources
                }
                // A watch keeps its source in shared use until the plan, and
                // the group begun from it, is destroyed.
                mir::Terminator::CheckedIo {
                    operation:
                        mir::CheckedIoOperation::WatchTransferPlan {
                            previous, source, ..
                        },
                    success,
                    ..
                } if *success == target => {
                    let mut sources = previous
                        .map(|previous| state.loans[previous.0].clone())
                        .unwrap_or_default();
                    sources.extend(state.roots[source.0].iter().cloned().map(|place| {
                        Source::new(place, false, false, mir::RetainedLifetime::Cleanup)
                    }));
                    sources
                }
                mir::Terminator::CheckedConstruct {
                    constructor,
                    args,
                    success,
                    ..
                } if *success == target => retained::call_sources(
                    program,
                    *constructor,
                    args,
                    true,
                    &state.roots,
                    &state.loans,
                )?,
                mir::Terminator::CheckedCall {
                    function: callee,
                    args,
                    success,
                    ..
                } if *success == target => retained::call_sources(
                    program,
                    *callee,
                    args,
                    false,
                    &state.roots,
                    &state.loans,
                )?,
                mir::Terminator::IndirectCall {
                    callee,
                    args,
                    continuation: success,
                    ..
                }
                | mir::Terminator::CheckedIndirectCall {
                    callee,
                    args,
                    success,
                    ..
                } if *success == target => retained::indirect_sources(
                    program,
                    callee,
                    args,
                    &state.roots,
                    &state.loans,
                    callback_origins.get(&(function.id, block)),
                )?,
                _ => HashSet::default(),
            };
            let parents = match terminator {
                mir::Terminator::CheckedCall {
                    function: callee,
                    args,
                    success,
                    ..
                } if *success == target => {
                    byte_regions::call_parents(program, function, *callee, args, &state.parents)?
                }
                mir::Terminator::IndirectCall {
                    function_type,
                    args,
                    continuation: success,
                    ..
                }
                | mir::Terminator::CheckedIndirectCall {
                    function_type,
                    args,
                    success,
                    ..
                } if *success == target => {
                    let signature = function_type_in(program, *function_type)?;
                    if let Some(mir::ReturnBorrow {
                        source: mir::BorrowSource::Parameter(index),
                        writable,
                        ..
                    }) = signature.return_borrow
                    {
                        let value = args.get(index).ok_or_else(|| {
                            malformed_mir("retained indirect parent argument is missing")
                        })?;
                        if signature.parameters[index].mode == mir::FunctionParameterMode::Take {
                            byte_regions::value_parents(program, function, value, &state.parents)?
                        } else {
                            byte_regions::reborrow_parents(
                                program,
                                function,
                                value,
                                writable,
                                &state.parents,
                            )?
                        }
                    } else {
                        HashSet::default()
                    }
                }
                _ => HashSet::default(),
            };
            let view_parents = if let Some(source) = readiness_source {
                HashSet::from_iter([source])
            } else {
                borrow
                    .map(|value| Self::value_parents(program, value))
                    .transpose()?
                    .unwrap_or_default()
            };
            let ty = local_in(function, result)?.ty;
            let loans = retained::held_as(ty, loans);
            let returned_storage = returned_storage.map(|storage| storage.read_as(ty));
            state.assign(function, result, roots);
            state.view_parents[result.0] = view_parents;
            state.loans[result.0] = loans;
            state.parents[result.0] = parents;
            if let Some(storage) = &returned_storage {
                state
                    .storage
                    .assign(result, storage, local_in(function, result)?.owned);
                // Unnormalized container contents do not replace a view's loan.
                if let Some(sources) = storage.normalized_sources() {
                    state.loans[result.0] = sources;
                }
            }
        }
        state.stored_call_edge(program, terminator, target)?;
        Ok(state)
    }

    /// Shared monotone join for ordinary views and whole-program pending proofs.
    pub(super) fn join(&mut self, incoming: Self) -> bool {
        let before = self.clone();
        self.storage
            .join(&incoming.storage, &self.loans, &incoming.loans);
        self.payload_loans.retain(|local, fields| {
            let Some(other) = incoming.payload_loans.get(local) else {
                return false;
            };
            merge_payload_loans(fields, other);
            true
        });
        self.roots.extend(&incoming.roots);
        self.loans.extend(&incoming.loans);
        self.parents.extend(&incoming.parents);
        self.view_parents.extend(&incoming.view_parents);
        self.view_access
            .join_settled(&incoming.view_access, |_, access, incoming| {
                let joined = match (*access, *incoming) {
                    (Some(left), Some(right)) => Some(left || right),
                    (left, right) => left.or(right),
                };
                (joined != *access).then_some(joined)
            });
        self.ended.extend(&incoming.ended);
        *self != before
    }

    pub(super) fn join_edge(&mut self, mut incoming: Self, cyclic: bool) -> bool {
        if cyclic {
            // An idle entry has no path that could grow.
            for (local, next) in incoming.roots.clone().active() {
                let old = &self.roots[local];
                let widened = next.iter().cloned().map(|mut place| {
                    place.widen_on_cycle(old.iter());
                    place
                });
                incoming.roots.set(mir::LocalId(local), widened.collect());
            }
            for (local, next) in incoming.loans.clone().active() {
                let mut next = next.clone();
                widen_sources_on_cycle(&self.loans[local], &mut next);
                incoming.loans.set(local, next);
            }
            for (local, fields) in &mut incoming.payload_loans {
                widen_payload_loans_on_cycle(&self.loans[local.0], fields);
            }
        }
        self.join(incoming)
    }
}

/// Reverse postorder avoids repeatedly propagating unfinished forward joins.
/// DFS backedges still govern widening on every reachable CFG cycle.
/// Reverse-postorder ranks and back edges of the reachable blocks.
pub(super) struct BlockOrder {
    back_edges: HashSet<(mir::BlockId, mir::BlockId)>,
    ranks: Vec<usize>,
}

impl BlockOrder {
    pub(super) fn new(function: &mir::Function) -> Result<Self, BackendError> {
        let mut marks = vec![0; function.blocks.len()];
        let mut edges = HashSet::default();
        let mut ranks = vec![usize::MAX; function.blocks.len()];
        let mut finished = 0;
        let mut stack = vec![(
            function.entry_block,
            analysis_terminator_targets(
                &block_in(function, function.entry_block)?.terminator,
                true,
            ),
        )];
        marks[function.entry_block.0] = 1;
        while let Some((id, targets)) = stack.last_mut() {
            if let Some(target) = targets.pop() {
                block_in(function, target)?;
                match marks[target.0] {
                    0 => {
                        marks[target.0] = 1;
                        stack.push((
                            target,
                            analysis_terminator_targets(
                                &block_in(function, target)?.terminator,
                                true,
                            ),
                        ));
                    }
                    1 => {
                        edges.insert((*id, target));
                    }
                    _ => {}
                }
            } else {
                marks[id.0] = 2;
                ranks[id.0] = finished;
                finished += 1;
                stack.pop();
            }
        }
        for rank in ranks.iter_mut().filter(|rank| **rank != usize::MAX) {
            *rank = finished - 1 - *rank;
        }
        Ok(Self {
            back_edges: edges,
            ranks,
        })
    }

    pub(super) fn is_back_edge(&self, from: mir::BlockId, to: mir::BlockId) -> bool {
        self.back_edges.contains(&(from, to))
    }
}

/// A worklist in reverse postorder whose nodes also carry the finalizer exits
/// selected on the way in (see [`super::FinalizerExits`]), so a shared
/// finalizer does not merge one exit's state into another exit's
/// continuation. Pushing a queued node again does not duplicate it.
pub(super) struct NodeWorklist {
    blocks: BlockOrder,
    /// Each node with its block's rank.
    pending: std::collections::BTreeSet<(usize, Node)>,
}

pub(super) type Node = (mir::BlockId, super::FinalizerSelections);

impl NodeWorklist {
    pub(super) fn new(function: &mir::Function) -> Result<Self, BackendError> {
        let blocks = BlockOrder::new(function)?;
        let mut worklist = Self {
            blocks,
            pending: std::collections::BTreeSet::new(),
        };
        worklist.push((function.entry_block, Vec::new()));
        Ok(worklist)
    }

    pub(super) fn push(&mut self, node: Node) {
        let rank = self.blocks.ranks[node.0 .0];
        self.pending.insert((rank, node));
    }

    pub(super) fn pop(&mut self) -> Option<Node> {
        self.pending.pop_first().map(|(_, node)| node)
    }

    pub(super) fn is_back_edge(&self, from: mir::BlockId, to: mir::BlockId) -> bool {
        self.blocks.is_back_edge(from, to)
    }
}

/// The successors of a node: the selected exit's continuation at a finalizer
/// completion entered through a known exit, otherwise every analysis target.
pub(super) fn node_successors(
    finalizers: &super::FinalizerExits<'_>,
    block: &mir::BasicBlock,
    incoming: &super::FinalizerSelections,
) -> Vec<Node> {
    let mut selections = incoming.clone();
    finalizers.enter(block.id, &mut selections);
    match finalizers.selected(block.id, &selections) {
        Some(selected) => vec![selected],
        None => analysis_terminator_targets(&block.terminator, true)
            .into_iter()
            .map(|target| (target, selections.clone()))
            .collect(),
    }
}

/// Only actual later uses extend LastUse loans. Lexical EndBorrow and
/// DropFunction bookkeeping does not use borrowed captures; cleanup-dependent
/// loans remain live independently until the owned environment is destroyed.
/// Reuse the canonical MIR access and CFG walkers, including checked edge defs.
/// Each live local also records what it still uses (see [`Hold`]).
struct LastUseLiveness {
    statements: Vec<Vec<Holds>>,
    terminators: Vec<Holds>,
}

impl LastUseLiveness {
    /// A Copy payload enum can hold a region, so its loans also end at last use.
    fn tracks(program: &mir::Program, ty: mir::Type) -> bool {
        byte_regions::kind(ty).is_some()
            || ty.has_move_ownership()
            || matches!(
                ty,
                mir::Type::PayloadEnum(_) | mir::Type::NullablePayloadEnum(_)
            ) && program.carries_retained_sources(ty)
    }

    /// What each tracked local is used for by one statement or terminator.
    /// Only synthetic carriers distinguish field uses; a named binding or
    /// owner is always used as a whole.
    fn uses(
        program: &mir::Program,
        function: &mir::Function,
        accesses: &ClassLocalAccesses<'_>,
        store: Option<(mir::LocalId, crate::class_layout::PropertyId)>,
    ) -> Uses {
        let definition = |local: mir::LocalId| {
            function
                .locals
                .get(local.0)
                .filter(|definition| Self::tracks(program, definition.ty))
        };
        let mut holds = Uses::default();
        let mut field_use =
            |local: mir::LocalId, field: Option<(crate::class_layout::PropertyId, FieldUse)>| {
                let Some(definition) = definition(local) else {
                    return;
                };
                let hold = match field {
                    Some((field, used)) if definition.synthetic && !definition.owned => {
                        Hold::Fields(HashMap::from_iter([(field, used)]))
                    }
                    _ => Hold::Whole,
                };
                holds
                    .entry(local)
                    .and_modify(|held: &mut Hold| held.merge(&hold))
                    .or_insert(hold);
            };
        for local in accesses
            .resource_reads
            .iter()
            .chain(&accesses.resource_transfers)
            .chain(&accesses.collection_mutations)
        {
            field_use(*local, None);
        }
        for access in accesses.iter() {
            match access {
                ClassLocalAccess::Borrow(local) | ClassLocalAccess::Transfer(local) => {
                    field_use(local, None)
                }
                ClassLocalAccess::PropertyBorrow(local, property) => {
                    field_use(local, Some((property, FieldUse::Read)))
                }
                ClassLocalAccess::BeginCall
                | ClassLocalAccess::Call(_, _)
                | ClassLocalAccess::BeginConditional
                | ClassLocalAccess::EndConditional => {}
            }
        }
        if let Some((object, property)) = store {
            field_use(object, Some((property, FieldUse::Store)));
        }
        holds
    }

    /// What is still used at the end of `block`, before its terminator.
    fn at_terminator(
        function: &mir::Function,
        block: &mir::BasicBlock,
        uses: &Uses,
        entries: &[Holds],
    ) -> Result<Holds, BackendError> {
        let mut live = None::<Holds>;
        for target in analysis_terminator_targets(&block.terminator, true) {
            block_in(function, target)?;
            let mut incoming = entries[target.0].clone();
            let defined = match &block.terminator {
                mir::Terminator::CheckedCall {
                    result, success, ..
                }
                | mir::Terminator::CheckedIndirectCall {
                    result, success, ..
                }
                | mir::Terminator::CheckedIo {
                    result, success, ..
                }
                | mir::Terminator::CheckedDeadlineFromNow {
                    result, success, ..
                }
                | mir::Terminator::CheckedCancellationRequest {
                    result, success, ..
                } if *success == target => *result,
                mir::Terminator::CheckedConstruct {
                    result, success, ..
                } if *success == target => Some(*result),
                mir::Terminator::CheckedCall { error, failure, .. }
                | mir::Terminator::CheckedIndirectCall { error, failure, .. }
                | mir::Terminator::CheckedConstruct { error, failure, .. }
                | mir::Terminator::CheckedIo { error, failure, .. }
                | mir::Terminator::CheckedDeadlineFromNow { error, failure, .. }
                | mir::Terminator::CheckedCancellationRequest { error, failure, .. }
                    if *failure == target =>
                {
                    Some(*error)
                }
                mir::Terminator::IndirectCall {
                    result,
                    continuation,
                    ..
                } if *continuation == target => *result,
                _ => None,
            };
            if let Some(result) = defined {
                incoming.set(result.0, None);
            }
            match &mut live {
                Some(live) => merge_holds(live, &incoming),
                None => live = Some(incoming),
            }
        }
        let mut live = live.unwrap_or_else(|| Holds::new(function.locals.len(), None));
        use_locals(&mut live, uses);
        Ok(live)
    }

    /// Goes back over `statement`: what it gives a value was not used before
    /// it, and what it uses was.
    fn before_statement(live: &mut Holds, statement: &mir::Statement, uses: &Uses) {
        match statement {
            mir::Statement::AssignLocal { target, .. }
            | mir::Statement::ExtractErrorObject { target, .. }
            | mir::Statement::TakeProperty { target, .. } => live.set(target.0, None),
            mir::Statement::AssignLocalGroup { targets, .. }
            | mir::Statement::BindPayloadEnumFields { targets, .. } => {
                for target in targets {
                    live.set(target.0, None);
                }
            }
            mir::Statement::CoreCollection { operation, .. } => {
                for target in operation.outputs() {
                    live.set(target.0, None);
                }
            }
            _ => {}
        }
        use_locals(live, uses);
    }

    fn new(program: &mir::Program, function: &mir::Function) -> Result<Self, BackendError> {
        let count = function.locals.len();
        let uses = function
            .blocks
            .iter()
            .map(|block| {
                let statements = block
                    .statements
                    .iter()
                    .map(|statement| {
                        let store = match statement {
                            mir::Statement::AssignProperty {
                                object, property, ..
                            } => Some((*object, *property)),
                            _ => None,
                        };
                        Self::uses(
                            program,
                            function,
                            &collect_statement_class_local_accesses(statement),
                            store,
                        )
                    })
                    .collect::<Vec<_>>();
                let terminator = Self::uses(
                    program,
                    function,
                    &collect_terminator_class_local_accesses(&block.terminator),
                    None,
                );
                (statements, terminator)
            })
            .collect::<Vec<_>>();
        // A block is read after the blocks it goes on to, except across a
        // loop's back edge, so one pass settles a body without loops.
        let mut blocks = function.blocks.iter().collect::<Vec<_>>();
        let order = BlockOrder::new(function)?;
        blocks.sort_by_key(|block| std::cmp::Reverse(order.ranks[block.id.0]));
        let mut entries = vec![Holds::new(count, None); function.blocks.len()];
        loop {
            let mut changed = false;
            for block in &blocks {
                let (statements, terminator) = &uses[block.id.0];
                let mut live = Self::at_terminator(function, block, terminator, &entries)?;
                for (statement, uses) in block.statements.iter().zip(statements).rev() {
                    Self::before_statement(&mut live, statement, uses);
                }
                if entries[block.id.0] != live {
                    entries[block.id.0] = live;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut result = Self {
            statements: Vec::new(),
            terminators: Vec::new(),
        };
        for (block, (uses, terminator)) in function.blocks.iter().zip(&uses) {
            let terminator = Self::at_terminator(function, block, terminator, &entries)?;
            let mut live = terminator.clone();
            let mut statements = Vec::with_capacity(uses.len());
            for (statement, uses) in block.statements.iter().zip(uses).rev() {
                Self::before_statement(&mut live, statement, uses);
                statements.push(live.clone());
            }
            statements.reverse();
            result.statements.push(statements);
            result.terminators.push(terminator);
        }
        Ok(result)
    }
}

/// What one statement or terminator uses.
type Uses = HashMap<mir::LocalId, Hold>;

fn use_locals(live: &mut Holds, uses: &Uses) {
    for (local, hold) in uses {
        if let Some(merged) = merged_hold(&live[local.0], &Some(hold.clone())) {
            live[local.0] = merged;
        }
    }
}

pub(super) fn validate(
    program: &mir::Program,
    function: &mir::Function,
    callback_origins: &call_origins::CallbackOrigins,
) -> Result<(), BackendError> {
    let mut returned_selectors = HashSet::default();
    let mut returned_storage = Vec::new();
    let mut normal_removals = Vec::new();
    let mut exceptional_removals = Vec::new();
    let liveness = LastUseLiveness::new(program, function)?;
    let finalizers = super::FinalizerExits::of(function);
    let mut pending = NodeWorklist::new(function)?;
    let mut entries = HashMap::<Node, State>::default();
    entries.insert(
        (function.entry_block, Vec::new()),
        State::new(program, function),
    );
    while let Some(node) = pending.pop() {
        let id = node.0;
        let mut state = entries[&node].clone();
        let block = block_in(function, id)?;
        for (index, statement) in block.statements.iter().enumerate() {
            state.expire_dead_last_use_sources(
                program,
                function,
                &liveness.statements[id.0][index],
            );
            state.statement(program, function, statement, false, None)?;
        }
        state.expire_dead_last_use_sources(program, function, &liveness.terminators[id.0]);
        state.accesses(
            program,
            function,
            &collect_terminator_class_local_accesses(&block.terminator),
            false,
        )?;
        for successor in node_successors(&finalizers, block, &node.1) {
            let target = successor.0;
            block_in(function, target)?;
            let outgoing = state.edge(
                program,
                function,
                id,
                &block.terminator,
                target,
                callback_origins,
            )?;
            let changed = match entries.get_mut(&successor) {
                None => {
                    entries.insert(successor.clone(), outgoing);
                    true
                }
                Some(existing) => existing.join_edge(outgoing, pending.is_back_edge(id, target)),
            };
            if changed {
                pending.push(successor);
            }
        }
    }
    let mut nodes = entries.into_iter().collect::<Vec<_>>();
    nodes.sort_by(|(left, _), (right, _)| left.cmp(right));
    for ((block_id, _), mut state) in nodes {
        let block = block_in(function, block_id)?;
        for (index, statement) in block.statements.iter().enumerate() {
            state.expire_dead_last_use_sources(
                program,
                function,
                &liveness.statements[block.id.0][index],
            );
            let after = liveness.statements[block.id.0]
                .get(index + 1)
                .unwrap_or(&liveness.terminators[block.id.0]);
            state
                .statement(program, function, statement, true, Some(after))
                .map_err(|mut error| {
                    error.message.push_str(&format!(
                        " in `{}` block{} statement{index}",
                        function.name, block.id.0
                    ));
                    error
                })?;
        }
        state.expire_dead_last_use_sources(program, function, &liveness.terminators[block.id.0]);
        if let mir::Terminator::Return(value) = &block.terminator {
            returned_selectors.extend(state.returned_storage_selectors(program, value)?);
            returned_storage.push(state.returned_storage(program, function, value)?);
            let sources = retained::value_sources(program, value, &state.roots, &state.loans)?;
            if matches!(value.ty(), mir::Type::Region(_)) && sources.is_empty() {
                return Err(malformed_mir(
                    "byte region return has no retained source provenance",
                ));
            }
            retained::validate_return(program, function, &sources)?;
        }
        retained::validate_indirect_inputs(
            program,
            function,
            &block.terminator,
            &state.roots,
            &state.loans,
        )?;
        state
            .accesses(
                program,
                function,
                &collect_terminator_class_local_accesses(&block.terminator),
                true,
            )
            .map_err(|mut error| {
                error.message.push_str(&format!(
                    " in `{}` block{} terminator",
                    function.name, block.id.0
                ));
                error
            })?;
        match &block.terminator {
            mir::Terminator::Return(_) | mir::Terminator::ReturnVoid => {
                state.validate_stored_exit(function, false)?;
                normal_removals.push(state.removed_storage(function));
            }
            mir::Terminator::PropagateError { .. } => {
                state.validate_stored_exit(function, true)?;
                exceptional_removals.push(state.removed_storage(function));
            }
            _ => {}
        }
    }
    let declared = retained::contract(function)
        .map(|plan| plan.returned_selectors.iter().cloned().collect())
        .unwrap_or_default();
    if returned_selectors != declared {
        return Err(malformed_mir(format!(
            "returned ownership selectors disagree with executable storage provenance in `{}`: inferred {returned_selectors:?}, declared {declared:?}",
            function.name
        )));
    }
    stored_owners::validate_returned_storage(function, returned_storage)?;
    stored_owners::validate_removals(function, normal_removals, exceptional_removals)?;
    Ok(())
}

/// The local that owns the storage of a foreign struct or union place: the
/// local itself, the class value whose property holds the aggregate, the
/// collection whose element it is or the region that views it. A
/// static property's storage belongs to no local.
fn aggregate_owner(place: mir::InlinePlace) -> Option<mir::LocalId> {
    match place {
        mir::InlinePlace::Local(local) | mir::InlinePlace::NullableLocalAssumeNonNull(local) => {
            Some(local)
        }
        mir::InlinePlace::Property { object, .. }
        | mir::InlinePlace::NullablePropertyAssumeNonNull { object, .. } => Some(object),
        mir::InlinePlace::CollectionElement { collection, .. }
        | mir::InlinePlace::NullableCollectionElementAssumeNonNull { collection, .. } => {
            Some(collection)
        }
        mir::InlinePlace::Static(_) | mir::InlinePlace::NullableStaticAssumeNonNull(_) => None,
    }
}

#[cfg(test)]
mod worklist_tests {
    use super::*;

    #[test]
    fn nested_payload_loan_paths_widen_with_the_carrier_on_loop_edges() {
        use crate::class_layout::{ClassId, PropertyId};
        use crate::enums::{EnumCaseId, EnumId};

        let owner = mir::LocalId(0);
        let property = PropertyId {
            class: ClassId(0),
            index: 0,
        };
        let prefix = Place::local(owner).project(property);
        let previous = HashSet::from_iter([Source::new(
            prefix.clone(),
            false,
            true,
            mir::RetainedLifetime::Cleanup,
        )]);
        let grown = Source::new(
            prefix.project(property),
            false,
            true,
            mir::RetainedLifetime::Cleanup,
        );
        let case = (
            EnumCaseId {
                enum_id: EnumId(0),
                index: 0,
            },
            0,
        );
        let mut payload = HashMap::from_iter([(
            case,
            PayloadFieldLoans {
                contents: stored_owners::Contents::unpartitioned(HashSet::from_iter([
                    grown.clone()
                ])),
                nested: Some(HashMap::from_iter([(
                    case,
                    PayloadFieldLoans {
                        contents: stored_owners::Contents::unpartitioned(HashSet::from_iter([
                            grown,
                        ])),
                        nested: None,
                    },
                )])),
            },
        )]);
        widen_payload_loans_on_cycle(&previous, &mut payload);
        let field = &payload[&case];
        let nested = &field.nested.as_ref().unwrap()[&case];
        let loans = nested.contents.sources();
        assert_eq!(field.contents.sources(), loans);
        let loan = loans.iter().next().unwrap();
        assert!(loan.place.opaque);
        assert_eq!(loan.contract.owned_path, loan.place.fields);
    }

    #[test]
    fn a_writable_access_object_can_lend_another_object() {
        let program = crate::lower_source_to_mir(
            "lease.doria",
            r#"
class Item { writable int $value = 1; }
function store(writable WritableSharedReferenceAccess<Item> $access, writable Item $item): void {
    $access->value = 2;
    $item->value = 3;
}
function main(): void {
    let $owner = new WritableSharedReference(new Item());
    let writable $access = $owner->acquireWritableAccess();
    let writable $item = new Item();
    store($access, $item);
}
"#,
        )
        .unwrap();
        let function = program
            .functions
            .iter()
            .find(|f| f.name == "store")
            .unwrap();
        let [access, item] = [0, 1].map(|index| &function.locals[function.params[index].0]);
        let value = program
            .classes
            .iter()
            .flat_map(|class| &class.properties)
            .find(|property| property.name == "value")
            .unwrap()
            .id;
        let survives = |view: mir::Type, root: &Place, written: &Place| {
            identity_survives_write(&program, function, view, root, written).unwrap()
        };
        let lease = Place::local(access.id);
        assert!(!survives(item.ty, &lease, &lease));
        assert!(survives(item.ty, &lease, &lease.project(value)));
        assert!(survives(access.ty, &lease, &lease));
        let object = Place::local(item.id);
        assert!(survives(item.ty, &object, &object));
    }

    #[test]
    fn consumed_payload_bindings_keep_their_own_field_loans() {
        let program = crate::lower_source_to_mir(
            "split-payload-loans.doria",
            r#"
enum Split { case Both(function(): int $first, function(): int $second); }
function split(take Split $pair, function(): int $a, function(): int $b): int {
    return match (take $pair) { Split::Both($first, $second) => $first() + $second(), };
}
function main(): void { let $sum = split(Split::Both(fn() => 1, fn() => 2), fn() => 3, fn() => 4); }
"#,
        )
        .unwrap();
        let function = program
            .functions
            .iter()
            .find(|f| f.name == "split")
            .unwrap();
        let binding = function
            .blocks
            .iter()
            .flat_map(|block| &block.statements)
            .find(|statement| {
                matches!(
                    statement,
                    mir::Statement::BindPayloadEnumFields {
                        mode: mir::MatchBindingMode::ConsumedArm,
                        ..
                    }
                )
            })
            .unwrap();
        let mir::Statement::BindPayloadEnumFields {
            source,
            ty,
            case,
            targets,
            ..
        } = binding
        else {
            unreachable!();
        };
        let mut state = State::new(&program, function);
        let [_, a, b] = function.params.as_slice() else {
            panic!("expected two loan inputs");
        };
        let fields = [*a, *b]
            .into_iter()
            .map(|local| {
                let mir::Type::Function(function_type) = function.locals[local.0].ty else {
                    panic!("loan input must be a callback");
                };
                mir::Rvalue::Function(mir::FunctionExpression::Local {
                    function_type,
                    local,
                    transfer: false,
                })
            })
            .collect();
        let value = mir::Rvalue::PayloadEnum(mir::PayloadEnumExpression::Construct {
            ty: *ty,
            case: *case,
            fields,
            span: Span::default(),
        });
        let exact = state
            .exact_payload_loans(&program, &value)
            .unwrap()
            .unwrap();
        state.loans[source.0] = exact
            .values()
            .flat_map(|field| field.contents.sources())
            .collect();
        state.payload_loans.insert(*source, exact);
        let mut guarded = state.clone();
        guarded
            .roots
            .set(*a, HashSet::from_iter([Place::local(*source)]));
        guarded.view_access[a.0] = Some(false);
        let error = guarded
            .statement(&program, function, binding, true, None)
            .expect_err("a live readonly payload view prevents a consuming bind");
        assert!(error
            .message
            .contains("conflicts with a live borrowed view"));

        state
            .statement(&program, function, binding, false, None)
            .unwrap();
        assert_eq!(state.loans[targets[0].0], state.loans[a.0]);
        assert_eq!(state.loans[targets[1].0], state.loans[b.0]);
        assert_ne!(state.loans[targets[0].0], state.loans[targets[1].0]);
        assert!(state.loans[source.0].is_empty());
        assert!(!state.payload_loans.contains_key(source));
    }

    #[test]
    fn payload_case_edges_release_only_impossible_loans() {
        let program = crate::lower_source_to_mir(
            "payload-case-loans.doria",
            r#"
enum Retry { case Complete; case Pending(function(): int $resume); }
function classify(Retry $retry): void {}
function classifyNullable(?Retry $retry): void { if ($retry == null) { return; } }
function main(): void { classify(Retry::Complete); classifyNullable(null); }
"#,
        )
        .unwrap();
        let function = program
            .functions
            .iter()
            .find(|f| f.name == "classify")
            .unwrap();
        let local = function.params[0];
        let mir::Type::PayloadEnum(ty) = function.locals[local.0].ty else {
            panic!("retry must be a payload enum");
        };
        let cases = &program.enums[ty.id.0].cases;
        let state = State::new(&program, function);
        assert_eq!(state.loans[local.0].len(), 1);
        let origins = call_origins::CallbackOrigins::default();
        let then_block = mir::BlockId(1);
        let else_block = mir::BlockId(2);
        for (index, case) in cases.iter().enumerate() {
            let branch = mir::Terminator::Branch {
                condition: mir::BoolExpression::PayloadEnumIsCase {
                    local,
                    ty,
                    case: case.id,
                    nullable: false,
                },
                then_block,
                else_block,
            };
            for (target, selected) in [(then_block, true), (else_block, false)] {
                let next = state
                    .edge(
                        &program,
                        function,
                        mir::BlockId(0),
                        &branch,
                        target,
                        &origins,
                    )
                    .unwrap();
                assert_eq!(next.loans[local.0].is_empty(), (index == 0) == selected);
            }
        }

        let function = program
            .functions
            .iter()
            .find(|function| function.name == "classifyNullable")
            .unwrap();
        let local = function.params[0];
        let state = State::new(&program, function);
        assert_eq!(state.loans[local.0].len(), 1);
        let entry = &function.blocks[function.entry_block.0];
        let mir::Terminator::Branch {
            then_block,
            else_block,
            ..
        } = &entry.terminator
        else {
            panic!("nullable comparison should branch");
        };
        for (target, absent) in [(*then_block, true), (*else_block, false)] {
            let next = state
                .edge(
                    &program,
                    function,
                    entry.id,
                    &entry.terminator,
                    target,
                    &origins,
                )
                .unwrap();
            assert_eq!(next.loans[local.0].is_empty(), absent);
        }
    }

    fn graph(edges: &[Vec<usize>]) -> mir::Function {
        let program = crate::lower_source_to_mir(
            "block-worklist.doria",
            "function graph(bool $condition): void {} function main(): void { graph(false); }",
        )
        .unwrap();
        let mut function = program
            .functions
            .iter()
            .find(|f| f.name == "graph")
            .unwrap()
            .clone();
        function.entry_block = mir::BlockId(0);
        function.blocks = edges
            .iter()
            .enumerate()
            .map(|(id, targets)| mir::BasicBlock {
                id: mir::BlockId(id),
                statements: Vec::new(),
                terminator: match targets.as_slice() {
                    [] => mir::Terminator::ReturnVoid,
                    [target] => mir::Terminator::Jump(mir::BlockId(*target)),
                    [then_block, else_block] => mir::Terminator::Branch {
                        condition: mir::BoolExpression::Use {
                            operand: mir::Operand::Local(function.params[0]),
                        },
                        then_block: mir::BlockId(*then_block),
                        else_block: mir::BlockId(*else_block),
                    },
                    _ => unreachable!(),
                },
            })
            .collect();
        function
    }

    fn solve(function: &mir::Function, ordered: bool) -> (Vec<u64>, usize) {
        assert!(function.blocks.len() < 64);
        let mut worklist = NodeWorklist::new(function).unwrap();
        let mut fifo = VecDeque::from([function.entry_block]);
        let mut queued = vec![false; function.blocks.len()];
        queued[function.entry_block.0] = true;
        let mut facts = vec![0; function.blocks.len()];
        let mut visits = 0;
        while let Some(id) = if ordered {
            worklist.pop().map(|(block, _)| block)
        } else {
            fifo.pop_front()
        } {
            queued[id.0] = false;
            visits += 1;
            facts[id.0] |= 1 << id.0;
            for target in analysis_terminator_targets(&function.blocks[id.0].terminator, true) {
                let incoming = facts[target.0] | facts[id.0];
                if incoming == facts[target.0] {
                    continue;
                }
                facts[target.0] = incoming;
                if ordered {
                    worklist.push((target, Vec::new()));
                } else if !queued[target.0] {
                    queued[target.0] = true;
                    fifo.push_back(target);
                }
            }
        }
        (facts, visits)
    }

    #[test]
    fn forward_joins_converge_once_per_block_without_changing_facts() {
        let mut edges = vec![Vec::new(); 33];
        for start in (0..32).step_by(4) {
            edges[start] = vec![start + 1, start + 2];
            edges[start + 1] = vec![start + 4];
            edges[start + 2] = vec![start + 3];
            edges[start + 3] = vec![start + 4];
        }
        let function = graph(&edges);
        let (ordered, visits) = solve(&function, true);
        let (fifo, fifo_visits) = solve(&function, false);
        assert_eq!(ordered, fifo);
        assert_eq!(visits, function.blocks.len());
        assert!(fifo_visits > visits, "{fifo_visits} vs {visits}");
    }

    #[test]
    fn cycles_revisit_changed_blocks_and_retain_the_fifo_fixed_point() {
        let mut revisited = false;
        for edges in [
            vec![vec![0, 1], vec![]],
            vec![vec![1, 2], vec![3], vec![3], vec![1, 4], vec![]],
            vec![vec![1], vec![2, 5], vec![3, 4], vec![2], vec![1], vec![]],
        ] {
            let function = graph(&edges);
            let order = BlockOrder::new(&function).unwrap();
            assert!(!order.back_edges.is_empty());
            let (ordered, visits) = solve(&function, true);
            assert_eq!(ordered, solve(&function, false).0);
            revisited |= visits > function.blocks.len();
        }
        assert!(revisited);
    }

    #[test]
    fn checked_constant_aware_reachability_and_queue_deduplication_are_preserved() {
        let mut function = graph(&[vec![1, 2], vec![], vec![]]);
        let mir::Terminator::Branch { condition, .. } = &mut function.blocks[0].terminator else {
            unreachable!()
        };
        *condition = mir::BoolExpression::Use {
            operand: mir::Operand::Scalar(mir::ScalarValue::Bool(true)),
        };
        let mut worklist = NodeWorklist::new(&function).unwrap();
        assert_eq!(worklist.blocks.ranks[2], usize::MAX);
        let block = |id| (mir::BlockId(id), Vec::new());
        worklist.push(block(1));
        worklist.push(block(1));
        assert_eq!(worklist.pop(), Some(block(0)));
        assert_eq!(worklist.pop(), Some(block(1)));
        assert_eq!(worklist.pop(), None);
        worklist.push(block(1));
        assert_eq!(worklist.pop(), Some(block(1)));
        function.blocks[0].terminator = mir::Terminator::Jump(mir::BlockId(99));
        assert!(BlockOrder::new(&function).is_err());

        let program = crate::lower_source_to_mir(
            "checked-block-worklist.doria",
            r#"class Failure implements Error { function __construct(string $message) {} }
function prepare(): void throws Failure {}
function graph(): void { try { prepare(); } catch (Failure) {} }
function main(): void { graph(); }"#,
        )
        .unwrap();
        let function = program
            .functions
            .iter()
            .find(|f| f.name == "graph")
            .unwrap();
        let worklist = BlockOrder::new(function).unwrap();
        let mut checked_calls = 0;
        for block in &function.blocks {
            if let mir::Terminator::CheckedCall {
                success, failure, ..
            } = block.terminator
            {
                checked_calls += 1;
                assert_ne!(worklist.ranks[success.0], usize::MAX);
                assert_ne!(worklist.ranks[failure.0], usize::MAX);
            }
        }
        assert_eq!(checked_calls, 1);
    }
}

/// Guards behind the checks that reject malformed MIR first. They keep a gap
/// in those checks from reaching a wrong answer or a crash.
#[cfg(test)]
mod guard_tests {
    use super::*;

    fn example(name: &str) -> mir::Program {
        let path = format!(
            "{}/../../examples/native/{name}.doria",
            env!("CARGO_MANIFEST_DIR")
        );
        let source = std::fs::read_to_string(path).unwrap();
        crate::lower_source_to_mir("guard.doria", &source).unwrap()
    }

    /// The answers for every normal edge of an indirect call that
    /// `damage` changed.
    fn edge_errors(
        program: &mir::Program,
        origins: &call_origins::CallbackOrigins,
        damage: impl Fn(&mut Vec<mir::Rvalue>),
    ) -> HashSet<String> {
        let mut errors = HashSet::default();
        for function in &program.functions {
            for block in &function.blocks {
                let mut call = block.terminator.clone();
                let (args, target) = match &mut call {
                    mir::Terminator::IndirectCall {
                        args,
                        continuation: target,
                        ..
                    }
                    | mir::Terminator::CheckedIndirectCall {
                        args,
                        success: target,
                        ..
                    } => (args, *target),
                    _ => continue,
                };
                damage(args);
                if let Err(error) = State::new(program, function)
                    .edge(program, function, block.id, &call, target, origins)
                {
                    errors.insert(error.message);
                }
            }
        }
        errors
    }

    #[test]
    fn the_views_of_a_local_are_those_with_a_place_in_it() {
        let mut seed = 0x9e37_79b9_u64;
        let mut random = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % limit
        };
        let mut states = vec![ViewedPlaces::new(20); 3];
        for _ in 0..2_000 {
            let at = random(3);
            if random(5) == 0 {
                let other = states[random(3)].clone();
                states[at].extend(&other);
            } else {
                let places = (0..random(4)).map(|_| Place::local(mir::LocalId(random(20))));
                let places = places.collect();
                states[at].set(mir::LocalId(random(20)), places);
            }
            for viewed in (0..20).map(mir::LocalId) {
                let views = states[at].active().map(|(local, places)| {
                    let views = places.iter().any(|place| place.local == viewed);
                    (mir::LocalId(local), views)
                });
                let views = views.filter(|(local, views)| *views && *local != viewed);
                let views = views.map(|(local, _)| local).collect::<HashSet<_>>();
                assert_eq!(*states[at].viewers(viewed), views);
            }
        }
    }

    #[test]
    fn an_indirect_result_needs_the_argument_it_borrows() {
        // Calls that lend an argument, where the borrowed result is itself a
        // callback.
        let mut forwards = example("main_temporary_returned_borrows");
        for index in 0..forwards.function_types.len() {
            let signature = &mut forwards.function_types[index];
            if let Some(borrow) = &mut signature.return_borrow {
                borrow.kind = mir::ReturnBorrowKind::Value;
                signature.return_type =
                    mir::ReturnType::Value(mir::Type::Function(mir::FunctionTypeId(index)));
            }
        }
        let origins = call_origins::CallbackOrigins::default();
        for (program, message) in [
            (
                example("main_stage35_interface_public_iteration"),
                "retained indirect parent argument is missing",
            ),
            (forwards, "returned callback storage source is missing"),
        ] {
            let errors = edge_errors(&program, &origins, Vec::clear);
            assert!(
                errors.iter().any(|error| error.contains(message)),
                "expected `{message}`, found {errors:?}"
            );
        }
    }

    #[test]
    fn an_interface_call_needs_an_entry_in_every_table() {
        let mut program = example("main_stage35_interface_inherited_generic");
        for table in &mut program.interface_vtables {
            table.methods.clear();
        }
        let origins = call_origins::CallbackOrigins::default();
        let errors = edge_errors(&program, &origins, |_| {});
        assert!(
            errors
                .iter()
                .any(|error| error.contains("returned storage interface call has no method entry")),
            "{errors:?}"
        );
        let mut calls = 0;
        for function in &program.functions {
            for block in &function.blocks {
                let (mir::Terminator::IndirectCall {
                    callee: mir::IndirectCallee::InterfaceMethod { .. },
                    continuation: target,
                    ..
                }
                | mir::Terminator::CheckedIndirectCall {
                    callee: mir::IndirectCallee::InterfaceMethod { .. },
                    success: target,
                    ..
                }) = &block.terminator
                else {
                    continue;
                };
                if let Err(error) = State::new(&program, function).stored_call_edge(
                    &program,
                    &block.terminator,
                    *target,
                ) {
                    assert!(error
                        .message
                        .contains("ownership selector interface call has no method entry"));
                    calls += 1;
                }
            }
        }
        assert!(calls > 0);
    }

    #[test]
    fn unbalanced_access_markers_are_rejected() {
        let program =
            crate::lower_source_to_mir("guard.doria", "function main(): void {}").unwrap();
        let function = function_in(&program, program.selected_entry.unwrap()).unwrap();
        for (marker, message) in [
            (
                ClassLocalAccess::BeginConditional,
                "conditional access markers are unbalanced",
            ),
            (
                ClassLocalAccess::EndConditional,
                "conditional access markers are unbalanced",
            ),
            (
                ClassLocalAccess::BeginCall,
                "call access markers are unbalanced",
            ),
            (
                ClassLocalAccess::Call(
                    CallTarget::Direct {
                        function: function.id,
                        parameter_offset: 0,
                    },
                    &[],
                ),
                "call access markers are unbalanced",
            ),
        ] {
            let mut accesses = ClassLocalAccesses::default();
            accesses.accesses.push(marker);
            let error = State::new(&program, function)
                .accesses(&program, function, &accesses, false)
                .unwrap_err();
            assert!(error.message.contains(message), "{}", error.message);
        }
    }

    #[test]
    fn a_returned_borrow_needs_its_source_argument() {
        let program = example("main_temporary_returned_borrows");
        let function = function_in(&program, program.selected_entry.unwrap()).unwrap();
        let state = State::new(&program, function);
        let mut checked = 0;
        for index in 0..program.function_types.len() {
            if program.function_types[index].return_borrow.is_none() {
                continue;
            }
            let error = state
                .temporary_call_sources(
                    &program,
                    &ClassLocalAccesses::default(),
                    0,
                    CallTarget::Indirect(mir::FunctionTypeId(index)),
                    &[],
                )
                .unwrap_err();
            assert!(error
                .message
                .contains("indirect returned borrow source is missing"));
            checked += 1;
        }
        assert!(checked > 0);
    }

    #[test]
    fn a_collection_cannot_keep_a_loan_of_an_ended_owner() {
        let program = crate::lower_source_to_mir(
            "guard.doria",
            r#"
class Owner {}
function keep(writable List<function(): int> $list, take function(): int $run, Owner $owner): void {
    $list->add($run);
}
function main(): void {
    writable List<function(): int> $list = [];
    keep($list, fn() => 1, new Owner());
}
"#,
        )
        .unwrap();
        let function = program
            .functions
            .iter()
            .find(|function| function.name == "keep")
            .unwrap();
        let [_, run, owner] = function.params.as_slice() else {
            panic!("expected a list, a callback and an owner");
        };
        let mut state = State::new(&program, function);
        // The callback keeps a loan of an owner that has already ended.
        state.loans[run.0] = HashSet::from_iter([Source::new(
            Place::local(*owner),
            false,
            false,
            mir::RetainedLifetime::Cleanup,
        )]);
        state.ended.insert(*owner);
        let errors = function
            .blocks
            .iter()
            .flat_map(|block| &block.statements)
            .filter_map(|statement| {
                state
                    .clone()
                    .statement(&program, function, statement, true, None)
                    .err()
            })
            .map(|error| error.message)
            .collect::<Vec<_>>();
        assert!(
            errors
                .iter()
                .any(|error| error.contains("collection retains an ended source owner")),
            "{errors:?}"
        );
    }
}

//! Stored owners retain loans; Copy selectors identify owners but lend nothing.

use super::*;
use crate::Span;
use local_map::{empty_set_entries, LocalEntry, LocalMap};
use retained::CallInputs;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Storage {
    contents: LocalMap<Contents>,
    selectors: LocalMap<HashSet<mir::RetainedStorageSelector>>,
    removals: HashSet<mir::RetainedStorageSelection>,
    forwarding_site: Option<Span>,
    signature: std::rc::Rc<Signature>,
    /// The locals that carry an enum payload's contents. A payload has no place
    /// of its own to find them at.
    payloads: HashSet<mir::LocalId>,
    /// The locals that hold a copy of a collection's element.
    elements: HashMap<mir::LocalId, ElementCopy>,
}

/// A copy of an element that is still in its collection. Writing it back adds
/// only what changed since it was read.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ElementCopy {
    collection: mir::LocalId,
    /// What replaced the element or was stored in it. A new value of the local
    /// has none until its sources are known.
    changed: Option<HashSet<Source>>,
}

empty_set_entries!(mir::RetainedStorageSelector);

/// What the function says about its locals and its stores.
#[derive(Default, PartialEq, Eq)]
struct Signature {
    types: Vec<mir::Type>,
    region_locals: Vec<mir::LocalId>,
    /// The region locals formed in this function.
    regions: HashSet<mir::LocalId>,
    writable: HashSet<mir::LocalId>,
    /// The locals of a type that can borrow.
    carriers: HashSet<mir::LocalId>,
    borrowed_params: HashSet<mir::LocalId>,
    stores: Vec<mir::RetainedStore>,
    exceptional_stores: Vec<mir::RetainedStore>,
}

/// The storage behind a region that a value is stored through.
#[derive(Default)]
struct RegionStorage {
    owners: HashSet<Place>,
    /// The inputs that hold the region. The storage it views belongs to the
    /// caller.
    inputs: HashSet<Place>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Contents {
    direct: Option<HashSet<Source>>,
    members: Vec<Member>,
    inputs: HashSet<mir::LocalId>,
    selections: Vec<(mir::RetainedStorageSelection, HashSet<Source>)>,
}

#[derive(Clone, PartialEq, Eq)]
struct Member {
    identity: mir::RetainedStorageIdentity,
    path: Vec<crate::class_layout::PropertyId>,
    sources: HashSet<Source>,
    repeated: bool,
}

#[derive(Clone)]
pub(super) struct Assignment {
    contents: Contents,
    selectors: HashSet<mir::RetainedStorageSelector>,
}

impl Assignment {
    pub(super) fn sources(&self) -> HashSet<Source> {
        self.contents.sources()
    }

    /// See [`Contents::read_as`].
    pub(super) fn read_as(mut self, ty: mir::Type) -> Self {
        self.contents = self.contents.read_as(ty);
        self
    }

    /// These contents, where `sources` are the loans no part is known to hold
    /// unless the contents already say which those are.
    pub(super) fn into_contents(mut self, sources: HashSet<Source>) -> Contents {
        self.contents.direct.get_or_insert(sources);
        self.contents
    }

    pub(super) fn normalized_sources(&self) -> Option<HashSet<Source>> {
        self.contents.direct.as_ref().map(|_| self.sources())
    }
}

impl LocalEntry for Contents {
    fn is_idle(&self, _: usize) -> bool {
        self.direct.as_ref().is_none_or(HashSet::is_empty)
            && self.members.is_empty()
            && self.inputs.is_empty()
            && self.selections.is_empty()
    }

    /// A join settles which sources no part is known to hold, and it adds the
    /// sources of a later entry for a member to the member's first entry.
    fn is_settled(&self) -> bool {
        let mut seen = HashSet::default();
        self.direct.is_some()
            && self
                .members
                .iter()
                .all(|member| seen.insert((&member.identity, &member.path)))
    }
}

impl Contents {
    /// Sources of which only the owner is known.
    pub(super) fn unpartitioned(sources: HashSet<Source>) -> Self {
        Self {
            direct: Some(sources),
            ..Self::default()
        }
    }

    pub(super) fn join(
        &mut self,
        incoming: &Self,
        sources: &HashSet<Source>,
        incoming_sources: &HashSet<Source>,
    ) {
        self.direct.get_or_insert_with(|| sources.clone()).extend(
            incoming
                .direct
                .as_ref()
                .unwrap_or(incoming_sources)
                .iter()
                .cloned(),
        );
        self.inputs.extend(&incoming.inputs);
        for (selection, sources) in &incoming.selections {
            self.select(selection.clone(), sources.clone());
        }
        for incoming in &incoming.members {
            if let Some(member) = self
                .members
                .iter_mut()
                .find(|member| member.identity == incoming.identity && member.path == incoming.path)
            {
                member.sources.extend(incoming.sources.iter().cloned());
                member.repeated |= incoming.repeated;
            } else {
                self.members.push(incoming.clone());
            }
        }
    }

    /// What a value of type `ty` read out of these contents holds. A region or
    /// a copied enum holds what it views. Where its owner kept it says nothing
    /// about the value's own storage.
    fn read_as(self, ty: mir::Type) -> Self {
        if ty.retained_lifetime() == mir::RetainedLifetime::Cleanup {
            return self;
        }
        Self {
            direct: self
                .direct
                .is_some()
                .then(|| retained::held_as(ty, self.sources())),
            ..Self::default()
        }
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&Source) -> bool) {
        for sources in self.held_mut() {
            sources.retain(&keep);
        }
    }

    /// These contents as elements of a collection, which holds whatever a
    /// region among them views.
    fn into_elements(mut self) -> Self {
        for sources in self.held_mut() {
            *sources = retained::marked_viewed(std::mem::take(sources), false).collect();
        }
        self
    }

    pub(super) fn held_mut(&mut self) -> impl Iterator<Item = &mut HashSet<Source>> {
        self.direct
            .iter_mut()
            .chain(self.members.iter_mut().map(|member| &mut member.sources))
            .chain(self.selections.iter_mut().map(|(_, sources)| sources))
    }

    fn held(&self) -> impl Iterator<Item = &HashSet<Source>> {
        self.direct
            .iter()
            .chain(self.members.iter().map(|member| &member.sources))
            .chain(self.selections.iter().map(|(_, sources)| sources))
    }

    pub(super) fn sources(&self) -> HashSet<Source> {
        self.held().flatten().cloned().collect()
    }

    fn select(&mut self, selection: mir::RetainedStorageSelection, sources: HashSet<Source>) {
        if let Some((_, existing)) = self.selections.iter_mut().find(|(s, _)| *s == selection) {
            existing.extend(sources);
        } else {
            self.selections.push((selection, sources));
        }
    }

    /// What the part of these contents at `path` holds. Sources without a known
    /// member can be anywhere in the owner, so every part keeps them.
    fn project(&mut self, path: &[crate::class_layout::PropertyId]) {
        self.members
            .retain(|member| member.path.starts_with(path) || path.starts_with(&member.path));
        for member in &mut self.members {
            member.path.drain(..member.path.len().min(path.len()));
        }
    }

    fn remove(
        &mut self,
        path: &[crate::class_layout::PropertyId],
        selectors: &HashSet<mir::RetainedStorageSelector>,
        direct: &HashSet<Source>,
    ) -> HashSet<Source> {
        if selectors.len() == 1 && selectors.contains(&mir::RetainedStorageSelector::All) {
            let mut sources = HashSet::default();
            if path.is_empty() {
                sources = self.sources();
                *self = Self {
                    direct: Some(HashSet::default()),
                    ..Self::default()
                };
            } else {
                self.direct.get_or_insert_with(|| direct.clone());
                self.members.retain(|member| {
                    if member.path.starts_with(path) {
                        sources.extend(member.sources.iter().cloned());
                        false
                    } else {
                        true
                    }
                });
            }
            return sources;
        }
        let mut sources = self.direct.get_or_insert_with(|| direct.clone()).clone();
        let unknown =
            selectors.is_empty() || selectors.contains(&mir::RetainedStorageSelector::Unknown);
        self.members.retain(|member| {
            if member.path != path {
                // What was stored as part of a larger or smaller place can be
                // here too, and stays with its owner.
                if member.path.starts_with(path) || path.starts_with(&member.path) {
                    sources.extend(member.sources.iter().cloned());
                }
                return true;
            }
            if !unknown
                && !selectors.contains(&mir::RetainedStorageSelector::Member(
                    member.identity.clone(),
                ))
            {
                return true;
            }
            sources.extend(member.sources.iter().cloned());
            unknown || selectors.len() != 1 || member.repeated
        });
        for (_, selected) in &self.selections {
            sources.extend(selected.iter().cloned());
        }
        sources
    }
}

impl Storage {
    pub(super) fn collection_inputs(
        &self,
        program: &mir::Program,
        values: &[&mir::Rvalue],
        locals: &[mir::LocalId],
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Assignment, BackendError> {
        let mut contents = Contents {
            direct: Some(HashSet::default()),
            ..Default::default()
        };
        for value in values {
            let incoming = self.value(program, value, roots, loans)?.contents;
            let sources = retained::value_sources(program, value, roots, loans)?;
            contents.join(&incoming, &HashSet::default(), &sources);
        }
        for local in locals {
            contents.join(
                &self.contents[local.0],
                &HashSet::default(),
                &loans[local.0],
            );
        }
        Ok(Assignment {
            contents: contents.into_elements(),
            selectors: HashSet::default(),
        })
    }

    pub(super) fn retain_cleanup_sources(&mut self, local: mir::LocalId) {
        self.retain_sources(local, |source| {
            source.lifetime == mir::RetainedLifetime::Cleanup
        });
    }

    pub(super) fn retain_sources(&mut self, local: mir::LocalId, keep: impl Fn(&Source) -> bool) {
        if !self.contents[local.0].held().flatten().all(&keep) {
            self.contents[local.0].retain(keep);
        }
    }

    /// The locals whose contents hold something.
    pub(super) fn holders(&self) -> impl Iterator<Item = mir::LocalId> + '_ {
        self.contents.active().map(|(local, _)| mir::LocalId(local))
    }

    /// Every local that is a region, inputs included.
    pub(super) fn region_locals(&self) -> &[mir::LocalId] {
        &self.signature.region_locals
    }

    pub(super) fn collection_value(
        &self,
        source: mir::LocalId,
        roots: &Roots,
        loans: &Loans,
    ) -> Assignment {
        Assignment {
            contents: self.held(source, roots, loans),
            selectors: HashSet::default(),
        }
    }

    /// What `local` holds. A view owns nothing: it holds what the places it
    /// views hold. Of a view a call returned, only the owner is known, so it
    /// holds what the call returned, and whatever was stored through it since.
    fn held(&self, local: mir::LocalId, roots: &Roots, loans: &Loans) -> Contents {
        if !self.signature.carriers.contains(&local)
            || self.payloads.contains(&local)
            || roots[local.0].is_empty()
            || roots[local.0].contains(&Place::local(local))
        {
            return self.contents[local.0].clone();
        }
        let held = self.held_at(roots[local.0].iter(), loans);
        if !roots[local.0].iter().any(|place| place.opaque) {
            return held;
        }
        let mut returned = self.contents[local.0].clone();
        returned
            .direct
            .get_or_insert_with(|| loans[local.0].clone());
        if self.signature.writable.contains(&local) {
            let known = returned.sources();
            let direct = returned.direct.as_mut().expect("normalized storage");
            direct.extend(held.sources().difference(&known).cloned());
        }
        returned
    }

    /// What a stored property of type `ty` holds.
    pub(super) fn property_value(
        &self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
        ty: mir::Type,
        roots: &Roots,
        loans: &Loans,
    ) -> Assignment {
        let contents = if roots[object.0].is_empty() {
            // Without a known owner, the property can hold all of the object's
            // sources.
            Contents::unpartitioned(loans[object.0].clone())
        } else {
            let places = roots[object.0]
                .iter()
                .map(|place| place.project(property))
                .collect::<Vec<_>>();
            self.held_at(places.iter(), loans)
        };
        Assignment {
            contents: contents.read_as(ty),
            selectors: HashSet::default(),
        }
    }

    fn held_at<'a>(&self, places: impl Iterator<Item = &'a Place>, loans: &Loans) -> Contents {
        let mut held = Contents {
            direct: Some(HashSet::default()),
            ..Default::default()
        };
        for place in places {
            let mut contents = self.contents[place.local.0].clone();
            let direct = contents
                .direct
                .get_or_insert_with(|| loans[place.local.0].clone());
            // Sources a caller keeps in a parameter are known to that caller
            // by the property they are in.
            if !place.fields.is_empty() && contents.inputs.is_empty() {
                let inherited = std::mem::take(direct);
                let unknown = HashSet::from_iter([mir::RetainedStorageSelector::Unknown]);
                contents.select(selection_at_place(place, &unknown), inherited);
            }
            contents.project(&place.fields);
            held.join(&contents, &HashSet::default(), &HashSet::default());
        }
        held
    }

    pub(super) fn new(program: &mir::Program, function: &mir::Function) -> Self {
        let count = function.locals.len();
        let plan = retained::contract(function);
        let region_locals = function
            .locals
            .iter()
            .filter(|local| byte_regions::kind(local.ty).is_some())
            .map(|local| local.id)
            .collect::<Vec<_>>();
        let mut storage = Self {
            signature: std::rc::Rc::new(Signature {
                types: function.locals.iter().map(|local| local.ty).collect(),
                regions: region_locals
                    .iter()
                    .copied()
                    .filter(|local| !function.params.contains(local))
                    .collect(),
                region_locals,
                writable: function
                    .locals
                    .iter()
                    .filter(|local| local.writable)
                    .map(|local| local.id)
                    .collect(),
                carriers: function
                    .locals
                    .iter()
                    .filter(|local| retained::carries_source(program, local.ty))
                    .map(|local| local.id)
                    .collect(),
                borrowed_params: function
                    .params
                    .iter()
                    .copied()
                    .filter(|local| !function.locals[local.0].owned)
                    .collect(),
                stores: plan.map(|plan| plan.stores.clone()).unwrap_or_default(),
                exceptional_stores: plan
                    .map(|plan| plan.exceptional_stores.clone())
                    .unwrap_or_default(),
            }),
            contents: LocalMap::new(count, Contents::default()),
            selectors: LocalMap::new(count, HashSet::default()),
            removals: HashSet::default(),
            payloads: HashSet::default(),
            elements: HashMap::default(),
            forwarding_site: program
                .interface_vtables
                .iter()
                .any(|table| table.methods.contains(&function.id))
                .then_some(function.source_span),
        };
        for local in &function.locals {
            if function.params.contains(&local.id)
                && local.owned
                // A copied value has no storage that others could change.
                && local.ty.has_move_ownership()
                && retained::carries_source(program, local.ty)
                && !matches!(
                    local.ty,
                    mir::Type::Function(_)
                        | mir::Type::NullableFunction(_)
                        | mir::Type::Region(_)
                        | mir::Type::NullableRegion(_)
                )
            {
                storage.contents[local.id.0].inputs.insert(local.id);
            }
            if is_key(local.ty) {
                storage.selectors[local.id.0].insert(
                    if function.params.contains(&local.id)
                        || function.closure.as_ref().is_some_and(|closure| {
                            closure
                                .capture_locals
                                .iter()
                                .any(|(_, capture)| *capture == local.id)
                        })
                    {
                        mir::RetainedStorageSelector::Input(local.id)
                    } else {
                        mir::RetainedStorageSelector::Unknown
                    },
                );
            }
        }
        storage
    }

    fn call_identity(
        &self,
        identity: &mir::RetainedStorageIdentity,
        span: Span,
    ) -> mir::RetainedStorageIdentity {
        // Generated interface forwarding is not another source-level call.
        // Its stores, selections, and returned owners keep the same identity.
        if self.forwarding_site == Some(span) {
            identity.clone()
        } else {
            identity.at_call(span)
        }
    }

    fn aggregate_contents<'a>(
        &self,
        program: &mir::Program,
        values: impl Iterator<Item = &'a mir::Rvalue>,
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Contents, BackendError> {
        let empty = HashSet::default();
        let mut contents = Contents {
            direct: Some(HashSet::default()),
            ..Default::default()
        };
        for value in values {
            let incoming = self.value(program, value, roots, loans)?.contents;
            let sources = retained::value_sources(program, value, roots, loans)?;
            contents.join(&incoming, &empty, &sources);
        }
        Ok(contents)
    }

    fn coalesced_payload_contents(
        &self,
        program: &mir::Program,
        left: &mir::NullablePayloadEnumExpression,
        right: impl FnOnce() -> mir::Rvalue,
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Contents, BackendError> {
        match nullable_payload_enum_expression_presence(left) {
            Some(true) => Ok(self
                .value(
                    program,
                    &mir::Rvalue::NullablePayloadEnum(left.clone()),
                    roots,
                    loans,
                )?
                .contents),
            Some(false) => Ok(self.value(program, &right(), roots, loans)?.contents),
            None => self.aggregate_contents(
                program,
                [&mir::Rvalue::NullablePayloadEnum(left.clone()), &right()].into_iter(),
                roots,
                loans,
            ),
        }
    }

    pub(super) fn value(
        &self,
        program: &mir::Program,
        value: &mir::Rvalue,
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Assignment, BackendError> {
        match value {
            mir::Rvalue::Class(mir::ClassExpression::Upcast { value, .. }) => {
                return self.value(
                    program,
                    &mir::Rvalue::Class((**value).clone()),
                    roots,
                    loans,
                );
            }
            mir::Rvalue::NullableClass(mir::NullableClassExpression::Upcast { value, .. }) => {
                return self.value(
                    program,
                    &mir::Rvalue::NullableClass((**value).clone()),
                    roots,
                    loans,
                );
            }
            _ => {}
        }
        let source = value.direct_place_local();
        let mut contents = if let Some(source) = source {
            if byte_regions::kind(value.ty()).is_some() {
                self.contents[source.0].clone()
            } else {
                self.held(source, roots, loans)
            }
        } else if let Some(source) = retained::collection_element_source(value)
            .filter(|_| retained::carries_source(program, value.ty()))
        {
            let mut contents = self.held(source, roots, loans);
            if !value.ty().has_move_ownership() {
                contents.retain(|source| !source.viewed);
            }
            contents
        } else if let Some((object, property)) = retained::stored_property(value)
            .filter(|_| retained::carries_source(program, value.ty()))
        {
            self.property_value(object, property, value.ty(), roots, loans)
                .contents
        } else {
            match value {
                mir::Rvalue::PayloadEnum(mir::PayloadEnumExpression::Construct {
                    fields, ..
                }) => self.aggregate_contents(program, fields.iter(), roots, loans)?,
                mir::Rvalue::PayloadEnum(mir::PayloadEnumExpression::Coalesce {
                    left,
                    right,
                    ..
                }) => self.coalesced_payload_contents(
                    program,
                    left,
                    || mir::Rvalue::PayloadEnum((**right).clone()),
                    roots,
                    loans,
                )?,
                mir::Rvalue::NullablePayloadEnum(
                    mir::NullablePayloadEnumExpression::Coalesce { left, right, .. },
                ) => self.coalesced_payload_contents(
                    program,
                    left,
                    || mir::Rvalue::NullablePayloadEnum((**right).clone()),
                    roots,
                    loans,
                )?,
                mir::Rvalue::Collection(mir::CollectionExpression::Literal { entries, .. }) => self
                    .aggregate_contents(
                        program,
                        entries.iter().flat_map(|entry| {
                            entry.key.iter().chain(std::iter::once(&entry.value))
                        }),
                        roots,
                        loans,
                    )?
                    .into_elements(),
                mir::Rvalue::Collection(mir::CollectionExpression::Fill { value, .. }) => {
                    let mut contents = self.value(program, value, roots, loans)?.contents;
                    contents
                        .direct
                        .get_or_insert(retained::value_sources(program, value, roots, loans)?);
                    contents.into_elements()
                }
                mir::Rvalue::Class(
                    mir::ClassExpression::InterfaceReceiver {
                        receiver: local, ..
                    }
                    | mir::ClassExpression::InterfacePayload { local, .. }
                    | mir::ClassExpression::MixedPayload { mixed: local, .. },
                )
                | mir::Rvalue::Collection(
                    mir::CollectionExpression::InterfaceReceiver {
                        receiver: local, ..
                    }
                    | mir::CollectionExpression::IteratorSource {
                        receiver: local, ..
                    },
                )
                | mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::NarrowedLocal { local, .. },
                    ..
                })
                | mir::Rvalue::Function(mir::FunctionExpression::MixedPayload {
                    mixed: local,
                    ..
                }) => self.held(*local, roots, loans),
                mir::Rvalue::Class(mir::ClassExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::NullableClass(mir::NullableClassExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::Collection(mir::CollectionExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::NullableCollection(mir::NullableCollectionExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::Function(mir::FunctionExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::PayloadEnum(mir::PayloadEnumExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::NullablePayloadEnum(mir::NullablePayloadEnumExpression::Call {
                    function,
                    args,
                    span,
                    ..
                })
                | mir::Rvalue::Interface(mir::InterfaceExpression {
                    value:
                        mir::InterfaceValue::Call {
                            function,
                            args,
                            span,
                            ..
                        },
                    ..
                })
                | mir::Rvalue::NullableInterface(mir::NullableInterfaceExpression {
                    value:
                        mir::NullableInterfaceValue::Call {
                            function,
                            args,
                            span,
                            ..
                        },
                    ..
                }) => self.call_contents(
                    program,
                    function_in(program, *function)?,
                    args,
                    *span,
                    roots,
                    loans,
                )?,
                mir::Rvalue::NullableClass(mir::NullableClassExpression::Class(value)) => {
                    self.value(program, &mir::Rvalue::Class(value.clone()), roots, loans)?
                        .contents
                }
                mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Present(value)) => {
                    self.value(program, &mir::Rvalue::Function(value.clone()), roots, loans)?
                        .contents
                }
                mir::Rvalue::NullablePayloadEnum(mir::NullablePayloadEnumExpression::Value(
                    value,
                )) => {
                    self.value(
                        program,
                        &mir::Rvalue::PayloadEnum(value.clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Function(mir::FunctionExpression::AssumePresent { value, .. }) => {
                    self.value(
                        program,
                        &mir::Rvalue::NullableFunction((**value).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::NullableCollection(mir::NullableCollectionExpression::Collection(
                    value,
                )) => {
                    self.value(
                        program,
                        &mir::Rvalue::Collection(value.clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Mixed(value)) => {
                    self.value(program, &mir::Rvalue::Mixed(value.clone()), roots, loans)?
                        .contents
                }
                mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::FromClass { object: value, .. },
                    ..
                }) => {
                    self.value(
                        program,
                        &mir::Rvalue::Class((**value).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Mixed(mir::MixedExpression::BoxClass { value, .. }) => {
                    self.value(program, &mir::Rvalue::Class(value.clone()), roots, loans)?
                        .contents
                }
                mir::Rvalue::Mixed(mir::MixedExpression::BoxPayloadEnum { value }) => {
                    self.value(
                        program,
                        &mir::Rvalue::PayloadEnum((**value).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::NullableMixed(
                    mir::NullableMixedExpression::BoxNullablePayloadEnum(value),
                ) => {
                    self.value(
                        program,
                        &mir::Rvalue::NullablePayloadEnum((**value).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Mixed(mir::MixedExpression::BoxFunction { value, .. }) => {
                    self.value(
                        program,
                        &mir::Rvalue::Function((**value).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::FromNullableClass { object, .. },
                    ..
                }) => {
                    self.value(
                        program,
                        &mir::Rvalue::NullableClass((**object).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::FromValue { value, .. },
                    ..
                }) => self.value(program, value, roots, loans)?.contents,
                mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::Upcast { source, .. },
                    ..
                })
                | mir::Rvalue::Mixed(mir::MixedExpression::BoxInterface {
                    value: source, ..
                }) => {
                    self.value(
                        program,
                        &mir::Rvalue::Interface((**source).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::NullableInterface(mir::NullableInterfaceExpression {
                    value: mir::NullableInterfaceValue::Upcast { source, .. },
                    ..
                }) => {
                    self.value(
                        program,
                        &mir::Rvalue::NullableInterface((**source).clone()),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::NullableInterface(mir::NullableInterfaceExpression {
                    interface,
                    value: mir::NullableInterfaceValue::Present(value),
                }) => {
                    self.value(
                        program,
                        &mir::Rvalue::Interface(mir::InterfaceExpression {
                            interface: *interface,
                            value: value.clone(),
                        }),
                        roots,
                        loans,
                    )?
                    .contents
                }
                mir::Rvalue::Class(mir::ClassExpression::Coalesce { left, right, .. }) => {
                    let left = mir::Rvalue::NullableClass((**left).clone());
                    let right = mir::Rvalue::Class((**right).clone());
                    let mut contents = self.value(program, &left, roots, loans)?.contents;
                    let incoming = self.value(program, &right, roots, loans)?.contents;
                    contents.join(
                        &incoming,
                        &retained::value_sources(program, &left, roots, loans)?,
                        &retained::value_sources(program, &right, roots, loans)?,
                    );
                    contents
                }
                _ => Contents::default(),
            }
        };
        if source.is_none() {
            contents = contents.read_as(value.ty());
        }
        let selectors = self.value_selectors(program, value)?;
        Ok(Assignment {
            contents,
            selectors,
        })
    }

    fn call_contents(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        args: &[mir::Rvalue],
        span: Span,
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Contents, BackendError> {
        let mut contents = Contents {
            direct: Some(HashSet::default()),
            ..Default::default()
        };
        for candidate in
            retained::possible_callees(program, callee.id, retained::receiver_class(args))?
        {
            let inputs = CallInputs::to(callee, args);
            let incoming =
                self.instantiate_contents(program, candidate, inputs, span, roots, loans)?;
            contents.join(&incoming, &HashSet::default(), &HashSet::default());
        }
        Ok(contents)
    }

    fn instantiate_contents(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        args: CallInputs<'_>,
        span: Span,
        roots: &Roots,
        loans: &Loans,
    ) -> Result<Contents, BackendError> {
        let Some(plan) = retained::contract(callee).and_then(|plan| plan.returned_storage.as_ref())
        else {
            return Ok(Contents {
                direct: Some(retained::direct_call_sources(
                    program, callee, args, false, roots, loans,
                )?),
                ..Default::default()
            });
        };
        let mut contents = Contents {
            direct: Some(map_call_sources(
                program,
                callee,
                args,
                &plan.direct,
                roots,
                loans,
            )?),
            ..Default::default()
        };
        for input in &plan.inputs {
            let value = argument(callee, args, *input)?;
            let mut incoming = self.value(program, value, roots, loans)?.contents;
            let input_loans = retained::value_sources(program, value, roots, loans)?;
            for removal in retained::contract(callee)
                .into_iter()
                .flat_map(|p| &p.removals)
                .filter(|r| r.destination == *input)
            {
                let selectors = self.selection_selectors(program, callee, args, removal, span)?;
                incoming.remove(&removal.path, &selectors, &input_loans);
            }
            contents.join(&incoming, &HashSet::default(), &input_loans);
        }
        for selection in &plan.selections {
            let input = argument(callee, args, selection.destination)?;
            let places = retained::source_roots(program, input, roots)?;
            let selectors = self.selection_selectors(program, callee, args, selection, span)?;
            let path = args.owned_path(program, callee, selection.destination, &selection.path);
            // A temporary owner has no place to select a part of, and a property
            // of an implementation has no name behind an interface.
            if places.is_empty()
                || path.len() < selection.path.len()
                || self.forwarding_site.is_some()
                    && callee.params.first() == Some(&selection.destination)
                    && !path.is_empty()
            {
                contents
                    .direct
                    .as_mut()
                    .expect("normalized storage")
                    .extend(retained::value_sources(program, input, roots, loans)?);
                continue;
            }
            for mut place in places {
                for property in path {
                    place = place.project(*property);
                }
                let mut incoming = self.contents[place.local.0].clone();
                let inherited = incoming
                    .direct
                    .as_ref()
                    .unwrap_or(&loans[place.local.0])
                    .clone();
                let selected = incoming.remove(&place.fields, &selectors, &loans[place.local.0]);
                contents
                    .direct
                    .as_mut()
                    .expect("normalized storage")
                    .extend(selected.difference(&inherited).cloned());
                contents.select(selection_at_place(&place, &selectors), inherited);
            }
        }
        for member in &plan.members {
            let incoming = Contents {
                direct: Some(HashSet::default()),
                members: vec![Member {
                    identity: self.call_identity(&member.identity, span),
                    path: member.path.clone(),
                    sources: map_call_sources(
                        program,
                        callee,
                        args,
                        &member.sources,
                        roots,
                        loans,
                    )?,
                    repeated: member.repeated,
                }],
                ..Default::default()
            };
            contents.join(&incoming, &HashSet::default(), &HashSet::default());
        }
        Ok(contents)
    }

    fn selection_selectors(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        inputs: CallInputs<'_>,
        selection: &mir::RetainedStorageSelection,
        span: Span,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        let mut result = HashSet::default();
        for selector in &selection.selectors {
            match selector {
                mir::RetainedStorageSelector::All => {
                    result.insert(mir::RetainedStorageSelector::All);
                }
                mir::RetainedStorageSelector::Member(identity) => {
                    result.insert(mir::RetainedStorageSelector::Member(
                        self.call_identity(identity, span),
                    ));
                }
                mir::RetainedStorageSelector::Input(local) => {
                    if let Some(input) = inputs.get(callee, *local)? {
                        result.extend(self.value_selectors(program, input)?);
                    }
                }
                mir::RetainedStorageSelector::Unknown => {
                    result.insert(mir::RetainedStorageSelector::Unknown);
                }
            }
        }
        Ok(result)
    }

    fn value_selectors(
        &self,
        program: &mir::Program,
        value: &mir::Rvalue,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        match value {
            mir::Rvalue::Class(mir::ClassExpression::Upcast { value, .. }) => {
                return self.value_selectors(program, &mir::Rvalue::Class((**value).clone()));
            }
            mir::Rvalue::NullableClass(mir::NullableClassExpression::Upcast { value, .. }) => {
                return self
                    .value_selectors(program, &mir::Rvalue::NullableClass((**value).clone()));
            }
            _ => {}
        }
        if let Some(local) = value.direct_place_local() {
            return Ok(self.selectors[local.0].clone());
        }
        match value {
            mir::Rvalue::Value(mir::ValueExpression::Inline(
                mir::InlineValueExpression::Call {
                    function,
                    args,
                    span,
                    ..
                },
            ))
            | mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Call {
                function,
                args,
                span,
                ..
            }) => self.call_selectors(program, function_in(program, *function)?, args, *span),
            mir::Rvalue::NullableScalar(mir::NullableScalarExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            }) => {
                let mut inputs = vec![mir::Rvalue::NullableClass(*object.clone())];
                inputs.extend(args.iter().cloned());
                self.call_selectors(program, function_in(program, *function)?, &inputs, *span)
            }
            mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Value(value)) => {
                self.value_selectors(program, &mir::Rvalue::Value(value.clone()))
            }
            mir::Rvalue::Value(mir::ValueExpression::Inline(
                mir::InlineValueExpression::Coalesce { left, right, .. },
            )) => {
                let mut selectors =
                    self.value_selectors(program, &mir::Rvalue::NullableScalar(*left.clone()))?;
                selectors.extend(self.value_selectors(
                    program,
                    &mir::Rvalue::Value(mir::ValueExpression::Inline(*right.clone())),
                )?);
                Ok(selectors)
            }
            mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Coalesce {
                left,
                right,
                ..
            }) => {
                let mut selectors =
                    self.value_selectors(program, &mir::Rvalue::NullableScalar(*left.clone()))?;
                selectors.extend(
                    self.value_selectors(program, &mir::Rvalue::NullableScalar(*right.clone()))?,
                );
                Ok(selectors)
            }
            mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Null(_)) => {
                Ok(HashSet::default())
            }
            _ if is_key(value.ty()) => {
                Ok(HashSet::from_iter([mir::RetainedStorageSelector::Unknown]))
            }
            _ => Ok(HashSet::default()),
        }
    }

    fn call_selectors(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        args: &[mir::Rvalue],
        span: Span,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        self.call_selectors_with_inputs(program, callee, args.into(), span)
    }

    /// Expands a call site's static callee into every executable candidate.
    fn call_selectors_with_inputs(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        args: CallInputs<'_>,
        span: Span,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        let mut selectors = HashSet::default();
        for candidate in retained::possible_callees(
            program,
            callee.id,
            (args.implicit == 0)
                .then(|| retained::receiver_class(args.args))
                .flatten(),
        )? {
            selectors.extend(self.candidate_selectors(program, candidate, args, span)?);
        }
        Ok(selectors)
    }

    /// Selectors returned by one executable body. A dispatch or vtable entry
    /// is already a candidate; expanding it again would ask its own override
    /// set about the caller's receiver domain.
    fn candidate_selectors(
        &self,
        program: &mir::Program,
        candidate: &mir::Function,
        args: CallInputs<'_>,
        span: Span,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        let mut selectors = HashSet::default();
        {
            for selector in retained::contract(candidate)
                .into_iter()
                .flat_map(|plan| &plan.returned_selectors)
            {
                match selector {
                    mir::RetainedStorageSelector::All => {
                        selectors.insert(mir::RetainedStorageSelector::All);
                    }
                    mir::RetainedStorageSelector::Member(identity) => {
                        selectors.insert(mir::RetainedStorageSelector::Member(
                            self.call_identity(identity, span),
                        ));
                    }
                    mir::RetainedStorageSelector::Input(local) => {
                        if candidate.params.contains(local) {
                            selectors.extend(
                                self.value_selectors(program, argument(candidate, args, *local)?)?,
                            );
                        } else {
                            selectors.insert(mir::RetainedStorageSelector::Unknown);
                        }
                    }
                    mir::RetainedStorageSelector::Unknown => {
                        selectors.insert(mir::RetainedStorageSelector::Unknown);
                    }
                }
            }
        }
        Ok(selectors)
    }

    pub(super) fn assign(&mut self, target: mir::LocalId, value: &Assignment, owned: bool) {
        self.contents[target.0] = if owned || !self.signature.regions.contains(&target) {
            value.contents.clone()
        } else {
            Contents::default()
        };
        self.selectors[target.0] = value.selectors.clone();
    }

    pub(super) fn hold_payload(&mut self, target: mir::LocalId, contents: Contents) {
        self.contents[target.0] = contents;
        self.payloads.insert(target);
    }

    pub(super) fn reset(&mut self, target: mir::LocalId, ty: mir::Type) {
        self.contents.set(target.0, Contents::default());
        self.payloads.remove(&target);
        // A collection that is replaced no longer holds the elements read.
        self.elements
            .retain(|local, element| *local != target && element.collection != target);
        self.selectors.set(
            target.0,
            is_key(ty)
                .then_some(mir::RetainedStorageSelector::Unknown)
                .into_iter()
                .collect(),
        );
    }

    pub(super) fn join(&mut self, incoming: &Self, sources: &Loans, incoming_sources: &Loans) {
        self.contents.join(
            &incoming.contents,
            // Once settled, contents gain nothing from themselves or from a
            // local that holds nothing.
            |own, incoming| {
                own.is_settled()
                    && (own.is_same(&incoming)
                        || incoming.is_idle() && incoming_sources.run(incoming.at).is_idle())
            },
            |index, own, incoming| {
                let mut contents = own.clone();
                contents.join(incoming, &sources[index], &incoming_sources[index]);
                (contents != *own).then_some(contents)
            },
        );
        self.selectors.extend(&incoming.selectors);
        self.removals
            .retain(|selection| incoming.removals.contains(selection));
        self.payloads.extend(&incoming.payloads);
        self.elements.retain(|local, element| {
            let Some(incoming) = incoming
                .elements
                .get(local)
                .filter(|incoming| incoming.collection == element.collection)
            else {
                return false;
            };
            element
                .changed
                .get_or_insert_default()
                .extend(incoming.changed.iter().flatten().cloned());
            true
        });
    }

    /// The element that `target` is a copy of once `statement` assigns it.
    pub(super) fn copied_element(
        &self,
        target: mir::LocalId,
        statement: &mir::Statement,
    ) -> Option<ElementCopy> {
        let read = |collection| ElementCopy {
            collection,
            changed: Some(HashSet::default()),
        };
        match statement {
            mir::Statement::CoreCollection {
                collection,
                operation: mir::CoreCollectionOperation::ValueAt { .. },
            } => Some(read(*collection)),
            mir::Statement::AssignLocal { value, .. } => value
                .copied_element_collection()
                .map(read)
                .or_else(|| self.elements.get(&value.direct_place_local()?).cloned())
                .or_else(|| {
                    Some(ElementCopy {
                        collection: self.elements.get(&target)?.collection,
                        changed: None,
                    })
                }),
            _ => None,
        }
    }

    pub(super) fn hold_element(
        &mut self,
        target: mir::LocalId,
        mut element: ElementCopy,
        sources: &HashSet<Source>,
    ) {
        element
            .changed
            .get_or_insert_with(|| retained::marked_viewed(sources.clone(), false).collect());
        self.elements.insert(target, element);
    }

    /// `incoming` without what `collection` already holds, for a statement that
    /// writes a copied element back to its position.
    pub(super) fn written_back(
        &self,
        collection: mir::LocalId,
        value: &mir::Rvalue,
        mut incoming: Assignment,
        sources: HashSet<Source>,
    ) -> Assignment {
        let Some(element) = value
            .direct_place_local()
            .and_then(|local| self.elements.get(&local))
            .filter(|element| element.collection == collection)
        else {
            return incoming;
        };
        let changed = retained::marked_viewed(sources, false)
            .filter(|source| {
                element
                    .changed
                    .as_ref()
                    .is_none_or(|changed| changed.contains(source))
            })
            .collect();
        incoming.contents = Contents::unpartitioned(changed);
        incoming
    }
}

impl State {
    pub(super) fn clear_collection_sources(&mut self, collection: mir::LocalId) {
        let places = self.roots[collection.0].clone();
        if places.len() != 1 {
            return;
        }
        for place in places.into_iter().filter(|place| !place.opaque) {
            let selectors = HashSet::from_iter([mir::RetainedStorageSelector::All]);
            self.remove_sources(&place, &selectors);
            self.storage
                .removals
                .insert(selection_at_place(&place, &selectors));
        }
    }

    pub(super) fn stored_call(
        &mut self,
        program: &mir::Program,
        accesses: &ClassLocalAccesses<'_>,
        position: usize,
        target: CallTarget,
        args: &[mir::Rvalue],
        span: Span,
    ) -> Result<(), BackendError> {
        let CallTarget::Direct {
            function,
            parameter_offset,
        } = target
        else {
            return Ok(());
        };
        let receiver = accesses
            .method_receivers
            .iter()
            .find_map(|(at, _, receiver)| (*at == position).then_some(*receiver));
        let mut inputs = Vec::new();
        if let Some(receiver) = receiver {
            inputs.push(mir::Rvalue::NullableClass(receiver.clone()));
            inputs.extend_from_slice(args);
        }
        self.dispatch_storage_call(
            program,
            retained::possible_callees(
                program,
                function,
                receiver
                    .map(mir::NullableClassExpression::static_receiver_class)
                    .or_else(|| {
                        (parameter_offset == 0)
                            .then(|| retained::receiver_class(args))
                            .flatten()
                    }),
            )?,
            if receiver.is_some() {
                CallInputs::after(&inputs, 0)
            } else {
                CallInputs::after(args, parameter_offset)
            },
            None,
            true,
            span,
        )?;
        Ok(())
    }

    pub(super) fn returned_storage_on_edge(
        &self,
        program: &mir::Program,
        terminator: &mir::Terminator,
        target: mir::BlockId,
        origin: Option<&call_origins::CallbackOrigin>,
    ) -> Result<Option<Assignment>, BackendError> {
        match terminator {
            mir::Terminator::CheckedCall {
                function,
                args,
                span,
                success,
                ..
            } if *success == target => {
                let callee = function_in(program, *function)?;
                Ok(Some(Assignment {
                    contents: self.storage.call_contents(
                        program,
                        callee,
                        args,
                        *span,
                        &self.roots,
                        &self.loans,
                    )?,
                    selectors: self.storage.call_selectors(program, callee, args, *span)?,
                }))
            }
            mir::Terminator::IndirectCall {
                callee,
                args,
                span,
                continuation: success,
                ..
            }
            | mir::Terminator::CheckedIndirectCall {
                callee,
                args,
                span,
                success,
                ..
            } if *success == target => {
                if let mir::IndirectCallee::Closure(value) = callee {
                    if let Some(origin) = origin.filter(|origin| !origin.unknown) {
                        let mut assignment = Assignment {
                            contents: Contents {
                                direct: Some(HashSet::default()),
                                ..Default::default()
                            },
                            selectors: HashSet::default(),
                        };
                        for target in &origin.targets {
                            let callee = function_in(program, *target)?;
                            let inputs = CallInputs::after(args, 1);
                            let incoming = self.storage.instantiate_contents(
                                program,
                                callee,
                                inputs,
                                *span,
                                &self.roots,
                                &self.loans,
                            )?;
                            assignment.contents.join(
                                &incoming,
                                &HashSet::default(),
                                &HashSet::default(),
                            );
                            assignment.selectors.extend(
                                self.storage
                                    .candidate_selectors(program, callee, inputs, *span)?,
                            );
                        }
                        return Ok(Some(assignment));
                    }
                    let contract = function_type_in(program, value.function_type())?;
                    if let Some(borrow) = contract.return_borrow {
                        let mir::BorrowSource::Parameter(index) = borrow.source else {
                            return Err(malformed_mir(
                                "returned callback storage has no explicit parameter source",
                            ));
                        };
                        let forwards_contents = match borrow.kind {
                            mir::ReturnBorrowKind::Value => matches!(contract.return_type,
                                mir::ReturnType::Value(ty) if retained::carries_source(program, ty)),
                            mir::ReturnBorrowKind::Retained => {
                                contract.parameters[index].mode == mir::FunctionParameterMode::Take
                            }
                        };
                        if forwards_contents {
                            let source = args.get(index).ok_or_else(|| {
                                malformed_mir("returned callback storage source is missing")
                            })?;
                            return self
                                .storage
                                .value(program, source, &self.roots, &self.loans)
                                .map(Some);
                        }
                    }
                    return Ok(None);
                }
                let mir::IndirectCallee::InterfaceMethod {
                    interface, slot, ..
                } = callee
                else {
                    return Ok(None);
                };
                let mut assignment = Assignment {
                    contents: Contents {
                        direct: Some(HashSet::default()),
                        ..Default::default()
                    },
                    selectors: HashSet::default(),
                };
                for table in &program.interface_vtables {
                    if table.interface == *interface {
                        let entry = table.methods.get(*slot).ok_or_else(|| {
                            malformed_mir("returned storage interface call has no method entry")
                        })?;
                        // A vtable entry is already the executable implementation.
                        let callee = function_in(program, *entry)?;
                        let incoming = self.storage.instantiate_contents(
                            program,
                            callee,
                            args.as_slice().into(),
                            *span,
                            &self.roots,
                            &self.loans,
                        )?;
                        assignment.contents.join(
                            &incoming,
                            &HashSet::default(),
                            &HashSet::default(),
                        );
                        assignment
                            .selectors
                            .extend(self.storage.candidate_selectors(
                                program,
                                callee,
                                args.as_slice().into(),
                                *span,
                            )?);
                    }
                }
                Ok(Some(assignment))
            }
            _ => Ok(None),
        }
    }

    /// Stores into `place` itself. A region formed in this function owns
    /// nothing, but sees what is stored through it.
    fn store_sources(
        &mut self,
        place: Place,
        identity: mir::RetainedStorageIdentity,
        sources: HashSet<Source>,
    ) {
        let sources = if self.storage.signature.regions.contains(&place.local) {
            retained::last_use_only(sources)
        } else {
            sources
        };
        self.store_owned_sources(place, identity, sources);
    }

    /// Stores behind the region `value`: in the array it views, and in
    /// everything that holds the region.
    fn store_through_region(
        &mut self,
        program: &mir::Program,
        value: &mir::Rvalue,
        identity: &mir::RetainedStorageIdentity,
        sources: &HashSet<Source>,
    ) -> Result<(), BackendError> {
        let Some(array) = byte_regions::kind(value.ty())
            .filter(|kind| kind.is_writable())
            .and_then(|kind| kind.array)
        else {
            return Ok(());
        };
        let (borrowed, mut parents) = match value.direct_place_local() {
            Some(local) => (self.loans[local.0].clone(), vec![local]),
            None => (
                retained::value_sources(program, value, &self.roots, &self.loans)?,
                Self::value_parents(program, value)?.into_iter().collect(),
            ),
        };
        let mut storage = RegionStorage::default();
        let mut seen = HashSet::default();
        while let Some(parent) = parents.pop() {
            if !seen.insert(parent) {
                continue;
            }
            let region = byte_regions::kind(self.storage.signature.types[parent.0]).is_some();
            for place in &self.roots[parent.0] {
                if region || self.holds_region(program, place, array)? {
                    storage.owners.insert(place.clone());
                }
            }
            if region {
                parents.extend(&self.view_parents[parent.0]);
            }
        }
        for source in borrowed {
            if source.inherited {
                // A store into a parameter that is this region is already part
                // of the contract.
                let direct = seen.contains(&source.local)
                    && byte_regions::kind(self.storage.signature.types[source.local.0])
                        .is_some_and(|kind| kind.array == Some(array))
                    && self
                        .storage
                        .signature
                        .borrowed_params
                        .contains(&source.local);
                if !direct && self.holds_region(program, &source.place, array)? {
                    storage.inputs.insert(source.place);
                }
            } else if source.writable
                && (self.place_type(program, &source.place)? == Some(mir::Type::Collection(array))
                    || self.holds_region(program, &source.place, array)?)
            {
                storage.owners.insert(source.place);
            }
        }
        self.store_in_region_storage(storage, identity, sources)
    }

    /// Stores behind the writable regions that `value` holds at `path`. A call
    /// does not say which of them a value went through.
    fn store_through_held_regions(
        &mut self,
        program: &mir::Program,
        value: &mir::Rvalue,
        path: &[crate::class_layout::PropertyId],
        identity: &mir::RetainedStorageIdentity,
        sources: &HashSet<Source>,
    ) -> Result<(), BackendError> {
        let held = retained::value_sources(program, value, &self.roots, &self.loans)?;
        let mut contents = self
            .storage
            .value(program, value, &self.roots, &self.loans)?
            .into_contents(held);
        contents.project(path);
        let mut storage = RegionStorage::default();
        for source in contents.sources() {
            if self
                .place_type(program, &source.place)?
                .is_some_and(|ty| !retained::carries_source(program, ty))
            {
                continue;
            }
            if source.inherited {
                storage.inputs.insert(source.place);
            } else if source.writable {
                storage.owners.insert(source.place);
            }
        }
        self.store_in_region_storage(storage, identity, sources)
    }

    fn store_in_region_storage(
        &mut self,
        storage: RegionStorage,
        identity: &mir::RetainedStorageIdentity,
        sources: &HashSet<Source>,
    ) -> Result<(), BackendError> {
        if sources.is_empty() {
            return Ok(());
        }
        let signature = &self.storage.signature;
        for input in &storage.inputs {
            for stores in [&signature.stores, &signature.exceptional_stores] {
                let declared = stores.iter().any(|store| {
                    store.through_region
                        && store.destination == input.local
                        && input.fields.starts_with(&store.path)
                        && store.identity == *identity
                        && sources.iter().all(|source| store_accepts(store, source))
                });
                if !declared {
                    return Err(malformed_mir(
                        "a store through a caller's region is missing from the contract",
                    ));
                }
            }
        }
        for owner in storage.owners {
            self.store_sources(owner, identity.clone(), sources.clone());
        }
        Ok(())
    }

    /// The type of the value at `place`, unless only its owner is known.
    fn place_type(
        &self,
        program: &mir::Program,
        place: &Place,
    ) -> Result<Option<mir::Type>, BackendError> {
        if place.opaque {
            return Ok(None);
        }
        Ok(Some(match place.fields.last() {
            Some(field) => property_in(program, field.class, *field)?.ty,
            None => self.storage.signature.types[place.local.0],
        }))
    }

    /// Whether the value at `place` can hold a writable region over `array`.
    fn holds_region(
        &self,
        program: &mir::Program,
        place: &Place,
        array: mir::CollectionTypeId,
    ) -> Result<bool, BackendError> {
        Ok(self
            .place_type(program, place)?
            .is_none_or(|ty| type_holds_region(program, ty, array)))
    }

    fn store_owned_sources(
        &mut self,
        place: Place,
        identity: mir::RetainedStorageIdentity,
        sources: HashSet<Source>,
    ) {
        let sources = retained::marked_viewed(sources, false).collect::<HashSet<_>>();
        if let Some(element) = self.storage.elements.get_mut(&place.local) {
            if let Some(changed) = &mut element.changed {
                changed.extend(sources.iter().cloned());
            }
        }
        let contents = &mut self.storage.contents[place.local.0];
        contents
            .direct
            .get_or_insert_with(|| self.loans[place.local.0].clone());
        if let Some(member) = contents
            .members
            .iter_mut()
            .find(|member| member.identity == identity && member.path == place.fields)
        {
            member.repeated = true;
            member.sources.extend(sources);
        } else {
            contents.members.push(Member {
                identity,
                path: place.fields,
                sources,
                repeated: false,
            });
        }
        self.loans[place.local.0] = contents.sources();
    }

    pub(super) fn store_collection_sources(
        &mut self,
        collection: mir::LocalId,
        origin: Option<Span>,
        incoming: Assignment,
        program: &mir::Program,
        function: &mir::Function,
    ) -> Result<(), BackendError> {
        let sources = incoming.sources();
        if sources.is_empty() {
            return Ok(());
        }
        if let (Some(kind), Some(origin)) =
            (byte_regions::kind(function.locals[collection.0].ty), origin)
        {
            let region = mir::Rvalue::Region(mir::RegionExpression::Local {
                kind,
                local: collection,
                transfer: false,
            });
            let identity = mir::RetainedStorageIdentity {
                origin,
                callers: Vec::new(),
            };
            self.store_through_region(program, &region, &identity, &sources)?;
        }
        for place in self.roots[collection.0].clone() {
            if let Some(origin) = origin {
                self.store_sources(
                    place,
                    mir::RetainedStorageIdentity {
                        origin,
                        callers: Vec::new(),
                    },
                    sources.clone(),
                );
            } else {
                if function.params.contains(&place.local) && !function.locals[place.local.0].owned {
                    return Err(malformed_mir(
                        "collection mutation loses its stored owner origin",
                    ));
                }
                self.storage.contents[place.local.0].join(
                    &incoming.contents,
                    &self.loans[place.local.0],
                    &sources,
                );
                self.loans[place.local.0] = self.storage.contents[place.local.0].sources();
            }
        }
        Ok(())
    }

    fn remove_sources(
        &mut self,
        place: &Place,
        selectors: &HashSet<mir::RetainedStorageSelector>,
    ) -> HashSet<Source> {
        // An element read before this can be the only one left to hold what it
        // borrows.
        self.storage.elements.clear();
        let contents = &mut self.storage.contents[place.local.0];
        let sources = contents.remove(&place.fields, selectors, &self.loans[place.local.0]);
        if contents.direct.is_some() {
            self.loans[place.local.0] = contents.sources();
        }
        sources
    }

    fn apply_call_removals(
        &mut self,
        program: &mir::Program,
        callee: &mir::Function,
        inputs: CallInputs<'_>,
        selections: &[mir::RetainedStorageSelection],
        span: Span,
    ) -> Result<(), BackendError> {
        for selection in selections {
            let Some(input) = inputs.get(callee, selection.destination)? else {
                continue;
            };
            let places = retained::source_roots(program, input, &self.roots)?;
            let mut selectors = self
                .storage
                .selection_selectors(program, callee, inputs, selection, span)?;
            // An ambiguous owner cannot prove which predecessor lost a member.
            if places.len() != 1 {
                selectors.insert(mir::RetainedStorageSelector::Unknown);
            }
            for mut place in places {
                for property in &selection.path {
                    place = place.project(*property);
                }
                if selectors.contains(&mir::RetainedStorageSelector::All) && place.opaque {
                    continue;
                }
                self.remove_sources(&place, &selectors);
                self.storage
                    .removals
                    .insert(selection_at_place(&place, &selectors));
            }
        }
        Ok(())
    }

    pub(super) fn stored_call_edge(
        &mut self,
        program: &mir::Program,
        terminator: &mir::Terminator,
        target: mir::BlockId,
    ) -> Result<(), BackendError> {
        let indirect = match terminator {
            mir::Terminator::IndirectCall {
                callee,
                args,
                result,
                continuation,
                span,
                ..
            } if *continuation == target => Some((callee, args, result, span, true)),
            mir::Terminator::CheckedIndirectCall {
                callee,
                args,
                result,
                success,
                span,
                ..
            } => Some((callee, args, result, span, *success == target)),
            _ => None,
        };
        if let Some((
            mir::IndirectCallee::InterfaceMethod {
                interface, slot, ..
            },
            args,
            result,
            span,
            succeeded,
        )) = indirect
        {
            let mut candidates = Vec::new();
            for table in &program.interface_vtables {
                if table.interface == *interface {
                    let implementation = table.methods.get(*slot).ok_or_else(|| {
                        malformed_mir("ownership selector interface call has no method entry")
                    })?;
                    candidates.push(function_in(program, *implementation)?);
                }
            }
            return self.dispatch_storage_call(
                program,
                candidates,
                args.as_slice().into(),
                *result,
                succeeded,
                *span,
            );
        }
        if let mir::Terminator::CheckedIo {
            operation,
            result,
            success,
            span,
            ..
        } = terminator
        {
            if *success == target {
                let (set, stream, key) = match operation {
                    mir::CheckedIoOperation::RegisterReadinessStream { set, stream, .. } => {
                        (*set, Some(*stream), None)
                    }
                    mir::CheckedIoOperation::UnregisterReadinessStream { set, key, .. } => {
                        (*set, None, Some(*key))
                    }
                    _ => return Ok(()),
                };
                let places = self.roots[set.0].clone();
                let sources = stream
                    .map(|stream| self.loans[stream.0].clone())
                    .unwrap_or_default();
                let selectors = key
                    .map(|key| self.storage.selectors[key.0].clone())
                    .unwrap_or_default();
                self.membership_update(places, sources, selectors, operation, *result, *span);
            }
            return Ok(());
        }
        if let mir::Terminator::CheckedConstruct {
            constructor,
            args,
            success,
            span,
            ..
        } = terminator
        {
            return self.dispatch_storage_call(
                program,
                retained::possible_callees(program, *constructor, None)?,
                CallInputs::after(args, 1),
                None,
                *success == target,
                *span,
            );
        }
        let mir::Terminator::CheckedCall {
            function,
            args,
            result,
            success,
            span,
            ..
        } = terminator
        else {
            return Ok(());
        };
        self.dispatch_storage_call(
            program,
            retained::possible_callees(program, *function, retained::receiver_class(args))?,
            args.as_slice().into(),
            *result,
            *success == target,
            *span,
        )
    }

    fn dispatch_storage_call(
        &mut self,
        program: &mir::Program,
        candidates: Vec<&mir::Function>,
        inputs: CallInputs<'_>,
        result: Option<mir::LocalId>,
        succeeded: bool,
        span: Span,
    ) -> Result<(), BackendError> {
        let mut joined = None::<Self>;
        for callee in candidates {
            let mut branch = self.clone();
            branch.storage_call(program, callee, inputs, result, succeeded, span)?;
            if let Some(joined) = &mut joined {
                joined.join(branch);
            } else {
                joined = Some(branch);
            }
        }
        if let Some(joined) = joined {
            *self = joined;
        }
        Ok(())
    }

    fn storage_call(
        &mut self,
        program: &mir::Program,
        callee: &mir::Function,
        inputs: CallInputs<'_>,
        result: Option<mir::LocalId>,
        succeeded: bool,
        span: Span,
    ) -> Result<(), BackendError> {
        // Identify the compiler-owned operation from its executable body. User
        // helpers use their checked effects, never a method-name heuristic.
        if crate::compiler_known_stream::readiness_function(callee.source_span).is_some() {
            if let Some(operation) =
                callee
                    .blocks
                    .iter()
                    .find_map(|block| match &block.terminator {
                        mir::Terminator::CheckedIo { operation, .. } => Some(operation),
                        _ => None,
                    })
            {
                if succeeded {
                    return self.membership_edge(program, callee, operation, inputs, result, span);
                }
                return Ok(());
            }
        }
        let Some(plan) = retained::contract(callee) else {
            return Ok(());
        };
        for store in if succeeded {
            &plan.stores
        } else {
            &plan.exceptional_stores
        } {
            let Some(input) = inputs.get(callee, store.destination)? else {
                continue;
            };
            let sources = map_call_sources(
                program,
                callee,
                inputs,
                &store.sources,
                &self.roots,
                &self.loans,
            )?;
            let identity = self.storage.call_identity(&store.identity, span);
            if store.through_region {
                self.store_through_held_regions(program, input, &store.path, &identity, &sources)?;
                continue;
            }
            self.store_through_region(program, input, &identity, &sources)?;
            for mut place in retained::source_roots(program, input, &self.roots)? {
                for property in &store.path {
                    place = place.project(*property);
                }
                self.store_sources(place, identity.clone(), sources.clone());
            }
        }
        self.apply_call_removals(
            program,
            callee,
            inputs,
            if succeeded {
                &plan.removals
            } else {
                &plan.exceptional_removals
            },
            span,
        )?;
        if succeeded {
            if let Some(result) = result {
                self.storage.selectors[result.0] = self
                    .storage
                    .candidate_selectors(program, callee, inputs, span)?;
            }
        }
        Ok(())
    }

    fn membership_edge(
        &mut self,
        program: &mir::Program,
        callee: &mir::Function,
        operation: &mir::CheckedIoOperation,
        inputs: CallInputs<'_>,
        result: Option<mir::LocalId>,
        span: Span,
    ) -> Result<(), BackendError> {
        let (set, stream, key) = match operation {
            mir::CheckedIoOperation::RegisterReadinessStream { set, stream, .. } => {
                (*set, Some(*stream), None)
            }
            mir::CheckedIoOperation::UnregisterReadinessStream { set, key, .. } => {
                (*set, None, Some(*key))
            }
            _ => return Ok(()),
        };
        let Some(set) = inputs.get(callee, set)? else {
            return Ok(());
        };
        let places = retained::source_roots(program, set, &self.roots)?;
        let sources = if let Some(stream) = stream {
            retained::value_sources(
                program,
                inputs
                    .get(callee, stream)?
                    .ok_or_else(|| malformed_mir("registered stream has no caller input"))?,
                &self.roots,
                &self.loans,
            )?
        } else {
            HashSet::default()
        };
        let selectors = if let Some(key) = key {
            self.storage.value_selectors(
                program,
                inputs
                    .get(callee, key)?
                    .ok_or_else(|| malformed_mir("ownership selector has no caller input"))?,
            )?
        } else {
            HashSet::default()
        };
        self.membership_update(places, sources, selectors, operation, result, span);
        Ok(())
    }

    fn membership_update(
        &mut self,
        places: HashSet<Place>,
        sources: HashSet<Source>,
        selectors: HashSet<mir::RetainedStorageSelector>,
        operation: &mir::CheckedIoOperation,
        result: Option<mir::LocalId>,
        span: Span,
    ) {
        if matches!(
            operation,
            mir::CheckedIoOperation::RegisterReadinessStream { .. }
        ) {
            let identity = mir::RetainedStorageIdentity {
                origin: span,
                callers: Vec::new(),
            };
            for place in places {
                self.store_sources(place, identity.clone(), sources.clone());
            }
            if let Some(result) = result {
                self.storage.selectors[result.0] =
                    HashSet::from_iter([mir::RetainedStorageSelector::Member(identity)]);
            }
        } else {
            let mut sources = HashSet::default();
            let mut selected = Contents {
                direct: Some(HashSet::default()),
                ..Default::default()
            };
            let mut selectors = selectors;
            if places.len() != 1 {
                selectors.insert(mir::RetainedStorageSelector::Unknown);
            }
            for place in places {
                let inherited = self.storage.contents[place.local.0]
                    .direct
                    .as_ref()
                    .unwrap_or(&self.loans[place.local.0])
                    .clone();
                let removed = self.remove_sources(&place, &selectors);
                sources.extend(removed.iter().cloned());
                let selection = selection_at_place(&place, &selectors);
                self.storage.removals.insert(selection.clone());
                selected
                    .direct
                    .as_mut()
                    .expect("normalized storage")
                    .extend(removed.difference(&inherited).cloned());
                selected.select(selection, inherited);
            }
            if let Some(result) = result {
                if matches!(operation,
                    mir::CheckedIoOperation::UnregisterReadinessStream { stream_type, .. }
                    if stream_type.has_move_ownership())
                {
                    self.loans[result.0] = sources;
                    self.storage.contents[result.0] = selected;
                }
            }
        }
    }

    pub(super) fn validate_stored_exit(
        &self,
        function: &mir::Function,
        exceptional: bool,
    ) -> Result<(), BackendError> {
        let declared = retained::contract(function).map(|plan| {
            if exceptional {
                &plan.exceptional_stores
            } else {
                &plan.stores
            }
        });
        for parameter in &function.params {
            if function.locals[parameter.0].owned {
                continue;
            }
            for member in &self.storage.contents[parameter.0].members {
                let store = declared.and_then(|stores| {
                    stores.iter().find(|store| {
                        !store.through_region
                            && store.destination == *parameter
                            && store.path == member.path
                            && store.identity == member.identity
                    })
                });
                if member.sources.iter().any(|source| {
                    !function.params.contains(&source.local)
                        || (!source.inherited && function.locals[source.local.0].owned)
                        || store.is_none_or(|store| !store_accepts(store, source))
                }) {
                    return Err(malformed_mir(
                        "stored owner loses or outlives a retained input source",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn returned_storage_selectors(
        &self,
        program: &mir::Program,
        value: &mir::Rvalue,
    ) -> Result<HashSet<mir::RetainedStorageSelector>, BackendError> {
        self.storage.value_selectors(program, value)
    }

    pub(super) fn returned_storage(
        &self,
        program: &mir::Program,
        function: &mir::Function,
        value: &mir::Rvalue,
    ) -> Result<mir::RetainedReturnedStorage, BackendError> {
        let contents = self
            .storage
            .value(program, value, &self.roots, &self.loans)?
            .contents;
        let loans = retained::value_sources(program, value, &self.roots, &self.loans)?;
        let mut direct = contents.direct.as_ref().unwrap_or(&loans).clone();
        for (selection, sources) in &contents.selections {
            if !function.params.contains(&selection.destination) {
                direct.extend(sources.iter().cloned());
            }
        }
        Ok(mir::RetainedReturnedStorage {
            inputs: contents.inputs.iter().copied().collect(),
            direct: direct
                .iter()
                .filter(|source| {
                    !(source.inherited
                        && source.place.fields.is_empty()
                        && contents.inputs.contains(&source.local))
                })
                .map(|source| source.contract.clone())
                .collect(),
            selections: contents
                .selections
                .iter()
                .filter(|(s, _)| function.params.contains(&s.destination))
                .map(|(s, _)| s.clone())
                .collect(),
            members: contents
                .members
                .iter()
                .map(|member| mir::RetainedReturnedMember {
                    identity: member.identity.clone(),
                    path: member.path.clone(),
                    sources: member
                        .sources
                        .iter()
                        .map(|source| source.contract.clone())
                        .collect(),
                    repeated: member.repeated,
                })
                .collect(),
        })
    }

    pub(super) fn removed_storage(
        &self,
        function: &mir::Function,
    ) -> HashSet<mir::RetainedStorageSelection> {
        self.storage
            .removals
            .iter()
            .filter(|selection| function.params.contains(&selection.destination))
            .cloned()
            .collect()
    }
}

fn selection_at_place(
    place: &Place,
    selectors: &HashSet<mir::RetainedStorageSelector>,
) -> mir::RetainedStorageSelection {
    let mut selectors = selectors.iter().cloned().collect::<Vec<_>>();
    selectors.sort();
    mir::RetainedStorageSelection {
        destination: place.local,
        path: place.fields.clone(),
        selectors,
    }
}

pub(super) fn validate_removals(
    function: &mir::Function,
    normal: Vec<HashSet<mir::RetainedStorageSelection>>,
    exceptional: Vec<HashSet<mir::RetainedStorageSelection>>,
) -> Result<(), BackendError> {
    let plan = retained::contract(function);
    for (exits, declared) in [
        (normal, plan.map(|p| &p.removals)),
        (exceptional, plan.map(|p| &p.exceptional_removals)),
    ] {
        let mut exits = exits.into_iter();
        let mut inferred = exits.next().unwrap_or_default();
        for exit in exits {
            inferred.retain(|selection| exit.contains(selection));
        }
        let declared = declared
            .into_iter()
            .flatten()
            .cloned()
            .collect::<HashSet<_>>();
        if inferred != declared {
            return Err(malformed_mir(format!(
                "removed storage disagrees with executable ownership effects in `{}`: inferred {inferred:?}, declared {declared:?}",
                function.name
            )));
        }
    }
    Ok(())
}

fn map_call_sources(
    program: &mir::Program,
    callee: &mir::Function,
    inputs: CallInputs<'_>,
    sources: &[mir::RetainedSource],
    roots: &Roots,
    loans: &Loans,
) -> Result<HashSet<Source>, BackendError> {
    let mut result = HashSet::default();
    for source in sources {
        let Some(input) = inputs.get(callee, source.local)? else {
            continue;
        };
        let incoming = if source.inherited {
            retained::value_sources(program, input, roots, loans)?
        } else {
            retained::borrowed_sources(
                program,
                input,
                source.writable,
                source.lifetime,
                roots,
                loans,
            )?
        };
        for mut incoming in incoming {
            for property in inputs.owned_path(program, callee, source.local, &source.owned_path) {
                incoming.place = incoming.place.project(*property);
            }
            incoming.contract.owned_path = incoming.place.fields.clone();
            incoming.lifetime = source.lifetime;
            result.insert(incoming);
        }
    }
    Ok(result)
}

fn argument<'a>(
    callee: &mir::Function,
    args: CallInputs<'a>,
    local: mir::LocalId,
) -> Result<&'a mir::Rvalue, BackendError> {
    args.get(callee, local)?
        .ok_or_else(|| malformed_mir("stored owner contract has no actual input"))
}

pub(super) fn validate_returned_storage(
    function: &mir::Function,
    inferred: Vec<mir::RetainedReturnedStorage>,
) -> Result<(), BackendError> {
    let declared = retained::contract(function).and_then(|plan| plan.returned_storage.as_ref());
    if declared.is_none()
        && inferred.iter().all(|storage| {
            storage.inputs.is_empty() && storage.members.is_empty() && storage.selections.is_empty()
        })
    {
        return Ok(());
    }
    let summarize = |storages: &[mir::RetainedReturnedStorage]| {
        let mut inputs = HashSet::<mir::LocalId>::default();
        let mut direct = HashSet::default();
        let mut members = crate::collections::HashMap::default();
        let mut selections = HashSet::default();
        for storage in storages {
            inputs.extend(storage.inputs.iter().copied());
            selections.extend(storage.selections.iter().cloned());
            direct.extend(storage.direct.iter().cloned());
            for member in &storage.members {
                let (sources, repeated) = members
                    .entry((member.identity.clone(), member.path.clone()))
                    .or_insert_with(|| (HashSet::default(), false));
                sources.extend(member.sources.iter().cloned());
                *repeated |= member.repeated;
            }
        }
        (inputs, direct, members, selections)
    };
    let inferred = summarize(&inferred);
    let declared = summarize(&declared.into_iter().cloned().collect::<Vec<_>>());
    if inferred != declared {
        return Err(malformed_mir(format!(
            "returned storage disagrees with executable ownership provenance in `{}`: inferred {inferred:?}, declared {declared:?}",
            function.name
        )));
    }
    Ok(())
}

fn is_key(ty: mir::Type) -> bool {
    matches!(
        ty,
        mir::Type::Scalar(mir::ScalarType::Inline(
            crate::inline_value::InlineValueType::RegistrationKey(_)
        )) | mir::Type::NullableScalar(mir::ScalarType::Inline(
            crate::inline_value::InlineValueType::RegistrationKey(_)
        ))
    )
}

/// Whether the contract of `store` covers `source`.
fn store_accepts(store: &mir::RetainedStore, source: &Source) -> bool {
    store.sources.iter().any(|declared| {
        declared.local == source.local
            && declared.inherited == source.inherited
            && source.place.fields.starts_with(&declared.owned_path)
            && (!source.writable || declared.writable)
            && declared.lifetime.accepts(source.lifetime)
    })
}

/// Whether a value of type `ty` can hold a writable region over `array`.
fn type_holds_region(program: &mir::Program, ty: mir::Type, array: mir::CollectionTypeId) -> bool {
    let holds = |ty| type_holds_region(program, ty, array);
    let elements = |collection: mir::CollectionTypeId| &program.collection_types[collection.0];
    match ty {
        mir::Type::Region(kind) | mir::Type::NullableRegion(kind) => {
            (kind.is_writable() && kind.array == Some(array))
                || kind
                    .array
                    .is_some_and(|viewed| holds(elements(viewed).value))
        }
        mir::Type::Collection(collection) | mir::Type::NullableCollection(collection) => {
            let collection = elements(collection);
            collection.key.is_some_and(holds) || holds(collection.value)
        }
        other => retained::carries_source(program, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(contents: Contents, loans: HashSet<Source>) -> State {
        State {
            roots: LocalMap::new(1, HashSet::from_iter([Place::local(mir::LocalId(0))])),
            loans: LocalMap::new(1, loans),
            payload_loans: HashMap::default(),
            parents: LocalMap::new(1, HashSet::default()),
            view_parents: LocalMap::new(1, HashSet::default()),
            view_access: LocalMap::new(1, None),
            carrier_fields: HashMap::default(),
            ended: LocalSet::new(1, |_| false),
            storage: Storage {
                contents: LocalMap::new(1, contents),
                selectors: LocalMap::new(1, HashSet::default()),
                removals: HashSet::default(),
                forwarding_site: None,
                signature: Default::default(),
                payloads: HashSet::default(),
                elements: HashMap::default(),
            },
        }
    }

    #[test]
    fn payload_views_preserve_storage_metadata_and_source_loans() {
        let program =
            crate::lower_source_to_mir("views.doria", "function main(): void {}").unwrap();
        let local = mir::LocalId(0);
        let class = crate::class_layout::ClassId(0);
        let interface = mir::InterfaceTypeId(0);
        let vtable = mir::InterfaceVtableId(0);
        let source = Source::input(local, false, mir::RetainedLifetime::Cleanup);
        let state = state(
            Contents {
                direct: Some(HashSet::default()),
                inputs: HashSet::from_iter([local]),
                selections: Vec::new(),
                members: vec![Member {
                    identity: mir::RetainedStorageIdentity {
                        origin: Span::new(10, 11),
                        callers: Vec::new(),
                    },
                    path: Vec::new(),
                    sources: HashSet::from_iter([source.clone()]),
                    repeated: false,
                }],
            },
            HashSet::from_iter([source.clone()]),
        );
        let payload = mir::ClassExpression::InterfacePayload {
            class,
            local,
            transfer: true,
        };
        let erased = mir::InterfaceExpression {
            interface,
            value: mir::InterfaceValue::FromClass {
                object: Box::new(payload.clone()),
                vtable,
            },
        };
        let nullable = mir::NullableInterfaceExpression {
            interface,
            value: mir::NullableInterfaceValue::Present(erased.value.clone()),
        };
        let boxed = mir::MixedExpression::BoxInterface {
            value: Box::new(erased.clone()),
            payload_owned: true,
        };
        let function_type = mir::FunctionTypeId(0);
        let callable = mir::FunctionExpression::Local {
            function_type,
            local,
            transfer: true,
        };
        let nullable_callable = mir::NullableFunctionExpression::Present(callable.clone());
        for value in [
            mir::Rvalue::NullableFunction(nullable_callable.clone()),
            mir::Rvalue::Function(mir::FunctionExpression::AssumePresent {
                function_type,
                value: Box::new(nullable_callable),
            }),
            mir::Rvalue::Function(mir::FunctionExpression::MixedPayload {
                function_type,
                mixed: local,
                transfer: true,
            }),
            mir::Rvalue::Mixed(mir::MixedExpression::BoxFunction {
                value: Box::new(callable),
                payload_owned: true,
            }),
            mir::Rvalue::Class(payload.clone()),
            mir::Rvalue::Class(mir::ClassExpression::InterfaceReceiver {
                class,
                receiver: local,
                vtable,
                transfer: true,
            }),
            mir::Rvalue::NullableClass(mir::NullableClassExpression::Class(payload.clone())),
            mir::Rvalue::Interface(erased.clone()),
            mir::Rvalue::Interface(mir::InterfaceExpression {
                interface,
                value: mir::InterfaceValue::FromNullableClass {
                    object: Box::new(mir::NullableClassExpression::Class(payload.clone())),
                    vtable,
                },
            }),
            mir::Rvalue::Interface(mir::InterfaceExpression {
                interface,
                value: mir::InterfaceValue::Upcast {
                    source: Box::new(erased),
                    interface,
                },
            }),
            mir::Rvalue::NullableInterface(nullable.clone()),
            mir::Rvalue::NullableInterface(mir::NullableInterfaceExpression {
                interface,
                value: mir::NullableInterfaceValue::Upcast {
                    source: Box::new(nullable),
                    interface,
                },
            }),
            mir::Rvalue::Interface(mir::InterfaceExpression {
                interface,
                value: mir::InterfaceValue::NarrowedLocal {
                    local,
                    interface,
                    transfer: true,
                },
            }),
            mir::Rvalue::Mixed(mir::MixedExpression::BoxClass {
                value: payload.clone(),
                payload_owned: true,
            }),
            mir::Rvalue::Mixed(boxed.clone()),
            mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Mixed(boxed)),
            mir::Rvalue::Class(mir::ClassExpression::MixedPayload {
                class,
                mixed: local,
                transfer: true,
            }),
            mir::Rvalue::Class(mir::ClassExpression::Coalesce {
                class,
                left: Box::new(mir::NullableClassExpression::Class(payload.clone())),
                right: Box::new(payload),
                transfer: true,
            }),
        ] {
            let assignment = state
                .storage
                .value(&program, &value, &state.roots, &state.loans)
                .unwrap();
            assert!(
                assignment.contents == state.storage.contents[0],
                "{value:?}"
            );
            assert_eq!(
                retained::value_sources(&program, &value, &state.roots, &state.loans).unwrap(),
                HashSet::from_iter([source.clone()]),
                "{value:?}"
            );
        }
    }

    /// Reading a part shortens paths, so two entries can name one member. A
    /// join with the same contents still brings their sources together.
    #[test]
    fn a_join_with_itself_brings_entries_for_one_member_together() {
        let member = |input: usize| Member {
            identity: mir::RetainedStorageIdentity {
                origin: Span::new(10, 11),
                callers: Vec::new(),
            },
            path: Vec::new(),
            sources: HashSet::from_iter([Source::input(
                mir::LocalId(input),
                false,
                mir::RetainedLifetime::Cleanup,
            )]),
            repeated: false,
        };
        let contents = Contents {
            direct: Some(HashSet::default()),
            members: vec![member(1), member(2)],
            ..Default::default()
        };
        let both = contents.sources();
        let mut joined = state(contents, HashSet::default());
        let same = joined.clone();
        joined.join(same);
        assert_eq!(joined.storage.contents[0].members[0].sources, both);
    }

    #[test]
    fn joined_opaque_sources_survive_removal_of_a_known_member() {
        let identity = mir::RetainedStorageIdentity {
            origin: Span::new(10, 11),
            callers: Vec::new(),
        };
        let known_source = Source::input(mir::LocalId(1), false, mir::RetainedLifetime::Cleanup);
        let opaque_source = Source::input(mir::LocalId(2), false, mir::RetainedLifetime::Cleanup);
        let known = state(
            Contents {
                direct: Some(HashSet::default()),
                members: vec![Member {
                    identity: identity.clone(),
                    path: Vec::new(),
                    sources: HashSet::from_iter([known_source.clone()]),
                    repeated: false,
                }],
                ..Default::default()
            },
            HashSet::from_iter([known_source.clone()]),
        );
        let opaque = state(
            Contents::default(),
            HashSet::from_iter([opaque_source.clone()]),
        );
        for reversed in [false, true] {
            let (mut joined, incoming) = if reversed {
                (opaque.clone(), known.clone())
            } else {
                (known.clone(), opaque.clone())
            };
            joined.join(incoming);
            let removed = joined.remove_sources(
                &Place::local(mir::LocalId(0)),
                &HashSet::from_iter([mir::RetainedStorageSelector::Member(identity.clone())]),
            );
            assert_eq!(
                removed,
                HashSet::from_iter([known_source.clone(), opaque_source.clone()])
            );
            assert_eq!(joined.loans[0], HashSet::from_iter([opaque_source.clone()]));
        }
    }
}

/// Guards behind the checks that reject malformed MIR first.
#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn a_stored_owner_needs_the_argument_its_contract_names() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/native/main_readiness_membership.doria"
        ))
        .unwrap();
        let program = crate::lower_source_to_mir("guard.doria", &source).unwrap();
        let mut found = HashSet::default();
        for function in &program.functions {
            for block in &function.blocks {
                let mir::Terminator::CheckedIo {
                    operation, span, ..
                } = &block.terminator
                else {
                    continue;
                };
                let (set, other, message) = match operation {
                    mir::CheckedIoOperation::RegisterReadinessStream { set, stream, .. } => {
                        (*set, *stream, "registered stream has no caller input")
                    }
                    mir::CheckedIoOperation::UnregisterReadinessStream { set, key, .. } => {
                        (*set, *key, "ownership selector has no caller input")
                    }
                    _ => continue,
                };
                // The second input becomes the hidden one no caller passes.
                let mut callee = function.clone();
                callee.params = vec![other, set];
                let args = [mir::Rvalue::Class(mir::ClassExpression::Local {
                    class: crate::class_layout::ClassId(0),
                    local: set,
                    transfer: false,
                })];
                let mut check = |args: &[mir::Rvalue], implicit, message: &'static str| {
                    let error = State::new(&program, function)
                        .membership_edge(
                            &program,
                            &callee,
                            operation,
                            CallInputs::after(args, implicit),
                            None,
                            *span,
                        )
                        .unwrap_err();
                    assert!(error.message.contains(message), "{}", error.message);
                    found.insert(message);
                };
                check(&args, 1, message);
                check(&[], 0, "stored owner contract has no actual input");
            }
        }
        assert_eq!(found.len(), 3, "{found:?}");
    }
}

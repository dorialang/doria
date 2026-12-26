//! Release sites come from ownership and definite-initialization analysis. This
//! consumer selects destructor effects; it does not decide who owns a value.

use super::*;
use crate::ownership::cleanup::{Analysis, Source, ValueId};
use crate::source::SpanIndex;

#[derive(Clone, Default)]
pub(super) struct Effects {
    pub targets: HashSet<(Span, ClassType<ResolvedType>)>,
    pub callbacks: HashSet<Value>,
    pub unknown: bool,
    pub generic: Vec<(ResolvedType, Value)>,
}

impl From<Source> for Value {
    fn from(source: Source) -> Self {
        match source {
            Source::Expression(span) => Self::Expression(span),
            Source::Binding(binding) => Self::Binding(binding),
            Source::CallbackReturn { callback } => Self::CallbackReturned(callback),
            Source::EnumPayload { .. } | Source::CollectionElement { .. } => {
                Self::Projection(source)
            }
        }
    }
}

/// The concrete specializations of generic bodies recorded by the shared
/// monomorphization facts. Generic bodies carry conditional cleanup
/// obligations, so each specialization is checked.
pub(super) struct Specializations {
    /// The bindings of every generic class's instances, by declaration.
    classes: SpanIndex<Vec<HashMap<String, ResolvedType>>>,
    /// The bindings of the generic calls that reach a callable.
    calls: HashMap<Span, Vec<HashMap<String, ResolvedType>>>,
}

impl Specializations {
    pub(super) fn new(checker: &Checker<'_>) -> Self {
        let mut instances = HashMap::<&str, Vec<HashMap<String, ResolvedType>>>::default();
        for instance in checker.class_instantiations.iter() {
            instances.entry(&instance.name).or_default().push(
                checker
                    .class_type_substitutions(instance)
                    .into_iter()
                    .map(|(name, ty)| (name, checker.types.resolved(ty)))
                    .collect(),
            );
        }
        let classes = SpanIndex::new(
            checker
                .classes
                .iter()
                .filter(|(_, class)| !class.type_params.is_empty())
                .map(|(name, class)| {
                    (
                        class.declaration,
                        instances.remove(name.as_str()).unwrap_or_default(),
                    )
                }),
        );
        let mut calls = HashMap::<Span, Vec<HashMap<String, ResolvedType>>>::default();
        for (site, pending) in &checker.pending_generic_calls {
            let Some(target) = checker.call_targets.get(site) else {
                continue;
            };
            let bindings = pending
                .inference
                .bindings
                .iter()
                .map(|(name, ty)| (name.clone(), checker.types.resolved(*ty)))
                .collect::<HashMap<_, _>>();
            for target in checker
                .blocking_target(target)
                .into_iter()
                .collect::<HashSet<_>>()
            {
                calls.entry(target).or_default().push(bindings.clone());
            }
        }
        Self { classes, calls }
    }

    /// The bindings `body` is checked with: one empty set where it is not
    /// generic.
    pub(super) fn of(&self, body: Span) -> Vec<HashMap<String, ResolvedType>> {
        match (self.classes.enclosing(body), self.calls.get(&body)) {
            (None, None) => vec![HashMap::default()],
            (Some(class), None) => class.clone(),
            (class, Some(calls)) => match class.map_or(&[][..], Vec::as_slice) {
                [] => calls.clone(),
                class => class
                    .iter()
                    .flat_map(|class| {
                        calls.iter().map(|call| {
                            let mut bindings = class.clone();
                            bindings.extend(call.clone());
                            bindings
                        })
                    })
                    .collect(),
            },
        }
    }
}

impl Checker<'_> {
    pub(super) fn blocking_cleanups(
        &mut self,
        graph: &mut Graph,
        cleanup: &Analysis,
        partial_cleanups: &[crate::constructor_init::ConstructorPartialCleanup],
    ) {
        for (source, target) in &cleanup.value_flows {
            graph.flow(Value::Expression(*source), Value::Expression(*target));
        }
        for (source, target) in &cleanup.source_flows {
            for source in [source, target] {
                if let Source::EnumPayload {
                    scrutinee,
                    case,
                    field,
                } = source
                {
                    graph.unpacked_fields.insert((
                        Value::Expression(*scrutinee),
                        (*source).into(),
                        StoredField::Payload {
                            case: *case,
                            index: *field,
                        },
                    ));
                }
            }
            graph.flow((*source).into(), (*target).into());
        }
        for value in cleanup.values.values() {
            if let Source::EnumPayload {
                scrutinee,
                case,
                field,
            } = value.source
            {
                graph.unpacked_fields.insert((
                    Value::Expression(scrutinee),
                    value.source.into(),
                    StoredField::Payload { case, index: field },
                ));
            }
        }
        for release in &cleanup.releases {
            let mut effects = Effects::default();
            let mut visited = HashSet::default();
            for value in &release.values {
                self.released_value_effects(cleanup, *value, &mut visited, &mut effects);
            }
            self.connect_cleanup(graph, release.owner, release.site, effects);
        }
        for release in partial_cleanups {
            let Some(name) = self.classes.iter().find_map(|(name, class)| {
                (class.declaration == release.class).then_some(name.clone())
            }) else {
                continue;
            };
            let ty = self.symbolic_class_type(&name);
            let Some(class) = self.class_type(ty) else {
                continue;
            };
            let mut owners = vec![class.clone()];
            owners.extend(self.specialized_ancestor_types(&class));
            let mut effects = Effects::default();
            for declaration in &release.initialized_properties {
                // Physical declaration identity selects storage; the releasing
                // class's ancestor view supplies its lexical type bindings.
                let property = owners.iter().find_map(|owner| {
                    self.classes.get(&owner.name).and_then(|class| {
                        class
                            .properties
                            .values()
                            .find(|property| property.declaration_span == *declaration)
                            .cloned()
                            .map(|property| (owner.clone(), property))
                    })
                });
                if let Some((owner, property)) = property {
                    let property = self.specialize_property_for_class(&property, &owner);
                    if property.borrowed_source.is_none() {
                        self.drop_effects(
                            &self.types.resolved(property.ty),
                            Value::Property(*declaration),
                            &mut HashSet::default(),
                            &mut effects,
                        );
                    }
                }
            }
            self.connect_cleanup(
                graph,
                release.constructor.unwrap_or(release.class),
                release.site,
                effects,
            );
        }
        for closure in self.closures.values() {
            let mut effects = Effects::default();
            for capture in &closure.captures {
                if capture.mode == ClosureCaptureMode::Take {
                    self.drop_effects(
                        &capture.source_type,
                        Value::Binding(capture.source_binding_id),
                        &mut HashSet::default(),
                        &mut effects,
                    );
                }
            }
            if let Some(span) = graph
                .closures
                .keys()
                .find(|span| ClosureId::from_span(**span) == closure.closure_id)
            {
                graph.closure_cleanups.insert(*span, effects);
            }
        }
    }

    fn connect_cleanup(&self, graph: &mut Graph, owner: Span, site: Span, effects: Effects) {
        for (target, class) in effects.targets {
            graph.calls.push(Call {
                owner,
                site,
                targets: vec![target],
                callee: None,
                arguments: Vec::new(),
                bindings: self.drop_target_bindings(&class),
            });
        }
        graph.cleanups.extend(
            effects
                .callbacks
                .into_iter()
                .map(|value| (owner, site, value)),
        );
        graph.generic_cleanups.extend(
            effects
                .generic
                .into_iter()
                .map(|(ty, source)| (owner, site, ty, source)),
        );
        if effects.unknown {
            graph
                .bodies
                .entry(owner)
                .or_default()
                .blocking
                .get_or_insert(site);
        }
    }

    pub(super) fn drop_target_bindings(
        &self,
        class: &ClassType<ResolvedType>,
    ) -> HashMap<String, ResolvedType> {
        self.classes
            .get(&class.name)
            .into_iter()
            .flat_map(|declaration| declaration.type_params.iter().zip(&class.arguments))
            .map(|(parameter, ty)| (parameter.name.clone(), ty.clone()))
            .collect()
    }

    fn released_value_effects(
        &self,
        analysis: &Analysis,
        id: ValueId,
        visited: &mut HashSet<ValueId>,
        effects: &mut Effects,
    ) {
        if !visited.insert(id) {
            return;
        }
        let Some(value) = analysis.values.get(&id) else {
            return;
        };
        for content in &value.contents {
            self.released_value_effects(analysis, *content, visited, effects);
        }
        if !value.contents.is_empty()
            && matches!(value.ty, ResolvedType::Function(_) | ResolvedType::Mixed)
        {
            return;
        }
        let source = value.source.into();
        self.drop_effects(&value.ty, source, &mut HashSet::default(), effects);
    }

    pub(super) fn drop_effects(
        &self,
        ty: &ResolvedType,
        source: Value,
        visited: &mut HashSet<ResolvedType>,
        effects: &mut Effects,
    ) {
        if !visited.insert(ty.clone()) {
            return;
        }
        match ty {
            ResolvedType::Function(_) => {
                effects.callbacks.insert(source);
            }
            ResolvedType::Nullable(inner)
            | ResolvedType::TypedArray(inner)
            | ResolvedType::ArrayRegion(_, inner)
            | ResolvedType::List(inner)
            | ResolvedType::Set(inner)
            | ResolvedType::SortedSet(inner)
            | ResolvedType::PriorityQueue(inner)
            | ResolvedType::Deque(inner) => self.drop_effects(inner, source, visited, effects),
            ResolvedType::Dictionary(key, value) | ResolvedType::SortedDictionary(key, value) => {
                self.drop_effects(key, source, visited, effects);
                self.drop_effects(value, source, visited, effects);
            }
            ResolvedType::SharedHandle(kind, inner) => {
                if !matches!(
                    kind,
                    SharedHandleKind::WeakReference | SharedHandleKind::WritableWeakReference
                ) {
                    self.drop_effects(inner, source, visited, effects);
                }
            }
            ResolvedType::Class(class_type) => {
                let Some(class) = self.classes.get(&class_type.name) else {
                    effects.unknown = true;
                    return;
                };
                if class.declaration.source == crate::compiler_known_stream::SOURCE_ID
                    && crate::compiler_known_stream::cleanup_may_block(&class_type.name)
                {
                    effects
                        .targets
                        .insert((class.declaration, class_type.clone()));
                }
                if let Some(destructor) = class.methods.get("__destruct") {
                    effects
                        .targets
                        .insert((destructor.declaration, class_type.clone()));
                }
                let substitutions = class
                    .type_params
                    .iter()
                    .map(|param| param.name.clone())
                    .zip(class_type.arguments.iter().cloned())
                    .collect::<HashMap<_, _>>();
                for property in class.properties.values() {
                    if property.borrowed_source.is_some()
                        || property.hooks.as_ref().is_some_and(|hooks| {
                            hooks.storage
                                == Some(crate::property_hooks::PropertyHookStorage::Computed)
                        })
                    {
                        continue;
                    }
                    let ty = crate::types::substitute_resolved_type(
                        &self.types.resolved(property.ty),
                        &substitutions,
                    );
                    self.drop_effects(
                        &ty,
                        Value::Property(property.declaration_span),
                        visited,
                        effects,
                    );
                }
                if let Some(parent) = &class.parent {
                    let parent = ResolvedType::Class(ClassType {
                        name: parent.name.clone(),
                        arguments: parent
                            .arguments
                            .iter()
                            .map(|ty| self.types.resolved(*ty))
                            .collect(),
                    });
                    self.drop_effects(
                        &crate::types::substitute_resolved_type(&parent, &substitutions),
                        source,
                        visited,
                        effects,
                    );
                }
            }
            ResolvedType::Interface(interface) => {
                if crate::types::resolved_type_is_symbolic(ty) {
                    effects.generic.push((ty.clone(), source));
                    return;
                }
                let implementations = self
                    .contracts
                    .conformances
                    .iter()
                    .filter(|conformance| conformance.interface == *interface)
                    .collect::<Vec<_>>();
                if implementations.is_empty() {
                    effects.unknown = true;
                }
                for conformance in implementations {
                    self.drop_effects(&conformance.implementing_type, source, visited, effects);
                }
            }
            ResolvedType::Enum(enum_type) => {
                if let Some(declaration) = self.enums.get(&enum_type.name) {
                    for case in &declaration.cases {
                        for field in &case.payload {
                            self.drop_effects(
                                &self.types.resolved(field.ty),
                                source,
                                visited,
                                effects,
                            );
                        }
                    }
                }
            }
            ResolvedType::TypeParameter(_)
            | ResolvedType::InterfaceSelf(_)
            | ResolvedType::TraitSelf(_) => effects.generic.push((ty.clone(), source)),
            ResolvedType::Mixed | ResolvedType::Error | ResolvedType::Unsupported => {
                effects.unknown = true
            }
            ResolvedType::Foreign(_)
            | ResolvedType::Void
            | ResolvedType::Integer(_)
            | ResolvedType::Float(_)
            | ResolvedType::String
            | ResolvedType::Bytes
            | ResolvedType::ByteRegion(_)
            | ResolvedType::Bool
            | ResolvedType::Null => {}
        }
        visited.remove(ty);
    }
}

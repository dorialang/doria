//! Execution effects are independent of checked-error escape. In particular,
//! catching an I/O error does not make the operation nonblocking.

use super::*;
use crate::control_flow::{build_function_cfg_with_checked_effects, NodeAction};
use crate::source::SpanIndex;
use crate::types::CollectionFamily;

mod call_contexts;
mod cleanup_effects;
mod relevance;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Value {
    Expression(Span),
    Binding(BindingId),
    Returned(Span),
    CallbackReturned(Span),
    Projection(crate::ownership::cleanup::Source),
    Property(Span),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum StoredField {
    Payload {
        case: crate::enums::EnumCaseSource,
        index: usize,
    },
    Element(Option<crate::ownership::cleanup::CollectionKey>),
}

impl StoredField {
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Element(left), Self::Element(right)) => {
                left.is_none() || right.is_none() || left == right
            }
            _ => self == other,
        }
    }
}

fn literal_collection_key(expression: &Expr) -> Option<crate::ownership::cleanup::CollectionKey> {
    use crate::ownership::cleanup::CollectionKey as K;
    match expression {
        Expr::Int { value, .. } => crate::numeric::parse_decimal_magnitude(value)
            .and_then(|value| i128::try_from(value).ok())
            .map(K::Integer),
        Expr::String { value, .. } => Some(K::String(value.clone())),
        Expr::Bool { value, .. } => Some(K::Bool(*value)),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
            ..
        } => match literal_collection_key(expr)? {
            K::Integer(value) => value.checked_neg().map(K::Integer),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Body {
    parameters: Vec<(String, Option<BindingId>)>,
    calls: HashSet<Span>,
    blocking: Option<Span>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    owner: Span,
    site: Span,
    targets: Vec<Span>,
    callee: Option<Value>,
    arguments: Vec<(Option<String>, Value)>,
    bindings: HashMap<String, ResolvedType>,
}

/// What one declaration says, with the closures written in it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Part {
    bodies: HashMap<Span, Body>,
    flows: Vec<(Value, Value)>,
    calls: Vec<Call>,
    closures: Vec<Span>,
    /// The expressions whose value is a callable or nothing.
    callables: HashSet<Span>,
    packed_fields: Vec<(Value, Value, StoredField)>,
    unpacked_fields: Vec<(Value, Value, StoredField)>,
    /// The regions of `closures`.
    closure_regions: SpanIndex<()>,
    visited_when: HashSet<Span>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Graph {
    bodies: HashMap<Span, Body>,
    parts: Vec<Part>,
    /// Which part says what happens in a body.
    part_of: HashMap<Span, usize>,
    /// The regions of `bodies`.
    regions: SpanIndex<()>,
    closures: HashSet<Span>,
    nonblocking_contracts: HashSet<Span>,
    cleanups: Vec<(Span, Span, Value)>,
    generic_cleanups: Vec<(Span, Span, ResolvedType, Value)>,
    closure_cleanups: HashMap<Span, cleanup_effects::Effects>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CallProvenance {
    graph: Graph,
    requirements: HashMap<Span, NonblockingRequirement>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonblockingRequirement {
    PropertyHook,
    PendingTransfer,
}

impl Part {
    fn flow(&mut self, source: Value, target: Value) {
        self.flows.push((source, target));
    }

    fn alias(&mut self, left: Value, right: Value) {
        self.flow(left, right);
        self.flow(right, left);
    }

    fn body(&mut self, declaration: Span) -> &mut Body {
        self.bodies.entry(declaration).or_default()
    }

    /// Takes in the closures that `visit` shows.
    fn find_closures<'a>(
        &mut self,
        parameters: &Parameters<'_>,
        visit: impl FnOnce(&mut dyn FnMut(&'a Expr)),
    ) -> Vec<&'a ClosureExpression> {
        let mut closures = Vec::new();
        visit(&mut |expression| {
            if let Expr::Closure(closure) = expression {
                closures.push(closure.as_ref());
            }
        });
        for closure in &closures {
            self.body(closure.span).parameters = parameters.of(
                closure.span,
                closure.parameters.iter().map(|item| &item.name),
            );
        }
        self.closures = closures.iter().map(|closure| closure.span).collect();
        self.closure_regions = SpanIndex::new(self.closures.iter().map(|span| (*span, ())));
        closures
    }

    fn owner(&self, enclosing: Span, expression: Span) -> Span {
        self.closure_regions
            .around(expression)
            .map(|(closure, ())| *closure)
            .find(|closure| closure.start < expression.start)
            .unwrap_or(enclosing)
    }

    fn connect_call(
        &mut self,
        owner: Span,
        site: Span,
        targets: &[Span],
        arguments: &[(Option<String>, Value)],
    ) {
        if !targets.is_empty() {
            self.calls.push(Call {
                owner,
                site,
                targets: targets.to_vec(),
                callee: None,
                arguments: arguments.to_vec(),
                bindings: HashMap::default(),
            });
        }
    }
}

impl Call {
    /// Which parameter of `body` each argument is for.
    fn bound(&self, body: &Body) -> Vec<Option<usize>> {
        let names = body.parameters.iter().map(|(name, _)| name.as_str());
        let given = self.arguments.iter().map(|(name, _)| name.as_deref());
        crate::arg_binding::bind_arguments(
            &names.collect::<Vec<_>>(),
            &vec![false; body.parameters.len()],
            &given.collect::<Vec<_>>(),
        )
        .arg_to_param
    }
}

impl Graph {
    /// Joins the facts of declarations that were read side by side.
    fn join(&mut self, parts: Vec<Part>) {
        for mut part in parts {
            for (declaration, found) in std::mem::take(&mut part.bodies) {
                let body = self.bodies.entry(declaration).or_default();
                body.parameters = found.parameters;
                body.calls.extend(found.calls);
                body.blocking = body.blocking.or(found.blocking);
                self.part_of.insert(declaration, self.parts.len());
            }
            self.closures.extend(part.closures.iter().copied());
            self.parts.push(part);
        }
        self.index_regions();
    }

    fn index_regions(&mut self) {
        self.regions = SpanIndex::new(self.bodies.keys().map(|body| (*body, ())));
    }

    /// The body that `value` belongs to. A property belongs to none.
    fn owner(&self, checker: &Checker<'_>, value: Value) -> Option<Span> {
        match value {
            Value::Property(_) => None,
            Value::Returned(owner) => Some(owner),
            Value::Binding(binding) => {
                let binding = checker
                    .binding_resolution
                    .declarations_by_id
                    .get(&binding)?;
                match binding.owner {
                    LexicalOwner::Callable(owner) => Some(owner),
                    LexicalOwner::Closure(id) => {
                        self.closures.contains(&id.span()).then_some(id.span())
                    }
                    LexicalOwner::TopLevel => None,
                }
            }
            // A closure belongs to the body it is written in.
            Value::Expression(span) | Value::CallbackReturned(span) => self
                .regions
                .around(span)
                .map(|(body, ())| *body)
                .find(|body| body.start < span.start),
            Value::Projection(source) => {
                use crate::ownership::cleanup::Source;
                match source {
                    Source::EnumPayload { scrutinee, .. } => {
                        self.owner(checker, Value::Expression(scrutinee))
                    }
                    Source::CollectionElement { collection, .. } => {
                        self.owner(checker, Value::Expression(collection))
                    }
                    _ => self.owner(checker, source.into()),
                }
            }
        }
    }

    /// The part that says what happens in the body of `value`, else the one
    /// for what holds outside every body.
    fn part_with(&mut self, checker: &Checker<'_>, value: Value) -> &mut Part {
        let owner = self.owner(checker, value);
        let part = owner.and_then(|owner| self.part_of.get(&owner)).copied();
        let part = part.unwrap_or(self.parts.len() - 1);
        &mut self.parts[part]
    }

    fn has_callback_calls(&self) -> bool {
        let mut calls = self.parts.iter().flat_map(|part| &part.calls);
        calls.any(|call| call.callee.is_some())
    }
}

/// The parameters of every callable, by its declaration and their names.
struct Parameters<'a>(HashMap<(Span, &'a str), BindingId>);

impl<'a> Parameters<'a> {
    fn new(bindings: &'a crate::symbols::BindingResolution) -> Self {
        let mut parameters = HashMap::default();
        for binding in bindings.declarations_by_id.values() {
            let owner = match binding.owner {
                LexicalOwner::Callable(owner) => owner,
                LexicalOwner::Closure(id) => id.span(),
                LexicalOwner::TopLevel => continue,
            };
            if matches!(
                binding.kind,
                BindingKind::FunctionParameter
                    | BindingKind::MethodParameter
                    | BindingKind::ClosureParameter
            ) {
                let first = parameters
                    .entry((owner, binding.name.as_str()))
                    .or_insert(binding.id);
                *first = (*first).min(binding.id);
            }
        }
        Self(parameters)
    }

    fn of<'n>(
        &self,
        callable: Span,
        names: impl Iterator<Item = &'n String>,
    ) -> Vec<(String, Option<BindingId>)> {
        names
            .map(|name| {
                let binding = self.0.get(&(callable, name.as_str())).copied();
                (name.clone(), binding)
            })
            .collect()
    }
}

/// What a part of the program is read from.
enum PartSource<'a> {
    Function(&'a FunctionDecl),
    /// A property and what it starts with.
    Initializer(Span, &'a Expr),
}

impl Checker<'_> {
    pub(super) fn prepare_call_provenance(
        &mut self,
        backing_fields: &HashMap<Span, crate::property_hooks::PropertyBackingField>,
    ) -> CallProvenance {
        let mut requirements = HashMap::default();
        let mut functions = Vec::new();
        let mut initializers = Vec::new();
        let mut initialized = Vec::new();
        for item in &self.callable_body_program().items {
            match item {
                Item::Function(function) => {
                    functions.push(std::borrow::Cow::Borrowed(function));
                }
                Item::Class(class) => {
                    for member in &class.members {
                        if let ClassMember::Property(property) = member {
                            requirements.extend(
                                property
                                    .hooks
                                    .iter()
                                    .map(|hook| (hook.span, NonblockingRequirement::PropertyHook)),
                            );
                        }
                        functions.extend(crate::property_hooks::member_callables(
                            member,
                            crate::property_hooks::PropertyHookContext::Class,
                        ));
                    }
                }
                Item::Trait(declaration) => {
                    for member in &declaration.members {
                        if let ClassMember::Property(property) = member {
                            requirements.extend(
                                property
                                    .hooks
                                    .iter()
                                    .map(|hook| (hook.span, NonblockingRequirement::PropertyHook)),
                            );
                        }
                        functions.extend(crate::property_hooks::member_callables(
                            member,
                            crate::property_hooks::PropertyHookContext::Trait,
                        ));
                    }
                }
                _ => {}
            }
        }
        // Initializers belong to the composing class, even when a trait authors them.
        for item in &self.program.items {
            if let Item::Class(class) = item {
                for member in &class.members {
                    if let ClassMember::Property(property) = member {
                        if let Some(initializer) = &property.initializer {
                            initialized.push((class.span, property.span));
                            initializers.push(PartSource::Initializer(property.span, initializer));
                        }
                    }
                }
            }
        }
        let pending_contracts = self.pending_transfer_requirements();
        if matches!(self.callable_body_program, CallableBodyProgram::Authored(_)) {
            for declaration in self.declared_requirement_implementations(&pending_contracts) {
                let body = callable_contracts::BodyInstance::new(
                    self.callable_body_program,
                    declaration,
                    HashMap::default(),
                    &self.composition,
                );
                requirements.insert(body.declaration, NonblockingRequirement::PendingTransfer);
            }
        }
        for conformance in &self.contracts.conformances {
            for implementation in &conformance.implementations {
                if implementation
                    .requirement_origins
                    .iter()
                    .any(|origin| pending_contracts.contains(&origin.declaration))
                {
                    if let Some(declaration) = implementation.implementation {
                        requirements.insert(declaration, NonblockingRequirement::PendingTransfer);
                    }
                }
            }
        }
        if requirements.is_empty()
            && self.callable_value_calls.is_empty()
            && self.list_algorithm_calls.is_empty()
        {
            return CallProvenance {
                graph: Graph::default(),
                requirements,
            };
        }
        let mut graph = Graph::default();
        graph.nonblocking_contracts.extend(pending_contracts);
        for item in &self.program.items {
            if let Item::Interface(interface) = item {
                graph.nonblocking_contracts.extend(
                    interface
                        .properties
                        .iter()
                        .flat_map(|property| property.hooks.iter().map(|hook| hook.span)),
                );
            }
        }
        let parameters = Parameters::new(&self.binding_resolution);
        // What holds outside every body.
        let mut classes = Part::default();
        for (declaration, field) in backing_fields {
            classes.alias(
                Value::Property(*declaration),
                Value::Property(field.declaration),
            );
        }
        for (name, class) in self.classes.iter() {
            if class.declaration.source == crate::compiler_known_stream::SOURCE_ID
                && crate::compiler_known_stream::cleanup_may_block(name)
            {
                let body = graph.bodies.entry(class.declaration).or_default();
                body.blocking = Some(class.declaration);
            }
            if let Some(parent) = class
                .parent
                .as_ref()
                .and_then(|parent| self.classes.get(&parent.name))
            {
                let body = graph.bodies.entry(class.declaration).or_default();
                body.calls.insert(parent.declaration);
            }
            if let Some(constructor) = class.methods.get("__construct") {
                for parameter in &constructor.params {
                    let Some(property) = class.properties.get(&parameter.name) else {
                        continue;
                    };
                    if property.init_state != PropertyInitState::PromotedParameter {
                        continue;
                    }
                    if let Some(binding) =
                        (parameters.0).get(&(constructor.declaration, parameter.name.as_str()))
                    {
                        classes.flow(
                            Value::Binding(*binding),
                            Value::Property(property.declaration_span),
                        );
                    }
                }
            }
        }
        for (class, property) in initialized {
            let body = graph.bodies.entry(class).or_default();
            body.calls.insert(property);
        }
        let terminal_assertions = self.terminal_assertion_spans();
        let sources = (functions.iter())
            .map(|function| PartSource::Function(function))
            .chain(initializers)
            .collect::<Vec<_>>();
        let (checker, sources) = (&*self, &sources);
        let mut workers = vec![(); crate::parallel::body_workers(sources.len())];
        graph.join(crate::parallel::map_with(
            &mut workers,
            sources.len(),
            |(), index| checker.blocking_part(&sources[index], &parameters, &terminal_assertions),
        ));
        graph.parts.push(classes);
        for iteration in self.foreach_loops.values() {
            let iterable = Value::Expression(iteration.iterable_span);
            let part = graph.part_with(self, iterable);
            for binding in &iteration.binding_ids {
                part.flow(iterable, Value::Binding(*binding));
            }
        }
        CallProvenance {
            graph,
            requirements,
        }
    }

    /// Reads the program again, which must find the same.
    #[cfg(any(test, debug_assertions))]
    pub(super) fn assert_call_provenance(
        &mut self,
        provenance: &CallProvenance,
        backing_fields: &HashMap<Span, crate::property_hooks::PropertyBackingField>,
    ) {
        let now = self.prepare_call_provenance(backing_fields);
        assert!(
            *provenance == now,
            "a call passes another callable value on"
        );
    }

    pub(super) fn known_callback_targets(
        &self,
        provenance: &CallProvenance,
    ) -> HashMap<Span, Vec<Span>> {
        if !provenance.graph.has_callback_calls() {
            return HashMap::default();
        }
        call_contexts::contract_callbacks(self, &provenance.graph).known_callback_targets
    }

    pub(super) fn callback_capture_targets(
        &self,
        provenance: &CallProvenance,
    ) -> (
        HashMap<Span, Vec<crate::ownership::CallbackCaptureTarget>>,
        HashMap<Span, Vec<crate::ownership::CallbackCaptureTarget>>,
    ) {
        if !provenance.graph.has_callback_calls() {
            return (HashMap::default(), HashMap::default());
        }
        let resolution = call_contexts::callbacks(self, &provenance.graph);
        (resolution.callback_captures, resolution.callback_values)
    }

    pub(super) fn check_nonblocking_contracts(
        &mut self,
        provenance: &mut CallProvenance,
        cleanup: &crate::ownership::cleanup::Analysis,
        partial_cleanups: &[crate::constructor_init::ConstructorPartialCleanup],
    ) {
        if provenance.requirements.is_empty() {
            return;
        }
        self.blocking_cleanups(&mut provenance.graph, cleanup, partial_cleanups);
        let blockers = call_contexts::blockers(
            self,
            &provenance.graph,
            &provenance.requirements.keys().copied().collect(),
        );
        let mut requirements = provenance.requirements.iter().collect::<Vec<_>>();
        requirements.sort_by_key(|(span, _)| (span.source, span.start, span.end));
        for (&declaration, requirement) in requirements {
            if let Some(site) = blockers.get(&declaration).copied() {
                let diagnostic = match requirement {
                    NonblockingRequirement::PropertyHook =>
                    Diagnostic::new("E0770", "property hooks must not perform potentially blocking work", declaration)
                        .with_title("Property Hook May Block")
                        .with_related(site, "Potentially Blocking Operation")
                        .with_explanation("the nonblocking rule applies through helpers and callback invocation; catching an I/O error does not make the operation nonblocking")
                        .with_help("perform input/output outside the hook, and use callbacks whose nonblocking body can be established"),
                    NonblockingRequirement::PendingTransfer =>
                    Diagnostic::new("E0771", "pending transfer preparation and completion must not perform potentially blocking work", declaration)
                        .with_title("Pending Transfer Phase May Block")
                        .with_related(site, "Potentially Blocking Operation")
                        .with_explanation("both phases must remain nonblocking through helpers, callbacks, and cleanup; native submission and waiting belong to the transfer group")
                        .with_help("configure the request during preparation and observe its retired outcome during completion; perform blocking work outside these phases"),
                };
                self.diagnostics.push(diagnostic);
            }
        }
    }

    fn pending_transfer_requirements(&self) -> HashSet<Span> {
        self.contracts
            .interfaces
            .iter()
            .filter(|interface| {
                interface.declaration.source == crate::compiler_known_stream::SOURCE_ID
            })
            .flat_map(|interface| {
                interface
                    .requirements
                    .iter()
                    .filter(|requirement| {
                        crate::compiler_known_stream::is_pending_phase(
                            &interface.name,
                            &requirement.name,
                        )
                    })
                    .flat_map(|requirement| {
                        requirement.origins.iter().map(|origin| origin.declaration)
                    })
            })
            .collect()
    }

    /// Whether `parameter` is a place of the caller that the callee may write.
    fn lends_place(&self, parameter: BindingId) -> bool {
        self.binding_resolution.declarations_by_id[&parameter].ownership
            == BindingOwnership::WritableBorrow
    }

    fn blocking_call_targets(&self, declaration: Span, direct: bool) -> Vec<Span> {
        let mut targets = vec![declaration];
        if !direct {
            let root = self
                .override_roots
                .get(&declaration)
                .copied()
                .unwrap_or(declaration);
            targets.extend(
                self.override_roots
                    .iter()
                    .filter_map(|(member, family)| (*family == root).then_some(*member)),
            );
            for conformance in &self.contracts.conformances {
                for implementation in &conformance.implementations {
                    if implementation
                        .requirement_origins
                        .iter()
                        .any(|origin| origin.declaration == declaration)
                    {
                        targets.extend(implementation.implementation);
                    }
                }
            }
        }
        targets.sort();
        targets.dedup();
        targets
    }

    fn blocking_receiver_targets(
        &self,
        declaration: Span,
        direct: bool,
        receiver: Option<&ResolvedType>,
    ) -> Vec<Span> {
        let mut receiver = receiver;
        while let Some(ResolvedType::Nullable(inner) | ResolvedType::SharedHandle(_, inner)) =
            receiver
        {
            receiver = Some(inner);
        }
        let mut targets = self.blocking_call_targets(declaration, direct);
        let Some(ResolvedType::Class(receiver)) = receiver else {
            return targets;
        };
        targets.retain(|target| {
            *target == declaration
                || self.classes.iter().any(|(name, class)| {
                    let declares_target = class
                        .methods
                        .values()
                        .any(|method| method.declaration == *target)
                        || class
                            .properties
                            .values()
                            .filter_map(|property| property.hooks.as_ref())
                            .any(|hooks| {
                                hooks
                                    .getter
                                    .iter()
                                    .chain(hooks.setter.iter())
                                    .any(|accessor| accessor.declaration == *target)
                            });
                    if !declares_target {
                        return false;
                    }
                    let mut current = Some(name.as_str());
                    let mut visited = HashSet::default();
                    while let Some(name) = current {
                        if name == receiver.name {
                            return true;
                        }
                        if !visited.insert(name) {
                            break;
                        }
                        current = self
                            .classes
                            .get(name)
                            .and_then(|class| class.parent.as_ref())
                            .map(|parent| parent.name.as_str());
                    }
                    false
                })
        });
        targets
    }

    fn expression_call_targets(&self, expression: &Expr) -> Vec<Span> {
        let span = expression.span();
        if let Some(method) = self.method_call_targets.get(&span) {
            let receiver = match expression {
                Expr::MethodCall { object, .. } => self.expression_types.get(&object.span()),
                _ => None,
            };
            return self.blocking_receiver_targets(
                method.declaration,
                method.direct_parent
                    || method.virtual_root.is_none()
                    || self
                        .exact_method_calls
                        .contains(&(span, method.declaration)),
                receiver,
            );
        }
        self.call_targets
            .get(&span)
            .map(|target| self.blocking_target(target))
            .unwrap_or_default()
    }

    fn blocking_target(&self, target: &CallableTarget) -> Vec<Span> {
        match target {
            CallableTarget::Function { name } => self
                .functions
                .get(name)
                .map(|function| vec![function.declaration])
                .unwrap_or_default(),
            CallableTarget::InterfaceMethod { requirement, .. } => {
                self.blocking_call_targets(*requirement, false)
            }
            // A constrained receiver reaches only the implementations its
            // instances select; a symbolic body is governed by the requirement.
            // Erased interface calls above keep whole-program dispatch.
            CallableTarget::ConstrainedMethod {
                requirement,
                implementations,
                ..
            } => {
                let mut targets = vec![*requirement];
                targets.extend(implementations.iter().flat_map(|implementation| {
                    self.blocking_call_targets(implementation.declaration, false)
                }));
                targets.sort();
                targets.dedup();
                targets
            }
            CallableTarget::Method {
                class_type,
                method_name,
                direct_parent,
            } => self
                .classes
                .get(&class_type.name)
                .and_then(|class| class.methods.get(method_name))
                .map(|method| self.blocking_call_targets(method.declaration, *direct_parent))
                .unwrap_or_default(),
        }
    }

    fn blocking_property_identity(&self, object: &Expr, name: &str) -> Option<Span> {
        let mut ty = self.expression_types.get(&object.span())?;
        while let ResolvedType::Nullable(inner) | ResolvedType::SharedHandle(_, inner) = ty {
            ty = inner;
        }
        let ResolvedType::Class(class) = ty else {
            return None;
        };
        let mut current = self.classes.get(&class.name)?;
        let mut visited = HashSet::default();
        while visited.insert(current.declaration) {
            if let Some(property) = current.properties.get(name) {
                return Some(property.declaration_span);
            }
            current = self.classes.get(&current.parent.as_ref()?.name)?;
        }
        None
    }

    fn blocking_expression(
        &self,
        part: &mut Part,
        enclosing: Span,
        expression: &Expr,
        terminal_assertions: &HashSet<Span>,
    ) {
        let span = expression.span();
        let owner = part.owner(enclosing, span);
        let value = Value::Expression(span);
        if let Some(ty) = self.expression_types.get(&span) {
            let ty = match ty {
                ResolvedType::Nullable(inner) => inner,
                ty => ty,
            };
            if matches!(ty, ResolvedType::Function(_)) {
                part.callables.insert(span);
            }
        }
        if let Some(binding) = self.binding_resolution.uses_by_span.get(&span) {
            part.alias(Value::Binding(*binding), value);
        }
        match expression {
            Expr::Grouped { expr, .. } | Expr::Unsafe { expr, .. } => {
                part.alias(Value::Expression(expr.span()), value)
            }
            Expr::PropertyAccess {
                object, property, ..
            } => {
                if matches!(property.as_str(), "keys" | "values")
                    && self
                        .expression_types
                        .get(&object.span())
                        .and_then(CollectionFamily::from_resolved)
                        == Some(CollectionFamily::Dictionary)
                {
                    part.flow(Value::Expression(object.span()), value);
                }
                if !self
                    .property_accessor_calls
                    .get(&span)
                    .is_some_and(|calls| calls.getter.is_some() || calls.setter.is_some())
                {
                    if let Some(property) = self.blocking_property_identity(object, property) {
                        part.alias(Value::Property(property), value);
                    }
                }
            }
            Expr::Index {
                collection, index, ..
            } => {
                part.unpacked_fields.push((
                    Value::Expression(collection.span()),
                    value,
                    StoredField::Element(literal_collection_key(index)),
                ));
            }
            Expr::Array { elements, .. } => {
                for (position, element) in elements.iter().enumerate() {
                    let key = element
                        .key
                        .as_ref()
                        .map(literal_collection_key)
                        .unwrap_or_else(|| {
                            Some(crate::ownership::cleanup::CollectionKey::Integer(
                                position as i128,
                            ))
                        });
                    part.packed_fields.push((
                        Value::Expression(element.value.span()),
                        value,
                        StoredField::Element(key),
                    ));
                    part.flow(Value::Expression(element.value.span()), value);
                }
            }
            Expr::ArrayRepeat { value: element, .. } => {
                part.packed_fields.push((
                    Value::Expression(element.span()),
                    value,
                    StoredField::Element(None),
                ));
                part.flow(Value::Expression(element.span()), value)
            }
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                if let Some(family) = self
                    .expression_types
                    .get(&object.span())
                    .and_then(CollectionFamily::from_resolved)
                {
                    for index in family.ingested_arguments(method) {
                        if let Some(argument) = args.get(*index) {
                            part.packed_fields.push((
                                Value::Expression(argument.value.span()),
                                Value::Expression(object.span()),
                                StoredField::Element(None),
                            ));
                            part.flow(
                                Value::Expression(argument.value.span()),
                                Value::Expression(object.span()),
                            );
                        }
                    }
                }
            }
            Expr::Binary {
                op: BinaryOp::Coalesce,
                left,
                right,
                ..
            } => {
                part.flow(Value::Expression(left.span()), value);
                part.flow(Value::Expression(right.span()), value);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                for (index, arm) in arms.iter().enumerate() {
                    part.flow(Value::Expression(arm.value.span()), value);
                    if let (
                        MatchPattern::EnumCase {
                            bindings: Some(bindings),
                            ..
                        },
                        Some(MatchArmSemanticInfo {
                            pattern: ResolvedMatchPattern::EnumCase { case_id, .. },
                            ..
                        }),
                    ) = (
                        &arm.pattern,
                        self.matches
                            .get(&span)
                            .and_then(|info| info.arms.get(index)),
                    ) {
                        for (field, binding) in bindings.iter().enumerate() {
                            if let Some(id) = self
                                .binding_resolution
                                .declaration_by_span
                                .get(&binding.span)
                            {
                                part.unpacked_fields.push((
                                    Value::Expression(scrutinee.span()),
                                    Value::Binding(*id),
                                    StoredField::Payload {
                                        case: *case_id,
                                        index: field,
                                    },
                                ));
                            }
                        }
                    }
                    let bindings = match &arm.pattern {
                        MatchPattern::TypeBinding { binding, .. } => std::slice::from_ref(binding),
                        _ => &[],
                    };
                    for binding in bindings {
                        if let Some(id) = self
                            .binding_resolution
                            .declaration_by_span
                            .get(&binding.span)
                        {
                            part.flow(Value::Expression(scrutinee.span()), Value::Binding(*id));
                        }
                    }
                }
            }
            Expr::When(when) if part.visited_when.insert(span) => {
                if let Some(given) = &when.given {
                    self.blocking_block(part, owner, &given.block, value, terminal_assertions);
                }
                for branch in &when.branches {
                    self.blocking_block(part, owner, &branch.block, value, terminal_assertions);
                }
                if let Some(finalizer) = &when.finally {
                    self.blocking_block(part, owner, &finalizer.block, value, terminal_assertions);
                }
            }
            Expr::FunctionCall { name, .. }
                if Builtin::from_name(name).is_some_and(Builtin::may_block) =>
            {
                part.body(owner).blocking.get_or_insert(span);
            }
            _ => {}
        }
        let arguments = match expression {
            Expr::FunctionCall { args, .. }
            | Expr::MethodCall { args, .. }
            | Expr::StaticCall { args, .. }
            | Expr::CallableCall { args, .. }
            | Expr::New { args, .. } => args.as_slice(),
            _ => &[],
        }
        .iter()
        .map(|argument| {
            (
                argument.name.as_ref().map(|name| name.text.clone()),
                Value::Expression(argument.value.span()),
            )
        })
        .collect::<Vec<_>>();
        part.connect_call(
            owner,
            span,
            &self.expression_call_targets(expression),
            &arguments,
        );
        if let Some(case_id) = self.enum_case_constructions.get(&span) {
            if let Some(case) = self
                .enums
                .values()
                .find(|definition| definition.source_type.id == case_id.declaration)
                .and_then(|definition| definition.cases.get(case_id.index))
            {
                let parameters = case
                    .payload
                    .iter()
                    .map(|field| field.name.as_str())
                    .collect::<Vec<_>>();
                let bound = crate::arg_binding::bind_arguments(
                    &parameters,
                    &vec![false; parameters.len()],
                    &arguments
                        .iter()
                        .map(|(name, _)| name.as_deref())
                        .collect::<Vec<_>>(),
                );
                for ((_, argument), field) in arguments.iter().zip(bound.arg_to_param) {
                    if let Some(field) = field {
                        part.packed_fields.push((
                            *argument,
                            value,
                            StoredField::Payload {
                                case: *case_id,
                                index: field,
                            },
                        ));
                    }
                }
            }
        }
        if let Some(calls) = self.core_operation_calls.get(&span) {
            for call in calls {
                part.connect_call(owner, span, &self.blocking_target(&call.target), &[]);
            }
        }
        if matches!(expression, Expr::New { .. }) {
            if let Some(ResolvedType::Class(class)) = self.expression_types.get(&span) {
                if let Some(class) = self.classes.get(&class.name) {
                    part.body(owner).calls.insert(class.declaration);
                }
            }
        }
        if let Some(calls) = self.property_accessor_calls.get(&span) {
            let receiver = match expression {
                Expr::PropertyAccess { object, .. } | Expr::MethodCall { object, .. } => {
                    self.expression_types.get(&object.span())
                }
                _ => None,
            };
            if let Some(accessor) = &calls.getter {
                part.connect_call(
                    owner,
                    span,
                    &self.blocking_receiver_targets(
                        accessor.declaration,
                        accessor.virtual_root.is_none()
                            || self
                                .exact_method_calls
                                .contains(&(span, accessor.declaration)),
                        receiver,
                    ),
                    &[],
                );
            }
        }
        if let Some(call) = self.callable_value_calls.get(&span) {
            if call.target_kind == CallableValueTargetKind::Property {
                if let Expr::MethodCall { object, method, .. } = expression {
                    if let Some(getter) = self
                        .property_accessor_calls
                        .get(&call.callee_span)
                        .and_then(|calls| calls.getter.as_ref())
                    {
                        part.connect_call(
                            owner,
                            call.callee_span,
                            &self.blocking_call_targets(getter.declaration, false),
                            &[],
                        );
                    } else if let Some(property) = self.blocking_property_identity(object, method) {
                        part.alias(
                            Value::Property(property),
                            Value::Expression(call.callee_span),
                        );
                    }
                }
            }
            part.calls.push(Call {
                owner,
                site: span,
                targets: Vec::new(),
                callee: Some(Value::Expression(call.callee_span)),
                arguments: arguments.clone(),
                bindings: HashMap::default(),
            });
        }
        if let Some(call) = self.list_algorithm_calls.get(&span) {
            let receiver = Value::Expression(call.receiver_span);
            let callback_arguments = if call.kind == ListAlgorithmKind::Reduce {
                let accumulator = arguments.first().map(|(_, value)| *value).unwrap_or(value);
                part.flow(value, accumulator);
                vec![(None, accumulator), (None, receiver)]
            } else {
                if call.kind == ListAlgorithmKind::Filter {
                    part.flow(receiver, value);
                }
                vec![(None, receiver)]
            };
            part.calls.push(Call {
                owner,
                site: span,
                targets: Vec::new(),
                callee: Some(Value::Expression(call.callback_span)),
                arguments: callback_arguments,
                bindings: HashMap::default(),
            });
        }
    }

    /// What `source` says, its closures included.
    fn blocking_part(
        &self,
        source: &PartSource<'_>,
        parameters: &Parameters<'_>,
        terminal_assertions: &HashSet<Span>,
    ) -> Part {
        let mut part = Part::default();
        let part = &mut part;
        let closures = match source {
            PartSource::Function(function) => {
                let names = function.params.iter().map(|parameter| &parameter.name);
                let names = parameters.of(function.span, names);
                if let crate::ast::FunctionBody::Intrinsic { implementation, .. } = function.body {
                    let body = part.body(function.span);
                    body.parameters = names;
                    body.blocking = implementation.may_block().then_some(function.span);
                    return std::mem::take(part);
                }
                let Some(block) = function.body.as_block() else {
                    return std::mem::take(part);
                };
                part.body(function.span).parameters = names;
                let closures = part.find_closures(parameters, |visit| {
                    crate::ast::visit::block(block, &mut |expr| visit(expr));
                });
                let returned = Value::Returned(function.span);
                self.blocking_block(part, function.span, block, returned, terminal_assertions);
                closures
            }
            PartSource::Initializer(property, initializer) => {
                part.body(*property);
                let closures = part.find_closures(parameters, |visit| {
                    crate::ast::visit::expr(initializer, &mut |expr| visit(expr));
                });
                part.flow(
                    Value::Expression(initializer.span()),
                    Value::Property(*property),
                );
                crate::ast::visit::expr(initializer, &mut |expr| {
                    self.blocking_expression(part, *property, expr, terminal_assertions)
                });
                closures
            }
        };
        for closure in closures {
            let returned = Value::Returned(closure.span);
            match &closure.body {
                ClosureBody::Block(block) => {
                    self.blocking_block(part, closure.span, block, returned, terminal_assertions);
                }
                ClosureBody::Expression { expression, .. } => {
                    part.flow(Value::Expression(expression.span()), returned);
                    crate::ast::visit::expr(expression, &mut |expr| {
                        self.blocking_expression(part, closure.span, expr, terminal_assertions)
                    });
                }
            }
        }
        std::mem::take(part)
    }

    fn blocking_block(
        &self,
        part: &mut Part,
        owner: Span,
        block: &Block,
        returned: Value,
        terminal_assertions: &HashSet<Span>,
    ) {
        let cfg = build_function_cfg_with_checked_effects(
            block,
            owner,
            self.given_preludes.found(),
            &self.checked_effect_sites,
            self.catch_error_types.found(),
            &self.catch_coverage,
            terminal_assertions,
        );
        for node in cfg.nodes {
            let statement = match &node.action {
                NodeAction::Statement(statement) => Some(statement),
                NodeAction::ForInitializer(ForInitializer::VarDecl(declaration)) => {
                    self.blocking_local(part, declaration);
                    crate::ast::visit::expr(&declaration.initializer, &mut |expr| {
                        self.blocking_expression(part, owner, expr, terminal_assertions)
                    });
                    None
                }
                _ => None,
            };
            if let Some(statement) = statement {
                match statement {
                    Stmt::Echo { span, .. } => {
                        part.body(owner).blocking.get_or_insert(*span);
                    }
                    Stmt::VarDecl(declaration) => self.blocking_local(part, declaration),
                    Stmt::Assignment(assignment) => {
                        self.blocking_assignment(part, owner, assignment)
                    }
                    Stmt::Increment(increment) => self.blocking_increment(part, owner, increment),
                    Stmt::Return {
                        expr: Some(expr), ..
                    } => part.flow(Value::Expression(expr.span()), returned),
                    _ => {}
                }
                crate::ast::visit::stmt(statement, &mut |expr| {
                    self.blocking_expression(part, owner, expr, terminal_assertions)
                });
            }
            match &node.action {
                NodeAction::Expression(expr)
                | NodeAction::Assume {
                    condition: expr, ..
                } => {
                    crate::ast::visit::expr(expr, &mut |expr| {
                        self.blocking_expression(part, owner, expr, terminal_assertions)
                    });
                }
                NodeAction::ForIncrement(ForIncrement::Increment(increment)) => {
                    self.blocking_increment(part, owner, increment);
                    crate::ast::visit::expr(&increment.target, &mut |expr| {
                        self.blocking_expression(part, owner, expr, terminal_assertions)
                    });
                }
                _ => {}
            }
            let assignment = match &node.action {
                NodeAction::ForInitializer(ForInitializer::Assignment(assignment)) => {
                    Some(assignment)
                }
                NodeAction::ForIncrement(ForIncrement::Assignment(assignment)) => {
                    Some(assignment.as_ref())
                }
                _ => None,
            };
            if let Some(assignment) = assignment {
                self.blocking_assignment(part, owner, assignment);
                crate::ast::visit::expr(&assignment.target, &mut |expr| {
                    self.blocking_expression(part, owner, expr, terminal_assertions)
                });
                crate::ast::visit::expr(&assignment.value, &mut |expr| {
                    self.blocking_expression(part, owner, expr, terminal_assertions)
                });
            }
        }
    }

    fn blocking_assignment(&self, part: &mut Part, owner: Span, assignment: &Assignment) {
        let source = Value::Expression(assignment.value.span());
        part.flow(source, Value::Expression(assignment.target.span()));
        if let Expr::Index {
            collection: stored,
            index,
            ..
        } = Self::ungroup_expr(&assignment.target)
        {
            let collection = Value::Expression(stored.span());
            part.packed_fields.push((
                source,
                collection,
                StoredField::Element(literal_collection_key(index)),
            ));
            part.flow(source, collection);
            let stores_key = assignment.op == crate::ast::AssignOp::Assign
                && self
                    .expression_types
                    .get(&stored.span())
                    .and_then(CollectionFamily::from_resolved)
                    == Some(CollectionFamily::Dictionary);
            if stores_key {
                let key = Value::Expression(index.span());
                part.packed_fields
                    .push((key, collection, StoredField::Element(None)));
                part.flow(key, collection);
            }
        }
        if let Some(setter) = self
            .property_accessor_calls
            .get(&assignment.target.span())
            .and_then(|calls| calls.setter.as_ref())
        {
            part.connect_call(
                owner,
                assignment.target.span(),
                &self.blocking_call_targets(setter.declaration, false),
                &[(None, source)],
            );
        }
    }

    fn blocking_increment(&self, part: &mut Part, owner: Span, increment: &IncrementStmt) {
        if let Some(setter) = self
            .property_accessor_calls
            .get(&increment.target.span())
            .and_then(|calls| calls.setter.as_ref())
        {
            part.connect_call(
                owner,
                increment.target.span(),
                &self.blocking_call_targets(setter.declaration, false),
                &[],
            );
        }
    }

    fn blocking_local(&self, part: &mut Part, declaration: &VarDecl) {
        for binding in &declaration.bindings {
            if let Some(id) = self
                .binding_resolution
                .declaration_by_span
                .get(&binding.span)
            {
                part.flow(
                    Value::Expression(declaration.initializer.span()),
                    Value::Binding(*id),
                );
            }
        }
    }
}

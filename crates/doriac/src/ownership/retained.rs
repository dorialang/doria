//! Source loans carried by iterators and byte regions, independently of carrier ownership.

use super::live::BindingSet;
use super::*;
use crate::class_layout::PropertyId;

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct SourceTypes {
    classes: HashSet<crate::types::ClassType<ResolvedType>>,
    interfaces: HashSet<crate::types::InterfaceType<ResolvedType>>,
    /// Each enum that can carry a source, and whether it is copied.
    enums: HashMap<crate::enums::EnumType, bool>,
}

impl SourceTypes {
    pub(crate) fn from_semantic_classes(
        classes: &[crate::semantics::ClassSemanticInfo],
        enums: &[crate::semantics::EnumSemanticInfo],
        contracts: &crate::semantics::contracts::ContractFacts,
    ) -> Self {
        Self::new(
            &classes
                .iter()
                .map(|class| {
                    (
                        crate::types::ClassType::new(
                            class.declaration_name.clone(),
                            class.arguments.clone(),
                        ),
                        class
                            .properties
                            .iter()
                            .any(|property| property.borrowed_source.is_some()),
                        class
                            .properties
                            .iter()
                            .map(|property| property.ty.clone())
                            .collect(),
                    )
                })
                .collect::<Vec<_>>(),
            &enums
                .iter()
                .map(|definition| {
                    (
                        definition.source_type.clone(),
                        definition.capabilities.copy,
                        definition
                            .cases
                            .iter()
                            .flat_map(|case| &case.payload)
                            .map(|field| field.ty.clone())
                            .collect(),
                    )
                })
                .collect::<Vec<_>>(),
            contracts,
        )
    }

    pub(crate) fn new(
        classes: &[(
            crate::types::ClassType<ResolvedType>,
            bool,
            Vec<ResolvedType>,
        )],
        enums: &[(crate::enums::EnumType, bool, Vec<ResolvedType>)],
        contracts: &crate::semantics::contracts::ContractFacts,
    ) -> Self {
        let mut sources = Self {
            enums: HashMap::default(),
            classes: classes
                .iter()
                .filter(|(name, borrowed, _)| {
                    *borrowed
                        || matches!(
                            name.name.as_str(),
                            crate::compiler_known_stream::READINESS_SET
                                | crate::compiler_known_stream::TRANSFER_PLAN
                                | crate::compiler_known_stream::TRANSFER_GROUP
                        )
                })
                .map(|(name, _, _)| name.clone())
                .collect(),
            interfaces: contracts
                .interface_specializations
                .iter()
                .filter(|interface| interface.valid)
                .filter(|interface| {
                    interface.requirements.iter().any(|requirement| {
                        requirement.origins.iter().any(|origin| {
                            origin.interface.name == "Iterator"
                                && origin.declaration.source
                                    == crate::compiler_known_contracts::SOURCE_ID
                        })
                    })
                })
                .map(|interface| interface.specialization.clone())
                .collect(),
        };
        loop {
            let before = sources.classes.len() + sources.interfaces.len() + sources.enums.len();
            for (ty, copy, fields) in enums {
                if fields.iter().any(|field| sources.carries(field)) {
                    sources.enums.insert(ty.clone(), *copy);
                }
            }
            for (name, _, properties) in classes {
                if properties.iter().any(|ty| sources.carries(ty)) {
                    sources.classes.insert(name.clone());
                }
            }
            for conformance in &contracts.conformances {
                if conformance.status == crate::semantics::contracts::ConformanceStatus::Checked
                    && sources.carries(&conformance.implementing_type)
                {
                    sources.interfaces.insert(conformance.interface.clone());
                }
            }
            if before == sources.classes.len() + sources.interfaces.len() + sources.enums.len() {
                break;
            }
        }
        sources
    }

    pub(crate) fn carries(&self, ty: &ResolvedType) -> bool {
        match ty {
            ResolvedType::ByteRegion(_)
            | ResolvedType::ArrayRegion(..)
            | ResolvedType::Function(_) => true,
            ResolvedType::Nullable(inner)
            | ResolvedType::TypedArray(inner)
            | ResolvedType::List(inner)
            | ResolvedType::Set(inner)
            | ResolvedType::SortedSet(inner)
            | ResolvedType::PriorityQueue(inner)
            | ResolvedType::Deque(inner) => self.carries(inner),
            ResolvedType::Dictionary(key, value) | ResolvedType::SortedDictionary(key, value) => {
                self.carries(key) || self.carries(value)
            }
            ResolvedType::Class(class) => self.classes.contains(class),
            ResolvedType::Interface(interface) => self.interfaces.contains(interface),
            ResolvedType::Enum(ty) => self.enums.contains_key(ty),
            _ => false,
        }
    }

    /// How long a value of type `ty` needs the sources it carries. Ending a
    /// region or a copied enum runs no code that could read them.
    pub(crate) fn lifetime(&self, ty: &ResolvedType) -> Option<RetainedLifetime> {
        match ty {
            ResolvedType::Nullable(inner) => self.lifetime(inner),
            ResolvedType::ByteRegion(_) | ResolvedType::ArrayRegion(..) => {
                Some(RetainedLifetime::LastUse)
            }
            ResolvedType::Enum(ty) => self.enums.get(ty).map(|copy| {
                if *copy {
                    RetainedLifetime::LastUse
                } else {
                    RetainedLifetime::Cleanup
                }
            }),
            _ => self.carries(ty).then_some(RetainedLifetime::Cleanup),
        }
    }
}

#[derive(Default)]
pub(super) struct Findings {
    diagnostics: Vec<Diagnostic>,
    constraints: Vec<writeback::Constraint>,
    closures: HashMap<ClosureId, ClosureOwnershipInfo>,
}

/// One step of settling the summaries: a body, by its index, or the join of a
/// requirement's implementations.
#[derive(Clone, Copy)]
enum Work {
    Body(usize),
    Dispatch,
}

/// Everything the check of one group of callables found.
#[derive(Default)]
struct Settled {
    findings: HashMap<(Span, Option<String>), Findings>,
    callables: HashMap<Span, RetainedCallableInfo>,
    live_bindings: HashMap<Span, HashMap<Span, BindingSet>>,
    binding_ownership: HashMap<BindingId, BindingOwnership>,
    writable_borrow_sources: HashSet<Span>,
    cleanup: cleanup::Analysis,
    /// The summaries each visit read.
    reads: Vec<(usize, HashSet<Span>)>,
}

/// What is known about the program before any body is checked. Checking a body
/// never changes it, so the checkers of different bodies share it.
#[derive(Clone, Default)]
pub(super) struct ProgramFacts {
    source_types: SourceTypes,
    requirements: HashMap<Span, Signature>,
    pub(super) implementations: HashMap<Span, Vec<Span>>,
    pub(super) analyzed_callables: HashSet<Span>,
    /// Bodyless trait members. An interface requirement is in `requirements`.
    trait_requirements: HashSet<Span>,
    /// Requirements returning one of their own generic parameters. That result
    /// comes from the call's arguments, so a region there is not the contract's.
    argument_typed_requirements: HashSet<Span>,
    pub(super) recursive_calls: HashSet<(Span, Span)>,
    /// Which declarations each callable's body, or each dispatch, selects.
    pub(super) call_graph: HashMap<Span, HashSet<Span>>,
    /// Declarations with bodies, before dispatch joins their implementations.
    pub(super) body_declarations: HashSet<Span>,
    /// What a caller knows its receiver to have, for each dispatched method.
    receiver_properties: HashMap<Span, HashSet<PropertyId>>,
    ancestors: HashMap<String, Vec<String>>,
    pub(super) pending_boundaries: HashSet<Span>,
    pub(super) properties: HashMap<(String, String), (crate::class_layout::PropertyId, bool)>,
    pub(super) pending_expressions: HashMap<Span, Expr>,
}

#[derive(Default)]
pub(super) struct Analysis {
    facts: std::sync::Arc<ProgramFacts>,
    pub callables: super::summaries::Summaries,
    pub current: Option<FunctionContext>,
    pub expression_values: HashMap<Span, RetainedValueState>,
    pub yielded_values: Vec<Option<RetainedValueState>>,
    live_bindings: super::summaries::Layered<HashMap<Span, BindingSet>>,
    pub(super) failed_storage_calls: HashMap<Span, Scopes>,
    /// What the last visit to each body found.
    pub(super) findings: HashMap<(Span, Option<String>), Findings>,
}

impl std::ops::Deref for Analysis {
    type Target = ProgramFacts;

    fn deref(&self) -> &ProgramFacts {
        &self.facts
    }
}

impl Analysis {
    /// The program's facts, to complete before a body is checked.
    pub(super) fn facts_mut(&mut self) -> &mut ProgramFacts {
        std::sync::Arc::make_mut(&mut self.facts)
    }

    /// An analysis that starts from everything settled here.
    pub(super) fn share(&self) -> Self {
        Self {
            facts: self.facts.clone(),
            callables: self.callables.share(),
            live_bindings: self.live_bindings.share(),
            ..Self::default()
        }
    }
}

/// The groups of nodes that reach each other, callees before callers. The
/// order follows source positions, so a table's own order never shows.
pub(super) fn strongly_connected(graph: &HashMap<Span, HashSet<Span>>) -> Vec<HashSet<Span>> {
    #[derive(Clone, Copy)]
    struct Node {
        index: usize,
        low: usize,
        open: bool,
    }
    let mut nodes = HashMap::<Span, Node>::default();
    let mut open = Vec::new();
    let mut components = Vec::new();
    let mut roots = graph.keys().copied().collect::<Vec<_>>();
    roots.sort_unstable();
    for root in roots {
        if nodes.contains_key(&root) {
            continue;
        }
        let mut path: Vec<(Span, Vec<Span>)> = Vec::new();
        let mut enter = Some(root);
        loop {
            if let Some(span) = enter.take() {
                let index = nodes.len();
                nodes.insert(
                    span,
                    Node {
                        index,
                        low: index,
                        open: true,
                    },
                );
                open.push(span);
                let mut callees = graph
                    .get(&span)
                    .into_iter()
                    .flatten()
                    .copied()
                    .collect::<Vec<_>>();
                callees.sort_unstable();
                path.push((span, callees));
            }
            let Some((span, callees)) = path.last_mut() else {
                break;
            };
            let span = *span;
            if let Some(callee) = callees.pop() {
                match nodes.get(&callee).copied() {
                    None => enter = Some(callee),
                    Some(node) if node.open => {
                        let low = nodes[&span].low.min(node.index);
                        nodes.get_mut(&span).expect("entered node").low = low;
                    }
                    Some(_) => {}
                }
                continue;
            }
            path.pop();
            let node = nodes[&span];
            if let Some((parent, _)) = path.last() {
                let parent = nodes.get_mut(parent).expect("entered node");
                parent.low = parent.low.min(node.low);
            }
            if node.low == node.index {
                let mut component = HashSet::default();
                while let Some(member) = open.pop() {
                    nodes.get_mut(&member).expect("entered node").open = false;
                    component.insert(member);
                    if member == span {
                        break;
                    }
                }
                components.push(component);
            }
        }
    }
    components
}

#[cfg(test)]
mod enum_source_tests {
    use super::*;
    use crate::enums::{EnumId, EnumType};

    #[test]
    fn retained_enum_payloads_follow_exact_applications_and_nested_storage() {
        let application = |argument| EnumType::with_arguments(EnumId(0), "Packet", vec![argument]);
        let region = ResolvedType::ByteRegion(crate::types::ByteRegionKind::Readonly);
        let carrying = application(region.clone());
        let plain = application(ResolvedType::Bool);
        let outer = EnumType::new(EnumId(1), "Outer");
        let class = crate::types::ClassType::new("Holder", vec![]);
        let sources = SourceTypes::new(
            &[(
                class.clone(),
                false,
                vec![ResolvedType::Enum(carrying.clone())],
            )],
            &[
                (outer.clone(), false, vec![ResolvedType::Class(class)]),
                (plain.clone(), true, vec![ResolvedType::Bool]),
                (carrying.clone(), true, vec![region]),
            ],
            &Default::default(),
        );
        assert_eq!(
            sources.lifetime(&ResolvedType::Enum(outer)),
            Some(RetainedLifetime::Cleanup)
        );
        assert_eq!(
            sources.lifetime(&ResolvedType::Nullable(Box::new(ResolvedType::Enum(
                carrying.clone()
            )))),
            Some(RetainedLifetime::LastUse)
        );
        assert!(sources.carries(&ResolvedType::Enum(carrying)));
        assert!(!sources.carries(&ResolvedType::Enum(plain)));
    }
}

pub(super) struct FunctionContext {
    pub(super) declaration: Span,
    pub(super) parameters: Vec<(Option<BindingId>, bool)>,
    constructor: bool,
    pub(super) closure: bool,
    pub(super) owns_receiver: bool,
    pub(super) returned_selectors: Vec<owned_storage::Selector>,
    pub(super) returned_storage: Option<owned_storage::ReturnedStorage>,
    return_borrow: Option<crate::types::FunctionReturnBorrow>,
}

impl Analysis {
    pub(super) fn seed_callables(
        &mut self,
        summaries: &HashMap<Span, RetainedCallableInfo>,
        composition: &crate::trait_composition::CompositionPlan,
    ) {
        self.callables.extend(summaries.clone());
        // Opaque contract summaries do not establish that a body was analyzed.
        self.facts_mut().analyzed_callables.extend(
            composition
                .callable_templates
                .keys()
                .filter(|declaration| summaries.contains_key(declaration))
                .copied(),
        );
    }

    /// A loan reached through a retained `borrow` field depends on the
    /// receiver's caller source; only the stored owning prefix names a path.
    pub(super) fn owning_prefix(
        &self,
        fields: &[crate::class_layout::PropertyId],
    ) -> Vec<crate::class_layout::PropertyId> {
        fields
            .iter()
            .take_while(|field| {
                !crate::compiler_known_stream::is_child_pipe_place(**field)
                    && !self
                        .properties
                        .values()
                        .any(|(id, borrowed)| id == *field && *borrowed)
            })
            .copied()
            .collect()
    }

    /// A generic template with no concrete instance is still checked; without
    /// field identities every field of `$this` would overlap every other.
    /// Declaration-scoped identities keep its stored paths disjoint. They name
    /// places only, never storage, and no instance shares their class id.
    pub(super) fn add_template_fields(
        &mut self,
        declarations: &HashMap<(String, String), super::PropertyInfo>,
    ) {
        let mut missing = declarations
            .iter()
            .filter(|(key, _)| !self.properties.contains_key(*key))
            .collect::<Vec<_>>();
        missing.sort_by(|left, right| left.0.cmp(right.0));
        let mut classes = HashMap::<&str, crate::class_layout::ClassId>::default();
        let mut indices = HashMap::<&str, usize>::default();
        for ((class, property), info) in missing {
            let next = usize::MAX - classes.len();
            let id = *classes
                .entry(class.as_str())
                .or_insert(crate::class_layout::ClassId(next));
            let index = indices.entry(class.as_str()).or_insert(0);
            self.facts_mut().properties.insert(
                (class.clone(), property.clone()),
                (
                    crate::class_layout::PropertyId {
                        class: id,
                        index: *index,
                    },
                    info.borrowed_source.is_some(),
                ),
            );
            *index += 1;
        }
    }

    pub fn new(
        classes: &[crate::semantics::ClassSemanticInfo],
        contracts: &crate::semantics::contracts::ContractFacts,
        move_enums: &super::MoveEnums,
        source_types: &SourceTypes,
    ) -> Self {
        let mut callables = super::summaries::Summaries::default();
        let mut facts = ProgramFacts {
            source_types: source_types.clone(),
            ancestors: classes
                .iter()
                .map(|class| {
                    (
                        class.declaration_name.clone(),
                        class
                            .ancestors
                            .iter()
                            .map(|ancestor| ancestor.name.clone())
                            .collect(),
                    )
                })
                .collect(),
            properties: classes
                .iter()
                .flat_map(|class| {
                    class.properties.iter().map(|property| {
                        (
                            (class.declaration_name.clone(), property.name.clone()),
                            (property.id, property.borrowed_source.is_some()),
                        )
                    })
                })
                .collect(),
            ..ProgramFacts::default()
        };
        for interface in contracts
            .interface_specializations
            .iter()
            .filter(|interface| interface.valid)
        {
            for requirement in &interface.requirements {
                for origin in &requirement.origins {
                    if origin.declaration.source == crate::compiler_known_stream::SOURCE_ID
                        && crate::compiler_known_stream::is_pending_phase(
                            &origin.interface.name,
                            &requirement.name,
                        )
                        && matches!(requirement.name.as_str(), "prepareRead" | "prepareWrite")
                    {
                        facts.pending_boundaries.insert(origin.declaration);
                    }
                    let signature = Signature {
                        declaration: Some(origin.declaration),
                        params: requirement
                            .signature
                            .parameters
                            .iter()
                            .map(|parameter| Parameter {
                                name: parameter.name.clone(),
                                move_type: resolved_type_is_move_type(
                                    &parameter.r#type,
                                    move_enums,
                                ) || resolved_type_requires_conservative_move(
                                    &parameter.r#type,
                                ),
                                class_type: matches!(parameter.r#type, ResolvedType::Class(_)),
                                generic: resolved_type_requires_conservative_move(
                                    &parameter.r#type,
                                ),
                                take: parameter.take,
                                writable: parameter.writable,
                                lends: parameter.writable,
                                borrow: false,
                            })
                            .collect(),
                        returns_move_type: resolved_type_is_move_type(
                            &requirement.signature.return_type,
                            move_enums,
                        ) && requirement
                            .return_borrow
                            .is_none_or(|borrow| borrow.kind == ReturnBorrowKind::Retained),
                        // A region contract follows the type of each call:
                        // see `specialize_requirement_return`.
                        return_borrow: requirement.return_borrow.filter(|_| {
                            crate::types::ByteRegionKind::from_resolved(
                                &requirement.signature.return_type,
                            )
                            .is_none()
                        }),
                        receiver: Some(if requirement.receiver_mode.is_consuming() {
                            UseMode::Give
                        } else if requirement.receiver_mode.is_writable() {
                            UseMode::Write
                        } else {
                            UseMode::Read
                        }),
                        ..Signature::default()
                    };
                    facts
                        .requirements
                        .entry(origin.declaration)
                        .or_insert(signature);
                    if requirement.signature.generic_parameter_count > 0
                        && crate::types::resolved_type_is_symbolic(
                            &requirement.signature.return_type,
                        )
                    {
                        facts.argument_typed_requirements.insert(origin.declaration);
                    }
                    if requirement.name == "iterator"
                        && requirement.origins.iter().any(|origin| {
                            origin.declaration.source == crate::compiler_known_contracts::SOURCE_ID
                                && origin.interface.name == "Iterable"
                        })
                    {
                        callables.set(
                            origin.declaration,
                            Some(RetainedCallableInfo {
                                returns: vec![RetainedSource {
                                    source: BorrowSource::Receiver,
                                    inherited: false,
                                    writable: false,
                                    lifetime: RetainedLifetime::Cleanup,
                                    owned_path: Vec::new(),
                                }],
                                ..RetainedCallableInfo::default()
                            }),
                        );
                    }
                }
            }
        }
        for conformance in &contracts.conformances {
            if conformance.status != crate::semantics::contracts::ConformanceStatus::Checked {
                continue;
            }
            for implementation in &conformance.implementations {
                let Some(declaration) = implementation.implementation else {
                    continue;
                };
                for origin in &implementation.requirement_origins {
                    if facts.pending_boundaries.contains(&origin.declaration) {
                        facts.pending_boundaries.insert(declaration);
                    }
                    let implementations =
                        facts.implementations.entry(origin.declaration).or_default();
                    if !implementations.contains(&declaration) {
                        implementations.push(declaration);
                    }
                }
            }
        }
        Self {
            facts: std::sync::Arc::new(facts),
            callables,
            ..Self::default()
        }
    }

    pub fn enter_function(
        &mut self,
        function: &ast::FunctionDecl,
        bindings: &BindingResolution,
    ) -> Option<FunctionContext> {
        if function.name == "__construct" {
            for (index, parameter) in function.params.iter().enumerate().filter(|(_, parameter)| {
                parameter.constructor_role.is_promoted() && parameter.borrow_span.is_some()
            }) {
                let source = RetainedSource {
                    source: BorrowSource::Parameter(index),
                    inherited: false,
                    writable: parameter.writable,
                    lifetime: RetainedLifetime::Cleanup,
                    owned_path: Vec::new(),
                };
                let info = self.callables.update(function.span);
                append_sources(&mut info.constructs, [source]);
            }
        }
        self.current.replace(FunctionContext {
            declaration: function.span,
            parameters: function
                .params
                .iter()
                .map(|parameter| {
                    (
                        bindings.declaration_by_span.get(&parameter.span).copied(),
                        parameter.take,
                    )
                })
                .collect(),
            constructor: function.name == "__construct",
            closure: false,
            owns_receiver: function.consuming_this,
            returned_selectors: Vec::new(),
            returned_storage: None,
            return_borrow: None,
        })
    }

    pub fn enter_closure(
        &mut self,
        closure: &ast::ClosureExpression,
        bindings: &BindingResolution,
        return_borrow: Option<crate::types::FunctionReturnBorrow>,
    ) -> Option<FunctionContext> {
        self.current.replace(FunctionContext {
            declaration: closure.span,
            parameters: closure
                .parameters
                .iter()
                .map(|parameter| {
                    (
                        bindings
                            .declaration_by_span
                            .get(&parameter.name_span)
                            .copied(),
                        parameter.take,
                    )
                })
                .collect(),
            constructor: false,
            closure: true,
            owns_receiver: false,
            returned_selectors: Vec::new(),
            returned_storage: None,
            return_borrow,
        })
    }

    pub fn leave_callable(&mut self, previous: Option<FunctionContext>) {
        if let Some(current) = std::mem::replace(&mut self.current, previous) {
            // Reanalysis replaces early unknowns without changing recursive call inputs mid-body.
            let info = self.callables.update(current.declaration);
            info.returned_selectors = current.returned_selectors;
            info.returned_storage = current.returned_storage;
        }
    }

    pub(super) fn carries_source(&self, ty: &ResolvedType) -> bool {
        self.source_types.carries(ty)
    }

    pub(super) fn source_lifetime(&self, ty: &ResolvedType) -> Option<RetainedLifetime> {
        self.source_types.lifetime(ty)
    }
}

impl Checker<'_> {
    pub(super) fn prepare_retained_liveness(&mut self, body: &ast::Block, declaration: Span) {
        if self.retained.live_bindings.get(&declaration).is_some() {
            return;
        }
        let graph = crate::control_flow::build_function_cfg_with_checked_effects(
            body,
            declaration,
            self.given_preludes,
            self.checked_effect_sites,
            self.catch_error_types,
            self.catch_coverage,
            &HashSet::default(),
        );
        let actions = graph
            .nodes
            .iter()
            .map(|node| {
                use crate::control_flow::NodeAction;
                let mut uses = Vec::new();
                let mut definitions = Vec::new();
                let mut excluded = Vec::<Span>::new();
                let assignment = match &node.action {
                    NodeAction::Statement(Stmt::Assignment(assignment))
                    | NodeAction::ForInitializer(ast::ForInitializer::Assignment(assignment)) => {
                        Some(assignment)
                    }
                    NodeAction::ForIncrement(ast::ForIncrement::Assignment(assignment)) => {
                        Some(assignment.as_ref())
                    }
                    _ => None,
                };
                if let Some(assignment) =
                    assignment.filter(|assignment| assignment.op == AssignOp::Assign)
                {
                    if let Expr::Variable { span, .. } = ungroup_expr(&assignment.target) {
                        let binding = self.binding_resolution.uses_by_span.get(span).copied();
                        definitions.extend(binding);
                        // Replacement acquires its RHS before releasing the
                        // previous value. Its existing loans therefore remain
                        // live at entry even though the committed assignment
                        // kills that value's identity for successor liveness.
                        uses.extend(binding);
                        excluded.push(*span);
                    }
                }
                if let NodeAction::Statement(Stmt::VarDecl(declaration))
                | NodeAction::ForInitializer(ast::ForInitializer::VarDecl(declaration)) =
                    &node.action
                {
                    definitions.extend(declaration.bindings.iter().filter_map(|binding| {
                        self.binding_resolution
                            .declaration_by_span
                            .get(&binding.span)
                            .copied()
                    }));
                }
                let mut visit = |expr: &Expr| {
                    if excluded.iter().any(|span| span.contains(expr.span())) {
                        return;
                    }
                    match expr {
                        Expr::Closure(closure) => {
                            if let Some(info) =
                                self.closures.get(&ClosureId::from_span(closure.span))
                            {
                                uses.extend(
                                    info.captures
                                        .iter()
                                        .map(|capture| capture.source_binding_id),
                                );
                            }
                            // Only acquisition runs here. The body has its own CFG.
                            excluded.push(closure.span);
                        }
                        Expr::When(when) => {
                            // The shared CFG already projects its branches and
                            // finalizers before the enclosing action commits.
                            excluded.push(when.span);
                        }
                        Expr::Variable { span, .. } | Expr::This { span } => {
                            uses.extend(self.binding_resolution.uses_by_span.get(span).copied());
                        }
                        _ => {}
                    }
                };
                match &node.action {
                    NodeAction::Statement(statement) => ast::visit::stmt(statement, &mut visit),
                    NodeAction::Expression(expr) => ast::visit::expr(expr, &mut visit),
                    NodeAction::ForInitializer(ast::ForInitializer::VarDecl(declaration)) => {
                        ast::visit::expr(&declaration.initializer, &mut visit);
                    }
                    NodeAction::ForInitializer(ast::ForInitializer::Assignment(assignment)) => {
                        ast::visit::expr(&assignment.target, &mut visit);
                        ast::visit::expr(&assignment.value, &mut visit);
                    }
                    NodeAction::ForIncrement(ast::ForIncrement::Assignment(assignment)) => {
                        ast::visit::expr(&assignment.target, &mut visit);
                        ast::visit::expr(&assignment.value, &mut visit);
                    }
                    NodeAction::ForIncrement(ast::ForIncrement::Increment(increment)) => {
                        ast::visit::expr(&increment.target, &mut visit);
                    }
                    // An assumption refines an already evaluated value.
                    NodeAction::None | NodeAction::Assume { .. } => {}
                }
                (uses, definitions)
            })
            .collect::<Vec<_>>();
        let mut live = vec![BindingSet::default(); actions.len()];
        loop {
            let mut changed = false;
            for node in graph.nodes.iter().rev() {
                let (uses, definitions) = &actions[node.id.0];
                let mut incoming = BindingSet::default();
                for successor in &node.successors {
                    incoming.add_all(&live[successor.0]);
                }
                for definition in definitions {
                    incoming.remove(*definition);
                }
                incoming.extend(uses.iter().copied());
                // What is live at a node only grows.
                if incoming.len() != live[node.id.0].len() {
                    live[node.id.0] = incoming;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut sites = HashMap::<Span, BindingSet>::default();
        for node in &graph.nodes {
            // Finalizers can appear along several edges. Releasing a loan at
            // their shared source site requires it to be dead on every edge.
            let site = sites.entry(node.span).or_default();
            for entry in &node.evaluation_entries {
                site.add_all(&live[entry.0]);
            }
        }
        self.retained.live_bindings.insert(declaration, sites);
    }

    pub(super) fn retained_live_bindings(&self, site: Span) -> Option<BindingSet> {
        let current = self.retained.current.as_ref()?;
        let mut live = self
            .retained
            .live_bindings
            .get(&current.declaration)?
            .get(&site)?
            .clone();
        // A borrowed input still belongs to the caller after this body returns.
        // Local last use cannot erase effects stored in that external owner.
        live.extend(
            current
                .parameters
                .iter()
                .filter(|(_, take)| !take)
                .filter_map(|(id, _)| *id),
        );
        Some(live)
    }

    pub(super) fn infer_retained_callables(&mut self, program: &ast::Program) {
        let callables = program_callables(program);
        self.index_pending_expressions(&callables);
        for (function, _) in &callables {
            self.seed_pending_file_selection(function);
            if matches!(function.body, ast::FunctionBody::Requirement { .. }) {
                self.retained
                    .facts_mut()
                    .trait_requirements
                    .insert(function.span);
            }
            if let ast::FunctionBody::Intrinsic { implementation, .. } = function.body {
                append_sources(
                    &mut self.retained.callables.update(function.span).returns,
                    implementation.retained_sources(),
                );
            }
        }
        for item in &program.items {
            if let Item::Interface(interface) = item {
                for requirement in &interface.requirements {
                    self.seed_pending_requirement_selection(requirement);
                }
            }
        }
        // Known bodies begin at the bottom of the source-summary lattice.
        // An opaque declaration's lifetime bound is not evidence that one of
        // those bodies actually creates such a dependency. Nor is a seeded
        // summary: it was computed by another pass under that pass's class
        // identities (the source pass numbers one template per generic class,
        // execution numbers each concrete instance), so joining it into a body
        // analyzed here would retain paths through unrelated classes.
        for (function, _) in &callables {
            if function.body.as_block().is_some() {
                self.retained.callables.remove(&function.span);
                self.retained
                    .facts_mut()
                    .analyzed_callables
                    .insert(function.span);
            }
        }
        for item in &program.items {
            let Item::Class(class) = item else { continue };
            for member in &class.members {
                let ClassMember::Method(method) = member else {
                    continue;
                };
                if !method.is_override {
                    continue;
                }
                let facts = self.retained.facts_mut();
                for ancestor in facts.ancestors.get(&class.name).into_iter().flatten() {
                    if let Some(base) = self
                        .methods
                        .get(&(ancestor.clone(), method.name.clone()))
                        .and_then(|signature| signature.declaration)
                    {
                        let implementations = facts.implementations.entry(base).or_default();
                        if !implementations.contains(&method.span) {
                            implementations.push(method.span);
                        }
                    }
                }
            }
        }
        for closure in self.closures.values() {
            let span = closure.closure_id.span();
            self.retained.callables.remove(&span);
            self.retained.facts_mut().analyzed_callables.insert(span);
        }
        // Known callback dispatch uses the same joined body summaries as
        // virtual method dispatch, including definite removals and returned storage.
        for (&site, targets) in self.callback_capture_targets {
            let implementations = self
                .retained
                .facts_mut()
                .implementations
                .entry(site)
                .or_default();
            for target in targets {
                if !implementations.contains(&target.declaration) {
                    implementations.push(target.declaration);
                }
            }
        }
        let body_declarations = self.retained.analyzed_callables.clone();
        let facts = self.retained.facts_mut();
        for (requirement, implementations) in &facts.implementations {
            if !implementations.is_empty()
                && implementations
                    .iter()
                    .all(|implementation| facts.analyzed_callables.contains(implementation))
            {
                facts.analyzed_callables.insert(*requirement);
            }
        }
        // A requirement's implementations can include classes a receiver is
        // not, so a call can only name what its own receiver has: the called
        // class's properties, and none behind an interface.
        let mut known = HashMap::<Span, HashSet<PropertyId>>::default();
        for requirement in self.retained.implementations.keys() {
            if self.retained.requirements.contains_key(requirement) {
                known.insert(*requirement, HashSet::default());
            }
        }
        for (function, receiver) in &callables {
            let Some(receiver) = receiver else { continue };
            if self.retained.implementations.contains_key(&function.span) {
                known.entry(function.span).or_insert_with(|| {
                    self.retained
                        .properties
                        .iter()
                        .filter(|((class, _), _)| class == receiver)
                        .map(|(_, (property, _))| *property)
                        .collect()
                });
            }
        }
        self.retained.facts_mut().receiver_properties = known;
        self.index_recursive_retained_calls(&callables);
        self.retained.facts_mut().body_declarations = body_declarations;
        let requirements = self
            .retained
            .implementations
            .keys()
            .copied()
            .collect::<Vec<_>>();
        self.converge_retained_callables(&callables, &requirements);
    }

    /// Analyzes `callables`, and joins the dispatch of `requirements`, until no
    /// summary changes. Callees come first, and only the readers of a changed
    /// summary are visited again, so a program without recursion settles after
    /// one visit to each body. Cyclic projected calls widen to their input
    /// subtree; finite paths stay exact.
    /// Settles the summaries of `callables` and `requirements`, callees first.
    /// Groups of declarations that call each other settle together, and groups
    /// that need nothing from each other settle at the same time.
    pub(super) fn converge_retained_callables(
        &mut self,
        callables: &[(std::borrow::Cow<'_, ast::FunctionDecl>, Option<&str>)],
        requirements: &[Span],
    ) {
        let mut work = callables
            .iter()
            .enumerate()
            .filter(|(_, (function, _))| function.body.as_block().is_some())
            .map(|(index, (function, _))| (function.span, Work::Body(index)))
            .chain(
                requirements
                    .iter()
                    .map(|requirement| (*requirement, Work::Dispatch)),
            )
            .collect::<Vec<_>>();
        let visited = work.iter().map(|(span, _)| *span).collect::<HashSet<_>>();
        let calls = visited
            .iter()
            .map(|caller| {
                let callees = self.retained.call_graph.get(caller).into_iter().flatten();
                let callees = callees.filter(|callee| visited.contains(callee));
                (*caller, callees.copied().collect())
            })
            .collect::<HashMap<Span, HashSet<Span>>>();
        // A group's level is above the level of every group it calls.
        let mut groups = HashMap::default();
        for (group, component) in strongly_connected(&calls).into_iter().enumerate() {
            let level = component
                .iter()
                .flat_map(|caller| &calls[caller])
                .filter_map(|callee| groups.get(callee))
                .map(|(level, _): &(usize, usize)| level + 1)
                .max()
                .unwrap_or(0);
            for declaration in component {
                groups.insert(declaration, (level, group));
            }
        }
        work.sort_by_key(|(declaration, work)| {
            (
                groups.get(declaration).copied(),
                *declaration,
                matches!(work, Work::Dispatch),
            )
        });
        let group_of = |position: usize| groups.get(&work[position].0).copied();
        let mut readers = HashMap::<Span, HashSet<usize>>::default();
        let mut pending = (0..work.len()).collect::<std::collections::BTreeSet<_>>();
        while let Some(first) = pending.first().copied() {
            let level = group_of(first).map(|(level, _)| level);
            let mut ready = Vec::<Vec<usize>>::new();
            while let Some(position) = pending.first().copied() {
                let group = group_of(position);
                if group.map(|(level, _)| level) != level {
                    break;
                }
                pending.pop_first();
                match ready.last_mut() {
                    Some(positions) if group_of(positions[0]) == group => positions.push(position),
                    _ => ready.push(vec![position]),
                }
            }
            let settled = self.settle_groups(&ready, &work, callables);
            // A group that read what another one changed at the same time saw
            // the earlier value, so it is checked again.
            let mut changes = Vec::new();
            for (positions, mut group) in ready.into_iter().zip(settled) {
                for (position, reads) in std::mem::take(&mut group.reads) {
                    for declaration in reads {
                        readers.entry(declaration).or_default().insert(position);
                    }
                }
                changes.push((positions, self.join(group)));
            }
            for (settled, changes) in changes {
                for declaration in changes {
                    let readers = readers.get(&declaration).into_iter().flatten();
                    pending.extend(readers.filter(|reader| !settled.contains(reader)));
                }
            }
        }
    }

    /// One checker for each worker. They read what is settled here.
    fn checkers(&mut self, workers: usize) -> Vec<Self> {
        self.retained.callables.settle();
        self.retained.live_bindings.settled();
        (0..workers).map(|_| self.share()).collect()
    }

    /// Settles each group from what is settled here, in the order given.
    fn settle_groups(
        &mut self,
        groups: &[Vec<usize>],
        work: &[(Span, Work)],
        callables: &[(std::borrow::Cow<'_, ast::FunctionDecl>, Option<&str>)],
    ) -> Vec<Settled> {
        let bodies = groups.iter().map(Vec::len).sum::<usize>();
        let workers = crate::parallel::body_workers(bodies).min(groups.len());
        let mut checkers = self.checkers(workers);
        crate::parallel::map_with(&mut checkers, groups.len(), |checker, group| {
            checker.settle_group(&groups[group], work, callables)
        })
    }

    fn settle_group(
        &mut self,
        positions: &[usize],
        work: &[(Span, Work)],
        callables: &[(std::borrow::Cow<'_, ast::FunctionDecl>, Option<&str>)],
    ) -> Settled {
        let mut settled = Settled::default();
        let mut readers = HashMap::<Span, HashSet<usize>>::default();
        let mut pending = positions
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        while let Some(position) = pending.pop_first() {
            self.retained.callables.begin();
            match work[position] {
                (_, Work::Body(index)) => {
                    let (function, receiver) = &callables[index];
                    self.check_function(function, *receiver);
                    // A body's last visit read only settled summaries, so it
                    // is the body's checked result.
                    let findings = Findings {
                        diagnostics: std::mem::take(&mut self.diagnostics),
                        constraints: std::mem::take(&mut self.writeback.constraints),
                        closures: std::mem::take(&mut self.closure_ownership),
                    };
                    settled
                        .findings
                        .insert((function.span, receiver.map(str::to_owned)), findings);
                    self.analyzed_closures.clear();
                    self.prepared_closure_evaluations.clear();
                    self.closure_values.clear();
                    self.retained.expression_values.clear();
                    self.retained.failed_storage_calls.clear();
                }
                (requirement, Work::Dispatch) => self.join_dispatch(requirement),
            }
            let reads = self.retained.callables.take_reads();
            for declaration in &reads {
                readers.entry(*declaration).or_default().insert(position);
            }
            settled.reads.push((position, reads));
            for declaration in self.retained.callables.take_changes() {
                pending.extend(readers.get(&declaration).into_iter().flatten());
            }
        }
        settled.callables = self.retained.callables.take_found();
        settled.live_bindings = self.retained.live_bindings.take_found();
        settled.binding_ownership = std::mem::take(&mut self.binding_ownership);
        settled.writable_borrow_sources = std::mem::take(&mut self.writable_borrow_sources);
        settled.cleanup = std::mem::take(&mut self.cleanup_analysis);
        self.conditional_borrow_sources.clear();
        settled
    }

    /// Settles what a group found, and returns the summaries that changed.
    fn join(&mut self, group: Settled) -> Vec<Span> {
        self.retained.findings.extend(group.findings);
        self.retained
            .live_bindings
            .settled()
            .extend(group.live_bindings);
        self.binding_ownership.extend(group.binding_ownership);
        self.writable_borrow_sources
            .extend(group.writable_borrow_sources);
        self.cleanup_analysis.join(group.cleanup);
        self.retained.callables.join(group.callables)
    }

    /// Publishes a body's settled findings, in the caller's order.
    pub(super) fn publish_function(
        &mut self,
        function: &ast::FunctionDecl,
        receiver: Option<&str>,
    ) {
        let key = (function.span, receiver.map(str::to_owned));
        match self.retained.findings.remove(&key) {
            Some(findings) => {
                self.diagnostics.extend(findings.diagnostics);
                self.writeback.constraints.extend(findings.constraints);
                self.closure_ownership.extend(findings.closures);
            }
            None => self.check_function(function, receiver),
        }
    }

    /// A call through a checked requirement can select any of its
    /// implementations. Keep their source dependencies at that boundary,
    /// in the requirement's dispatch join. The requirement's own entry
    /// stays its body: an open method's body and MIR plan retain only
    /// what that body returns, never an override's properties.
    fn join_dispatch(&mut self, requirement: Span) {
        let implementations = &self.retained.implementations[&requirement];
        let candidates = implementations
            .iter()
            .chain(
                self.retained
                    .body_declarations
                    .contains(&requirement)
                    .then_some(&requirement),
            )
            .filter_map(|implementation| self.retained.callables.get(implementation).cloned())
            .collect::<Vec<_>>();
        let mut summary = RetainedCallableInfo {
            dispatch: None,
            ..self
                .retained
                .callables
                .get(&requirement)
                .cloned()
                .unwrap_or_default()
        };
        summary.returned_storage = None;
        summary.removals = candidates
            .first()
            .map(|s| s.removals.clone())
            .unwrap_or_default();
        summary.exceptional_removals = candidates
            .first()
            .map(|s| s.exceptional_removals.clone())
            .unwrap_or_default();
        for candidate in candidates {
            writeback::append(&mut summary.writeback.returns, &candidate.writeback.returns);
            writeback::append(&mut summary.writeback.writes, &candidate.writeback.writes);
            writeback::append(
                &mut summary.writeback.invocations,
                &candidate.writeback.invocations,
            );
            summary
                .removals
                .retain(|selection| candidate.removals.contains(selection));
            summary
                .exceptional_removals
                .retain(|selection| candidate.exceptional_removals.contains(selection));
            let mut storage =
                candidate
                    .returned_storage
                    .unwrap_or_else(|| owned_storage::ReturnedStorage {
                        direct: candidate.returns.clone(),
                        ..Default::default()
                    });
            let mut returns = candidate.returns;
            if let Some(known) = self.retained.receiver_properties.get(&requirement) {
                name_receiver(&mut returns, known);
                storage.name_receiver(known);
            }
            summary
                .returned_storage
                .get_or_insert_with(Default::default)
                .merge(storage);
            append_sources(&mut summary.returns, returns);
            owned_storage::append_stores(&mut summary.stored_sources, candidate.stored_sources);
            owned_storage::append_stores(
                &mut summary.exceptional_stored_sources,
                candidate.exceptional_stored_sources,
            );
            pending::append_selections(
                &mut summary.pending_selections,
                candidate.pending_selections,
            );
            for source in candidate.requires_independent {
                if !summary.requires_independent.contains(&source) {
                    summary.requires_independent.push(source);
                }
            }
            for source in candidate.payload_inputs {
                if !summary.payload_inputs.contains(&source) {
                    summary.payload_inputs.push(source);
                }
            }
        }
        self.retained.callables.update(requirement).dispatch = Some(Box::new(summary));
    }

    fn index_recursive_retained_calls(
        &mut self,
        callables: &[(std::borrow::Cow<'_, ast::FunctionDecl>, Option<&str>)],
    ) {
        let mut graph = HashMap::<Span, HashSet<Span>>::default();
        let workers = crate::parallel::body_workers(callables.len());
        let mut checkers = self.checkers(workers);
        let called = crate::parallel::map_with(&mut checkers, callables.len(), |checker, index| {
            let (function, _) = &callables[index];
            let body = function.body.as_block()?;
            Some((function.span, checker.retained_callees(body)))
        });
        for (caller, callees) in called.into_iter().flatten() {
            graph.entry(caller).or_default().extend(callees);
        }
        drop(checkers);
        for (effective, template) in &self.composition.callable_templates {
            graph
                .entry(*effective)
                .or_default()
                .insert(template.declaration);
        }
        for (requirement, implementations) in &self.retained.implementations {
            graph
                .entry(*requirement)
                .or_default()
                .extend(implementations);
        }
        for component in strongly_connected(&graph) {
            for caller in &component {
                for callee in graph.get(caller).into_iter().flatten() {
                    if component.contains(callee) {
                        self.retained
                            .facts_mut()
                            .recursive_calls
                            .insert((*caller, *callee));
                    }
                }
            }
        }
        self.retained.facts_mut().call_graph = graph;
    }

    /// The declarations `body` calls.
    pub(super) fn retained_callees(&self, body: &ast::Block) -> HashSet<Span> {
        let scopes = Scopes::default();
        let mut callees = HashSet::default();
        ast::visit::block(body, &mut |expr| {
            if let Some(declaration) = self
                .retained_call(expr, &scopes)
                .and_then(|(signature, _, _)| signature.declaration)
            {
                callees.insert(declaration);
            }
        });
        callees
    }

    pub(super) fn extend_retained_place(
        &self,
        place: &mut BorrowPlace,
        fields: &[crate::class_layout::PropertyId],
        signature: &Signature,
    ) {
        let recursive = self.retained.current.as_ref().is_some_and(|current| {
            signature.declaration.is_some_and(|callee| {
                self.retained
                    .recursive_calls
                    .contains(&(current.declaration, callee))
            })
        });
        if recursive && !place.fields.is_empty() && !fields.is_empty() {
            place.projectable = false;
        } else {
            place.extend(fields);
        }
    }

    pub(super) fn parameter_retained_value(
        &self,
        id: Option<BindingId>,
    ) -> Option<RetainedValueState> {
        let selector = self.parameter_storage_selector(id);
        let id = id?;
        let declaration = self.binding_resolution.declarations_by_id.get(&id)?;
        let ty = declaration.source_type.as_ref()?;
        // Symbolic input contents may carry loans, independently of whether
        // the callable returns ownership or borrows the input's own storage.
        let symbolic_owner = crate::types::resolved_type_is_symbolic(ty)
            && self.retained.current.as_ref().is_some_and(|current| {
                current
                    .parameters
                    .iter()
                    .any(|(parameter, take)| *parameter == Some(id) && *take)
            });
        let carries_source = self.retained.carries_source(ty)
            || symbolic_owner
            || matches!(ty, ResolvedType::TypeParameter(name)
            if self.current_type_params.iter().any(|parameter| parameter.name == *name && parameter.constraints.iter()
                .any(|constraint| self.retained.source_types.interfaces.iter().any(|interface| interface.name == constraint.name))));
        let value = carries_source.then(|| {
            let mut value = iterator_value(vec![RetainedLoan {
                root: BorrowRoot::Binding(id),
                root_key: format!("retained-parameter:{}", id.0).into(),
                access: if crate::types::ByteRegionKind::from_resolved(ty)
                    .is_some_and(crate::types::ByteRegionKind::is_writable)
                {
                    BorrowAccess::Writable
                } else {
                    BorrowAccess::Readonly
                },
                capture_span: declaration.span.unwrap_or_default(),
                source_depth: 0,
                inherited: true,
                lifetime: self
                    .retained
                    .source_lifetime(ty)
                    .unwrap_or(RetainedLifetime::Cleanup),
                reborrows: Vec::new(),
                pending_capture: None,
                carried: false,
            }]);
            if let Some(current) = self.retained.current.as_ref().filter(|_| {
                non_null_function_type(ty).is_none()
                    && crate::types::ByteRegionKind::from_resolved(ty).is_none()
                    && (resolved_type_is_move_type(ty, &self.move_enum_names)
                        || resolved_type_requires_conservative_move(ty))
            }) {
                if let Some(index) = current
                    .parameters
                    .iter()
                    .position(|(parameter, take)| *parameter == Some(id) && *take)
                {
                    value.storage.input(BorrowSource::Parameter(index));
                }
            }
            value
        });
        join_retained_value(value.as_ref(), selector.as_ref())
    }

    pub(super) fn retained_call<'a>(
        &self,
        expr: &'a Expr,
        scopes: &Scopes,
    ) -> Option<(Signature, Option<&'a Expr>, &'a [Argument])> {
        let (receiver, args) = match ungroup_expr(expr) {
            Expr::PropertyAccess { object, .. } => {
                let mut signature = self.getter_signature(expr)?;
                self.specialize_carrier_return(expr, &mut signature);
                self.specialize_requirement_return(expr, &mut signature);
                return Some((signature, Some(object), &[]));
            }
            Expr::New {
                class_type, args, ..
            } => {
                return Some((self.constructors.get(&class_type.name)?.clone(), None, args));
            }
            Expr::CallableCall { args, span, .. } => {
                let call = self.callable_value_calls.get(span)?;
                let function = non_null_function_type(&call.function_type)?;
                let mut signature = Signature::for_function_value(
                    function,
                    self.retained
                        .implementations
                        .contains_key(span)
                        .then_some(*span),
                    &self.move_enum_names,
                );
                self.specialize_copy_parameter_return(expr, args, &mut signature);
                return Some((signature, None, args));
            }
            // Handles (Decision 0148 section 11): `Handle::create` takes its
            // value, `reclaim` gives an owned value back, and `borrow` lends
            // a value its handle argument holds.
            Expr::StaticCall {
                qualifier,
                method,
                args,
                ..
            } if crate::foreign_handles::static_call(qualifier, method).is_some() => {
                let (_, operation) = crate::foreign_handles::static_call(qualifier, method)
                    .expect("the handle operation was matched");
                let create = operation == crate::foreign_handles::HandleOperation::Create;
                return Some((
                    Signature {
                        params: vec![Parameter {
                            name: if create { "value" } else { "handle" }.to_string(),
                            move_type: create,
                            class_type: create,
                            generic: false,
                            take: create,
                            writable: false,
                            lends: false,
                            borrow: false,
                        }],
                        returns_move_type: !create,
                        return_borrow: (operation
                            == crate::foreign_handles::HandleOperation::Borrow)
                            .then_some(ReturnBorrow {
                                source: BorrowSource::Parameter(0),
                                writable: false,
                                kind: crate::types::ReturnBorrowKind::Value,
                                lifetime: crate::types::RetainedLifetime::LastUse,
                            }),
                        ..Signature::default()
                    },
                    None,
                    args,
                ));
            }
            // A region over foreign memory borrows its owner, with writable
            // access for a writable region (Decision 0148 section 10).
            Expr::StaticCall {
                qualifier,
                method,
                args,
                ..
            } if crate::byte_intrinsics::RegionCompanion::from_pointer_call(qualifier, method)
                .is_some() =>
            {
                let region =
                    crate::byte_intrinsics::RegionCompanion::from_pointer_call(qualifier, method)
                        .expect("the region companion was matched");
                let writable = region.kind.is_writable();
                return Some((
                    Signature {
                        params: crate::byte_intrinsics::FROM_POINTER_PARAMETERS
                            .iter()
                            .enumerate()
                            .map(|(index, name)| Parameter {
                                name: (*name).to_string(),
                                move_type: false,
                                class_type: false,
                                generic: false,
                                take: false,
                                writable: index == 0 && writable,
                                lends: false,
                                borrow: false,
                            })
                            .collect(),
                        returns_move_type: writable,
                        return_borrow: Some(ReturnBorrow {
                            source: BorrowSource::Parameter(0),
                            writable,
                            kind: crate::types::ReturnBorrowKind::Retained,
                            lifetime: crate::types::RetainedLifetime::LastUse,
                        }),
                        ..Signature::default()
                    },
                    None,
                    args,
                ));
            }
            Expr::FunctionCall { args, .. } | Expr::StaticCall { args, .. } => (None, args),
            Expr::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // `$reference->toHandle()` consumes the reference's strong
                // claim (Decision 0148 section 11).
                if let Some(ResolvedType::SharedHandle(kind, _)) = self.resolved_type(object) {
                    if crate::foreign_handles::instance_operation(*kind, method).is_some() {
                        return Some((
                            Signature {
                                receiver: Some(UseMode::Give),
                                ..Signature::default()
                            },
                            Some(object),
                            args,
                        ));
                    }
                }
                if let Some(intrinsic) = self
                    .resolved_type(object)
                    .and_then(|ty| {
                        let ty = match ty {
                            ResolvedType::Nullable(inner) => inner,
                            _ => ty,
                        };
                        crate::byte_intrinsics::member(ty, method)
                    })
                    .filter(|member| member.kind == crate::byte_intrinsics::ByteMemberKind::Method)
                {
                    return Some((
                        Signature {
                            params: intrinsic
                                .parameters
                                .into_iter()
                                .map(|parameter| Parameter {
                                    name: parameter.name.to_string(),
                                    move_type: false,
                                    class_type: false,
                                    generic: false,
                                    take: false,
                                    writable: false,
                                    lends: false,
                                    borrow: false,
                                })
                                .collect(),
                            receiver: Some(
                                if intrinsic.receiver_mode
                                    == Some(crate::symbols::ReceiverMode::Writable)
                                {
                                    UseMode::Write
                                } else {
                                    UseMode::Read
                                },
                            ),
                            returns_move_type: resolved_type_is_move_type(
                                &intrinsic.return_type,
                                &self.move_enum_names,
                            ),
                            ..Signature::default()
                        },
                        Some(object),
                        args,
                    ));
                }
                (Some(object.as_ref()), args)
            }
            _ => return None,
        };
        let signature = match self.call_targets.get(&expr.span()) {
            Some(crate::semantics::CallableTarget::Function { name }) => self.signatures.get(name),
            Some(crate::semantics::CallableTarget::Method {
                class_type,
                method_name,
                ..
            }) => self.retained_method(&class_type.name, method_name),
            Some(crate::semantics::CallableTarget::ConstrainedMethod {
                receiver: ResolvedType::TraitSelf(owner),
                method_name,
                ..
            }) => self.retained_method(owner, method_name),
            Some(
                crate::semantics::CallableTarget::InterfaceMethod { requirement, .. }
                | crate::semantics::CallableTarget::ConstrainedMethod { requirement, .. },
            ) => self.retained.requirements.get(requirement),
            _ => match ungroup_expr(expr) {
                Expr::FunctionCall { name, .. } => self.signatures.get(name),
                Expr::MethodCall { object, method, .. } => self
                    .expr_class(object, scopes)
                    .and_then(|class| self.retained_method(&class, method)),
                Expr::StaticCall {
                    qualifier, method, ..
                } => self
                    .qualifier_class(qualifier)
                    .and_then(|class| self.methods.get(&(class, method.clone()))),
                _ => None,
            },
        }?;
        let mut signature = signature.clone();
        self.specialize_carrier_return(expr, &mut signature);
        self.specialize_copy_parameter_return(expr, args, &mut signature);
        self.specialize_requirement_return(expr, &mut signature);
        Some((signature, receiver, args))
    }

    /// Whether this call reaches a bodyless requirement whose contract decides
    /// its result. An interface requirement never has a body; a trait member may.
    fn calls_requirement(&self, expr: &Expr) -> bool {
        let target = self.call_targets.get(&expr.span()).or_else(|| {
            self.property_accessor_calls
                .get(&ungroup_expr(expr).span())
                .and_then(|calls| calls.getter.as_ref())
                .map(|getter| &getter.target)
        });
        let Some(
            crate::semantics::CallableTarget::InterfaceMethod { requirement, .. }
            | crate::semantics::CallableTarget::ConstrainedMethod { requirement, .. },
        ) = target
        else {
            return false;
        };
        (self.retained.requirements.contains_key(requirement)
            || self.retained.trait_requirements.contains(requirement))
            && !self
                .retained
                .argument_typed_requirements
                .contains(requirement)
    }

    /// A call through a requirement carries the loan that requirement elides
    /// (Decision 0134). The call's own type decides it, because a generic
    /// requirement returns a region only where its `T` is one.
    fn specialize_requirement_return(&self, expr: &Expr, signature: &mut Signature) {
        if !self.calls_requirement(expr) {
            return;
        }
        let region = self
            .resolved_type(expr)
            .and_then(crate::types::ByteRegionKind::from_resolved);
        if region.is_some() {
            signature.return_borrow = super::requirement_return_borrow(
                region,
                signature.receiver.map(|mode| match mode {
                    UseMode::Read => crate::symbols::ReceiverMode::Readonly,
                    UseMode::Write => crate::symbols::ReceiverMode::Writable,
                    UseMode::Give => crate::symbols::ReceiverMode::Consuming,
                }),
            );
        }
    }

    /// The source a call through a region-returning requirement retains: the
    /// whole receiver, whichever implementation the call selects.
    fn requirement_region_source(
        &self,
        expr: &Expr,
        signature: &Signature,
    ) -> Option<RetainedSource> {
        if !self.calls_requirement(expr) {
            return None;
        }
        self.resolved_type(expr)
            .and_then(crate::types::ByteRegionKind::from_resolved)?;
        let borrow = signature.return_borrow?;
        Some(RetainedSource {
            source: borrow.source,
            inherited: false,
            writable: borrow.writable,
            lifetime: borrow.lifetime,
            owned_path: Vec::new(),
        })
    }

    fn specialize_carrier_return(&self, expr: &Expr, signature: &mut Signature) {
        let Some(declaration) = signature.declaration else {
            return;
        };
        let substitutions = self.call_type_substitutions(expr.span(), signature);
        if let Some(borrow) = crate::semantics::specialized_return_borrow(
            self.specialized_return_borrows,
            declaration,
            &substitutions,
        ) {
            signature.return_borrow = borrow;
            if let Some(ty) = self
                .resolved_type(expr)
                .filter(|ty| !resolved_type_requires_conservative_move(ty))
            {
                signature.returns_move_type = resolved_type_is_move_type(ty, &self.move_enum_names);
            }
        }
    }

    fn specialize_copy_parameter_return(
        &self,
        expr: &Expr,
        args: &[Argument],
        signature: &mut Signature,
    ) {
        let Some(borrow) = signature
            .return_borrow
            .filter(|borrow| borrow.kind == ReturnBorrowKind::Value)
        else {
            return;
        };
        let BorrowSource::Parameter(index) = borrow.source else {
            return;
        };
        let Some(parameter) = signature.params.get(index) else {
            return;
        };
        if parameter.move_type {
            return;
        }
        let copy = if parameter.generic {
            self.call_borrow_source_expr(borrow, None, signature, args)
                .and_then(|source| self.resolved_type(source))
                .is_some_and(|ty| {
                    !resolved_type_is_move_type(ty, &self.move_enum_names)
                        && !resolved_type_requires_conservative_move(ty)
                })
        } else {
            true
        };
        if copy {
            signature.return_borrow = None;
            signature.returns_move_type = self
                .resolved_type(expr)
                .is_some_and(|ty| resolved_type_is_move_type(ty, &self.move_enum_names));
        }
    }

    fn retained_method(&self, class: &str, method: &str) -> Option<&Signature> {
        std::iter::once(class)
            .chain(
                self.retained
                    .ancestors
                    .get(class)
                    .into_iter()
                    .flatten()
                    .map(String::as_str),
            )
            .find_map(|class| self.methods.get(&(class.to_owned(), method.to_owned())))
    }

    fn constructor_sources(&self, signature: &Signature) -> Vec<RetainedSource> {
        let mut sources = signature
            .declaration
            .and_then(|declaration| self.retained.callables.get(&declaration))
            .map(|info| info.for_callers().constructs.clone())
            .unwrap_or_default();
        for (index, parameter) in signature
            .params
            .iter()
            .enumerate()
            .filter(|(_, parameter)| parameter.borrow)
        {
            let source = RetainedSource {
                source: BorrowSource::Parameter(index),
                inherited: false,
                writable: parameter.writable,
                lifetime: RetainedLifetime::Cleanup,
                owned_path: Vec::new(),
            };
            append_sources(&mut sources, [source]);
        }
        sources
    }

    /// What a constructed object keeps from its arguments. Destroying the
    /// object can run code that reads what it holds, so every loan lasts until
    /// then, also one whose own value would end at its last use.
    fn constructed_loans(
        &self,
        site: Span,
        args: &[Argument],
        signature: &Signature,
        scopes: &Scopes,
    ) -> Option<Vec<RetainedLoan>> {
        let sources = self.constructor_sources(signature);
        if sources.is_empty() {
            return None;
        }
        let mut loans = self.retained_call_loans(&sources, site, None, args, signature, scopes)?;
        for loan in &mut loans {
            loan.lifetime = RetainedLifetime::Cleanup;
        }
        Some(loans)
    }

    /// The constructor input a loan of the new object comes from. A writable
    /// loan needs a `take` parameter: without it the caller lends its region
    /// for the call only.
    fn constructed_source(&self, loan: &RetainedLoan) -> Option<RetainedSource> {
        let mut source = self.parameter_source(loan)?;
        if loan.inherited && source.writable {
            let BorrowSource::Parameter(index) = source.source else {
                return None;
            };
            if !self.retained.current.as_ref()?.parameters.get(index)?.1 {
                return None;
            }
        }
        source.lifetime = RetainedLifetime::Cleanup;
        Some(source)
    }

    pub(super) fn retain_parent_constructor_sources(
        &mut self,
        site: Span,
        signature: &Signature,
        args: &[Argument],
        scopes: &Scopes,
    ) {
        if !self
            .retained
            .current
            .as_ref()
            .is_some_and(|current| current.constructor)
        {
            return;
        }
        let loans = self
            .constructed_loans(site, args, signature, scopes)
            .unwrap_or_default();
        let mut sources = Vec::new();
        for loan in loans {
            if let Some(source) = self.constructed_source(&loan) {
                append_sources(&mut sources, [source]);
            } else {
                self.diagnostics.push(iterator_escape(
                    site,
                    loan.capture_span,
                    "constructed owner would outlive its constructor-local source",
                ));
            }
        }
        let current = self.retained.current.as_ref().expect("constructor context");
        let info = self.retained.callables.update(current.declaration);
        append_sources(&mut info.constructs, sources);
    }

    pub(super) fn iterator_value_from_expr(
        &self,
        expr: &Expr,
        scopes: &Scopes,
    ) -> Option<RetainedValueState> {
        if let Some(value) = self.retained.expression_values.get(&expr.span()) {
            return Some(value.clone());
        }
        if matches!(ungroup_expr(expr), Expr::This { .. }) {
            return self
                .receiver_class
                .as_ref()
                .filter(|class| {
                    self.retained
                        .source_types
                        .classes
                        .iter()
                        .any(|source| source.name == **class)
                })
                .map(|_| {
                    if let Some(value) = scopes
                        .get("this")
                        .and_then(|binding| binding.retained_value.clone())
                    {
                        return value;
                    }
                    let mut value = iterator_value(vec![RetainedLoan {
                        root: BorrowRoot::Receiver,
                        root_key: "retained-receiver".into(),
                        access: BorrowAccess::Readonly,
                        capture_span: expr.span(),
                        source_depth: 0,
                        inherited: true,
                        lifetime: RetainedLifetime::Cleanup,
                        reborrows: Vec::new(),
                        pending_capture: None,
                        carried: false,
                    }]);
                    if self
                        .retained
                        .current
                        .as_ref()
                        .is_some_and(|current| current.owns_receiver)
                    {
                        value.storage.input(BorrowSource::Receiver);
                    }
                    value
                });
        }
        if let Expr::Binary {
            left,
            op: BinaryOp::Coalesce,
            right,
            ..
        } = ungroup_expr(expr)
        {
            match self.flow_fact(left) {
                Some(Fact::NonNull | Fact::Exact(_) | Fact::Constructed { .. }) => {
                    return self.retained_value_from_expr(left, scopes);
                }
                Some(Fact::Null) => return self.retained_value_from_expr(right, scopes),
                None if matches!(ungroup_expr(left), Expr::Null { .. }) => {
                    return self.retained_value_from_expr(right, scopes);
                }
                None => {}
            }
            return join_retained_value(
                self.retained_value_from_expr(left, scopes).as_ref(),
                self.retained_value_from_expr(right, scopes).as_ref(),
            );
        }
        let viewed = match ungroup_expr(expr) {
            Expr::MethodCall { object, method, .. } => self
                .resolved_type(object)
                .and_then(|ty| crate::types::ByteRegionKind::method_result(ty, method))
                .map(|kind| (object.as_ref(), kind)),
            Expr::PropertyAccess {
                object, property, ..
            } => self
                .resolved_type(object)
                .and_then(|ty| crate::types::ByteRegionKind::property_result(ty, property))
                // A fixed-length array field of a foreign struct or union
                // is a region over the containing value (Decision 0148
                // section 6).
                .or_else(|| {
                    let receiver = self.resolved_type(object)?;
                    let is_aggregate = matches!(
                        receiver,
                        ResolvedType::Foreign(foreign)
                            if matches!(foreign.as_ref(), crate::foreign::ForeignType::Aggregate(_))
                    );
                    match self.resolved_type(expr)? {
                        ResolvedType::ArrayRegion(kind, _) if is_aggregate => Some(*kind),
                        _ => None,
                    }
                })
                .map(|kind| (object.as_ref(), kind)),
            // A region over foreign memory views its owner (Decision 0148
            // section 10).
            Expr::StaticCall {
                qualifier,
                method,
                args,
                ..
            } => crate::byte_intrinsics::RegionCompanion::from_pointer_call(qualifier, method)
                .and_then(|region| {
                    let (_, owner) = crate::byte_intrinsics::from_pointer_argument(args, 0)?;
                    Some((&owner.value, region.kind))
                }),
            _ => None,
        };
        if let Some((object, kind)) = viewed {
            let access = if kind.is_writable() {
                BorrowAccess::Writable
            } else {
                BorrowAccess::Readonly
            };
            let mut loans = self.reborrow_source_loans(object, scopes, access);
            // A region over an array whose elements carry loans of their own
            // depends on the array as well as on what those elements hold.
            if self
                .resolved_type(object)
                .is_some_and(|ty| crate::types::ByteRegionKind::from_resolved(ty).is_none())
            {
                append_loans(
                    &mut loans,
                    &self.retained_source_loans(object, scopes, access),
                );
            }
            // Ending a region runs no cleanup, whatever its elements hold, so
            // its loans end at its last use.
            for loan in &mut loans {
                loan.lifetime = RetainedLifetime::LastUse;
            }
            return Some(iterator_value(loans));
        }
        // An element of a region stays in the array the region views, so a
        // borrow of it holds that array as the region does.
        if let Expr::Index { collection, .. } = ungroup_expr(expr) {
            if self
                .expr_collection_info(collection, scopes)
                .is_some_and(|info| info.family == CollectionFamily::ArrayRegion && info.value_move)
            {
                return self.retained_value_from_expr(collection, scopes);
            }
        }
        if self
            .resolved_type(expr)
            .is_some_and(|ty| self.retained.carries_source(ty))
        {
            let collection = match ungroup_expr(expr) {
                Expr::Index { collection, .. } => Some(collection.as_ref()),
                Expr::MethodCall { object, method, .. }
                    if self
                        .expr_collection_info(object, scopes)
                        .is_some_and(|info| {
                            info.family.borrows_element(method)
                                || info.family.removes_element(method)
                        }) =>
                {
                    Some(object.as_ref())
                }
                Expr::PropertyAccess {
                    object, property, ..
                } if self
                    .expr_collection_info(object, scopes)
                    .is_some_and(|info| info.family.borrows_element(property)) =>
                {
                    Some(object.as_ref())
                }
                _ => None,
            };
            if let Some(collection) = collection {
                // Opaque selection retains candidate partitions. Discharging a
                // collection member requires a separate, proved removal.
                let value = self.retained_value_from_expr(collection, scopes);
                // An element that can be copied leaves a region's array behind.
                return if self
                    .expr_collection_info(collection, scopes)
                    .is_some_and(|info| info.family == CollectionFamily::ArrayRegion)
                {
                    value.map(|value| iterator_value(value.element_loans()))
                } else {
                    value
                };
            }
        }
        if let Expr::CallableCall { args, span, .. } = ungroup_expr(expr) {
            if !self.retained.implementations.contains_key(span) {
                let call = self.callable_value_calls.get(span)?;
                let function = non_null_function_type(&call.function_type)?;
                let returned = function.return_borrow?;
                let crate::types::FunctionBorrowSource::Parameter(index) = returned.source;
                let input = &args.get(index)?.value;
                if returned.kind == ReturnBorrowKind::Value {
                    // A returned carrier preserves its existing loans; a borrowed
                    // leaf from that carrier depends only on ordinary borrow roots.
                    if !self.retained.carries_source(&function.return_type)
                        && non_null_function_type(&function.return_type).is_none()
                        && !crate::types::resolved_type_is_symbolic(&function.return_type)
                    {
                        return None;
                    }
                    return self.retained_value_from_expr(input, scopes);
                }
                if !self.retained.carries_source(&function.return_type)
                    && !crate::types::resolved_type_is_symbolic(&function.return_type)
                {
                    return None;
                }
                let access = if returned.writable {
                    BorrowAccess::Writable
                } else {
                    BorrowAccess::Readonly
                };
                let consumes_source = function.parameters.get(index)?.ownership_mode
                    == crate::types::FunctionTypeParameterMode::Take;
                if consumes_source {
                    return self.retained_value_from_expr(input, scopes);
                }
                let mut loans = self.reborrow_source_loans(input, scopes, access);
                if !consumes_source {
                    for loan in &mut loans {
                        loan.lifetime = returned.lifetime;
                    }
                }
                return Some(iterator_value(loans));
            }
        }
        let Some((signature, receiver, args)) = self.retained_call(expr, scopes) else {
            return self.stored_property_value(expr, scopes);
        };
        // One join covers every specialization of a generic requirement. A
        // call whose own result cannot carry a loan keeps none of them.
        if self.calls_requirement(expr)
            && self.resolved_type(expr).is_some_and(|ty| {
                !self.retained.carries_source(ty) && !crate::types::resolved_type_is_symbolic(ty)
            })
        {
            return None;
        }
        // The contract is all a caller can rely on. Paths from the dispatch join
        // would name properties of implementers this receiver may not be.
        if let Some(declared) = self.requirement_region_source(expr, &signature) {
            return self
                .retained_call_loans(&[declared], expr.span(), receiver, args, &signature, scopes)
                .map(iterator_value);
        }
        if !matches!(ungroup_expr(expr), Expr::New { .. }) {
            let storage = signature
                .declaration
                .and_then(|declaration| self.retained.callables.get(&declaration))
                .and_then(|info| info.for_callers().returned_storage.as_ref());
            if let Some(storage) = storage {
                return self.returned_storage_from_call(
                    storage,
                    expr.span(),
                    receiver,
                    args,
                    &signature,
                    scopes,
                );
            }
        }
        if matches!(ungroup_expr(expr), Expr::New { .. }) {
            return self
                .constructed_loans(expr.span(), args, &signature, scopes)
                .map(iterator_value);
        }
        let sources = signature
            .declaration
            .and_then(|declaration| self.retained.callables.get(&declaration))
            .map(|info| info.for_callers().returns.clone())
            .unwrap_or_default();
        if sources.is_empty() {
            if signature
                .return_borrow
                .is_some_and(|borrow| borrow.kind == ReturnBorrowKind::Retained)
                && signature.declaration.is_some_and(|declaration| {
                    self.retained.analyzed_callables.contains(&declaration)
                })
            {
                return Some(iterator_value(Vec::new()));
            }
            return None;
        }
        self.retained_call_loans(&sources, expr.span(), receiver, args, &signature, scopes)
            .map(iterator_value)
    }

    pub(super) fn retained_call_loans(
        &self,
        sources: &[RetainedSource],
        site: Span,
        receiver: Option<&Expr>,
        args: &[Argument],
        signature: &Signature,
        scopes: &Scopes,
    ) -> Option<Vec<RetainedLoan>> {
        let mut loans = Vec::new();
        for source in sources {
            let input = self.call_borrow_source_expr(
                ReturnBorrow {
                    kind: ReturnBorrowKind::Retained,
                    source: source.source,
                    writable: source.writable,
                    lifetime: source.lifetime,
                },
                receiver,
                signature,
                args,
            )?;
            if source.inherited {
                let region = self
                    .resolved_types
                    .get(&site)
                    .and_then(crate::types::ByteRegionKind::from_resolved);
                let consumes_source = match source.source {
                    BorrowSource::Receiver => signature.receiver == Some(UseMode::Give),
                    BorrowSource::Parameter(index) => {
                        signature.params.get(index).is_some_and(|param| param.take)
                    }
                };
                if region.is_some() && !consumes_source {
                    let access = if source.writable {
                        BorrowAccess::Writable
                    } else {
                        BorrowAccess::Readonly
                    };
                    let mut inherited = self.reborrow_source_loans(input, scopes, access);
                    for loan in &mut inherited {
                        loan.lifetime = source.lifetime;
                        self.extend_retained_place(
                            &mut loan.root_key,
                            &source.owned_path,
                            signature,
                        );
                    }
                    append_loans(&mut loans, &inherited);
                } else if let Some(value) = self.retained_value_from_expr(input, scopes) {
                    let mut inherited = value.leases;
                    if !consumes_source {
                        for loan in &mut inherited {
                            loan.lifetime = source.lifetime;
                        }
                    }
                    for loan in &mut inherited {
                        self.extend_retained_place(
                            &mut loan.root_key,
                            &source.owned_path,
                            signature,
                        );
                    }
                    append_loans(&mut loans, &inherited);
                }
            } else {
                let access = if source.writable {
                    BorrowAccess::Writable
                } else {
                    BorrowAccess::Readonly
                };
                for mut loan in self.retained_source_loans(input, scopes, access) {
                    loan.lifetime = source.lifetime;
                    self.extend_retained_place(&mut loan.root_key, &source.owned_path, signature);
                    append_loans(&mut loans, &[loan]);
                }
            }
        }
        Some(loans)
    }

    pub(super) fn reborrow_source_loans(
        &self,
        input: &Expr,
        scopes: &Scopes,
        access: BorrowAccess,
    ) -> Vec<RetainedLoan> {
        if let Some(value) = self.retained_value_from_expr(input, scopes) {
            let mut loans = value.leases;
            match self
                .resolved_type(input)
                .and_then(crate::types::ByteRegionKind::from_resolved)
            {
                Some(kind) if !kind.is_writable() => return loans,
                Some(_) => {}
                // What an owner carries, its elements hold: a view of the
                // owner keeps those loans, and none of them is what it views.
                None => {
                    for loan in &mut loans {
                        loan.carried = true;
                    }
                }
            }
            for key in self.borrow_root_keys(input, scopes) {
                for loan in &mut loans {
                    let reborrow = (key.clone(), access);
                    if !loan.reborrows.contains(&reborrow) {
                        loan.reborrows.push(reborrow);
                    }
                }
            }
            loans
        } else {
            self.retained_source_loans(input, scopes, access)
        }
    }

    pub(super) fn retained_source_loans(
        &self,
        expr: &Expr,
        scopes: &Scopes,
        access: BorrowAccess,
    ) -> Vec<RetainedLoan> {
        self.retained_loans_at_source(
            self.borrow_source_root(expr, scopes),
            expr.span(),
            scopes,
            access,
        )
    }

    pub(super) fn retained_loans_at_source(
        &self,
        source: Option<BorrowSourceRoot>,
        span: Span,
        scopes: &Scopes,
        access: BorrowAccess,
    ) -> Vec<RetainedLoan> {
        if access == BorrowAccess::Readonly && source == Some(BorrowSourceRoot::ImmutableNull) {
            return Vec::new();
        }
        if let Some(source) = source.filter(|source| !source.places().is_empty()) {
            return source
                .places()
                .iter()
                .map(|key| self.retained_loan_for_place(Some(key.clone()), span, scopes, access))
                .collect();
        }
        vec![self.retained_loan_for_place(None, span, scopes, access)]
    }

    fn retained_loan_for_place(
        &self,
        key: Option<BorrowPlace>,
        span: Span,
        scopes: &Scopes,
        access: BorrowAccess,
    ) -> RetainedLoan {
        let binding = key.as_ref().and_then(|key| {
            scopes
                .0
                .iter()
                .rev()
                .flat_map(|scope| scope.iter())
                .find_map(|(name, binding)| {
                    let captured_place = binding
                        .canonical_id
                        .and_then(|id| self.binding_resolution.declarations_by_id.get(&id))
                        .is_some_and(|declaration| declaration.kind == BindingKind::ClosureCapture)
                        && binding
                            .borrow_root
                            .as_ref()
                            .is_some_and(|source| source.places().contains(key));
                    (binding_identity_key(binding.id, name) == key.owner || captured_place)
                        .then_some(binding)
                })
        });
        let (root, source_depth) = if key.as_ref().is_some_and(|place| place.owner == "$this") {
            (BorrowRoot::Receiver, 0)
        } else if let Some(binding) = binding {
            (
                binding
                    .canonical_id
                    .map(BorrowRoot::Binding)
                    .unwrap_or(BorrowRoot::Temporary),
                binding.scope_depth,
            )
        } else {
            (BorrowRoot::Temporary, scopes.lexical_depth() + 1)
        };
        RetainedLoan {
            root,
            root_key: key.unwrap_or_else(|| format!("temporary:{}", span.start).into()),
            access,
            capture_span: span,
            source_depth,
            inherited: false,
            lifetime: RetainedLifetime::LastUse,
            reborrows: Vec::new(),
            pending_capture: None,
            carried: false,
        }
    }

    pub(super) fn parameter_source(&self, loan: &RetainedLoan) -> Option<RetainedSource> {
        let current = self.retained.current.as_ref()?;
        let source = match loan.root {
            BorrowRoot::Receiver
                if !current.closure && (!current.owns_receiver || loan.inherited) =>
            {
                BorrowSource::Receiver
            }
            BorrowRoot::Binding(id) => {
                let (index, (_, take)) = current
                    .parameters
                    .iter()
                    .enumerate()
                    .find(|(_, (parameter, _))| *parameter == Some(id))?;
                if *take && !loan.inherited {
                    return None;
                }
                BorrowSource::Parameter(index)
            }
            BorrowRoot::Receiver | BorrowRoot::Temporary | BorrowRoot::EnclosingEnvironment(_) => {
                return None;
            }
        };
        Some(RetainedSource {
            source,
            inherited: loan.inherited,
            writable: loan.access == BorrowAccess::Writable,
            lifetime: loan.lifetime,
            owned_path: self.retained.owning_prefix(&loan.root_key.fields),
        })
    }

    pub(super) fn record_returned_sources(&mut self, value: &RetainedValueState) {
        let sources = value
            .leases
            .iter()
            .filter_map(|loan| self.parameter_source(loan))
            .collect::<Vec<_>>();
        let Some(current) = &self.retained.current else {
            return;
        };
        let info = self.retained.callables.update(current.declaration);
        append_sources(&mut info.returns, sources);
    }

    pub(super) fn validate_returned_iterator(
        &mut self,
        value: &RetainedValueState,
        span: Span,
    ) -> bool {
        let mut sources = Vec::new();
        for loan in &value.leases {
            if self
                .retained
                .current
                .as_ref()
                .is_some_and(|current| current.closure)
                && self.loan_is_from_closure_environment(loan)
            {
                self.diagnostics.push(Diagnostic::new(
                    "E0653",
                    "a closure cannot return a borrow of a value it captured yet",
                    span,
                ).with_title("Captured Environment Borrow Cannot Be Returned")
                 .with_help("pass the source as a typed argument, or return an independently owned value"));
                return false;
            }
            let Some(mut source) = self.parameter_source(loan) else {
                self.diagnostics.push(iterator_escape(
                    span,
                    loan.capture_span,
                    "returned borrow-bound value would outlive its source",
                ));
                return false;
            };
            if let Some(kind) = self
                .resolved_types
                .get(&span)
                .and_then(crate::types::ByteRegionKind::from_resolved)
            {
                source.writable = kind.is_writable();
            }
            append_sources(&mut sources, [source]);
        }
        if let Some(current) = self
            .retained
            .current
            .as_ref()
            .filter(|current| current.closure)
        {
            if sources.iter().any(|source| {
                current.return_borrow.is_none_or(|borrow| {
                    let crate::types::FunctionBorrowSource::Parameter(index) = borrow.source;
                    source.source != BorrowSource::Parameter(index)
                })
            }) {
                self.diagnostics.push(Diagnostic::new(
                    "E0659",
                    "returned borrow-bound value requires one proven argument source in the closure type",
                    span,
                ).with_title("Closure Has Multiple Incompatible Return Roots")
                 .with_help("return a view tied to one borrowed argument; a function type cannot name several sources yet"));
                return false;
            }
        }
        if let Some(current) = &self.retained.current {
            let info = self.retained.callables.update(current.declaration);
            if !current.closure
                && self
                    .resolved_types
                    .get(&span)
                    .and_then(crate::types::ByteRegionKind::from_resolved)
                    .is_some()
            {
                let mut roots = info.returns.iter().chain(&sources).map(|loan| loan.source);
                if roots
                    .next()
                    .is_some_and(|root| roots.any(|other| other != root))
                {
                    self.diagnostics.push(
                        Diagnostic::new(
                            "E0478",
                            "returned byte region has multiple incompatible source roots",
                            span,
                        )
                        .with_title("Returned Borrow Has Ambiguous Source")
                        .with_help("return a region tied to `$this` or to one borrowed parameter"),
                    );
                    return false;
                }
            }
            append_sources(&mut info.returns, sources);
        }
        true
    }

    fn loan_is_from_closure_environment(&self, loan: &RetainedLoan) -> bool {
        match loan.root {
            BorrowRoot::EnclosingEnvironment(_) | BorrowRoot::Receiver => true,
            BorrowRoot::Binding(id) => self
                .binding_resolution
                .declarations_by_id
                .get(&id)
                .is_some_and(|declaration| {
                    matches!(declaration.owner, crate::symbols::LexicalOwner::Closure(_))
                        && matches!(
                            declaration.kind,
                            BindingKind::ClosureCapture | BindingKind::MethodReceiver
                        )
                }),
            BorrowRoot::Temporary => false,
        }
    }

    pub(super) fn validate_iterator_storage(
        &mut self,
        value: &RetainedValueState,
        span: Span,
        destination: &str,
    ) -> bool {
        for loan in &value.leases {
            if loan.inherited {
                if let Some(source) = self.parameter_source(loan) {
                    if let Some(current) = &self.retained.current {
                        let info = self.retained.callables.update(current.declaration);
                        if !info.requires_independent.contains(&source.source) {
                            info.requires_independent.push(source.source);
                        }
                        continue;
                    }
                }
            }
            self.diagnostics.push(iterator_escape(
                span,
                loan.capture_span,
                &format!("borrow-bound value cannot be retained in {destination}"),
            ));
            return false;
        }
        true
    }

    /// An opaque input's incoming dependencies reached an enum payload; the
    /// caller decides whether its actual argument can travel there.
    pub(super) fn record_payload_inputs(&mut self, value: &RetainedValueState) {
        let Some(declaration) = self
            .retained
            .current
            .as_ref()
            .map(|current| current.declaration)
        else {
            return;
        };
        let sources = value
            .leases
            .iter()
            .filter(|loan| loan.inherited)
            .filter_map(|loan| self.parameter_source(loan))
            .map(|source| source.source)
            .collect::<Vec<_>>();
        let info = self.retained.callables.update(declaration);
        for source in sources {
            if !info.payload_inputs.contains(&source) {
                info.payload_inputs.push(source);
            }
        }
    }

    pub(super) fn validate_constructed_property_storage(
        &mut self,
        value: &RetainedValueState,
        span: Span,
        destination: &str,
        on_receiver: bool,
    ) -> bool {
        if on_receiver
            && value.kind == RetainedValueKind::SourceCarrier
            && self
                .retained
                .current
                .as_ref()
                .is_some_and(|current| current.constructor)
        {
            let mut sources = Vec::new();
            for loan in &value.leases {
                if let Some(source) = loan
                    .inherited
                    .then(|| self.constructed_source(loan))
                    .flatten()
                {
                    append_sources(&mut sources, [source]);
                } else {
                    return self.validate_owned_function_storage(value, span, destination);
                }
            }
            // Construction transfers incoming dependencies to the new owner;
            // it does not store them in an independently surviving receiver.
            let declaration = self.retained.current.as_ref().unwrap().declaration;
            let info = self.retained.callables.update(declaration);
            append_sources(&mut info.constructs, sources);
            return true;
        }
        self.validate_owned_function_storage(value, span, destination)
    }

    pub(super) fn validate_retained_call_inputs(
        &mut self,
        receiver: Option<&Expr>,
        args: &[Argument],
        signature: &Signature,
        scopes: &Scopes,
    ) {
        let (required, payload_inputs) = signature
            .declaration
            .and_then(|declaration| self.retained.callables.get(&declaration))
            .map(RetainedCallableInfo::for_callers)
            .map(|info| {
                (
                    info.requires_independent.clone(),
                    info.payload_inputs.clone(),
                )
            })
            .unwrap_or_default();
        for source in payload_inputs {
            let Some(input) = self.call_borrow_source_expr(
                ReturnBorrow {
                    kind: ReturnBorrowKind::Retained,
                    source,
                    writable: false,
                    lifetime: RetainedLifetime::Cleanup,
                },
                receiver,
                signature,
                args,
            ) else {
                continue;
            };
            if let Some(value) = self
                .retained_value_from_expr(input, scopes)
                .filter(|value| value.kind == RetainedValueKind::Closure)
            {
                self.validate_owned_function_storage(&value, input.span(), "an enum payload");
            }
        }
        for source in required {
            let Some(input) = self.call_borrow_source_expr(
                ReturnBorrow {
                    kind: ReturnBorrowKind::Retained,
                    source,
                    writable: false,
                    lifetime: RetainedLifetime::Cleanup,
                },
                receiver,
                signature,
                args,
            ) else {
                continue;
            };
            if let Some(value) = self.retained_value_from_expr(input, scopes) {
                self.validate_owned_function_storage(
                    &value,
                    input.span(),
                    "storage retained by the callee",
                );
            }
        }
    }
}

pub(super) fn loan_provenance(leases: &[RetainedLoan]) -> ValueProvenance {
    let mut roots = leases
        .iter()
        .map(|loan| loan.root.clone())
        .collect::<Vec<_>>();
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        ValueProvenance::Owned
    } else {
        ValueProvenance::BorrowBound(roots)
    }
}

pub(super) fn iterator_value(leases: Vec<RetainedLoan>) -> RetainedValueState {
    RetainedValueState {
        kind: RetainedValueKind::SourceCarrier,
        closure_id: None,
        provenance: loan_provenance(&leases),
        leases,
        nonescaping_parameter: false,
        take_parameter_insertion: None,
        storage: owned_storage::Contents::default(),
        enum_payloads: None,
    }
}

pub(super) fn append_loans(destination: &mut Vec<RetainedLoan>, incoming: &[RetainedLoan]) {
    for loan in incoming {
        if let Some(found) = destination.iter_mut().find(|found| found.same_source(loan)) {
            found.lifetime = found.lifetime.join(loan.lifetime);
        } else {
            destination.push(loan.clone());
        }
    }
}

/// Whether `path` names something in a value with the properties `known`.
pub(super) fn names(known: &HashSet<PropertyId>, path: &[PropertyId]) -> bool {
    path.first().is_none_or(|property| known.contains(property))
}

/// Widens a path the receiver is not known to have to the whole receiver.
pub(super) fn name_receiver(sources: &mut [RetainedSource], known: &HashSet<PropertyId>) {
    for source in sources {
        if source.source == BorrowSource::Receiver && !names(known, &source.owned_path) {
            source.owned_path.clear();
        }
    }
}

pub(super) fn append_sources(
    destination: &mut Vec<RetainedSource>,
    incoming: impl IntoIterator<Item = RetainedSource>,
) {
    for source in incoming {
        if let Some(found) = destination.iter_mut().find(|found| {
            found.source == source.source
                && found.inherited == source.inherited
                && found.owned_path == source.owned_path
        }) {
            found.writable |= source.writable;
            found.lifetime = found.lifetime.join(source.lifetime);
        } else {
            destination.push(source);
        }
    }
}

pub(super) fn iterator_escape(span: Span, source: Span, message: &str) -> Diagnostic {
    Diagnostic::new("E0762", message, span)
        .with_title("Value Cannot Outlive Borrowed Source")
        .with_related(source, "Source Loan Starts Here")
        .with_help("keep the borrowed value within its source's lifetime, or build an independently owned value")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_seeds_preserve_opaque_declaration_knowledge() {
        let opaque = Span {
            start: 1,
            end: 2,
            ..Span::default()
        };
        let authored = Span {
            start: 3,
            end: 4,
            ..Span::default()
        };
        let effective = authored.in_expansion(crate::source::ExpansionId(1));
        let missing = authored.in_expansion(crate::source::ExpansionId(2));
        let mut composition = crate::trait_composition::CompositionPlan::default();
        for declaration in [effective, missing] {
            composition.callable_templates.insert(
                declaration,
                crate::trait_composition::CallableTemplate {
                    declaration: authored,
                    bindings: HashMap::default(),
                    receiver: ResolvedType::TraitSelf("Owner".into()),
                },
            );
        }
        let summaries = HashMap::from_iter([
            (opaque, RetainedCallableInfo::default()),
            (effective, RetainedCallableInfo::default()),
        ]);
        let mut analysis = Analysis::default();
        analysis.seed_callables(&summaries, &composition);
        assert_eq!(analysis.callables.values(), summaries);
        assert_eq!(analysis.analyzed_callables, HashSet::from_iter([effective]));
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[test]
    fn groups_recursive_callables_and_puts_callees_first() {
        let span = |start| Span {
            start,
            end: start + 1,
            ..Span::default()
        };
        // Every graph of four callables without self calls.
        for edges in 0_u32..1 << 12 {
            let mut graph = HashMap::<Span, HashSet<Span>>::default();
            let mut reaches = HashSet::<(usize, usize)>::default();
            let mut bit = 0;
            for caller in 0..4 {
                graph.entry(span(caller)).or_default();
                for callee in (0..4).filter(|callee| *callee != caller) {
                    if edges >> bit & 1 == 1 {
                        graph.entry(span(caller)).or_default().insert(span(callee));
                        reaches.insert((caller, callee));
                    }
                    bit += 1;
                }
            }
            for middle in 0..4 {
                for from in 0..4 {
                    for to in 0..4 {
                        if reaches.contains(&(from, middle)) && reaches.contains(&(middle, to)) {
                            reaches.insert((from, to));
                        }
                    }
                }
            }
            let groups = strongly_connected(&graph);
            let position = |node| {
                let mut holders =
                    (0..groups.len()).filter(|index| groups[*index].contains(&span(node)));
                let position = holders.next().expect("every callable has a group");
                assert_eq!(holders.next(), None);
                position
            };
            for from in 0..4 {
                for to in (0..4).filter(|to| *to != from) {
                    assert_eq!(
                        position(from) == position(to),
                        reaches.contains(&(from, to)) && reaches.contains(&(to, from))
                    );
                    if reaches.contains(&(from, to)) {
                        assert!(position(to) <= position(from));
                    }
                }
            }
        }
    }
}

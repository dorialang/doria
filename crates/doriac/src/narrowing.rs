use crate::collections::HashMap;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::ast::{
    Argument, Block, ClosureBody, ElseBranch, Expr, ForIncrement, ForInitializer, FunctionDecl,
    IfStmt, Item, Param, Program, Stmt,
};
use crate::builtins::Builtin;
use crate::control_flow::{build_function_cfg, Node, NodeAction};
use crate::dataflow::{solve_forward, ForwardAnalysis};
use crate::property_hooks::{member_callables, PropertyHookContext};
use crate::shared_map::SharedMap;
use crate::source::Span;
use crate::types::{SharedHandleKind, TypeRef};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fact {
    NonNull,
    Null,
    Exact(TypeRef),
    Constructed {
        origins: BTreeSet<Span>,
        tested: Option<TypeRef>,
    },
}

impl Fact {
    pub fn is_non_null(&self) -> bool {
        !matches!(self, Self::Null)
    }

    pub(crate) fn tested_type(&self) -> Option<&TypeRef> {
        match self {
            Self::Exact(ty)
            | Self::Constructed {
                tested: Some(ty), ..
            } => Some(ty),
            _ => None,
        }
    }

    fn refine_type(self, ty: TypeRef) -> Self {
        match self {
            Self::Constructed { origins, .. } => Self::Constructed {
                origins,
                tested: Some(ty),
            },
            _ => Self::Exact(ty),
        }
    }
}

pub type FactsByUse = HashMap<Span, Fact>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BindingId(usize);

#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    reachable: bool,
    facts: SharedMap<BindingId, Fact>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallExecution {
    Always,
    Never,
    Maybe,
}

#[derive(Default)]
struct Resolution {
    uses: HashMap<Span, BindingId>,
    property_uses: HashMap<Span, BindingId>,
    declarations: HashMap<usize, BindingId>,
    declaration_types: HashMap<BindingId, Option<TypeRef>>,
    declaration_callable_modes: HashMap<BindingId, ParamModes>,
    declaration_member_types: HashMap<BindingId, TypeRef>,
    current_class: Option<String>,
    type_params: BTreeSet<String>,
    nullability: Arc<NullabilityCatalog>,
    member_types: Arc<MemberTypeCatalog>,
    closure_bodies: Vec<(Block, Span)>,
    entry_facts: SharedMap<BindingId, Fact>,
    constructor_properties: HashMap<String, BindingId>,
    /// Each place a `WritablePointer::to` addresses, with the unsafe context it is
    /// formed in. C can write the place through the pointer during any call
    /// in that context (Decision 0148 section 7), so no fact about it
    /// survives a call there.
    pointer_exposures: Vec<(Span, BindingId)>,
}

#[derive(Default)]
struct MutationCatalog {
    functions: HashMap<String, ParamModes>,
    methods: HashMap<String, ParamModes>,
    qualified_methods: HashMap<(String, String), ParamModes>,
    constructors: HashMap<String, ParamModes>,
}

/// Per-parameter mutability with parameter names, so named-argument binding
/// (decision 0098) can find the parameter a named argument targets rather than
/// assuming source position. `names` is empty when it cannot be determined
/// unambiguously (overloaded unqualified methods merged from different classes);
/// callers treat a named argument against empty `names` conservatively.
#[derive(Default, Clone)]
struct ParamModes {
    names: Vec<String>,
    mutable: Vec<bool>,
}

impl ParamModes {
    /// Whether the parameter bound by `argument` is mutated by the callee (so any
    /// narrowing fact about the argument's target must be discarded). Positional
    /// arguments use their source position; named arguments resolve by name.
    fn argument_is_mutating(&self, index: usize, argument: &Argument) -> bool {
        match &argument.name {
            None => self.mutable.get(index).copied().unwrap_or(false),
            Some(name) => {
                if self.names.is_empty() {
                    // Callee parameter names are ambiguous; conservatively assume
                    // the argument may be mutated (over-discarding narrowing facts
                    // is sound — it can never invent knowledge).
                    true
                } else if let Some(position) = self
                    .names
                    .iter()
                    .position(|candidate| candidate == &name.text)
                {
                    self.mutable.get(position).copied().unwrap_or(false)
                } else {
                    // Unknown name: semantic analysis reports it; nothing to kill.
                    false
                }
            }
        }
    }
}

#[derive(Default, Clone)]
struct NullabilityCatalog {
    functions: HashMap<String, bool>,
    methods: HashMap<String, bool>,
    qualified_methods: HashMap<(String, String), bool>,
    properties: HashMap<String, bool>,
    qualified_properties: HashMap<(String, String), bool>,
    /// The type parameters of the program's functions and classes. A
    /// declared type can name one, and a use outside the declaration cannot
    /// tell whether it is specialized to a nullable type.
    type_params: BTreeSet<String>,
}

#[derive(Default, Clone)]
struct MemberTypeCatalog {
    functions: HashMap<String, TypeRef>,
    methods: HashMap<(String, String), TypeRef>,
    properties: HashMap<(String, String), TypeRef>,
}

struct FlowCatalog {
    mutations: MutationCatalog,
    nullability: Arc<NullabilityCatalog>,
    member_types: Arc<MemberTypeCatalog>,
}

impl FlowCatalog {
    fn from_program(program: &Program) -> Self {
        Self {
            mutations: MutationCatalog::from_program(program),
            nullability: Arc::new(NullabilityCatalog::from_program(program)),
            member_types: Arc::new(MemberTypeCatalog::from_program(program)),
        }
    }
}

impl MemberTypeCatalog {
    fn from_program(program: &Program) -> Self {
        let mut catalog = Self::default();
        for item in &program.items {
            if let Item::Function(function) = item {
                if let Some(return_type) = &function.return_type {
                    catalog
                        .functions
                        .insert(function.name.clone(), return_type.clone());
                }
            }
            let Item::Class(class) = item else {
                continue;
            };
            let self_type = TypeRef::named(&class.name);
            for member in &class.members {
                match member {
                    crate::ast::ClassMember::Method(method) => {
                        if let Some(return_type) = &method.return_type {
                            catalog.methods.insert(
                                (class.name.clone(), method.name.clone()),
                                return_type.resolve_self_in(&self_type),
                            );
                        }
                        if method.name == "__construct" {
                            for parameter in method
                                .params
                                .iter()
                                .filter(|parameter| parameter.constructor_role.is_promoted())
                            {
                                catalog.properties.insert(
                                    (class.name.clone(), parameter.name.clone()),
                                    parameter.ty.resolve_self_in(&self_type),
                                );
                            }
                        }
                    }
                    crate::ast::ClassMember::Property(property) => {
                        catalog.properties.insert(
                            (class.name.clone(), property.name.clone()),
                            property.ty.resolve_self_in(&self_type),
                        );
                    }
                    crate::ast::ClassMember::Constant(_) | crate::ast::ClassMember::Uses(_) => {}
                }
            }
        }
        catalog
    }
}

impl NullabilityCatalog {
    fn from_program(program: &Program) -> Self {
        let mut catalog = Self::default();
        for item in &program.items {
            match item {
                Item::Function(function) => {
                    catalog.record_type_params(&function.type_params);
                    if let Some(non_null) = declared_return_is_non_null(function, &[]) {
                        catalog.functions.insert(function.name.clone(), non_null);
                    }
                }
                Item::Class(class) => {
                    catalog.record_type_params(&class.type_params);
                    for member in &class.members {
                        match member {
                            crate::ast::ClassMember::Method(method) => {
                                catalog.record_type_params(&method.type_params);
                                if let Some(non_null) =
                                    declared_return_is_non_null(method, &class.type_params)
                                {
                                    merge_guarantee(
                                        catalog.methods.entry(method.name.clone()),
                                        non_null,
                                    );
                                    catalog.qualified_methods.insert(
                                        (class.name.clone(), method.name.clone()),
                                        non_null,
                                    );
                                }
                                if method.name == "__construct" {
                                    for parameter in method.params.iter().filter(|parameter| {
                                        parameter.constructor_role.is_promoted()
                                    }) {
                                        catalog.record_property(
                                            &class.name,
                                            &parameter.name,
                                            declared_type_is_non_null(
                                                &parameter.ty,
                                                class
                                                    .type_params
                                                    .iter()
                                                    .map(|param| param.name.as_str()),
                                            ),
                                        );
                                    }
                                }
                            }
                            crate::ast::ClassMember::Property(property) => {
                                catalog.record_property(
                                    &class.name,
                                    &property.name,
                                    declared_type_is_non_null(
                                        &property.ty,
                                        class.type_params.iter().map(|param| param.name.as_str()),
                                    ),
                                );
                            }
                            crate::ast::ClassMember::Constant(_)
                            | crate::ast::ClassMember::Uses(_) => {}
                        }
                    }
                }
                Item::Enum(_)
                | Item::Interface(_)
                | Item::Trait(_)
                | Item::Constant(_)
                | Item::ExternBlock(_)
                | Item::ForeignAggregate(_)
                | Item::Statement(_) => {}
            }
        }
        catalog
    }

    fn record_type_params(&mut self, params: &[crate::ast::TypeParamDecl]) {
        self.type_params
            .extend(params.iter().map(|param| param.name.clone()));
    }

    fn record_property(&mut self, class: &str, property: &str, non_null: bool) {
        merge_guarantee(self.properties.entry(property.to_string()), non_null);
        self.qualified_properties
            .insert((class.to_string(), property.to_string()), non_null);
    }

    fn function_is_non_null(&self, name: &str) -> Option<bool> {
        Builtin::from_name(name)
            .and_then(Builtin::return_is_non_null)
            .or_else(|| self.functions.get(name).copied())
    }

    fn method_is_non_null(&self, method: &str) -> Option<bool> {
        // An unresolved receiver may be a compiler-known wrapper. Its operation
        // cannot inherit a guarantee from unrelated user methods with that name.
        if SharedHandleKind::ALL
            .into_iter()
            .any(|kind| kind.method_result(method).is_some())
        {
            return None;
        }
        self.methods.get(method).copied()
    }

    fn instance_method_is_non_null(
        &self,
        object: &Expr,
        method: &str,
        resolution: &Resolution,
        state: &State,
    ) -> Option<bool> {
        match expression_member_type(object, resolution, Some(state)) {
            Some(ty) => match method_owner(&ty, method) {
                MemberOwner::Declared(class) => self
                    .qualified_methods
                    .get(&(class, method.to_string()))
                    .copied(),
                // Intrinsic flow facts remain conservative. User declarations
                // must never supply facts for a compiler-owned operation.
                MemberOwner::CompilerKnown => None,
            },
            None => self.method_is_non_null(method),
        }
    }

    fn static_method_is_non_null(
        &self,
        qualifier: &crate::ast::StaticQualifier,
        method: &str,
        resolution: &Resolution,
    ) -> Option<bool> {
        if let Some(class) = static_qualifier_class_name(qualifier, resolution) {
            self.qualified_methods
                .get(&(class, method.to_string()))
                .copied()
                .or_else(|| self.method_is_non_null(method))
        } else {
            self.method_is_non_null(method)
        }
    }

    fn property_is_non_null(&self, property: &str) -> Option<bool> {
        if SharedHandleKind::ALL
            .into_iter()
            .any(|kind| kind.projects_payload_property(property))
        {
            return None;
        }
        self.properties.get(property).copied()
    }

    fn instance_property_is_non_null(
        &self,
        object: &Expr,
        property: &str,
        resolution: &Resolution,
        state: &State,
    ) -> Option<bool> {
        match expression_member_type(object, resolution, Some(state)) {
            Some(ty) => match property_owner(&ty, property) {
                MemberOwner::Declared(class) => self
                    .qualified_properties
                    .get(&(class, property.to_string()))
                    .copied(),
                MemberOwner::CompilerKnown => None,
            },
            None => self.property_is_non_null(property),
        }
    }

    fn static_property_is_non_null(
        &self,
        qualifier: &crate::ast::StaticQualifier,
        property: &str,
        resolution: &Resolution,
    ) -> Option<bool> {
        if let Some(class) = static_qualifier_class_name(qualifier, resolution) {
            self.qualified_properties
                .get(&(class, property.to_string()))
                .copied()
                .or_else(|| self.property_is_non_null(property))
        } else {
            self.property_is_non_null(property)
        }
    }
}

fn declared_return_is_non_null(
    function: &FunctionDecl,
    enclosing_type_params: &[crate::ast::TypeParamDecl],
) -> Option<bool> {
    function.return_type.as_ref().map(|ty| {
        declared_type_is_non_null(
            ty,
            enclosing_type_params
                .iter()
                .chain(&function.type_params)
                .map(|param| param.name.as_str()),
        )
    })
}

/// Bare type parameters can specialize to nullable values; enclosing a type
/// parameter in a non-null aggregate does not make the aggregate nullable.
fn declared_type_is_non_null<'a>(
    mut ty: &TypeRef,
    mut type_params: impl Iterator<Item = &'a str>,
) -> bool {
    loop {
        if ty.nullable {
            return false;
        }
        let Some(grouped) = &ty.grouped else {
            return !type_params.any(|name| name == ty.name);
        };
        ty = &grouped.inner;
    }
}

fn merge_guarantee(entry: std::collections::hash_map::Entry<'_, String, bool>, incoming: bool) {
    entry
        .and_modify(|existing| *existing &= incoming)
        .or_insert(incoming);
}

impl MutationCatalog {
    fn from_program(program: &Program) -> Self {
        let mut catalog = Self::default();
        let classes = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Class(class) => Some(class.name.clone()),
                _ => None,
            })
            .collect();
        for item in &program.items {
            match item {
                Item::Function(function) => merge_parameter_modes(
                    catalog.functions.entry(function.name.clone()).or_default(),
                    &function.params,
                    &classes,
                    None,
                ),
                Item::Class(class) => {
                    for member in &class.members {
                        let crate::ast::ClassMember::Method(method) = member else {
                            continue;
                        };
                        let modes = parameter_modes(&method.params, &classes, Some(&class.name));
                        merge_modes(
                            catalog.methods.entry(method.name.clone()).or_default(),
                            &modes,
                        );
                        merge_modes(
                            catalog
                                .qualified_methods
                                .entry((class.name.clone(), method.name.clone()))
                                .or_default(),
                            &modes,
                        );
                        if method.name == "__construct" {
                            merge_modes(
                                catalog.constructors.entry(class.name.clone()).or_default(),
                                &modes,
                            );
                        }
                    }
                }
                Item::Enum(_)
                | Item::Interface(_)
                | Item::Trait(_)
                | Item::Constant(_)
                | Item::ExternBlock(_)
                | Item::ForeignAggregate(_)
                | Item::Statement(_) => {}
            }
        }
        catalog
    }

    fn function_modes(&self, name: &str) -> Option<&ParamModes> {
        self.functions.get(name)
    }

    fn method_modes(&self, method: &str) -> Option<&ParamModes> {
        self.methods.get(method)
    }

    fn instance_method_modes(
        &self,
        object: &Expr,
        method: &str,
        resolution: &Resolution,
        state: &State,
    ) -> Option<&ParamModes> {
        match expression_member_type(object, resolution, Some(state)) {
            Some(ty) => match method_owner(&ty, method) {
                MemberOwner::Declared(class) => {
                    self.qualified_methods.get(&(class, method.to_string()))
                }
                MemberOwner::CompilerKnown => None,
            },
            None => self.method_modes(method),
        }
    }

    fn static_method_modes(
        &self,
        qualifier: &crate::ast::StaticQualifier,
        method: &str,
        resolution: &Resolution,
    ) -> Option<&ParamModes> {
        if let Some(class) = static_qualifier_class_name(qualifier, resolution) {
            self.qualified_methods
                .get(&(class, method.to_string()))
                .or_else(|| self.methods.get(method))
        } else {
            self.method_modes(method)
        }
    }

    fn constructor_modes(&self, class: &str) -> Option<&ParamModes> {
        self.constructors.get(class)
    }
}

fn merge_parameter_modes(
    target: &mut ParamModes,
    parameters: &[Param],
    classes: &crate::collections::HashSet<String>,
    declaring_class: Option<&str>,
) {
    let modes = parameter_modes(parameters, classes, declaring_class);
    merge_modes(target, &modes);
}

fn parameter_modes(
    parameters: &[Param],
    classes: &crate::collections::HashSet<String>,
    declaring_class: Option<&str>,
) -> ParamModes {
    ParamModes {
        names: parameters
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect(),
        mutable: parameters
            .iter()
            .map(|parameter| {
                parameter.writable
                    || (parameter.take
                        && crate::ownership::type_ref_is_move_type(
                            &parameter.ty,
                            classes,
                            declaring_class,
                        ))
            })
            .collect(),
    }
}

fn merge_modes(target: &mut ParamModes, incoming: &ParamModes) {
    let fresh = target.mutable.is_empty() && target.names.is_empty();
    if target.mutable.len() < incoming.mutable.len() {
        target.mutable.resize(incoming.mutable.len(), false);
    }
    for (index, mutable) in incoming.mutable.iter().enumerate() {
        target.mutable[index] |= mutable;
    }
    // Parameter names are usable only when every merged callable agrees on them;
    // an overloaded unqualified method name with differing parameter names leaves
    // the names ambiguous, so blank them and fall back to conservative handling.
    if fresh {
        target.names = incoming.names.clone();
    } else if target.names != incoming.names {
        target.names.clear();
    }
}

pub fn analyze_program(program: &Program) -> FactsByUse {
    let mut facts = HashMap::default();
    let catalog = FlowCatalog::from_program(program);
    let top_level_span = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Statement(statement) => Some(statement_span(statement)),
            _ => None,
        })
        .reduce(Span::merge)
        .unwrap_or_default();
    let top_level = Block {
        statements: program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Statement(statement) => Some(statement.clone()),
                _ => None,
            })
            .collect(),
        span: top_level_span,
    };
    if !top_level.statements.is_empty() {
        let resolution = Resolver::resolve(
            &top_level,
            &[],
            None,
            None,
            &catalog.nullability,
            &catalog.member_types,
            BTreeSet::new(),
        );
        analyze_body(
            &top_level,
            top_level_span,
            &resolution,
            &mut facts,
            &catalog,
        );
    }

    let mut functions = Vec::new();
    for item in &program.items {
        let (class, owner, type_params, members, context) = match item {
            Item::Function(function) => {
                functions.push((Cow::Borrowed(function), None, &[][..], None));
                continue;
            }
            Item::Class(class) => (
                Some(class),
                &class.name,
                &class.type_params,
                &class.members,
                PropertyHookContext::Class,
            ),
            Item::Trait(declaration) => (
                None,
                &declaration.name,
                &declaration.type_params,
                &declaration.members,
                PropertyHookContext::Trait,
            ),
            Item::Enum(_)
            | Item::Interface(_)
            | Item::Constant(_)
            | Item::ExternBlock(_)
            | Item::ForeignAggregate(_)
            | Item::Statement(_) => continue,
        };
        for callable in members
            .iter()
            .flat_map(|member| member_callables(member, context))
        {
            let constructed = class.filter(|_| callable.name == "__construct");
            functions.push((
                callable,
                Some(owner.as_str()),
                type_params.as_slice(),
                constructed,
            ));
        }
    }
    let mut workers = vec![(); crate::parallel::body_workers(functions.len())];
    let found = crate::parallel::map_with(&mut workers, functions.len(), |(), index| {
        let (function, owner, type_params, constructed) = &functions[index];
        let mut facts = HashMap::default();
        analyze_function(
            function,
            *owner,
            type_params,
            *constructed,
            &mut facts,
            &catalog,
        );
        facts
    });
    for found in found {
        facts.extend(found);
    }
    facts
}

fn statement_span(statement: &Stmt) -> Span {
    match statement {
        Stmt::Block(block) => block.span,
        Stmt::Unsafe(statement) => statement.span,
        Stmt::VarDecl(declaration) => declaration.span,
        Stmt::Assignment(assignment) => assignment.span,
        Stmt::Echo { span, .. }
        | Stmt::Return { span, .. }
        | Stmt::Break { span }
        | Stmt::Continue { span }
        | Stmt::Expr { span, .. } => *span,
        Stmt::If(statement) => statement.span,
        Stmt::While(statement) => statement.span,
        Stmt::DoWhile(statement) => statement.span,
        Stmt::For(statement) => statement.span,
        Stmt::Foreach(statement) => statement.span,
        Stmt::Increment(statement) => statement.span,
        Stmt::Throw(statement) => statement.span,
        Stmt::Try(statement) => statement.span,
    }
}

fn analyze_function(
    function: &FunctionDecl,
    current_class: Option<&str>,
    enclosing_type_params: &[crate::ast::TypeParamDecl],
    constructor_class: Option<&crate::ast::ClassDecl>,
    facts: &mut FactsByUse,
    catalog: &FlowCatalog,
) {
    let Some(body) = function.body.as_block() else {
        return;
    };
    let resolution = Resolver::resolve(
        body,
        &function.params,
        current_class,
        constructor_class,
        &catalog.nullability,
        &catalog.member_types,
        enclosing_type_params
            .iter()
            .chain(&function.type_params)
            .map(|param| param.name.clone())
            .collect(),
    );
    analyze_body(body, function.span, &resolution, facts, catalog);
}

fn analyze_body(
    body: &Block,
    span: Span,
    resolution: &Resolution,
    facts: &mut FactsByUse,
    catalog: &FlowCatalog,
) {
    analyze_resolved_body(body, span, resolution, facts, catalog);
    for (closure_body, closure_span) in &resolution.closure_bodies {
        analyze_resolved_body(closure_body, *closure_span, resolution, facts, catalog);
    }
}

fn analyze_resolved_body(
    body: &Block,
    span: Span,
    resolution: &Resolution,
    facts: &mut FactsByUse,
    catalog: &FlowCatalog,
) {
    let graph = build_function_cfg(body, span);
    let analysis = NarrowingAnalysis {
        resolution,
        mutations: &catalog.mutations,
        nullability: &catalog.nullability,
    };
    let result = solve_forward(&graph, &analysis);

    for node_id in result.traversal_order {
        let input = &result.inputs[node_id.0];
        if !input.reachable {
            continue;
        }
        collect_action_facts(
            &graph.nodes[node_id.0].action,
            input,
            resolution,
            &catalog.mutations,
            facts,
        );
    }
}

struct NarrowingAnalysis<'a> {
    resolution: &'a Resolution,
    mutations: &'a MutationCatalog,
    nullability: &'a NullabilityCatalog,
}

impl ForwardAnalysis for NarrowingAnalysis<'_> {
    type State = State;

    fn bottom(&self) -> Self::State {
        State {
            reachable: false,
            facts: SharedMap::default(),
        }
    }

    fn entry_state(&self) -> Self::State {
        State {
            reachable: true,
            facts: self.resolution.entry_facts.clone(),
        }
    }

    fn transfer(&self, node: &Node<'_>, input: &Self::State) -> Self::State {
        if !input.reachable {
            return input.clone();
        }
        let mut output = input.clone();
        match &node.action {
            NodeAction::Assume { condition, truth } => apply_condition_with_effects(
                condition,
                *truth,
                &mut output,
                self.resolution,
                self.mutations,
            ),
            NodeAction::Statement(statement) => transfer_statement(
                statement,
                &mut output,
                self.resolution,
                self.mutations,
                self.nullability,
            ),
            NodeAction::ForInitializer(initializer) => match initializer {
                ForInitializer::VarDecl(declaration) => transfer_declaration(
                    &declaration.bindings,
                    &declaration.initializer,
                    &mut output,
                    self.resolution,
                    self.mutations,
                    self.nullability,
                ),
                ForInitializer::Assignment(assignment) => transfer_assignment(
                    &assignment.target,
                    &assignment.op,
                    &assignment.value,
                    &mut output,
                    self.resolution,
                    self.mutations,
                    self.nullability,
                ),
            },
            NodeAction::ForIncrement(increment) => match increment {
                ForIncrement::Assignment(assignment) => transfer_assignment(
                    &assignment.target,
                    &assignment.op,
                    &assignment.value,
                    &mut output,
                    self.resolution,
                    self.mutations,
                    self.nullability,
                ),
                ForIncrement::Increment(increment) => {
                    kill_mutated_call_arguments(
                        &increment.target,
                        &mut output,
                        self.resolution,
                        self.mutations,
                    );
                    mark_mutated_scalar_non_null(&increment.target, &mut output, self.resolution)
                }
            },
            NodeAction::Expression(expression) => kill_mutated_call_arguments(
                expression,
                &mut output,
                self.resolution,
                self.mutations,
            ),
            NodeAction::None => {}
        }
        output
    }

    fn join(&self, state: &mut Self::State, incoming: &Self::State) -> bool {
        if !incoming.reachable {
            return false;
        }
        if !state.reachable {
            *state = incoming.clone();
            return true;
        }

        let merged = joined_facts(&state.facts, &incoming.facts);
        if state.facts == merged {
            false
        } else {
            state.facts = merged;
            true
        }
    }
}

fn joined_facts(
    left: &SharedMap<BindingId, Fact>,
    right: &SharedMap<BindingId, Fact>,
) -> SharedMap<BindingId, Fact> {
    left.intersect_with(right, &join_fact)
}

fn joined_state(left: &State, right: &State) -> State {
    State {
        reachable: left.reachable || right.reachable,
        facts: joined_facts(&left.facts, &right.facts),
    }
}

fn join_fact(left: &Fact, right: &Fact) -> Option<Fact> {
    if left == right {
        return Some(left.clone());
    }

    match (left, right) {
        (
            Fact::Constructed {
                origins: left,
                tested: left_type,
            },
            Fact::Constructed {
                origins: right,
                tested: right_type,
            },
        ) => Some(Fact::Constructed {
            origins: left.union(right).copied().collect(),
            tested: (left_type == right_type)
                .then(|| left_type.clone())
                .flatten(),
        }),
        (left, right)
            if left.tested_type().is_some() && left.tested_type() == right.tested_type() =>
        {
            Some(Fact::Exact(left.tested_type().unwrap().clone()))
        }
        (left, right) if left.is_non_null() && right.is_non_null() => Some(Fact::NonNull),
        _ => None,
    }
}

fn transfer_statement(
    statement: &Stmt,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    nullability: &NullabilityCatalog,
) {
    match statement {
        Stmt::Block(_) | Stmt::Unsafe(_) => {}
        Stmt::VarDecl(declaration) => transfer_declaration(
            &declaration.bindings,
            &declaration.initializer,
            state,
            resolution,
            mutations,
            nullability,
        ),
        Stmt::Assignment(assignment) => transfer_assignment(
            &assignment.target,
            &assignment.op,
            &assignment.value,
            state,
            resolution,
            mutations,
            nullability,
        ),
        Stmt::Increment(increment) => {
            kill_mutated_call_arguments(&increment.target, state, resolution, mutations);
            mark_mutated_scalar_non_null(&increment.target, state, resolution);
        }
        Stmt::Echo { expr, .. } | Stmt::Expr { expr, .. } => {
            kill_mutated_call_arguments(expr, state, resolution, mutations);
        }
        Stmt::Return { expr, .. } => {
            if let Some(expr) = expr {
                kill_mutated_call_arguments(expr, state, resolution, mutations);
            }
        }
        Stmt::Throw(statement) => {
            kill_mutated_call_arguments(&statement.expr, state, resolution, mutations);
        }
        Stmt::If(_)
        | Stmt::While(_)
        | Stmt::DoWhile(_)
        | Stmt::For(_)
        | Stmt::Foreach(_)
        | Stmt::Try(_)
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => {}
    }
}

fn transfer_declaration(
    bindings: &[crate::ast::VarBinding],
    initializer: &Expr,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    nullability: &NullabilityCatalog,
) {
    kill_mutated_call_arguments(initializer, state, resolution, mutations);
    for declaration in bindings {
        if let Some(binding) = resolution.declarations.get(&declaration.span.start) {
            set_from_value(*binding, initializer, state, resolution, nullability);
        }
    }
}

fn transfer_assignment(
    target: &Expr,
    op: &crate::ast::AssignOp,
    value: &Expr,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    nullability: &NullabilityCatalog,
) {
    kill_mutated_call_arguments(target, state, resolution, mutations);
    kill_mutated_call_arguments(value, state, resolution, mutations);
    if let Some(binding) = place_binding(target, resolution) {
        if matches!(op, crate::ast::AssignOp::Assign) {
            set_from_value(binding, value, state, resolution, nullability);
        } else {
            state.facts.insert(binding, Fact::NonNull);
        }
    }
}

fn mark_mutated_scalar_non_null(target: &Expr, state: &mut State, resolution: &Resolution) {
    if let Some(binding) = place_binding(target, resolution) {
        state.facts.insert(binding, Fact::NonNull);
    }
}

fn kill_target(target: &Expr, state: &mut State, resolution: &Resolution) {
    if matches!(ungroup(target), Expr::This { .. }) {
        kill_constructor_property_facts(state, resolution);
        return;
    }
    if let Some(binding) = place_binding(target, resolution) {
        state.facts.remove(&binding);
    }
}

fn kill_constructor_property_facts(state: &mut State, resolution: &Resolution) {
    for binding in resolution.constructor_properties.values() {
        state.facts.remove(binding);
    }
}

fn apply_condition_with_effects(
    condition: &Expr,
    truth: bool,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
) {
    match ungroup(condition) {
        Expr::Unary {
            op: crate::ast::UnaryOp::Not,
            expr,
            ..
        } => apply_condition_with_effects(expr, !truth, state, resolution, mutations),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::And,
            right,
            ..
        } if truth => {
            apply_condition_with_effects(left, true, state, resolution, mutations);
            apply_condition_with_effects(right, true, state, resolution, mutations);
        }
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Or,
            right,
            ..
        } if !truth => {
            apply_condition_with_effects(left, false, state, resolution, mutations);
            apply_condition_with_effects(right, false, state, resolution, mutations);
        }
        _ => {
            kill_mutated_call_arguments(condition, state, resolution, mutations);
            apply_condition(condition, truth, state, resolution);
        }
    }
}

fn kill_mutated_call_arguments(
    expr: &Expr,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
) {
    if matches!(
        expr,
        Expr::MethodCall { .. }
            | Expr::FunctionCall { .. }
            | Expr::StaticCall { .. }
            | Expr::CallableCall { .. }
            | Expr::New { .. }
    ) {
        kill_exposed_places(expr.span(), state, resolution);
    }
    match expr {
        Expr::PropertyAccess { object, .. }
        | Expr::Grouped { expr: object, .. }
        | Expr::Unsafe { expr: object, .. }
        | Expr::Unary { expr: object, .. }
        | Expr::IsType { expr: object, .. } => {
            kill_mutated_call_arguments(object, state, resolution, mutations)
        }
        Expr::MethodCall {
            object,
            method,
            args,
            null_safe,
            ..
        } => {
            kill_mutated_call_arguments(object, state, resolution, mutations);
            let apply_arguments = |state: &mut State| {
                kill_calls_in_arguments(args, state, resolution, mutations);
                kill_arguments_for_modes(
                    args,
                    mutations.instance_method_modes(object, method, resolution, state),
                    state,
                    resolution,
                );
            };
            match call_execution(*null_safe, object, state, resolution) {
                CallExecution::Never => {}
                CallExecution::Maybe => {
                    let mut evaluated = state.clone();
                    assume_non_null(object, &mut evaluated, resolution);
                    apply_arguments(&mut evaluated);
                    *state = joined_state(state, &evaluated);
                }
                CallExecution::Always => apply_arguments(state),
            }
            if matches!(ungroup(object), Expr::This { .. }) {
                kill_constructor_property_facts(state, resolution);
            }
        }
        Expr::FunctionCall { name, args, .. } => {
            kill_calls_in_arguments(args, state, resolution, mutations);
            kill_arguments_for_modes(args, mutations.function_modes(name), state, resolution);
        }
        Expr::StaticCall {
            qualifier,
            method,
            args,
            ..
        } => {
            kill_calls_in_arguments(args, state, resolution, mutations);
            kill_arguments_for_modes(
                args,
                mutations.static_method_modes(qualifier, method, resolution),
                state,
                resolution,
            );
        }
        Expr::New {
            class_type, args, ..
        } => {
            kill_calls_in_arguments(args, state, resolution, mutations);
            kill_arguments_for_modes(
                args,
                mutations.constructor_modes(&class_type.name),
                state,
                resolution,
            );
        }
        Expr::InterpolatedString { parts, .. } => {
            for part in parts {
                if let crate::ast::InterpolatedStringPart::Expr(expr) = part {
                    kill_mutated_call_arguments(expr, state, resolution, mutations);
                }
            }
        }
        Expr::Array { elements, .. } => {
            for element in elements {
                if let Some(key) = &element.key {
                    kill_mutated_call_arguments(key, state, resolution, mutations);
                }
                kill_mutated_call_arguments(&element.value, state, resolution, mutations);
            }
        }
        Expr::ArrayRepeat { value, count, .. } => {
            kill_mutated_call_arguments(value, state, resolution, mutations);
            kill_mutated_call_arguments(count, state, resolution, mutations);
        }
        Expr::Index {
            collection, index, ..
        } => {
            kill_mutated_call_arguments(collection, state, resolution, mutations);
            kill_mutated_call_arguments(index, state, resolution, mutations);
        }
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::And,
            right,
            ..
        } => kill_short_circuit_effects(left, right, true, state, resolution, mutations),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Or,
            right,
            ..
        } => kill_short_circuit_effects(left, right, false, state, resolution, mutations),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Coalesce,
            right,
            ..
        } => {
            kill_mutated_call_arguments(left, state, resolution, mutations);
            let left_fact = expression_fact(left, state, resolution, &resolution.nullability);
            if left_fact.as_ref().is_some_and(Fact::is_non_null) {
                return;
            }
            if matches!(left_fact, Some(Fact::Null)) {
                kill_mutated_call_arguments(right, state, resolution, mutations);
                return;
            }

            let mut fallback = state.clone();
            if let Some(binding) = place_binding(left, resolution) {
                fallback.facts.insert(binding, Fact::Null);
            }
            kill_mutated_call_arguments(right, &mut fallback, resolution, mutations);
            state.facts = joined_facts(&state.facts, &fallback.facts);
        }
        Expr::Binary { left, right, .. }
        | Expr::Range {
            start: left,
            end: right,
            ..
        } => {
            kill_mutated_call_arguments(left, state, resolution, mutations);
            kill_mutated_call_arguments(right, state, resolution, mutations);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            kill_mutated_call_arguments(scrutinee, state, resolution, mutations);
            let incoming = state.clone();
            let mut outcomes = Vec::new();
            for arm in arms {
                let mut arm_state = incoming.clone();
                if let crate::ast::MatchPattern::Expression(pattern) = &arm.pattern {
                    kill_mutated_call_arguments(pattern, &mut arm_state, resolution, mutations);
                }
                apply_match_pattern_fact(&arm.pattern, scrutinee, &mut arm_state, resolution);
                kill_mutated_call_arguments(&arm.value, &mut arm_state, resolution, mutations);
                outcomes.push(arm_state);
            }
            if let Some(joined) = outcomes
                .into_iter()
                .reduce(|left, right| joined_state(&left, &right))
            {
                *state = joined;
            }
        }
        Expr::When(when) => {
            if let Some(given) = &when.given {
                for statement in &given.block.statements {
                    kill_mutated_calls_in_statement(statement, state, resolution, mutations);
                }
            }
            let incoming = state.clone();
            let mut outcomes = Vec::new();
            for branch in &when.branches {
                let mut branch_state = incoming.clone();
                if let Some(condition) = &branch.condition {
                    kill_mutated_call_arguments(
                        condition,
                        &mut branch_state,
                        resolution,
                        mutations,
                    );
                }
                for statement in &branch.block.statements {
                    kill_mutated_calls_in_statement(
                        statement,
                        &mut branch_state,
                        resolution,
                        mutations,
                    );
                }
                outcomes.push(branch_state);
            }
            if let Some(joined) = outcomes
                .into_iter()
                .reduce(|left, right| joined_state(&left, &right))
            {
                *state = joined;
            }
            if let Some(finally) = &when.finally {
                for statement in &finally.block.statements {
                    kill_mutated_calls_in_statement(statement, state, resolution, mutations);
                }
            }
        }
        Expr::CallableCall { callee, args, .. } => {
            kill_mutated_call_arguments(callee, state, resolution, mutations);
            kill_calls_in_arguments(args, state, resolution, mutations);
            let modes = callable_parameter_modes(callee, args.len(), resolution);
            kill_arguments_for_modes(args, Some(&modes), state, resolution);
        }
        Expr::Variable { .. }
        | Expr::Closure(_)
        | Expr::This { .. }
        | Expr::Identifier { .. }
        | Expr::String { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Null { .. }
        | Expr::StaticMember { .. } => {}
    }
}

fn kill_mutated_calls_in_statement(
    statement: &Stmt,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
) {
    match statement {
        Stmt::Block(block) | Stmt::Unsafe(crate::ast::UnsafeBlock { block, .. }) => {
            for statement in &block.statements {
                kill_mutated_calls_in_statement(statement, state, resolution, mutations);
            }
        }
        Stmt::VarDecl(declaration) => {
            kill_mutated_call_arguments(&declaration.initializer, state, resolution, mutations)
        }
        Stmt::Assignment(assignment) => {
            kill_mutated_call_arguments(&assignment.target, state, resolution, mutations);
            kill_mutated_call_arguments(&assignment.value, state, resolution, mutations);
        }
        Stmt::Echo { expr, .. } | Stmt::Expr { expr, .. } => {
            kill_mutated_call_arguments(expr, state, resolution, mutations)
        }
        Stmt::Return { expr, .. } => {
            if let Some(expr) = expr {
                kill_mutated_call_arguments(expr, state, resolution, mutations);
            }
        }
        Stmt::Throw(statement) => {
            kill_mutated_call_arguments(&statement.expr, state, resolution, mutations)
        }
        Stmt::If(_)
        | Stmt::While(_)
        | Stmt::DoWhile(_)
        | Stmt::For(_)
        | Stmt::Foreach(_)
        | Stmt::Try(_)
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => {}
        Stmt::Increment(increment) => {
            kill_mutated_call_arguments(&increment.target, state, resolution, mutations)
        }
    }
}

fn kill_short_circuit_effects(
    left: &Expr,
    right: &Expr,
    continue_when: bool,
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
) {
    kill_mutated_call_arguments(left, state, resolution, mutations);
    let left_constant = crate::ownership::constant_bool(left);

    let mut evaluated = state.clone();
    apply_condition(left, continue_when, &mut evaluated, resolution);
    kill_mutated_call_arguments(right, &mut evaluated, resolution, mutations);

    match left_constant {
        Some(value) if value == continue_when => *state = evaluated,
        Some(_) => {}
        None => {
            let mut skipped = state.clone();
            apply_condition(left, !continue_when, &mut skipped, resolution);
            *state = joined_state(&skipped, &evaluated);
        }
    }
}

/// Forgets every fact about a place a `WritablePointer` addresses in the unsafe
/// context the call at `call` runs in.
fn kill_exposed_places(call: Span, state: &mut State, resolution: &Resolution) {
    for (context, binding) in &resolution.pointer_exposures {
        if context.contains(call) {
            state.facts.remove(binding);
        }
    }
}

fn kill_calls_in_arguments(
    args: &[Argument],
    state: &mut State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
) {
    for argument in args {
        kill_mutated_call_arguments(&argument.value, state, resolution, mutations);
    }
}

fn kill_arguments_for_modes(
    args: &[Argument],
    modes: Option<&ParamModes>,
    state: &mut State,
    resolution: &Resolution,
) {
    let Some(modes) = modes else {
        return;
    };
    for (index, argument) in args.iter().enumerate() {
        if modes.argument_is_mutating(index, argument) {
            kill_target(&argument.value, state, resolution);
        }
    }
}

fn assume_non_null(expr: &Expr, state: &mut State, resolution: &Resolution) {
    if let Some(binding) = place_binding(expr, resolution) {
        if !state.facts.get(&binding).is_some_and(Fact::is_non_null) {
            state.facts.insert(binding, Fact::NonNull);
        }
    }
}

fn call_execution(
    null_safe: bool,
    receiver: &Expr,
    state: &State,
    resolution: &Resolution,
) -> CallExecution {
    if !null_safe {
        return CallExecution::Always;
    }
    match expression_fact(receiver, state, resolution, &resolution.nullability) {
        Some(Fact::Null) => CallExecution::Never,
        Some(Fact::NonNull | Fact::Exact(_) | Fact::Constructed { .. }) => CallExecution::Always,
        None => CallExecution::Maybe,
    }
}

fn set_from_value(
    binding: BindingId,
    value: &Expr,
    state: &mut State,
    resolution: &Resolution,
    nullability: &NullabilityCatalog,
) {
    let fact = expression_fact(value, state, resolution, nullability);
    if let Some(fact) = fact {
        state.facts.insert(binding, fact);
    } else {
        state.facts.remove(&binding);
    }
}

fn expression_fact(
    value: &Expr,
    state: &State,
    resolution: &Resolution,
    nullability: &NullabilityCatalog,
) -> Option<Fact> {
    let value = ungroup(value);
    match value {
        Expr::Null { .. } => Some(Fact::Null),
        Expr::String { .. }
        | Expr::InterpolatedString { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Array { .. }
        | Expr::ArrayRepeat { .. }
        | Expr::Range { .. }
        | Expr::This { .. }
        | Expr::Unary { .. }
        | Expr::IsType { .. } => Some(Fact::NonNull),
        Expr::New { span, .. } => Some(Fact::Constructed {
            origins: BTreeSet::from([*span]),
            tested: None,
        }),
        Expr::Closure(_) | Expr::CallableCall { .. } | Expr::Match { .. } | Expr::When(_) => None,
        Expr::Index { collection, .. } => element_type(collection, resolution, state)
            .filter(|element| {
                declared_type_is_non_null(
                    element,
                    resolution
                        .type_params
                        .iter()
                        .chain(&nullability.type_params)
                        .map(String::as_str),
                )
            })
            .map(|_| Fact::NonNull),
        Expr::Variable { .. } => variable_binding(value, resolution).and_then(|binding| {
            state.facts.get(&binding).cloned().or_else(|| {
                resolution
                    .declaration_types
                    .get(&binding)
                    .and_then(Option::as_ref)
                    .filter(|ty| {
                        declared_type_is_non_null(
                            ty,
                            resolution.type_params.iter().map(String::as_str),
                        )
                    })
                    .map(|_| Fact::NonNull)
            })
        }),
        Expr::FunctionCall { name, .. } => nullability
            .function_is_non_null(name)
            .filter(|non_null| *non_null)
            .map(|_| Fact::NonNull),
        Expr::MethodCall {
            object,
            method,
            null_safe,
            ..
        } => (!null_safe)
            .then(|| nullability.instance_method_is_non_null(object, method, resolution, state))
            .flatten()
            .filter(|non_null| *non_null)
            .map(|_| Fact::NonNull),
        Expr::StaticCall {
            qualifier, method, ..
        } => nullability
            .static_method_is_non_null(qualifier, method, resolution)
            .filter(|non_null| *non_null)
            .map(|_| Fact::NonNull),
        Expr::PropertyAccess {
            object,
            property,
            null_safe,
            ..
        } => place_binding(value, resolution)
            .and_then(|binding| state.facts.get(&binding).cloned())
            .or_else(|| {
                (!null_safe)
                    .then(|| {
                        nullability
                            .instance_property_is_non_null(object, property, resolution, state)
                    })
                    .flatten()
                    .filter(|non_null| *non_null)
                    .map(|_| Fact::NonNull)
            }),
        Expr::StaticMember {
            qualifier, member, ..
        } => nullability
            .static_property_is_non_null(qualifier, member, resolution)
            .filter(|non_null| *non_null)
            .map(|_| Fact::NonNull),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Coalesce,
            right,
            ..
        } => {
            let left = expression_fact(left, state, resolution, nullability);
            let right = expression_fact(right, state, resolution, nullability);
            match (left, right) {
                (Some(fact), _) if fact.is_non_null() => Some(fact),
                (Some(Fact::Null), selected) => selected,
                (None, Some(fact)) if fact.is_non_null() => Some(Fact::NonNull),
                _ => None,
            }
        }
        Expr::Binary { .. } => Some(Fact::NonNull),
        Expr::Identifier { .. } | Expr::Grouped { .. } | Expr::Unsafe { .. } => None,
    }
}

fn apply_condition(condition: &Expr, truth: bool, state: &mut State, resolution: &Resolution) {
    match ungroup(condition) {
        Expr::Unary {
            op: crate::ast::UnaryOp::Not,
            expr,
            ..
        } => apply_condition(expr, !truth, state, resolution),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::And,
            right,
            ..
        } if truth => {
            apply_condition(left, true, state, resolution);
            apply_condition(right, true, state, resolution);
        }
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Or,
            right,
            ..
        } if !truth => {
            apply_condition(left, false, state, resolution);
            apply_condition(right, false, state, resolution);
        }
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Equal | crate::ast::BinaryOp::NotEqual,
            right,
            ..
        } => {
            let equality = matches!(
                ungroup(condition),
                Expr::Binary {
                    op: crate::ast::BinaryOp::Equal,
                    ..
                }
            );
            let non_null = truth != equality;
            let variable = match (ungroup(left), ungroup(right)) {
                (_, Expr::Null { .. }) => place_binding(left, resolution),
                (Expr::Null { .. }, _) => place_binding(right, resolution),
                _ => None,
            };
            if let Some(variable) = variable {
                if !non_null || !state.facts.get(&variable).is_some_and(Fact::is_non_null) {
                    state
                        .facts
                        .insert(variable, if non_null { Fact::NonNull } else { Fact::Null });
                }
            }
        }
        Expr::IsType { expr, ty, .. } if truth => {
            if let Some(variable) = place_binding(expr, resolution) {
                let previous = state.facts.remove(&variable).unwrap_or(Fact::NonNull);
                state
                    .facts
                    .insert(variable, previous.refine_type(ty.clone()));
            }
        }
        _ => {}
    }
}

fn collect_action_facts(
    action: &NodeAction<'_>,
    state: &State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    facts: &mut FactsByUse,
) {
    match action {
        NodeAction::Statement(statement) => {
            collect_statement(statement, state, resolution, mutations, facts)
        }
        NodeAction::Expression(expression)
        | NodeAction::Assume {
            condition: expression,
            ..
        } => {
            collect_expr(expression, state, resolution, mutations, facts);
        }
        NodeAction::ForInitializer(initializer) => match initializer {
            ForInitializer::VarDecl(declaration) => {
                collect_expr(
                    &declaration.initializer,
                    state,
                    resolution,
                    mutations,
                    facts,
                );
            }
            ForInitializer::Assignment(assignment) => {
                let state = collect_expr(&assignment.target, state, resolution, mutations, facts);
                collect_expr(&assignment.value, &state, resolution, mutations, facts);
            }
        },
        NodeAction::ForIncrement(increment) => match increment {
            ForIncrement::Increment(increment) => {
                collect_expr(&increment.target, state, resolution, mutations, facts);
            }
            ForIncrement::Assignment(assignment) => {
                let state = collect_expr(&assignment.target, state, resolution, mutations, facts);
                collect_expr(&assignment.value, &state, resolution, mutations, facts);
            }
        },
        NodeAction::None => {}
    }
}

fn collect_statement(
    statement: &Stmt,
    state: &State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    facts: &mut FactsByUse,
) {
    match statement {
        Stmt::Block(_) | Stmt::Unsafe(_) => {}
        Stmt::VarDecl(declaration) => {
            collect_expr(
                &declaration.initializer,
                state,
                resolution,
                mutations,
                facts,
            );
        }
        Stmt::Assignment(assignment) => {
            let state = collect_expr(&assignment.target, state, resolution, mutations, facts);
            collect_expr(&assignment.value, &state, resolution, mutations, facts);
        }
        Stmt::Echo { expr, .. } | Stmt::Expr { expr, .. } => {
            collect_expr(expr, state, resolution, mutations, facts);
        }
        Stmt::Return { expr, .. } => {
            if let Some(expr) = expr {
                collect_expr(expr, state, resolution, mutations, facts);
            }
        }
        Stmt::Throw(statement) => {
            collect_expr(&statement.expr, state, resolution, mutations, facts);
        }
        Stmt::Increment(increment) => {
            collect_expr(&increment.target, state, resolution, mutations, facts);
        }
        Stmt::If(_)
        | Stmt::While(_)
        | Stmt::DoWhile(_)
        | Stmt::For(_)
        | Stmt::Foreach(_)
        | Stmt::Try(_)
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => {}
    }
}

fn collect_expr(
    expr: &Expr,
    state: &State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    facts: &mut FactsByUse,
) -> State {
    if let Expr::Variable { span, .. } = expr {
        if let Some(binding) = resolution.uses.get(span) {
            if let Some(fact) = state.facts.get(binding) {
                facts.insert(*span, fact.clone());
            }
        }
        return state.clone();
    }

    match expr {
        Expr::PropertyAccess { object, span, .. } => {
            if let Some(binding) = resolution.property_uses.get(span) {
                if let Some(fact) = state.facts.get(binding) {
                    facts.insert(*span, fact.clone());
                }
            }
            collect_expr(object, state, resolution, mutations, facts)
        }
        Expr::Grouped { expr: object, .. }
        | Expr::Unsafe { expr: object, .. }
        | Expr::Unary { expr: object, .. }
        | Expr::IsType { expr: object, .. } => {
            collect_expr(object, state, resolution, mutations, facts)
        }
        Expr::MethodCall {
            object,
            method,
            args,
            null_safe,
            ..
        } => {
            let state = collect_expr(object, state, resolution, mutations, facts);
            let collect_arguments = |state: &State, facts: &mut FactsByUse| {
                let mut state = collect_expr_sequence(args, state, resolution, mutations, facts);
                let modes = mutations.instance_method_modes(object, method, resolution, &state);
                kill_arguments_for_modes(args, modes, &mut state, resolution);
                state
            };
            let mut result = match call_execution(*null_safe, object, &state, resolution) {
                CallExecution::Never => state,
                CallExecution::Maybe => {
                    let mut evaluated = state.clone();
                    assume_non_null(object, &mut evaluated, resolution);
                    let evaluated = collect_arguments(&evaluated, facts);
                    joined_state(&state, &evaluated)
                }
                CallExecution::Always => collect_arguments(&state, facts),
            };
            if matches!(ungroup(object), Expr::This { .. }) {
                kill_constructor_property_facts(&mut result, resolution);
            }
            result
        }
        Expr::FunctionCall { name, args, .. } => {
            let mut state = collect_expr_sequence(args, state, resolution, mutations, facts);
            kill_arguments_for_modes(args, mutations.function_modes(name), &mut state, resolution);
            state
        }
        Expr::StaticCall {
            qualifier,
            method,
            args,
            ..
        } => {
            let mut state = collect_expr_sequence(args, state, resolution, mutations, facts);
            kill_arguments_for_modes(
                args,
                mutations.static_method_modes(qualifier, method, resolution),
                &mut state,
                resolution,
            );
            state
        }
        Expr::New {
            class_type, args, ..
        } => {
            let mut state = collect_expr_sequence(args, state, resolution, mutations, facts);
            kill_arguments_for_modes(
                args,
                mutations.constructor_modes(&class_type.name),
                &mut state,
                resolution,
            );
            state
        }
        Expr::InterpolatedString { parts, .. } => {
            let mut state = state.clone();
            for part in parts {
                if let crate::ast::InterpolatedStringPart::Expr(expr) = part {
                    state = collect_expr(expr, &state, resolution, mutations, facts);
                }
            }
            state
        }
        Expr::Array { elements, .. } => {
            let mut state = state.clone();
            for element in elements {
                if let Some(key) = &element.key {
                    state = collect_expr(key, &state, resolution, mutations, facts);
                }
                state = collect_expr(&element.value, &state, resolution, mutations, facts);
            }
            state
        }
        Expr::ArrayRepeat { value, count, .. } => {
            let state = collect_expr(value, state, resolution, mutations, facts);
            collect_expr(count, &state, resolution, mutations, facts)
        }
        Expr::Index {
            collection, index, ..
        } => {
            let state = collect_expr(collection, state, resolution, mutations, facts);
            collect_expr(index, &state, resolution, mutations, facts)
        }
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::And,
            right,
            ..
        } => collect_short_circuit(left, right, true, state, resolution, mutations, facts),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Or,
            right,
            ..
        } => collect_short_circuit(left, right, false, state, resolution, mutations, facts),
        Expr::Binary {
            left,
            op: crate::ast::BinaryOp::Coalesce,
            right,
            ..
        } => {
            let left_state = collect_expr(left, state, resolution, mutations, facts);
            let left_fact = expression_fact(left, &left_state, resolution, &resolution.nullability);
            let mut fallback_input = left_state.clone();
            if !left_fact.as_ref().is_some_and(Fact::is_non_null) {
                if let Some(binding) = place_binding(left, resolution) {
                    fallback_input.facts.insert(binding, Fact::Null);
                }
            }
            let fallback = collect_expr(right, &fallback_input, resolution, mutations, facts);
            match left_fact {
                Some(Fact::NonNull | Fact::Exact(_) | Fact::Constructed { .. }) => left_state,
                Some(Fact::Null) => fallback,
                None => State {
                    reachable: left_state.reachable || fallback.reachable,
                    facts: joined_facts(&left_state.facts, &fallback.facts),
                },
            }
        }
        Expr::Binary { left, right, .. }
        | Expr::Range {
            start: left,
            end: right,
            ..
        } => {
            let state = collect_expr(left, state, resolution, mutations, facts);
            collect_expr(right, &state, resolution, mutations, facts)
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            let incoming = collect_expr(scrutinee, state, resolution, mutations, facts);
            let mut outcomes = Vec::new();
            for arm in arms {
                let mut arm_state = incoming.clone();
                if let crate::ast::MatchPattern::Expression(pattern) = &arm.pattern {
                    arm_state = collect_expr(pattern, &arm_state, resolution, mutations, facts);
                }
                apply_match_pattern_fact(&arm.pattern, scrutinee, &mut arm_state, resolution);
                outcomes.push(collect_expr(
                    &arm.value, &arm_state, resolution, mutations, facts,
                ));
            }
            outcomes
                .into_iter()
                .reduce(|left, right| joined_state(&left, &right))
                .unwrap_or(incoming)
        }
        Expr::When(when) => {
            let mut incoming = state.clone();
            if let Some(given) = &when.given {
                for statement in &given.block.statements {
                    collect_statement(statement, &incoming, resolution, mutations, facts);
                }
            }
            let mut outcomes = Vec::new();
            for branch in &when.branches {
                let mut branch_state = incoming.clone();
                if let Some(condition) = &branch.condition {
                    branch_state =
                        collect_expr(condition, &branch_state, resolution, mutations, facts);
                }
                for statement in &branch.block.statements {
                    collect_statement(statement, &branch_state, resolution, mutations, facts);
                }
                outcomes.push(branch_state);
            }
            incoming = outcomes
                .into_iter()
                .reduce(|left, right| joined_state(&left, &right))
                .unwrap_or(incoming);
            if let Some(finally) = &when.finally {
                for statement in &finally.block.statements {
                    collect_statement(statement, &incoming, resolution, mutations, facts);
                }
            }
            incoming
        }
        Expr::CallableCall { callee, args, .. } => {
            let mut state = collect_expr(callee, state, resolution, mutations, facts);
            state = collect_expr_sequence(args, &state, resolution, mutations, facts);
            let modes = callable_parameter_modes(callee, args.len(), resolution);
            kill_arguments_for_modes(args, Some(&modes), &mut state, resolution);
            state
        }
        Expr::This { .. }
        | Expr::Closure(_)
        | Expr::Identifier { .. }
        | Expr::String { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Null { .. }
        | Expr::StaticMember { .. }
        | Expr::Variable { .. } => state.clone(),
    }
}

fn collect_short_circuit(
    left: &Expr,
    right: &Expr,
    continue_when: bool,
    state: &State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    facts: &mut FactsByUse,
) -> State {
    collect_expr(left, state, resolution, mutations, facts);
    let mut evaluated = state.clone();
    apply_condition_with_effects(left, continue_when, &mut evaluated, resolution, mutations);
    collect_expr(right, &evaluated, resolution, mutations, facts);

    let mut result = state.clone();
    kill_short_circuit_effects(
        left,
        right,
        continue_when,
        &mut result,
        resolution,
        mutations,
    );
    result
}

fn collect_expr_sequence(
    arguments: &[Argument],
    state: &State,
    resolution: &Resolution,
    mutations: &MutationCatalog,
    facts: &mut FactsByUse,
) -> State {
    arguments.iter().fold(state.clone(), |state, argument| {
        collect_expr(&argument.value, &state, resolution, mutations, facts)
    })
}

fn variable_binding(expr: &Expr, resolution: &Resolution) -> Option<BindingId> {
    let Expr::Variable { span, .. } = ungroup(expr) else {
        return None;
    };
    resolution.uses.get(span).copied()
}

fn place_binding(expr: &Expr, resolution: &Resolution) -> Option<BindingId> {
    variable_binding(expr, resolution).or_else(|| {
        let Expr::PropertyAccess { span, .. } = ungroup(expr) else {
            return None;
        };
        resolution.property_uses.get(span).copied()
    })
}

fn callable_parameter_modes(expr: &Expr, arity: usize, resolution: &Resolution) -> ParamModes {
    let function = match ungroup(expr) {
        Expr::Variable { .. } => {
            let Some(binding) = variable_binding(expr, resolution) else {
                return unknown_callable_modes(arity);
            };
            if let Some(modes) = resolution.declaration_callable_modes.get(&binding) {
                return modes.clone();
            }
            let Some(function) = resolution
                .declaration_types
                .get(&binding)
                .and_then(Option::as_ref)
                .and_then(function_type_ref)
            else {
                return unknown_callable_modes(arity);
            };
            function
        }
        Expr::Closure(closure) => {
            return closure_parameter_modes(closure);
        }
        _ => return unknown_callable_modes(arity),
    };
    ParamModes {
        names: Vec::new(),
        mutable: function
            .parameters
            .iter()
            .map(|parameter| {
                parameter.ownership_mode != crate::types::FunctionTypeParameterMode::Readonly
            })
            .collect(),
    }
}

fn closure_parameter_modes(closure: &crate::ast::ClosureExpression) -> ParamModes {
    ParamModes {
        names: Vec::new(),
        mutable: closure
            .parameters
            .iter()
            .map(|parameter| parameter.writable || parameter.take)
            .collect(),
    }
}

fn unknown_callable_modes(arity: usize) -> ParamModes {
    ParamModes {
        names: Vec::new(),
        mutable: vec![true; arity],
    }
}

fn inferred_callable_parameter_modes(expr: &Expr, resolution: &Resolution) -> Option<ParamModes> {
    match ungroup(expr) {
        Expr::Closure(closure) => Some(closure_parameter_modes(closure)),
        Expr::Variable { .. } => variable_binding(expr, resolution)
            .and_then(|binding| resolution.declaration_callable_modes.get(&binding).cloned())
            .or_else(|| {
                let binding = variable_binding(expr, resolution)?;
                let function = resolution
                    .declaration_types
                    .get(&binding)
                    .and_then(Option::as_ref)
                    .and_then(function_type_ref)?;
                Some(ParamModes {
                    names: Vec::new(),
                    mutable: function
                        .parameters
                        .iter()
                        .map(|parameter| {
                            parameter.ownership_mode
                                != crate::types::FunctionTypeParameterMode::Readonly
                        })
                        .collect(),
                })
            }),
        _ => None,
    }
}

fn function_type_ref(ty: &TypeRef) -> Option<&crate::types::FunctionTypeRef> {
    if let Some(grouped) = &ty.grouped {
        return function_type_ref(&grouped.inner);
    }
    ty.function.as_deref()
}

fn apply_match_pattern_fact(
    pattern: &crate::ast::MatchPattern,
    scrutinee: &Expr,
    state: &mut State,
    resolution: &Resolution,
) {
    let Some(binding) = place_binding(scrutinee, resolution) else {
        return;
    };
    match pattern {
        crate::ast::MatchPattern::Expression(expr)
            if matches!(ungroup(expr), Expr::Null { .. }) =>
        {
            state.facts.insert(binding, Fact::Null);
        }
        crate::ast::MatchPattern::TypeBinding { ty, .. } => {
            let previous = state.facts.remove(&binding).unwrap_or(Fact::NonNull);
            state
                .facts
                .insert(binding, previous.refine_type(ty.clone()));
        }
        crate::ast::MatchPattern::EnumCase { .. } => {
            state.facts.insert(binding, Fact::NonNull);
        }
        crate::ast::MatchPattern::Default { .. } | crate::ast::MatchPattern::Expression(_) => {}
    }
}

enum MemberOwner {
    Declared(String),
    CompilerKnown,
}

fn shared_member_type(ty: &TypeRef) -> Option<(SharedHandleKind, &TypeRef)> {
    let kind = SharedHandleKind::from_source_name(&ty.name)?;
    Some((kind, ty.type_arguments().next()?))
}

fn method_owner(ty: &TypeRef, method: &str) -> MemberOwner {
    if let Some((kind, payload)) = shared_member_type(ty) {
        if kind.method_result(method).is_some() || !kind.forwards_payload() {
            return MemberOwner::CompilerKnown;
        }
        return method_owner(payload, method);
    }
    MemberOwner::Declared(ty.name.clone())
}

fn property_owner(ty: &TypeRef, property: &str) -> MemberOwner {
    if let Some((kind, payload)) = shared_member_type(ty) {
        if kind.projects_payload_property(property) || !kind.forwards_payload() {
            return MemberOwner::CompilerKnown;
        }
        return property_owner(payload, property);
    }
    MemberOwner::Declared(ty.name.clone())
}

/// Preserve the receiver's type identity separately from its nullability fact.
/// In particular, a shared construction owns a wrapper, not its payload class.
fn expression_member_type(
    expr: &Expr,
    resolution: &Resolution,
    state: Option<&State>,
) -> Option<TypeRef> {
    match ungroup(expr) {
        Expr::New {
            class_type,
            shared,
            args,
            ..
        } => {
            if *shared {
                return Some(TypeRef::generic(
                    SharedHandleKind::SharedReference.source_name(),
                    vec![class_type.clone()],
                ));
            }
            if SharedHandleKind::from_source_name(&class_type.name)
                .is_some_and(SharedHandleKind::is_directly_constructible)
                && class_type.type_argument_count() == 0
            {
                let payload = expression_member_type(&args.first()?.value, resolution, state)?;
                return Some(TypeRef::generic(&class_type.name, vec![payload]));
            }
            Some(class_type.clone())
        }
        Expr::This { .. } => resolution.current_class.as_ref().map(TypeRef::named),
        Expr::Variable { .. } => {
            let binding = variable_binding(expr, resolution)?;
            if let Some(ty) = state
                .and_then(|state| state.facts.get(&binding))
                .and_then(Fact::tested_type)
            {
                return Some(ty.resolve_self_in(&TypeRef::named(
                    resolution.current_class.as_deref().unwrap_or(&ty.name),
                )));
            }
            resolution.declaration_member_types.get(&binding).cloned()
        }
        Expr::FunctionCall { name, .. } => resolution.member_types.functions.get(name).cloned(),
        Expr::PropertyAccess {
            object,
            property,
            null_safe,
            ..
        } => {
            let receiver = expression_member_type(object, resolution, state)?;
            if let Some((kind, payload)) = shared_member_type(&receiver) {
                if kind.projects_payload_property(property) {
                    let mut result = payload.clone();
                    result.nullable |= *null_safe;
                    return Some(result);
                }
            }
            let MemberOwner::Declared(class) = property_owner(&receiver, property) else {
                return None;
            };
            let mut result = resolution
                .member_types
                .properties
                .get(&(class, property.clone()))
                .cloned()?;
            result.nullable |= *null_safe;
            Some(result)
        }
        Expr::MethodCall {
            object,
            method,
            null_safe,
            ..
        } => {
            let receiver = expression_member_type(object, resolution, state)?;
            if let Some((kind, payload)) = shared_member_type(&receiver) {
                if let Some((result_kind, nullable)) = kind.method_result(method) {
                    let mut result =
                        TypeRef::generic(result_kind.source_name(), vec![payload.clone()]);
                    result.nullable = nullable || *null_safe;
                    return Some(result);
                }
            }
            let MemberOwner::Declared(class) = method_owner(&receiver, method) else {
                return None;
            };
            let mut result = resolution
                .member_types
                .methods
                .get(&(class, method.clone()))
                .cloned()?;
            result.nullable |= *null_safe;
            Some(result)
        }
        Expr::StaticMember {
            qualifier, member, ..
        } => {
            let class = static_qualifier_class_name(qualifier, resolution)?;
            resolution
                .member_types
                .properties
                .get(&(class, member.clone()))
                .cloned()
        }
        Expr::StaticCall {
            qualifier, method, ..
        } => {
            let class = static_qualifier_class_name(qualifier, resolution)?;
            resolution
                .member_types
                .methods
                .get(&(class, method.clone()))
                .cloned()
        }
        _ => None,
    }
}

/// The declared type of the elements an index into `collection` reads, when
/// the collection's own declared type is known.
fn element_type(collection: &Expr, resolution: &Resolution, state: &State) -> Option<TypeRef> {
    let mut collection = match ungroup(collection) {
        Expr::Index { collection, .. } => element_type(collection, resolution, state)?,
        collection => expression_member_type(collection, resolution, Some(state))?,
    };
    while let Some(grouped) = collection.grouped {
        collection = grouped.inner;
    }
    let position = match collection.name.as_str() {
        "[]" | "List" | "ArrayRegion" | "WritableArrayRegion" => 0,
        "Dictionary" | "SortedDictionary" => 1,
        "Bytes" | "ByteRegion" | "WritableByteRegion" => return Some(TypeRef::named("uint8")),
        _ => return None,
    };
    match collection.arguments.into_iter().nth(position)? {
        crate::types::TypeArgumentRef::Type(element) => Some(element),
        crate::types::TypeArgumentRef::Value(_) => None,
    }
}

fn static_qualifier_class_name(
    qualifier: &crate::ast::StaticQualifier,
    resolution: &Resolution,
) -> Option<String> {
    match qualifier {
        crate::ast::StaticQualifier::Class(class) => Some(class.clone()),
        crate::ast::StaticQualifier::SelfType => resolution.current_class.clone(),
        crate::ast::StaticQualifier::Parent | crate::ast::StaticQualifier::InvalidStatic => None,
    }
}

fn ungroup(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped { expr: inner, .. } | Expr::Unsafe { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

fn initial_value_fact(expr: &Expr) -> Option<Fact> {
    match ungroup(expr) {
        Expr::Null { .. } => Some(Fact::Null),
        Expr::String { .. }
        | Expr::InterpolatedString { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Array { .. }
        | Expr::ArrayRepeat { .. }
        | Expr::Range { .. }
        | Expr::Closure(_) => Some(Fact::NonNull),
        Expr::New { span, .. } => Some(Fact::Constructed {
            origins: BTreeSet::from([*span]),
            tested: None,
        }),
        _ => None,
    }
}

struct Resolver {
    next_binding: usize,
    scopes: Vec<HashMap<String, BindingId>>,
    resolution: Resolution,
    unsafe_contexts: Vec<Span>,
}

impl Resolver {
    fn resolve(
        body: &Block,
        params: &[Param],
        current_class: Option<&str>,
        constructor_class: Option<&crate::ast::ClassDecl>,
        nullability: &Arc<NullabilityCatalog>,
        member_types: &Arc<MemberTypeCatalog>,
        type_params: BTreeSet<String>,
    ) -> Resolution {
        let mut resolver = Self {
            next_binding: 0,
            scopes: vec![HashMap::default()],
            resolution: Resolution {
                current_class: current_class.map(str::to_string),
                type_params,
                nullability: Arc::clone(nullability),
                member_types: Arc::clone(member_types),
                ..Resolution::default()
            },
            unsafe_contexts: Vec::new(),
        };
        if let Some(class) = constructor_class {
            for member in &class.members {
                let crate::ast::ClassMember::Property(property) = member else {
                    continue;
                };
                if property.is_static {
                    continue;
                }
                let binding = resolver.declare_unscoped(Some(property.ty.clone()));
                resolver
                    .resolution
                    .constructor_properties
                    .insert(property.name.clone(), binding);
                if let Some(fact) = property.initializer.as_ref().and_then(initial_value_fact) {
                    resolver.resolution.entry_facts.insert(binding, fact);
                }
            }
            for parameter in params
                .iter()
                .filter(|parameter| parameter.constructor_role.is_promoted())
            {
                let binding = resolver.declare_unscoped(Some(parameter.ty.clone()));
                resolver
                    .resolution
                    .constructor_properties
                    .insert(parameter.name.clone(), binding);
                if declared_type_is_non_null(
                    &parameter.ty,
                    resolver.resolution.type_params.iter().map(String::as_str),
                ) {
                    resolver
                        .resolution
                        .entry_facts
                        .insert(binding, Fact::NonNull);
                }
            }
        }
        for parameter in params {
            resolver.declare(
                &parameter.name,
                parameter.span.start,
                Some(parameter.ty.clone()),
            );
        }
        resolver.resolve_statements(&body.statements);
        resolver.resolution
    }

    fn declare(&mut self, name: &str, span_start: usize, ty: Option<TypeRef>) -> BindingId {
        let id = self.declare_unscoped(ty);
        self.scopes
            .last_mut()
            .expect("scope")
            .insert(name.to_string(), id);
        self.resolution.declarations.insert(span_start, id);
        id
    }

    fn declare_unscoped(&mut self, ty: Option<TypeRef>) -> BindingId {
        let id = BindingId(self.next_binding);
        self.next_binding += 1;
        if let Some(ty) = ty.as_ref() {
            let self_type =
                TypeRef::named(self.resolution.current_class.as_deref().unwrap_or(&ty.name));
            self.resolution
                .declaration_member_types
                .insert(id, ty.resolve_self_in(&self_type));
        }
        self.resolution.declaration_types.insert(id, ty);
        id
    }

    fn resolve_statements(&mut self, statements: &[Stmt]) {
        for statement in statements {
            self.resolve_statement(statement);
        }
    }

    fn resolve_block(&mut self, block: &Block) {
        self.scopes.push(HashMap::default());
        self.resolve_statements(&block.statements);
        self.scopes.pop();
    }

    /// Records the place a `WritablePointer::to` call addresses inside an unsafe
    /// context.
    fn record_pointer_exposure(
        &mut self,
        qualifier: &crate::ast::StaticQualifier,
        method: &str,
        args: &[Argument],
    ) {
        let crate::ast::StaticQualifier::Class(class) = qualifier else {
            return;
        };
        if crate::foreign::PointerAccess::from_source_name(class)
            != Some(crate::foreign::PointerAccess::Write)
            || crate::pointer_intrinsics::static_member(
                crate::foreign::PointerAccess::Write,
                method,
            )
            .map(|member| member.operation)
                != Some(crate::pointer_intrinsics::PointerOperation::AddressOf)
        {
            return;
        }
        let (Some(context), [argument]) = (self.unsafe_contexts.last().copied(), args) else {
            return;
        };
        if let Some(binding) = place_binding(&argument.value, &self.resolution) {
            self.resolution.pointer_exposures.push((context, binding));
        }
    }

    fn resolve_if(&mut self, statement: &IfStmt) {
        let has_given = statement.given.is_some();
        if let Some(given) = &statement.given {
            self.scopes.push(HashMap::default());
            self.resolve_statements(&given.block.statements);
        }
        self.resolve_expr(&statement.condition);
        self.resolve_block(&statement.then_block);
        if let Some(branch) = &statement.else_branch {
            match branch {
                ElseBranch::If(statement) => self.resolve_if(statement),
                ElseBranch::Block(block) => self.resolve_block(block),
            }
        }
        if let Some(finally) = &statement.finally {
            self.resolve_block(&finally.block);
        }
        if has_given {
            self.scopes.pop();
        }
    }

    fn resolve_statement(&mut self, statement: &Stmt) {
        match statement {
            Stmt::Block(block) => self.resolve_block(block),
            Stmt::Unsafe(crate::ast::UnsafeBlock { block, span, .. }) => {
                self.unsafe_contexts.push(*span);
                self.resolve_block(block);
                self.unsafe_contexts.pop();
            }
            Stmt::VarDecl(declaration) => {
                self.resolve_expr(&declaration.initializer);
                let inferred_member_type = self.resolved_member_type(&declaration.initializer);
                let inferred_callable =
                    inferred_callable_parameter_modes(&declaration.initializer, &self.resolution);
                for declaration_binding in &declaration.bindings {
                    let binding = self.declare(
                        &declaration_binding.name,
                        declaration_binding.span.start,
                        declaration.ty.clone(),
                    );
                    if declaration.ty.is_none() {
                        if let Some(ty) = inferred_member_type.clone() {
                            self.resolution.declaration_member_types.insert(binding, ty);
                        }
                    }
                    if let Some(modes) = inferred_callable.clone() {
                        self.resolution
                            .declaration_callable_modes
                            .insert(binding, modes);
                    }
                }
            }
            Stmt::Assignment(assignment) => {
                self.resolve_expr(&assignment.target);
                self.resolve_expr(&assignment.value);
            }
            Stmt::Echo { expr, .. } | Stmt::Expr { expr, .. } => self.resolve_expr(expr),
            Stmt::Return { expr, .. } => {
                if let Some(expr) = expr {
                    self.resolve_expr(expr);
                }
            }
            Stmt::Throw(statement) => self.resolve_expr(&statement.expr),
            Stmt::Try(statement) => {
                self.resolve_block(&statement.body);
                for catch in &statement.catches {
                    self.scopes.push(HashMap::default());
                    if let Some(binding) = &catch.binding {
                        self.declare(&binding.name, binding.span.start, Some(catch.ty.clone()));
                    }
                    self.resolve_statements(&catch.body.statements);
                    self.scopes.pop();
                }
                if let Some(finally) = &statement.finally {
                    self.resolve_block(&finally.body);
                }
            }
            Stmt::If(statement) => self.resolve_if(statement),
            Stmt::While(statement) => {
                let has_given = statement.given.is_some();
                if let Some(given) = &statement.given {
                    self.scopes.push(HashMap::default());
                    self.resolve_statements(&given.block.statements);
                }
                self.resolve_expr(&statement.condition);
                self.resolve_block(&statement.body);
                if let Some(finally) = &statement.finally {
                    self.resolve_block(&finally.block);
                }
                if has_given {
                    self.scopes.pop();
                }
            }
            Stmt::DoWhile(statement) => {
                self.resolve_block(&statement.body);
                self.resolve_expr(&statement.condition);
                if let Some(finally) = &statement.finally {
                    self.resolve_block(&finally.block);
                }
            }
            Stmt::For(statement) => {
                self.scopes.push(HashMap::default());
                if let Some(initializer) = &statement.initializer {
                    match initializer {
                        ForInitializer::VarDecl(declaration) => {
                            self.resolve_expr(&declaration.initializer);
                            let inferred_member_type =
                                self.resolved_member_type(&declaration.initializer);
                            let inferred_callable = inferred_callable_parameter_modes(
                                &declaration.initializer,
                                &self.resolution,
                            );
                            for declaration_binding in &declaration.bindings {
                                let binding = self.declare(
                                    &declaration_binding.name,
                                    declaration_binding.span.start,
                                    declaration.ty.clone(),
                                );
                                if declaration.ty.is_none() {
                                    if let Some(ty) = inferred_member_type.clone() {
                                        self.resolution
                                            .declaration_member_types
                                            .insert(binding, ty);
                                    }
                                }
                                if let Some(modes) = inferred_callable.clone() {
                                    self.resolution
                                        .declaration_callable_modes
                                        .insert(binding, modes);
                                }
                            }
                        }
                        ForInitializer::Assignment(assignment) => {
                            self.resolve_expr(&assignment.target);
                            self.resolve_expr(&assignment.value);
                        }
                    }
                }
                if let Some(condition) = &statement.condition {
                    self.resolve_expr(condition);
                }
                self.resolve_block(&statement.body);
                if let Some(increment) = &statement.increment {
                    match increment {
                        ForIncrement::Increment(increment) => self.resolve_expr(&increment.target),
                        ForIncrement::Assignment(assignment) => {
                            self.resolve_expr(&assignment.target);
                            self.resolve_expr(&assignment.value);
                        }
                    }
                }
                self.scopes.pop();
            }
            Stmt::Foreach(statement) => {
                self.resolve_expr(&statement.iterable);
                self.scopes.push(HashMap::default());
                if let Some(first_binding) = &statement.first_binding {
                    self.declare(
                        &first_binding.name,
                        statement.span.start,
                        first_binding.ty.clone(),
                    );
                }
                self.declare(
                    &statement.value_binding.name,
                    statement.span.start.saturating_add(1),
                    statement.value_binding.ty.clone(),
                );
                self.resolve_statements(&statement.body.statements);
                self.scopes.pop();
            }
            Stmt::Increment(increment) => self.resolve_expr(&increment.target),
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    fn resolve_expr(&mut self, expr: &Expr) {
        if let Expr::Variable { name, span } = expr {
            if let Some(binding) = self
                .scopes
                .iter()
                .rev()
                .find_map(|scope| scope.get(name))
                .copied()
            {
                self.resolution.uses.insert(*span, binding);
            }
            return;
        }
        match expr {
            Expr::PropertyAccess {
                object,
                property,
                span,
                ..
            } if matches!(ungroup(object), Expr::This { .. }) => {
                self.resolve_expr(object);
                if let Some(binding) = self
                    .resolution
                    .constructor_properties
                    .get(property)
                    .copied()
                {
                    self.resolution.property_uses.insert(*span, binding);
                }
            }
            Expr::Unsafe { expr, span, .. } => {
                self.unsafe_contexts.push(*span);
                self.resolve_expr(expr);
                self.unsafe_contexts.pop();
            }
            Expr::PropertyAccess { object, .. }
            | Expr::Grouped { expr: object, .. }
            | Expr::Unary { expr: object, .. }
            | Expr::IsType { expr: object, .. } => self.resolve_expr(object),
            Expr::MethodCall { object, args, .. } => {
                self.resolve_expr(object);
                for argument in args {
                    self.resolve_expr(&argument.value);
                }
            }
            Expr::StaticCall {
                qualifier,
                method,
                args,
                ..
            } => {
                for argument in args {
                    self.resolve_expr(&argument.value);
                }
                self.record_pointer_exposure(qualifier, method, args);
            }
            Expr::FunctionCall { args, .. } | Expr::New { args, .. } => {
                for argument in args {
                    self.resolve_expr(&argument.value);
                }
            }
            Expr::CallableCall { callee, args, .. } => {
                self.resolve_expr(callee);
                for argument in args {
                    self.resolve_expr(&argument.value);
                }
            }
            Expr::Closure(closure) => {
                let captured = closure
                    .captures
                    .iter()
                    .flat_map(|clause| &clause.captures)
                    .filter_map(|capture| {
                        self.scopes
                            .iter()
                            .rev()
                            .find_map(|scope| scope.get(&capture.name))
                            .copied()
                            .map(|binding| {
                                (
                                    capture.name.clone(),
                                    capture.name_span.start,
                                    self.resolution
                                        .declaration_types
                                        .get(&binding)
                                        .cloned()
                                        .flatten(),
                                    self.resolution
                                        .declaration_member_types
                                        .get(&binding)
                                        .cloned(),
                                    self.resolution
                                        .declaration_callable_modes
                                        .get(&binding)
                                        .cloned(),
                                )
                            })
                    })
                    .collect::<Vec<_>>();

                self.scopes.push(HashMap::default());
                for (name, span_start, ty, member_type, callable_modes) in captured {
                    let binding = self.declare(&name, span_start, ty);
                    if let Some(member_type) = member_type {
                        self.resolution
                            .declaration_member_types
                            .insert(binding, member_type);
                    }
                    if let Some(modes) = callable_modes {
                        self.resolution
                            .declaration_callable_modes
                            .insert(binding, modes);
                    }
                }
                for parameter in &closure.parameters {
                    self.declare(
                        &parameter.name,
                        parameter.name_span.start,
                        Some(parameter.ty.clone()),
                    );
                }
                match &closure.body {
                    ClosureBody::Expression { expression, .. } => {
                        self.resolve_expr(expression);
                        self.resolution.closure_bodies.push((
                            Block {
                                statements: vec![Stmt::Return {
                                    expr: Some((**expression).clone()),
                                    span: closure.span,
                                }],
                                span: closure.span,
                            },
                            closure.span,
                        ));
                    }
                    ClosureBody::Block(block) => {
                        self.resolve_statements(&block.statements);
                        self.resolution
                            .closure_bodies
                            .push((block.clone(), closure.span));
                    }
                }
                self.scopes.pop();
            }
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let crate::ast::InterpolatedStringPart::Expr(expr) = part {
                        self.resolve_expr(expr);
                    }
                }
            }
            Expr::Array { elements, .. } => {
                for element in elements {
                    if let Some(key) = &element.key {
                        self.resolve_expr(key);
                    }
                    self.resolve_expr(&element.value);
                }
            }
            Expr::ArrayRepeat { value, count, .. } => {
                self.resolve_expr(value);
                self.resolve_expr(count);
            }
            Expr::Index {
                collection, index, ..
            } => {
                self.resolve_expr(collection);
                self.resolve_expr(index);
            }
            Expr::Binary { left, right, .. }
            | Expr::Range {
                start: left,
                end: right,
                ..
            } => {
                self.resolve_expr(left);
                self.resolve_expr(right);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.resolve_expr(scrutinee);
                for arm in arms {
                    if let crate::ast::MatchPattern::Expression(pattern) = &arm.pattern {
                        self.resolve_expr(pattern);
                    }
                    self.scopes.push(HashMap::default());
                    match &arm.pattern {
                        crate::ast::MatchPattern::EnumCase {
                            bindings: Some(bindings),
                            ..
                        } => {
                            for binding in bindings {
                                self.declare(&binding.name, binding.span.start, None);
                            }
                        }
                        crate::ast::MatchPattern::TypeBinding { ty, binding, .. } => {
                            self.declare(&binding.name, binding.span.start, Some(ty.clone()));
                        }
                        crate::ast::MatchPattern::Default { .. }
                        | crate::ast::MatchPattern::EnumCase { bindings: None, .. }
                        | crate::ast::MatchPattern::Expression(_) => {}
                    }
                    self.resolve_expr(&arm.value);
                    self.scopes.pop();
                }
            }
            Expr::When(when) => {
                let has_given = when.given.is_some();
                if let Some(given) = &when.given {
                    self.scopes.push(HashMap::default());
                    self.resolve_statements(&given.block.statements);
                }
                for branch in &when.branches {
                    if let Some(condition) = &branch.condition {
                        self.resolve_expr(condition);
                    }
                    self.resolve_block(&branch.block);
                }
                if let Some(finally) = &when.finally {
                    self.resolve_block(&finally.block);
                }
                if has_given {
                    self.scopes.pop();
                }
            }
            Expr::This { .. }
            | Expr::Identifier { .. }
            | Expr::String { .. }
            | Expr::Int { .. }
            | Expr::Float { .. }
            | Expr::Bool { .. }
            | Expr::Null { .. }
            | Expr::StaticMember { .. }
            | Expr::Variable { .. } => {}
        }
    }

    fn resolved_member_type(&self, expr: &Expr) -> Option<TypeRef> {
        expression_member_type(expr, &self.resolution, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_returns_keep_callable_and_enclosing_nullability_unknown() {
        let program = crate::parse_source(
            "generic-return-facts.doria",
            r#"
function relay<T>(T $value): T { return $value; }
function collect<T>(List<T> $values): List<T> { return $values; }
class Holder<T> {
    function __construct(take T $value) {}
    function getValue(): T { return $this->value; }
    function relay<U>(U $value): U { return $value; }
    static function relayStatic<U>(U $value): U { return $value; }
    function getNumber(): int { return 1; }
}
"#,
        )
        .unwrap();
        let catalog = NullabilityCatalog::from_program(&program);
        assert_eq!(catalog.function_is_non_null("relay"), Some(false));
        assert_eq!(catalog.function_is_non_null("collect"), Some(true));
        for method in ["getValue", "relay", "relayStatic"] {
            assert_eq!(
                catalog
                    .qualified_methods
                    .get(&("Holder".into(), method.into())),
                Some(&false),
                "{method}",
            );
        }
        assert_eq!(catalog.method_is_non_null("getNumber"), Some(true));
        assert_eq!(catalog.property_is_non_null("value"), Some(false));
    }

    #[test]
    fn generic_binding_facts_require_proof_but_preserve_real_narrowing() {
        for (source, non_null) in [
            ("function relay<T>(T $value): T { T $copy = $value; return $copy; }", false),
            ("class Holder<T> { function relay(T $value): T { T $copy = $value; return $copy; } }", false),
            ("class Holder<T> { function __construct(take T $value) { let $copy = $this->value; } }", false),
            ("function relay((?int) $value): (?int) { (?int) $copy = $value; return $copy; }", false),
            ("class Holder { function __construct((?int) $value) { let $copy = $this->value; echo $copy; } }", false),
            ("function relay(?int $value): int { if ($value == null) { return 0; } let $copy = $value; return $copy; }", true),
            ("class Holder { function __construct(int $value) { let $copy = $this->value; echo $copy; } }", true),
        ] {
            let program = crate::parse_source("generic-binding-facts.doria", source).unwrap();
            let facts = analyze_program(&program);
            let start = source.rfind("$copy").unwrap();
            let fact = facts.iter().find_map(|(span, fact)| (span.start == start).then_some(fact));
            assert_eq!(fact, non_null.then_some(&Fact::NonNull), "{source}");
        }
    }

    #[test]
    fn grouped_type_facts_preserve_inner_nullability() {
        let program = crate::parse_source(
            "grouped-type-facts.doria",
            r#"
function optional((?int) $value): (?int) { return $value; }
function optionalOuter(?(int) $value): ?(int) { return $value; }
function number(((int)) $value): ((int)) { return $value; }
function collect<T>((List<?T>) $values): (List<?T>) { return $values; }
class Holder {
    function __construct((?int) $value) {}
    function getValue(): (?int) { return $this->value; }
}
"#,
        )
        .unwrap();
        let catalog = NullabilityCatalog::from_program(&program);
        assert_eq!(catalog.function_is_non_null("optional"), Some(false));
        assert_eq!(catalog.function_is_non_null("optionalOuter"), Some(false));
        assert_eq!(catalog.function_is_non_null("number"), Some(true));
        assert_eq!(catalog.function_is_non_null("collect"), Some(true));
        assert_eq!(catalog.method_is_non_null("getValue"), Some(false));
        assert_eq!(catalog.property_is_non_null("value"), Some(false));
    }

    #[test]
    fn unresolved_shared_member_names_do_not_inherit_user_nullability_guarantees() {
        let program = crate::parse_source(
            "shared-member-flow-owner.doria",
            r#"
class Payload
{
    string $referencedValue = "payload";
    string $label = "label";
    function share(): string { return "payload share"; }
    function describe(): string { return "description"; }
}
"#,
        )
        .expect("member declarations should parse");
        let catalog = NullabilityCatalog::from_program(&program);
        assert_eq!(catalog.property_is_non_null("referencedValue"), None);
        assert_eq!(catalog.method_is_non_null("share"), None);
        assert_eq!(catalog.property_is_non_null("label"), Some(true));
        assert_eq!(catalog.method_is_non_null("describe"), Some(true));
        assert_eq!(
            catalog
                .qualified_properties
                .get(&("Payload".into(), "referencedValue".into())),
            Some(&true),
            "the resolved payload declaration retains its own guarantee",
        );
    }

    #[test]
    fn ordinary_constructor_parameters_do_not_become_property_type_facts() {
        let mut program = crate::parse_source(
            "constructor-parameter-facts.doria",
            r#"
class Right {}
class Wrong {}
class Owner
{
    Right $item;
    function __construct(Wrong $item) {}
}
"#,
        )
        .expect("fixture should parse");

        let Item::Class(owner) = &mut program.items[2] else {
            panic!("expected Owner class");
        };
        let crate::ast::ClassMember::Method(constructor) = &mut owner.members[1] else {
            panic!("expected constructor");
        };
        constructor.params[0].constructor_role = crate::ast::ConstructorParameterRole::Ordinary;

        let catalog = MemberTypeCatalog::from_program(&program);
        assert_eq!(
            catalog
                .properties
                .get(&("Owner".to_string(), "item".to_string()))
                .map(|ty| ty.name.as_str()),
            Some("Right")
        );
    }
}

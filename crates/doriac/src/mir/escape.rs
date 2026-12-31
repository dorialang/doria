//! Which byte regions and payload enum values never escape.
//!
//! A byte region over `Bytes` or text, and a value of a payload enum whose
//! copy copies its fields and runs nothing, is a small descriptor. A
//! backend may hold one in its parts instead of in one object: a region's
//! storage, start and length, and an enum value's case and the fields of
//! its cases. It may also pass one to a function, and return one, in its
//! parts. This analysis records where that holds for every path: a
//! descriptor local is *contained* when its value only moves between
//! locals, into parameters that take it in parts and out of functions that
//! return it in parts, and is otherwise only read where it is: a byte, the
//! length, presence, the case or a case's fields, a comparison, a byte copy
//! or the operand of an I/O operation. A value kept anywhere else (a
//! property, a collection, a closure, a mixed value, an error, a parameter
//! that takes one object) escapes, and so does every local it was copied
//! from, so the object a backend builds for it is built once, where the
//! value is made.
//!
//! The analysis runs across calls. The functions one call may run share one
//! boundary: the implementations of an interface method, a virtual method
//! family, the bodies of a function type's closures, and a method's direct
//! entry and adapters. A parameter of the boundary takes its value in parts
//! when every member declares the same descriptor type and mode there and
//! keeps the value contained, so no callee builds an object for a value its
//! caller made; a writable one also needs every argument a caller lends it
//! to stay contained, since the callee may replace the value. A result
//! comes back in parts when every member returns the same descriptor
//! type and none returns a writable borrow, which returns the place its
//! caller lent. Boundaries other code calls by its own convention take
//! and return objects: constructors and destructors, functions C calls,
//! and the compiler-owned interface methods the runtime calls by its own
//! convention, which are every one except a stream's `read` and `write`
//! and the pending transfer callbacks: a readiness set calls a stream's
//! `prepareRead`, `completeRead`, `prepareWrite` and `completeWrite` the
//! way their boundary takes and returns values.
//!
//! An unsafe region's edge is such a boundary too. The native companion
//! library takes each value that crosses into or out of a region, and each
//! value a host operation touches, through a slot record, and a host
//! exchanges whole values with those records and runs each host operation
//! in a frame keyed by local. Every descriptor local of a region's inputs,
//! outputs and result, and every one a host operation touches, escapes, in
//! every lowering of the region.
//!
//! The facts are an optimisation a backend may ignore: a backend that holds
//! every descriptor in one object is correct, and one that holds contained
//! values in parts converts at each boundary that disagrees.

use crate::collections::HashMap;

use super::local_access::{
    statement_locals, statement_uses, terminator_locals, terminator_uses, DescriptorSink,
    DescriptorUse, DescriptorValue, IndirectTarget,
};
use super::*;
use crate::compiler_known_stream::StreamOperation;

/// The analysis' result, by function, function type and interface method.
/// Empty until `analyze` runs: then every descriptor escapes.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct EscapeFacts {
    /// By `FunctionId`.
    pub functions: Vec<FunctionEscape>,
    /// How a call through a value of each function type, by
    /// `FunctionTypeId`, passes its arguments and receives its result.
    pub function_types: Vec<Boundary>,
    /// How a call of each interface method passes its arguments, the
    /// receiver first, and receives its result.
    #[serde(with = "crate::map_entries")]
    pub interface_methods: HashMap<(InterfaceTypeId, usize), Boundary>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct FunctionEscape {
    /// By `LocalId`: the local holds a descriptor whose value never escapes.
    pub contained: Vec<bool>,
    /// How callers pass the parameters and receive the result.
    pub boundary: Boundary,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Boundary {
    /// By parameter position: the argument is passed in parts.
    pub parameters: Vec<bool>,
    /// The result is returned in parts.
    pub returns: bool,
}

impl Boundary {
    pub fn parameter(&self, position: usize) -> bool {
        self.parameters.get(position).copied().unwrap_or(false)
    }
}

impl EscapeFacts {
    pub fn function(&self, function: FunctionId) -> Option<&FunctionEscape> {
        self.functions.get(function.0)
    }

    /// Whether `local` of `function` is a descriptor held in its parts.
    pub fn contained(&self, function: FunctionId, local: LocalId) -> bool {
        self.function(function)
            .and_then(|facts| facts.contained.get(local.0))
            .copied()
            .unwrap_or(false)
    }

    pub fn boundary(&self, function: FunctionId) -> Option<&Boundary> {
        self.function(function).map(|facts| &facts.boundary)
    }

    pub fn function_type(&self, function_type: FunctionTypeId) -> Option<&Boundary> {
        self.function_types.get(function_type.0)
    }

    pub fn interface_method(&self, interface: InterfaceTypeId, slot: usize) -> Option<&Boundary> {
        self.interface_methods.get(&(interface, slot))
    }
}

/// Whether a value of `ty` is a descriptor.
pub fn is_descriptor(program: &Program, ty: Type) -> bool {
    match ty {
        Type::Region(region) | Type::NullableRegion(region) => region.array.is_none(),
        Type::PayloadEnum(value) | Type::NullablePayloadEnum(value) => {
            descriptor_enum(program, value)
        }
        _ => false,
    }
}

fn descriptor_enum(program: &Program, value: PayloadEnumType) -> bool {
    value.capabilities.trivial_copy
        && !value.capabilities.needs_drop
        && program
            .enums
            .get(value.id.0)
            .is_some_and(|definition| definition.id == value.id)
}

/// Computes the facts for `program`.
pub fn analyze(program: &Program) -> EscapeFacts {
    let groups = Groups::build(program);
    let mut graph = Graph::new(program);
    let count = program.functions.len();
    let mut workers = vec![(); crate::parallel::body_workers(count)];
    let found = crate::parallel::map_with(&mut workers, count, |(), index| {
        let mut flows = Flows::new(&groups, &graph.offsets);
        flows.function(&program.functions[index]);
        (flows.edges, flows.seeds)
    });
    for (edges, seeds) in found {
        graph.add(edges, seeds);
    }
    graph.companion();
    let escaped = graph.solve();
    let functions = program
        .functions
        .iter()
        .map(|function| {
            let root = groups.find(function.id);
            FunctionEscape {
                contained: function
                    .locals
                    .iter()
                    .enumerate()
                    .map(|(index, local)| {
                        is_descriptor(program, local.ty)
                            && !escaped[graph.local(function.id, LocalId(index))]
                    })
                    .collect(),
                boundary: groups.boundary(root, &graph, &escaped),
            }
        })
        .collect();
    let function_types = program
        .function_types
        .iter()
        .map(|function_type| {
            groups
                .closure_bodies
                .get(&function_type.id)
                .map(|body| {
                    // A body takes its environment first.
                    let boundary = groups.boundary(groups.find(*body), &graph, &escaped);
                    Boundary {
                        parameters: boundary.parameters.into_iter().skip(1).collect(),
                        returns: boundary.returns,
                    }
                })
                .unwrap_or_default()
        })
        .collect();
    let interface_methods = groups
        .interface_methods
        .iter()
        .map(|(slot, entry)| {
            (
                *slot,
                groups.boundary(groups.find(*entry), &graph, &escaped),
            )
        })
        .collect();
    EscapeFacts {
        functions,
        function_types,
        interface_methods,
    }
}

/// The functions that share a boundary, as a union-find over functions.
struct Groups<'p> {
    program: &'p Program,
    parent: Vec<usize>,
    /// A closure body of each function type that has closures.
    closure_bodies: HashMap<FunctionTypeId, FunctionId>,
    /// An implementation of each interface method that has one.
    interface_methods: HashMap<(InterfaceTypeId, usize), FunctionId>,
    /// By group root: the members.
    members: HashMap<usize, Vec<FunctionId>>,
    /// Group roots whose boundary takes and returns objects.
    external: Vec<bool>,
    /// Group roots whose result an adapter changes.
    adapted: Vec<bool>,
}

impl<'p> Groups<'p> {
    fn build(program: &'p Program) -> Self {
        let count = program.functions.len();
        let mut groups = Self {
            program,
            parent: (0..count).collect(),
            closure_bodies: HashMap::default(),
            interface_methods: HashMap::default(),
            members: HashMap::default(),
            external: vec![false; count],
            adapted: vec![false; count],
        };
        let valid = |id: FunctionId| id.0 < count;
        let mut families: HashMap<&VirtualMethodFamily, FunctionId> = HashMap::default();
        let mut external = Vec::new();
        let mut adapted = Vec::new();
        let mut methods: HashMap<(ClassId, &str), Vec<FunctionId>> = HashMap::default();
        for function in &program.functions {
            if let Some(closure) = &function.closure {
                match groups.closure_bodies.get(&closure.function_type) {
                    Some(body) => groups.union(*body, function.id),
                    None => {
                        groups
                            .closure_bodies
                            .insert(closure.function_type, function.id);
                    }
                }
            }
            if let Some(method) = &function.method {
                let named = methods.entry((method.class, &method.name)).or_default();
                named.push(function.id);
                if let Some(target) = method.direct_entry_of.filter(|id| valid(*id)) {
                    groups.union(function.id, target);
                }
                if let Some(adapter) = method.return_adapter {
                    for member in [adapter.implementation, adapter.direct] {
                        if valid(member) {
                            groups.union(function.id, member);
                        }
                    }
                    adapted.push(function.id);
                }
                if let Some(family) = &method.virtual_family {
                    match families.get(family) {
                        Some(first) => groups.union(*first, function.id),
                        None => {
                            families.insert(family, function.id);
                        }
                    }
                }
                if matches!(method.name.as_str(), "__construct" | "__destruct") {
                    external.push(function.id);
                }
            }
            if function.is_foreign_binding() {
                external.push(function.id);
            }
        }
        for class in &program.classes {
            external.extend(class.constructor);
            external.extend(class.destructor);
        }
        external.extend(program.c_entries.iter().copied());
        for table in &program.interface_vtables {
            let Some(interface) = program.interface_types.get(table.interface.0) else {
                continue;
            };
            for (slot, entry) in table.methods.iter().enumerate() {
                if !valid(*entry) {
                    continue;
                }
                let key = (table.interface, slot);
                match groups.interface_methods.get(&key) {
                    Some(first) => groups.union(*first, *entry),
                    None => {
                        groups.interface_methods.insert(key, *entry);
                    }
                }
                let Some(method) = interface.methods.get(slot) else {
                    continue;
                };
                // A call reaches the method of the implementing class that
                // declares the interface method's name.
                if let ImplementingType::Class(class) = table.implementing_type {
                    let ancestors = program.classes.get(class.0).map(|class| &class.ancestors);
                    for class in std::iter::once(&class).chain(ancestors.into_iter().flatten()) {
                        let named = methods.get(&(*class, method.name.as_str()));
                        for candidate in named.into_iter().flatten() {
                            groups.union(*entry, *candidate);
                        }
                    }
                }
                let runtime_called = method
                    .requirement_origins
                    .iter()
                    .any(|origin| origin.source.is_compiler_owned())
                    && !matches!(
                        interface.stream_operation(slot),
                        Some(
                            StreamOperation::Read
                                | StreamOperation::Write
                                | StreamOperation::PrepareRead
                                | StreamOperation::PrepareWrite
                                | StreamOperation::CompleteRead
                                | StreamOperation::CompleteWrite
                        )
                    );
                if runtime_called {
                    external.push(*entry);
                }
            }
        }
        for id in external.into_iter().filter(|id| valid(*id)) {
            let root = groups.find(id);
            groups.external[root] = true;
        }
        for id in adapted.into_iter().filter(|id| valid(*id)) {
            let root = groups.find(id);
            groups.adapted[root] = true;
        }
        // Roots may have moved since the flags were set on them.
        for index in 0..count {
            let root = groups.find(FunctionId(index));
            if groups.external[index] {
                groups.external[root] = true;
            }
            if groups.adapted[index] {
                groups.adapted[root] = true;
            }
            groups
                .members
                .entry(root)
                .or_default()
                .push(FunctionId(index));
        }
        groups
    }

    fn find(&self, function: FunctionId) -> usize {
        let mut current = function.0;
        while self.parent[current] != current {
            current = self.parent[current];
        }
        current
    }

    fn union(&mut self, left: FunctionId, right: FunctionId) {
        let left_root = self.find(left);
        let right_root = self.find(right);
        if left_root == right_root {
            return;
        }
        let (keep, merge) = if left_root < right_root {
            (left_root, right_root)
        } else {
            (right_root, left_root)
        };
        self.parent[merge] = keep;
        // Flags set on the merged root move with it.
        if self.external[merge] {
            self.external[keep] = true;
        }
        if self.adapted[merge] {
            self.adapted[keep] = true;
        }
    }

    fn members(&self, root: usize) -> &[FunctionId] {
        self.members.get(&root).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The descriptor type and mode every member declares at `position`,
    /// when they agree and the boundary may pass it in parts.
    fn parameter(&self, root: usize, position: usize) -> Option<(Type, FunctionParameterMode)> {
        if self.external[root] {
            return None;
        }
        let mut shared = None;
        for member in self.members(root) {
            let function = self.program.functions.get(member.0)?;
            // A receiver and a closure's environment are objects.
            if position == 0 && (function.receiver_mode.is_some() || function.closure.is_some()) {
                return None;
            }
            let local = function.params.get(position)?;
            let ty = function.locals.get(local.0)?.ty;
            let mode = *function.parameter_modes.get(position)?;
            if !is_descriptor(self.program, ty) {
                return None;
            }
            match shared {
                None => shared = Some((ty, mode)),
                Some(found) if found == (ty, mode) => {}
                Some(_) => return None,
            }
        }
        shared
    }

    /// Whether the boundary returns its result in parts.
    fn returns(&self, root: usize) -> bool {
        if self.external[root] || self.adapted[root] {
            return false;
        }
        let mut shared = None;
        for member in self.members(root) {
            let Some(function) = self.program.functions.get(member.0) else {
                return false;
            };
            let ReturnType::Value(ty) = function.return_type else {
                return false;
            };
            // A writable borrow returns the place its caller lent, which
            // the caller then reaches through the result.
            if function.return_borrow.is_some_and(|borrow| borrow.writable) {
                return false;
            }
            if !is_descriptor(self.program, ty) {
                return false;
            }
            match shared {
                None => shared = Some(ty),
                Some(found) if found == ty => {}
                Some(_) => return false,
            }
        }
        shared.is_some()
    }

    fn boundary(&self, root: usize, graph: &Graph<'_>, escaped: &[bool]) -> Boundary {
        let count = self
            .members(root)
            .iter()
            .filter_map(|member| self.program.functions.get(member.0))
            .map(|function| function.params.len())
            .max()
            .unwrap_or(0);
        Boundary {
            parameters: (0..count)
                .map(|position| {
                    graph
                        .parameters
                        .get(&(root, position))
                        .is_some_and(|node| !escaped[*node])
                })
                .collect(),
            returns: self.returns(root),
        }
    }
}

/// A local, by its number in the graph, or a boundary parameter that may pass
/// parts, by group root and position.
#[derive(Clone, Copy)]
enum Node {
    Local(usize),
    Parameter(usize, usize),
}

/// What one function adds to the graph.
struct Flows<'g> {
    program: &'g Program,
    groups: &'g Groups<'g>,
    offsets: &'g [usize],
    edges: Vec<(Node, Node)>,
    seeds: Vec<Node>,
}

/// "If this node escapes, so do these": nodes are locals and boundary
/// parameters.
struct Graph<'p> {
    program: &'p Program,
    /// The first local node of each function.
    offsets: Vec<usize>,
    /// The node of each boundary parameter that may pass parts, by group
    /// root and position.
    parameters: HashMap<(usize, usize), usize>,
    edges: Vec<Vec<usize>>,
    seeds: Vec<usize>,
}

/// What one statement or terminator does with descriptor locals.
#[derive(Default)]
struct Uses {
    /// Every occurrence of a descriptor local.
    touched: Vec<LocalId>,
    /// The occurrences a recognised use accounts for.
    accounted: Vec<LocalId>,
    /// The values the outermost descriptor expressions give, where each
    /// goes, whether the expression's own type is a descriptor, and whether
    /// it reads one local whole.
    values: Vec<(Vec<LocalId>, DescriptorSink, bool, bool)>,
}

impl<'g> Flows<'g> {
    fn new(groups: &'g Groups<'g>, offsets: &'g [usize]) -> Self {
        Self {
            program: groups.program,
            groups,
            offsets,
            edges: Vec::new(),
            seeds: Vec::new(),
        }
    }

    fn local(&self, function: FunctionId, local: LocalId) -> Node {
        Node::Local(self.offsets[function.0] + local.0)
    }

    /// The node of a boundary parameter that may pass parts.
    fn parameter(&self, root: usize, position: usize) -> Option<Node> {
        self.groups.parameter(root, position)?;
        Some(Node::Parameter(root, position))
    }

    /// When `from` escapes, `to` escapes.
    fn edge(&mut self, from: Node, to: Node) {
        self.edges.push((from, to));
    }

    fn function(&mut self, function: &Function) {
        let (program, groups) = (self.program, self.groups);
        let descriptor = |local: LocalId| {
            function
                .locals
                .get(local.0)
                .is_some_and(|local| is_descriptor(program, local.ty))
        };
        let root = groups.find(function.id);
        let returns_parts = groups.returns(root);
        // Each parameter shares its boundary's representation.
        for (position, local) in function.params.iter().enumerate() {
            if !descriptor(*local) {
                continue;
            }
            let node = self.local(function.id, *local);
            // A member that lets the value escape takes an object, which
            // its callers then build where they make the value.
            match self.parameter(root, position) {
                Some(parameter) => {
                    self.edge(parameter, node);
                    self.edge(node, parameter);
                }
                None => self.seeds.push(node),
            }
        }
        let modes = |callee: FunctionId, position: usize| {
            program
                .functions
                .get(callee.0)
                .and_then(|callee| callee.parameter_modes.get(position).copied())
        };
        for block in &function.blocks {
            for statement in &block.statements {
                let mut uses = Uses::default();
                let mut touched = Vec::new();
                statement_uses(
                    statement,
                    &modes,
                    &mut |local, _| {
                        if descriptor(local) {
                            touched.push(local);
                        }
                    },
                    &mut |value| uses.record(value),
                );
                uses.touched = touched;
                match statement {
                    Statement::AssignLocal { target, .. } => uses.accounted.push(*target),
                    Statement::BindPayloadEnumFields { targets, .. } => {
                        uses.accounted.extend(targets.iter().copied())
                    }
                    Statement::EndBorrow { local } | Statement::DropPayloadEnum { local, .. } => {
                        uses.accounted.push(*local)
                    }
                    _ => {}
                }
                self.uses(function, returns_parts, uses);
            }
            let mut uses = Uses::default();
            let mut touched = Vec::new();
            terminator_uses(
                &block.terminator,
                &modes,
                &mut |local, _| {
                    if descriptor(local) {
                        touched.push(local);
                    }
                },
                &mut |value| uses.record(value),
            );
            uses.touched = touched;
            // A result is the callee's or the runtime's value, which a
            // backend takes in the representation the local has.
            let result = match &block.terminator {
                Terminator::CheckedCall { result, .. }
                | Terminator::IndirectCall { result, .. }
                | Terminator::CheckedIndirectCall { result, .. }
                | Terminator::CheckedIo { result, .. } => *result,
                _ => None,
            };
            uses.accounted.extend(result);
            self.uses(function, returns_parts, uses);
        }
    }

    fn uses(&mut self, function: &Function, returns_parts: bool, uses: Uses) {
        let (program, groups) = (self.program, self.groups);
        let descriptor = |local: &LocalId| {
            function
                .locals
                .get(local.0)
                .is_some_and(|local| is_descriptor(program, local.ty))
        };
        let Uses {
            touched,
            mut accounted,
            values,
        } = uses;
        for (flows, sink, own, bare) in values {
            let flows: Vec<LocalId> = flows.into_iter().filter(descriptor).collect();
            accounted.extend(flows.iter().copied());
            let nodes: Vec<Node> = flows
                .iter()
                .map(|local| self.local(function.id, *local))
                .collect();
            if !own {
                self.seeds.extend(nodes);
                continue;
            }
            let (parameter, writable) = match sink {
                DescriptorSink::Local(target) => {
                    if descriptor(&target) {
                        let target = self.local(function.id, target);
                        for node in nodes {
                            self.edge(target, node);
                        }
                    } else {
                        self.seeds.extend(nodes);
                    }
                    continue;
                }
                DescriptorSink::Transient => continue,
                DescriptorSink::Returned => {
                    if !returns_parts {
                        self.seeds.extend(nodes);
                    }
                    continue;
                }
                DescriptorSink::Retained => {
                    self.seeds.extend(nodes);
                    continue;
                }
                DescriptorSink::Argument {
                    function: callee,
                    position,
                } => {
                    let writable = program
                        .functions
                        .get(callee.0)
                        .and_then(|callee| callee.parameter_modes.get(position))
                        == Some(&FunctionParameterMode::Writable);
                    (self.parameter(groups.find(callee), position), writable)
                }
                DescriptorSink::IndirectArgument { callee, position } => {
                    let entry = match callee {
                        IndirectTarget::FunctionType(function_type) => groups
                            .closure_bodies
                            .get(&function_type)
                            .map(|body| (*body, position + 1)),
                        IndirectTarget::InterfaceMethod { interface, slot } => groups
                            .interface_methods
                            .get(&(interface, slot))
                            .map(|entry| (*entry, position)),
                    };
                    match entry {
                        Some((entry, position)) => {
                            let root = groups.find(entry);
                            let writable = groups
                                .parameter(root, position)
                                .is_some_and(|(_, mode)| mode == FunctionParameterMode::Writable);
                            (self.parameter(root, position), writable)
                        }
                        None => (None, false),
                    }
                }
            };
            match parameter {
                // A writable parameter in parts writes the caller's own
                // locals: it lends only a whole local.
                Some(parameter) if writable && !bare => {
                    self.seeds.push(parameter);
                    self.seeds.extend(nodes);
                }
                Some(parameter) => {
                    for node in nodes {
                        self.edge(parameter, node);
                        if writable {
                            self.edge(node, parameter);
                        }
                    }
                }
                None => self.seeds.extend(nodes),
            }
        }
        // Any other occurrence escapes.
        let mut remaining: HashMap<LocalId, isize> = HashMap::default();
        for local in touched {
            *remaining.entry(local).or_default() += 1;
        }
        for local in accounted {
            *remaining.entry(local).or_default() -= 1;
        }
        let mut unaccounted: Vec<LocalId> = remaining
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(local, _)| local)
            .collect();
        unaccounted.sort_by_key(|local| local.0);
        for local in unaccounted {
            let node = self.local(function.id, local);
            self.seeds.push(node);
        }
    }
}

impl<'p> Graph<'p> {
    fn new(program: &'p Program) -> Self {
        let mut offsets = Vec::with_capacity(program.functions.len());
        let mut count = 0;
        for function in &program.functions {
            offsets.push(count);
            count += function.locals.len();
        }
        Self {
            program,
            offsets,
            parameters: HashMap::default(),
            edges: vec![Vec::new(); count],
            seeds: Vec::new(),
        }
    }

    fn local(&self, function: FunctionId, local: LocalId) -> usize {
        self.offsets[function.0] + local.0
    }

    /// Adds what one function found.
    fn add(&mut self, edges: Vec<(Node, Node)>, seeds: Vec<Node>) {
        for (from, to) in edges {
            let (from, to) = (self.number(from), self.number(to));
            self.edges[from].push(to);
        }
        for seed in seeds {
            let seed = self.number(seed);
            self.seeds.push(seed);
        }
    }

    fn number(&mut self, node: Node) -> usize {
        match node {
            Node::Local(number) => number,
            Node::Parameter(root, position) => *(self.parameters.entry((root, position)))
                .or_insert_with(|| {
                    self.edges.push(Vec::new());
                    self.edges.len() - 1
                }),
        }
    }

    /// Every descriptor local that crosses an unsafe region's edge escapes:
    /// the region's inputs, outputs and result, and the locals its host
    /// operations touch, in each lowering. Every lowering numbers those
    /// locals as the first does, where the operations' sites are.
    fn companion(&mut self) {
        let program = self.program;
        let mut crossing: Vec<(FunctionId, LocalId)> = Vec::new();
        for function in &program.functions {
            for region in &function.unsafe_regions {
                let values = region.inputs.iter().chain(&region.outputs);
                crossing.extend(values.map(|value| (function.id, value.local)));
                crossing.extend(region.result.map(|local| (function.id, local)));
            }
        }
        let modes = |callee: FunctionId, position: usize| {
            program
                .functions
                .get(callee.0)
                .and_then(|callee| callee.parameter_modes.get(position).copied())
        };
        for operation in &program.companion.host_operations {
            let Some(region) = program.companion.regions.get(operation.region) else {
                continue;
            };
            let Some(first) = region.lowerings.first() else {
                continue;
            };
            let Some(block) = program
                .functions
                .get(first.function.0)
                .and_then(|function| function.blocks.get(operation.block.0))
            else {
                continue;
            };
            let mut touched = Vec::new();
            let mut note = |local: LocalId, _| touched.push(local);
            match operation.site {
                HostOperationSite::Statement(position) => {
                    if let Some(statement) = block.statements.get(position) {
                        statement_locals(statement, &modes, &mut note);
                    }
                }
                HostOperationSite::Terminator => {
                    terminator_locals(&block.terminator, &modes, &mut note)
                }
            }
            for lowering in &region.lowerings {
                crossing.extend(touched.iter().map(|local| (lowering.function, *local)));
            }
        }
        for (function, local) in crossing {
            let descriptor = program
                .functions
                .get(function.0)
                .and_then(|function| function.locals.get(local.0))
                .is_some_and(|local| is_descriptor(program, local.ty));
            if descriptor {
                let node = self.local(function, local);
                self.seeds.push(node);
            }
        }
    }

    fn solve(&self) -> Vec<bool> {
        let mut escaped = vec![false; self.edges.len()];
        let mut pending = self.seeds.clone();
        while let Some(node) = pending.pop() {
            if escaped[node] {
                continue;
            }
            escaped[node] = true;
            pending.extend(self.edges[node].iter().copied());
        }
        escaped
    }
}

impl Uses {
    fn record(&mut self, value: DescriptorUse<'_>) {
        match value {
            DescriptorUse::Part(local) => self.accounted.push(local),
            DescriptorUse::Value(value, sink) => {
                let mut flows = Vec::new();
                let mut reads = Vec::new();
                let bare = matches!(
                    value,
                    DescriptorValue::Region(RegionExpression::Local { .. })
                        | DescriptorValue::NullableRegion(NullableRegionExpression::Local { .. })
                        | DescriptorValue::PayloadEnum(PayloadEnumExpression::Use {
                            place: PayloadEnumPlace::Local(_),
                            ..
                        })
                        | DescriptorValue::NullablePayloadEnum(
                            NullablePayloadEnumExpression::Use {
                                place: PayloadEnumPlace::Local(_),
                                ..
                            }
                        )
                );
                let own = match value {
                    DescriptorValue::Region(value) => {
                        region(value, &mut flows, &mut reads);
                        value.kind().array.is_none()
                    }
                    DescriptorValue::NullableRegion(value) => {
                        nullable_region(value, &mut flows, &mut reads);
                        value.kind().array.is_none()
                    }
                    DescriptorValue::PayloadEnum(value) => {
                        payload_enum(value, &mut flows, &mut reads);
                        value.ty().capabilities.trivial_copy && !value.ty().capabilities.needs_drop
                    }
                    DescriptorValue::NullablePayloadEnum(value) => {
                        nullable_payload_enum(value, &mut flows, &mut reads);
                        value.ty().capabilities.trivial_copy && !value.ty().capabilities.needs_drop
                    }
                };
                // A region's source is read where the region is formed.
                self.accounted.extend(reads);
                self.values.push((flows, sink, own, bare));
            }
        }
    }
}

/// The locals whose whole value an expression gives (`flows`) and the
/// descriptor locals it reads only to form a new value (`reads`).
fn rvalue(value: &Rvalue, flows: &mut Vec<LocalId>, reads: &mut Vec<LocalId>) {
    match value {
        Rvalue::Region(value) => region(value, flows, reads),
        Rvalue::NullableRegion(value) => nullable_region(value, flows, reads),
        Rvalue::PayloadEnum(value) => payload_enum(value, flows, reads),
        Rvalue::NullablePayloadEnum(value) => nullable_payload_enum(value, flows, reads),
        _ => {}
    }
}

fn region(value: &RegionExpression, flows: &mut Vec<LocalId>, reads: &mut Vec<LocalId>) {
    match value {
        RegionExpression::Region { source, .. } => {
            let mut source_flows = Vec::new();
            rvalue(source, &mut source_flows, reads);
            reads.extend(source_flows);
        }
        RegionExpression::Local { local, .. } => flows.push(*local),
        RegionExpression::AssumePresent { value, .. } => nullable_region(value, flows, reads),
        RegionExpression::Property { .. }
        | RegionExpression::CollectionIndex { .. }
        | RegionExpression::Call { .. }
        | RegionExpression::Foreign { .. } => {}
    }
}

fn nullable_region(
    value: &NullableRegionExpression,
    flows: &mut Vec<LocalId>,
    reads: &mut Vec<LocalId>,
) {
    match value {
        NullableRegionExpression::Present(value) => region(value, flows, reads),
        NullableRegionExpression::Local { local, .. } => flows.push(*local),
        NullableRegionExpression::Null { .. }
        | NullableRegionExpression::Property { .. }
        | NullableRegionExpression::CollectionIndex { .. }
        | NullableRegionExpression::CollectionGet { .. }
        | NullableRegionExpression::Call { .. } => {}
    }
}

fn payload_place(place: &PayloadEnumPlace, flows: &mut Vec<LocalId>) {
    if let PayloadEnumPlace::Local(local) | PayloadEnumPlace::NullableLocalAssumeNonNull(local) =
        place
    {
        flows.push(*local);
    }
}

fn payload_enum(value: &PayloadEnumExpression, flows: &mut Vec<LocalId>, reads: &mut Vec<LocalId>) {
    match value {
        PayloadEnumExpression::Construct { fields, .. } => {
            for field in fields {
                rvalue(field, flows, reads);
            }
        }
        PayloadEnumExpression::Use { place, .. } => payload_place(place, flows),
        PayloadEnumExpression::Call { .. } => {}
    }
}

fn nullable_payload_enum(
    value: &NullablePayloadEnumExpression,
    flows: &mut Vec<LocalId>,
    reads: &mut Vec<LocalId>,
) {
    match value {
        NullablePayloadEnumExpression::Value(value) => payload_enum(value, flows, reads),
        NullablePayloadEnumExpression::Use { place, .. } => payload_place(place, flows),
        NullablePayloadEnumExpression::Null(_)
        | NullablePayloadEnumExpression::Call { .. }
        | NullablePayloadEnumExpression::CollectionGet { .. } => {}
    }
}

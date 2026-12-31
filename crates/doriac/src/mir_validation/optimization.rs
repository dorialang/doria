//! Shared optimizer proofs derived from validated MIR, never source modifiers alone.

use super::*;
use std::cell::OnceCell;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct ParameterFacts {
    pub readonly: bool,
    pub nocapture: bool,
    pub noalias: bool,
    pub nonnull: bool,
    pub dereferenceable: u32,
    pub alignment: u32,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct FunctionOptimizationFacts {
    pub parameters: Vec<ParameterFacts>,
    #[serde(serialize_with = "crate::map_entries::serialize")]
    pub stack_classes: HashMap<mir::LocalId, ClassId>,
    /// Locals that hold no reference to the string they name.
    #[serde(serialize_with = "crate::map_entries::serialize_set")]
    pub borrowed_strings: HashSet<mir::LocalId>,
    #[serde(serialize_with = "crate::map_entries::serialize_set")]
    pub constructed_closures: HashSet<mir::ClosureDescriptorId>,
    /// Where each local can hold a value, and which start out empty.
    pub local_values: mir::local_values::LocalValues,
    pub recursion: Recursion,
}

/// What a backend needs to decide how a function's calls of itself are lowered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Recursion {
    /// How many places in the function call it directly.
    pub calls: usize,
    /// How much code the function is: its statements, terminators and the
    /// expressions in them.
    pub size: usize,
}

impl Recursion {
    fn count(&mut self, function: &mir::Function, accesses: &ClassLocalAccesses<'_>) {
        self.size += 1 + accesses.expressions;
        self.calls += accesses
            .accesses
            .iter()
            .filter(|access| {
                matches!(
                    access,
                    ClassLocalAccess::Call(CallTarget::Direct { function: callee, .. }, _)
                        if *callee == function.id
                )
            })
            .count();
    }
}

#[derive(Debug, Clone)]
pub struct OptimizationFacts {
    pub functions: Vec<FunctionOptimizationFacts>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizationMetrics {
    pub direct_call_site_count: usize,
    pub virtual_call_site_count: usize,
    pub interface_call_site_count: usize,
    pub closure_call_site_count: usize,
    pub stack_class_allocation_count: usize,
    pub stack_closure_environment_count: usize,
    pub pointer_readonly_parameter_count: usize,
    pub pointer_nocapture_parameter_count: usize,
    pub pointer_noalias_parameter_count: usize,
}

impl OptimizationMetrics {
    fn include(&mut self, other: &Self) {
        self.direct_call_site_count += other.direct_call_site_count;
        self.virtual_call_site_count += other.virtual_call_site_count;
        self.interface_call_site_count += other.interface_call_site_count;
        self.closure_call_site_count += other.closure_call_site_count;
        self.stack_class_allocation_count += other.stack_class_allocation_count;
        self.stack_closure_environment_count += other.stack_closure_environment_count;
        self.pointer_readonly_parameter_count += other.pointer_readonly_parameter_count;
        self.pointer_nocapture_parameter_count += other.pointer_nocapture_parameter_count;
        self.pointer_noalias_parameter_count += other.pointer_noalias_parameter_count;
    }

    fn calls(&mut self, program: &mir::Program, accesses: &ClassLocalAccesses<'_>) {
        for access in &accesses.accesses {
            if let ClassLocalAccess::Call(CallTarget::Direct { function, .. }, _) = access {
                if program.functions[function.0].virtual_slot.is_some() {
                    self.virtual_call_site_count += 1;
                } else {
                    self.direct_call_site_count += 1;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Effects {
    captures: bool,
    writes: bool,
}

impl Effects {
    const UNKNOWN: Self = Self {
        captures: true,
        writes: true,
    };

    fn include(&mut self, other: Self) {
        self.captures |= other.captures;
        self.writes |= other.writes;
    }
}

/// Call only after `validate_program`. Backend ABI facts and storage choices
/// must use the same proof, including its conservative unknown-call boundary.
pub fn optimization_facts(program: &mir::Program) -> OptimizationFacts {
    optimization_facts_with_metrics(program, None)
}

pub(crate) fn optimization_facts_with_metrics(
    program: &mir::Program,
    mut metrics: Option<&mut OptimizationMetrics>,
) -> OptimizationFacts {
    let functions = &program.functions;
    let uses = functions.iter().map(|_| OnceLock::new());
    let summaries = Summaries {
        program,
        uses: uses.collect(),
    };
    let workers = &mut vec![(); crate::parallel::body_workers(functions.len())];
    let mut effects = (functions.iter())
        .map(|function| vec![Effects::default(); function.params.len()])
        .collect::<Vec<_>>();
    // Start with no observed effects and propagate them through direct calls.
    // This finite lattice also handles mutually recursive noncapturing calls.
    loop {
        let found = crate::parallel::map_with(workers, functions.len(), |(), index| {
            let parameters = functions[index].params.iter();
            parameters
                .map(|parameter| summaries.effects(index, *parameter, &effects))
                .collect::<Vec<_>>()
        });
        if effects == found {
            break;
        }
        effects = found;
    }
    let constructors: HashSet<mir::FunctionId> = program
        .classes
        .iter()
        .filter_map(|class| class.constructor)
        .collect();
    let counts = metrics.is_some();
    let functions = crate::parallel::map_with(workers, functions.len(), |(), index| {
        let mut metrics = counts.then(OptimizationMetrics::default);
        let function = &functions[index];
        let constructs = constructors.contains(&function.id);
        let facts = function_facts(function, &summaries, &effects, constructs, &mut metrics);
        (facts, metrics)
    });
    let functions = functions.into_iter().map(|(facts, found)| {
        if let (Some(metrics), Some(found)) = (metrics.as_deref_mut(), found) {
            metrics.include(&found);
        }
        facts
    });
    OptimizationFacts {
        functions: functions.collect(),
    }
}

/// What the effects of each function are found from.
struct Summaries<'program> {
    program: &'program mir::Program,
    uses: Vec<OnceLock<RootUses<'program>>>,
}

impl<'program> Summaries<'program> {
    fn uses(&self, function: usize) -> &RootUses<'program> {
        self.uses[function].get_or_init(|| RootUses::of(&self.program.functions[function]))
    }

    /// What `function` does with `root`, given the effects of what it calls.
    fn effects(&self, function: usize, root: mir::LocalId, summaries: &[Vec<Effects>]) -> Effects {
        let uses = self.uses(function);
        let function = &self.program.functions[function];
        root_effects(self.program, function, uses, root, summaries)
    }
}

fn function_facts(
    function: &mir::Function,
    summaries: &Summaries<'_>,
    effects: &[Vec<Effects>],
    constructs: bool,
    metrics: &mut Option<OptimizationMetrics>,
) -> FunctionOptimizationFacts {
    let program = summaries.program;
    let parameters = function
        .params
        .iter()
        .enumerate()
        .map(|(index, local)| {
            let mir::Type::Class(class) = function.locals[local.0].ty else {
                return ParameterFacts::default();
            };
            let class = &program.classes[class.0];
            // Opaque runtime owners do not have the source property layout
            // or ordinary-class alias guarantees. Aggregate carriers also
            // cannot receive facts about a single payload pointer.
            if class.is_open
                || class.runtime_payload.is_some()
                || function.closure.is_some()
                || (index == 0 && function.uses_virtual_receiver_abi())
            {
                return ParameterFacts::default();
            }
            let effect = effects[function.id.0][index];
            let scalar_payload = class.properties.iter().all(|property| {
                matches!(
                    property.ty,
                    mir::Type::Scalar(_) | mir::Type::NullableScalar(_)
                )
            });
            let facts = ParameterFacts {
                // Copying a string or inspecting shared access can write through
                // a payload pointer even when the source receiver is readonly.
                readonly: !effect.writes && scalar_payload,
                nocapture: !effect.captures,
                noalias: !effect.captures
                    && function.parameter_modes[index] == mir::FunctionParameterMode::Writable
                    && scalar_payload,
                nonnull: true,
                // The function may release a value it takes, and a
                // writable place it replaces, before it returns.
                dereferenceable: if function.parameter_modes[index]
                    == mir::FunctionParameterMode::Readonly
                {
                    class.layout.size
                } else {
                    0
                },
                alignment: class.layout.align,
            };
            if let Some(metrics) = metrics.as_mut() {
                metrics.pointer_readonly_parameter_count += usize::from(facts.readonly);
                metrics.pointer_nocapture_parameter_count += usize::from(facts.nocapture);
                metrics.pointer_noalias_parameter_count += usize::from(facts.noalias);
            }
            facts
        })
        .collect();
    let mut stack_classes = HashMap::default();
    let repeating = OnceCell::new();
    // Bound the total added frame, not each allocation independently. Large
    // objects keep the heap path.
    let mut stack_bytes = 0_u32;
    for block in &function.blocks {
        for (index, statement) in block.statements.iter().enumerate() {
            let mir::Statement::AssignLocal {
                target,
                value:
                    mir::Rvalue::Class(mir::ClassExpression::New {
                        class,
                        concrete_class,
                        constructor,
                        ..
                    }),
            } = statement
            else {
                continue;
            };
            if class != concrete_class
                || program.classes[class.0].is_open
                || program.classes[class.0].runtime_payload.is_some()
                || !function.locals[target.0].owned
                || summaries.uses(function.id.0).assignments[target.0] != 1
                || repeating.get_or_init(|| repeating_blocks(function))[block.id.0]
                    && !ends_before_next_construction(function, block.id, index, *target)
                || summaries.effects(function.id.0, *target, effects).captures
                || constructor.is_some_and(|id| effects[id.0][0].captures)
            {
                continue;
            }
            let mut phase = Some(*class);
            let mut safe_drop = true;
            while let Some(id) = phase {
                let definition = &program.classes[id.0];
                safe_drop &= definition
                    .destructor
                    .is_none_or(|id| !effects[id.0][0].captures);
                phase = definition.parent;
            }
            let layout = &program.classes[class.0].layout;
            let end = stack_bytes
                .checked_add(layout.align - 1)
                .map(|value| value & !(layout.align - 1))
                .and_then(|value| value.checked_add(layout.size.max(1)));
            if safe_drop && end.is_some_and(|end| end <= 4096) {
                stack_bytes = end.unwrap();
                stack_classes.insert(*target, *class);
                if let Some(metrics) = metrics.as_mut() {
                    metrics.stack_class_allocation_count += 1;
                }
            }
        }
    }
    let mut constructed_closures = HashSet::default();
    let mut recursion = Recursion::default();
    for block in &function.blocks {
        for statement in &block.statements {
            let accesses = collect_statement_class_local_accesses(statement);
            recursion.count(function, &accesses);
            if let Some(metrics) = metrics.as_mut() {
                metrics.calls(program, &accesses);
            }
            constructed_closures.extend(accesses.closure_constructions);
        }
        let accesses = collect_terminator_class_local_accesses(&block.terminator);
        recursion.count(function, &accesses);
        if let Some(metrics) = metrics.as_mut() {
            metrics.calls(program, &accesses);
            if let mir::Terminator::IndirectCall { callee, .. }
            | mir::Terminator::CheckedIndirectCall { callee, .. } = &block.terminator
            {
                match callee {
                    mir::IndirectCallee::Closure(_) => metrics.closure_call_site_count += 1,
                    mir::IndirectCallee::InterfaceMethod { .. } => {
                        metrics.interface_call_site_count += 1
                    }
                }
            }
        }
        constructed_closures.extend(accesses.closure_constructions);
    }
    if let Some(metrics) = metrics.as_mut() {
        metrics.stack_closure_environment_count += constructed_closures
            .iter()
            .filter(|id| {
                program.closure_descriptors[id.0].environment_placement
                    == mir::ClosureEnvironmentPlacement::Stack
            })
            .count();
    }
    let uses = mir::local_values::Uses::of(function, &|callee, position| {
        program.functions[callee.0]
            .parameter_modes
            .get(position)
            .copied()
    });
    let borrowed_strings =
        borrowed_strings::borrowed_strings(function, &uses.parameters(function), constructs);
    let local_values =
        mir::local_values::LocalValues::of(function, &uses, &borrowed_strings, |ty| {
            points_into_strings(program, ty)
        });
    FunctionOptimizationFacts {
        parameters,
        stack_classes,
        borrowed_strings,
        constructed_closures,
        local_values,
        recursion,
    }
}

/// Whether a value of type `ty` can hold an address inside a string without a
/// claim on the string: a view, a closure over a borrowed local, or a pointer.
fn points_into_strings(program: &mir::Program, ty: mir::Type) -> bool {
    use crate::inline_value::InlineValueType;
    matches!(
        ty,
        mir::Type::Scalar(mir::ScalarType::Inline(InlineValueType::Pointer))
            | mir::Type::NullableScalar(mir::ScalarType::Inline(InlineValueType::Pointer))
            | mir::Type::ForeignAggregate(_)
            | mir::Type::NullableForeignAggregate(_)
            | mir::Type::ClosureEnvironment(_)
    ) || program.carries_retained_sources(ty)
}

/// Which blocks can run again after they have run: those on a cycle.
fn repeating_blocks(function: &mir::Function) -> Vec<bool> {
    let successors = function
        .blocks
        .iter()
        .map(|block| block.terminator.targets());
    let successors = successors.collect::<Vec<_>>();
    let mut predecessors = vec![Vec::new(); successors.len()];
    for (block, targets) in successors.iter().enumerate() {
        for target in targets {
            predecessors[target.0].push(block);
        }
    }
    // Blocks in the order in which a depth-first walk leaves them. The blocks
    // that reach the last one left, among those not yet grouped, share every
    // cycle with it.
    let mut left = Vec::with_capacity(successors.len());
    let mut seen = vec![false; successors.len()];
    for start in 0..successors.len() {
        let mut path = Vec::new();
        if !std::mem::replace(&mut seen[start], true) {
            path.push((start, 0));
        }
        while let Some((block, next)) = path.last_mut() {
            if let Some(target) = successors[*block].get(*next) {
                *next += 1;
                if !std::mem::replace(&mut seen[target.0], true) {
                    path.push((target.0, 0));
                }
            } else {
                left.push(*block);
                path.pop();
            }
        }
    }
    let mut repeating = vec![false; successors.len()];
    let mut grouped = vec![false; successors.len()];
    for last in left.into_iter().rev() {
        if std::mem::replace(&mut grouped[last], true) {
            continue;
        }
        let mut group = vec![last];
        let mut index = 0;
        while let Some(block) = group.get(index).copied() {
            index += 1;
            for predecessor in &predecessors[block] {
                if !std::mem::replace(&mut grouped[*predecessor], true) {
                    group.push(*predecessor);
                }
            }
        }
        let own = successors[last].iter().any(|target| target.0 == last);
        if group.len() > 1 || own {
            group.iter().for_each(|block| repeating[*block] = true);
        }
    }
    repeating
}

/// Whether every path from the object's construction back to that same
/// construction drops the object first, so one storage serves them all.
fn ends_before_next_construction(
    function: &mir::Function,
    block: mir::BlockId,
    construction: usize,
    object: mir::LocalId,
) -> bool {
    let ends = |statements: &[mir::Statement]| {
        statements.iter().any(
            |statement| matches!(statement, mir::Statement::DropClass { local, .. } if *local == object),
        )
    };
    let body = &function.blocks[block.0];
    if ends(&body.statements[construction + 1..]) {
        return true;
    }
    let mut pending = body.terminator.targets();
    let mut seen = HashSet::default();
    while let Some(next) = pending.pop() {
        if !seen.insert(next) {
            continue;
        }
        let following = &function.blocks[next.0];
        if next == block {
            if !ends(&following.statements[..construction]) {
                return false;
            }
        } else if !ends(&following.statements) {
            pending.extend(following.terminator.targets());
        }
    }
    true
}

/// Where one function uses each of its locals, so that following one value
/// reads only the places that name it.
struct RootUses<'function> {
    /// How many places give each local a value.
    assignments: Vec<usize>,
    /// The unowned locals that each local is copied to.
    aliases: HashMap<mir::LocalId, Vec<mir::LocalId>>,
    places: Vec<RootUse<'function>>,
    /// The indices in `places` that name each local, in ascending order.
    by_local: HashMap<mir::LocalId, Vec<usize>>,
}

enum RootUse<'function> {
    /// A class owner is destroyed.
    Destruction {
        class: ClassId,
        runs_destructor: bool,
    },
    Statement(&'function mir::Statement, ClassLocalAccesses<'function>),
    Terminator(&'function mir::Terminator, ClassLocalAccesses<'function>),
}

impl<'function> RootUses<'function> {
    fn of(function: &'function mir::Function) -> Self {
        let mut uses = Self {
            assignments: vec![0; function.locals.len()],
            aliases: HashMap::default(),
            places: Vec::new(),
            by_local: HashMap::default(),
        };
        for block in &function.blocks {
            for_each_assigned_local(block, |target| uses.assignments[target.0] += 1);
            for statement in &block.statements {
                match statement {
                    mir::Statement::DropClass {
                        local,
                        class,
                        runs_destructor,
                    } => {
                        uses.destruction(*local, *class, *runs_destructor);
                        continue;
                    }
                    mir::Statement::CleanupConstructorPhase { object, class } => {
                        uses.destruction(*object, *class, false);
                        continue;
                    }
                    mir::Statement::AssignLocal { target, value }
                        if !function.locals[target.0].owned =>
                    {
                        if let Some(source) = local_alias(value) {
                            uses.aliases.entry(source).or_default().push(*target);
                        }
                    }
                    _ => {}
                }
                let accesses = collect_statement_class_local_accesses(statement);
                uses.name(&accesses);
                uses.places.push(RootUse::Statement(statement, accesses));
            }
            let accesses = collect_terminator_class_local_accesses(&block.terminator);
            uses.name(&accesses);
            uses.places
                .push(RootUse::Terminator(&block.terminator, accesses));
        }
        uses
    }

    fn destruction(&mut self, local: mir::LocalId, class: ClassId, runs_destructor: bool) {
        self.by_local
            .entry(local)
            .or_default()
            .push(self.places.len());
        self.places.push(RootUse::Destruction {
            class,
            runs_destructor,
        });
    }

    /// Records that the next place names the locals `accesses` touches.
    fn name(&mut self, accesses: &ClassLocalAccesses<'_>) {
        let place = self.places.len();
        for local in touched(accesses) {
            let places = self.by_local.entry(local).or_default();
            if places.last() != Some(&place) {
                places.push(place);
            }
        }
    }

    /// `root` and every unowned local its value is copied to.
    fn roots(&self, root: mir::LocalId) -> HashSet<mir::LocalId> {
        let mut roots = HashSet::from_iter([root]);
        let mut pending = vec![root];
        while let Some(local) = pending.pop() {
            for target in self.aliases.get(&local).into_iter().flatten() {
                if roots.insert(*target) {
                    pending.push(*target);
                }
            }
        }
        roots
    }

    /// Every place that names one of `roots`, once.
    fn naming(&self, roots: &HashSet<mir::LocalId>) -> Vec<&RootUse<'function>> {
        let mut places = roots
            .iter()
            .filter_map(|root| self.by_local.get(root))
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        places.sort_unstable();
        places.dedup();
        places
            .into_iter()
            .map(|place| &self.places[place])
            .collect()
    }
}

/// Names each local that a statement or the terminator gives a value.
pub(super) fn for_each_assigned_local(
    block: &mir::BasicBlock,
    mut assigned: impl FnMut(mir::LocalId),
) {
    for statement in &block.statements {
        match statement {
            mir::Statement::AssignLocal { target, .. }
            | mir::Statement::ExtractErrorObject { target, .. }
            | mir::Statement::TakeProperty { target, .. } => assigned(*target),
            mir::Statement::AssignLocalGroup { targets, .. }
            | mir::Statement::BindPayloadEnumFields { targets, .. } => {
                targets.iter().copied().for_each(&mut assigned);
            }
            mir::Statement::BindClosureEnvironment { bindings, .. } => {
                bindings.iter().for_each(|(_, target)| assigned(*target));
            }
            mir::Statement::CoreCollection { operation, .. } => {
                operation.outputs().into_iter().for_each(&mut assigned);
            }
            _ => {}
        }
    }
    match &block.terminator {
        mir::Terminator::CheckedCall { result, error, .. }
        | mir::Terminator::CheckedIndirectCall { result, error, .. }
        | mir::Terminator::CheckedIo { result, error, .. }
        | mir::Terminator::CheckedDeadlineFromNow { result, error, .. }
        | mir::Terminator::CheckedCancellationRequest { result, error, .. } => {
            result.iter().copied().for_each(&mut assigned);
            assigned(*error);
        }
        mir::Terminator::IndirectCall { result, .. } => {
            result.iter().copied().for_each(&mut assigned);
        }
        mir::Terminator::CheckedConstruct { result, error, .. } => {
            assigned(*result);
            assigned(*error);
        }
        _ => {}
    }
}

fn local_alias(value: &mir::Rvalue) -> Option<mir::LocalId> {
    match value {
        mir::Rvalue::Class(mir::ClassExpression::Local {
            local,
            transfer: false,
            ..
        }) => Some(*local),
        _ => None,
    }
}

/// The locals whose value `accesses` reads, borrows or moves.
fn touched<'accesses>(
    accesses: &'accesses ClassLocalAccesses<'_>,
) -> impl Iterator<Item = mir::LocalId> + 'accesses {
    accesses
        .borrowed()
        .chain(accesses.transferred())
        .chain(accesses.resource_reads.iter().copied())
        .chain(accesses.resource_transfers.iter().copied())
}

fn touches(accesses: &ClassLocalAccesses<'_>, roots: &HashSet<mir::LocalId>) -> bool {
    touched(accesses).any(|local| roots.contains(&local))
}

fn value_touches(value: &mir::Rvalue, roots: &HashSet<mir::LocalId>) -> bool {
    let mut accesses = ClassLocalAccesses::default();
    collect_rvalue_class_local_accesses(value, &mut accesses);
    touches(&accesses, roots)
}

fn copied_result(value: &mir::Rvalue) -> bool {
    matches!(
        value.ty(),
        mir::Type::Scalar(_)
            | mir::Type::NullableScalar(_)
            | mir::Type::String
            | mir::Type::NullableString
    )
}

fn call_effects(
    program: &mir::Program,
    accesses: &ClassLocalAccesses<'_>,
    roots: &HashSet<mir::LocalId>,
    summaries: &[Vec<Effects>],
) -> Effects {
    let mut result = Effects::default();
    for (_, callee, receiver) in &accesses.method_receivers {
        let mut receiver_accesses = ClassLocalAccesses::default();
        collect_nullable_class_local_accesses(receiver, &mut receiver_accesses);
        if touches(&receiver_accesses, roots) {
            // Null-safe calls record the receiver separately from explicit arguments.
            result.include(
                if program.functions[callee.0].virtual_slot.is_none()
                    && program.functions[callee.0].return_borrow.is_none()
                {
                    summaries[callee.0][0]
                } else {
                    Effects::UNKNOWN
                },
            );
        }
    }
    if accesses
        .transferred()
        .chain(accesses.resource_transfers.iter().copied())
        .any(|local| roots.contains(&local))
    {
        result.include(Effects::UNKNOWN);
    }
    for access in &accesses.accesses {
        let ClassLocalAccess::Call(target, args) = access else {
            continue;
        };
        for (index, value) in args.iter().enumerate() {
            if !value_touches(value, roots) {
                continue;
            }
            match target {
                CallTarget::Direct {
                    function,
                    parameter_offset,
                } if program.functions[function.0].virtual_slot.is_none()
                    && program.functions[function.0].return_borrow.is_none() =>
                {
                    result.include(summaries[function.0][index + parameter_offset]);
                }
                _ => result.include(Effects::UNKNOWN),
            }
        }
    }
    result
}

fn root_effects(
    program: &mir::Program,
    function: &mir::Function,
    uses: &RootUses<'_>,
    root: mir::LocalId,
    summaries: &[Vec<Effects>],
) -> Effects {
    let roots = uses.roots(root);
    if roots
        .iter()
        .any(|local| uses.assignments[local.0] > usize::from(!function.params.contains(local)))
    {
        return Effects::UNKNOWN;
    }
    let mut result = Effects::default();
    for place in uses.naming(&roots) {
        match place {
            RootUse::Destruction {
                class,
                runs_destructor,
            } => {
                result.writes = true;
                let mut run_destructor = *runs_destructor;
                let mut phase = Some(*class);
                while let Some(class) = phase {
                    let definition = &program.classes[class.0];
                    if let Some(destructor) = definition.destructor.filter(|_| run_destructor) {
                        result.include(summaries[destructor.0][0]);
                    }
                    phase = definition.parent;
                    run_destructor = true;
                }
            }
            RootUse::Statement(statement, accesses) => {
                result.include(call_effects(program, accesses, &roots, summaries));
                match statement {
                    mir::Statement::AssignLocal { target, value }
                        if roots.contains(target)
                            && local_alias(value).is_some_and(|local| roots.contains(&local)) => {}
                    mir::Statement::AssignLocal { value, .. }
                    | mir::Statement::AssignLocalGroup { value, .. }
                    | mir::Statement::AssignStatic { value, .. }
                        if copied_result(value) => {}
                    mir::Statement::AssignProperty { object, value, .. } => {
                        result.writes |= roots.contains(object);
                        if value_touches(value, &roots) && !copied_result(value) {
                            result.include(Effects::UNKNOWN);
                        }
                    }
                    mir::Statement::CallVoid { .. }
                    | mir::Statement::EchoString(_)
                    | mir::Statement::WriteStderr(_)
                    | mir::Statement::Printf(_) => {}
                    _ => result.include(Effects::UNKNOWN),
                }
            }
            RootUse::Terminator(terminator, accesses) => {
                result.include(call_effects(program, accesses, &roots, summaries));
                match terminator {
                    mir::Terminator::CheckedCancellationRequest { source, .. } => {
                        result.writes |= roots.contains(source);
                    }
                    mir::Terminator::Return(value) if copied_result(value) => {}
                    mir::Terminator::Branch { .. }
                    | mir::Terminator::Panic { .. }
                    | mir::Terminator::CheckedCall { .. }
                    | mir::Terminator::CheckedIo { .. }
                    | mir::Terminator::CheckedDeadlineFromNow { .. } => {}
                    _ => result.include(Effects::UNKNOWN),
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeating_blocks_are_those_that_reach_themselves() {
        let program = crate::lower_source_to_mir(
            "loop.doria",
            "function main(): void { writable int $n = 0; while ($n < 3) { $n++; } }",
        )
        .unwrap();
        let mut function = program.functions[program.entry.0].clone();
        let branches = |block: &mir::BasicBlock| block.terminator.targets().len() == 2;
        let branch = function.blocks.iter().find(|block| branches(block));
        let branch = branch.unwrap().terminator.clone();
        let mut seed = 0x9e37_79b9_u64;
        let mut random = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % limit
        };
        for _ in 0..500 {
            let count = 1 + random(9);
            let block = function.blocks[0].clone();
            function.blocks = (0..count)
                .map(|id| {
                    let mut block = block.clone();
                    block.id = mir::BlockId(id);
                    block.terminator = match random(3) {
                        0 => mir::Terminator::ReturnVoid,
                        1 => mir::Terminator::Jump(mir::BlockId(random(count))),
                        _ => {
                            let mut branch = branch.clone();
                            for target in branch.targets_mut() {
                                *target = mir::BlockId(random(count));
                            }
                            branch
                        }
                    };
                    block
                })
                .collect();
            let reaches_itself = |block: usize| {
                let mut pending = function.blocks[block].terminator.targets();
                let mut seen = HashSet::default();
                while let Some(next) = pending.pop() {
                    if seen.insert(next) {
                        pending.extend(function.blocks[next.0].terminator.targets());
                    }
                }
                seen.contains(&mir::BlockId(block))
            };
            let expected = (0..count).map(reaches_itself).collect::<Vec<_>>();
            assert_eq!(repeating_blocks(&function), expected);
        }
    }
}

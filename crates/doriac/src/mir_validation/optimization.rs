//! Shared optimizer proofs derived from validated MIR, never source modifiers alone.

use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParameterFacts {
    pub readonly: bool,
    pub nocapture: bool,
    pub noalias: bool,
    pub nonnull: bool,
    pub dereferenceable: u32,
    pub alignment: u32,
}

#[derive(Debug, Clone, Default)]
pub struct FunctionOptimizationFacts {
    pub parameters: Vec<ParameterFacts>,
    pub stack_classes: HashMap<mir::LocalId, ClassId>,
    /// Locals that hold no reference to the string they name.
    pub borrowed_strings: HashSet<mir::LocalId>,
    pub constructed_closures: HashSet<mir::ClosureDescriptorId>,
    /// Where each local can hold a value, and which start out empty.
    pub local_values: mir::local_values::LocalValues,
    pub recursion: Recursion,
}

/// What a backend needs to decide how a function's calls of itself are lowered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    let mut effects: Vec<Vec<Effects>> = program
        .functions
        .iter()
        .map(|function| vec![Effects::default(); function.params.len()])
        .collect();
    // Start with no observed effects and propagate them through direct calls.
    // This finite lattice also handles mutually recursive noncapturing calls.
    loop {
        let previous = effects.clone();
        for function in &program.functions {
            for (index, parameter) in function.params.iter().enumerate() {
                effects[function.id.0][index] =
                    root_effects(program, function, *parameter, &previous);
            }
        }
        if effects == previous {
            break;
        }
    }
    let constructors: HashSet<mir::FunctionId> = program
        .classes
        .iter()
        .filter_map(|class| class.constructor)
        .collect();
    let functions = program
        .functions
        .iter()
        .map(|function| {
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
                            && function.parameter_modes[index]
                                == mir::FunctionParameterMode::Writable
                            && scalar_payload,
                        nonnull: true,
                        dereferenceable: class.layout.size,
                        alignment: class.layout.align,
                    };
                    if let Some(metrics) = metrics.as_deref_mut() {
                        metrics.pointer_readonly_parameter_count += usize::from(facts.readonly);
                        metrics.pointer_nocapture_parameter_count += usize::from(facts.nocapture);
                        metrics.pointer_noalias_parameter_count += usize::from(facts.noalias);
                    }
                    facts
                })
                .collect();
            let mut stack_classes = HashMap::default();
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
                        || assignment_count(function, *target) != 1
                        || !ends_before_next_construction(function, block.id, index, *target)
                        || root_effects(program, function, *target, &effects).captures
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
                        if let Some(metrics) = metrics.as_deref_mut() {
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
                    if let Some(metrics) = metrics.as_deref_mut() {
                        metrics.calls(program, &accesses);
                    }
                    constructed_closures.extend(accesses.closure_constructions);
                }
                let accesses = collect_terminator_class_local_accesses(&block.terminator);
                recursion.count(function, &accesses);
                if let Some(metrics) = metrics.as_deref_mut() {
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
            if let Some(metrics) = metrics.as_deref_mut() {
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
            let borrowed_strings = borrowed_strings::borrowed_strings(
                function,
                &uses.parameters(function),
                constructors.contains(&function.id),
            );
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
        })
        .collect();
    OptimizationFacts { functions }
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

fn assignment_count(function: &mir::Function, local: mir::LocalId) -> usize {
    let mut count = 0;
    for block in &function.blocks {
        for_each_assigned_local(block, |target| count += usize::from(target == local));
    }
    count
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

fn touches(accesses: &ClassLocalAccesses<'_>, roots: &HashSet<mir::LocalId>) -> bool {
    accesses
        .borrowed()
        .chain(accesses.transferred())
        .chain(accesses.resource_reads.iter().copied())
        .chain(accesses.resource_transfers.iter().copied())
        .any(|local| roots.contains(&local))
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
    root: mir::LocalId,
    summaries: &[Vec<Effects>],
) -> Effects {
    let mut roots = HashSet::from_iter([root]);
    loop {
        let count = roots.len();
        for statement in function.blocks.iter().flat_map(|block| &block.statements) {
            if let mir::Statement::AssignLocal { target, value } = statement {
                if local_alias(value).is_some_and(|source| roots.contains(&source))
                    && !function.locals[target.0].owned
                {
                    roots.insert(*target);
                }
            }
        }
        if count == roots.len() {
            break;
        }
    }
    if roots.iter().any(|local| {
        assignment_count(function, *local) > usize::from(!function.params.contains(local))
    }) {
        return Effects::UNKNOWN;
    }
    let mut result = Effects::default();
    for block in &function.blocks {
        for statement in &block.statements {
            let destruction = match statement {
                mir::Statement::DropClass {
                    local,
                    class,
                    runs_destructor,
                } => Some((*local, *class, *runs_destructor)),
                mir::Statement::CleanupConstructorPhase { object, class } => {
                    Some((*object, *class, false))
                }
                _ => None,
            };
            if let Some((local, class, mut run_destructor)) = destruction {
                if roots.contains(&local) {
                    result.writes = true;
                    let mut phase = Some(class);
                    while let Some(class) = phase {
                        let definition = &program.classes[class.0];
                        if let Some(destructor) = definition.destructor.filter(|_| run_destructor) {
                            result.include(summaries[destructor.0][0]);
                        }
                        phase = definition.parent;
                        run_destructor = true;
                    }
                }
                continue;
            }
            let accesses = collect_statement_class_local_accesses(statement);
            if !touches(&accesses, &roots) {
                continue;
            }
            result.include(call_effects(program, &accesses, &roots, summaries));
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
        let accesses = collect_terminator_class_local_accesses(&block.terminator);
        if !touches(&accesses, &roots) {
            continue;
        }
        result.include(call_effects(program, &accesses, &roots, summaries));
        match &block.terminator {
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
    result
}

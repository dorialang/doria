//! Function bodies: structured PHP rebuilt from a function's structure plan.
//!
//! The walk follows MIR validation's structure walk
//! (`mir_validation/structure.rs`) step for step: each construct opens
//! where the plan anchors it, conditionals evaluate their condition tree
//! and then each arm, loops run their body and latch, and every jump either
//! continues straight on, ends an arm at its merge, repeats or leaves a
//! loop, or is a recorded structured exit. Validation guarantees that walk
//! reaches every reachable block once, so writing PHP as it goes writes
//! every block once, in structured form.

use crate::collections::{HashMap, HashSet};
use std::cell::RefCell;

use super::{location, malformed, Context, Emit};
use crate::codegen_php::emit_php_string_literal;
use crate::mir::{
    self, BlockId, LocalId, Statement, StructureCondition, StructureExit, StructureId,
    StructureShape, StructuredExitKind, Terminator,
};

/// How PHP spells a loop: a `while` that repeats at its header, a `for`
/// whose update runs the latch, a `while` that reaches its latch through a
/// label, or the `foreach` a foreach plan proves, whose latch advances the
/// ordinal when the body still reads it.
#[derive(Debug, Clone)]
enum LoopForm {
    While,
    For,
    Labeled(String),
    Foreach { advance: Option<String> },
}

#[derive(Debug, Clone)]
enum Frame {
    Arm {
        stop: Option<BlockId>,
    },
    Loop {
        header: BlockId,
        latch: Option<BlockId>,
        exit: Option<BlockId>,
        form: LoopForm,
    },
    Handler {
        dispatcher: BlockId,
    },
    /// A finalizer's protected code: every exit that crosses the finalizer
    /// records its pending exit and goes to `label`, where the finalizer
    /// body starts.
    Finalizer {
        region: mir::FinalizerRegionId,
        label: String,
    },
    /// A region with early outcomes: reaching an outcome, or reaching the
    /// merge from inside another construct, goes to its label.
    Labeled {
        merge: Option<BlockId>,
        merge_label: String,
        outcomes: Vec<(BlockId, String)>,
    },
    /// A finalizer's completion, resuming the pending exit; a resumed
    /// `break` that reaches `merge` continues after the construct.
    Completion {
        merge: Option<BlockId>,
    },
}

pub(super) struct Walk<'c, 'a> {
    pub(super) context: &'c Context<'a>,
    pub(super) function: &'a mir::Function,
    plan: &'a mir::StructurePlan,
    reachable: Vec<bool>,
    opened: Vec<bool>,
    frames: Vec<Frame>,
    until: Vec<BlockId>,
    conditionals: HashMap<BlockId, StructureId>,
    switches: HashMap<BlockId, StructureId>,
    dispatches: HashMap<BlockId, StructureId>,
    anchors: HashMap<BlockId, Vec<StructureId>>,
    exits: HashMap<BlockId, StructureExit>,
    pub(super) output: String,
    pub(super) indent: usize,
    pub(super) locals: Vec<String>,
    /// The callable identity runtime helpers report.
    pub(super) callable: String,
    /// Whether the function owns a diagnostic frame whose site it updates.
    owns_frame: bool,
    /// The site of the first call the line being written runs. Every call
    /// records its own source location as its caller's site; the line
    /// records the first call's before it runs, and each later call with
    /// another site records its own once its arguments are evaluated.
    pub(super) pending_site: Option<usize>,
    /// The site in effect after the last call written into the line.
    pub(super) line_site: Option<usize>,
    /// Set while writing a call whose result a reference binds: the call
    /// stays a plain PHP call, so the reference binds its returned place.
    pub(super) binds_reference: bool,
    /// The borrow locals that hold a PHP reference to a place.
    /// Every assignment to one rebinds it, so that a later value never
    /// writes the place an earlier assignment bound.
    pub(super) reference_locals: HashSet<LocalId>,
    /// The byte loans of the statement being written.
    pub(super) loans: Vec<Loan>,
    /// The foreach plans by loop header.
    traversals: HashMap<BlockId, &'a mir::ForeachPlan>,
    /// Statements PHP's `foreach` performs itself, by block and position:
    /// the bindings of each element and an unread ordinal's start.
    skipped: HashSet<(BlockId, usize)>,
    /// Foreach ordinals nothing but the traversal reads.
    elided: HashSet<LocalId>,
    /// The expression parts written where their expression reads them.
    inline_parts: HashSet<LocalId>,
    /// The operand each `??` or null-safe construct tests and then uses.
    construct_operands: HashMap<StructureId, LocalId>,
    /// The value each `&&`, `||`, `!`, `??` or null-safe construct gives.
    construct_results: HashMap<StructureId, LocalId>,
    /// The PHP expression of each such part once its assignment is reached.
    inlined: HashMap<LocalId, String>,
    /// The parts in `inlined` no written code has read yet, in the order
    /// they were made.
    held: RefCell<Vec<LocalId>>,
    /// While writing a null-safe construct's present arm: the operand a
    /// method call reaches with `?->`.
    pub(super) null_safe_operand: Option<LocalId>,
    /// The call written with `?->` on that operand.
    pub(super) null_safe_call: Option<String>,
    temporaries: usize,
    /// The variables, without `$`, of each local held in its fields.
    pub(super) fields: HashMap<LocalId, Vec<String>>,
    /// The parameters whose callers pass them in fields: the variables of
    /// each, without `$`, where the local itself is not held in fields.
    parameter_fields: HashMap<LocalId, Vec<String>>,
    /// When the function returns its result in fields: the reference
    /// parameters, without `$`, its fields after the first go to.
    pub(super) return_outputs: Vec<String>,
    /// Every variable name fields and parameters declare.
    declared: HashSet<String>,
    /// Set while writing one host operation of an unsafe region (see
    /// `host`): the targets of its terminator, in `Terminator::targets`
    /// order. Each edge returns the index of its target, which the
    /// companion continues at.
    pub(super) host_targets: Option<Vec<BlockId>>,
}

/// The walk state a tentative expression changes, restored when the
/// expression cannot be written.
struct Snapshot {
    output: usize,
    indent: usize,
    temporaries: usize,
    inlined: HashMap<LocalId, String>,
    held: Vec<LocalId>,
    pending_site: Option<usize>,
    line_site: Option<usize>,
}

/// Where a statement or terminator sits in its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Site {
    Statement(usize),
    Terminator,
}

/// Where PHP output writes compiler values inside the expressions that read
/// them.
#[derive(Default)]
struct Inlining {
    /// The expression parts written where their expression reads them.
    parts: HashSet<LocalId>,
    /// The operand a `??` or null-safe construct tests and then uses.
    operands: HashMap<StructureId, LocalId>,
    /// The value an `&&`, `||`, `!`, `??` or null-safe construct gives
    /// its reader.
    results: HashMap<StructureId, LocalId>,
}

/// Where an expression part is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    /// By the statement at this position of its block.
    Statement(BlockId, usize),
    /// By the checked call ending this block, whose success continues
    /// straight into the reader's block.
    Call(BlockId),
}

/// The expression parts PHP output writes inside the expression that reads
/// them. A part qualifies when its one reader comes right after it, with
/// only other qualifying parts of that reader in between, and the reader
/// reads them in the order they were made: the part then runs exactly
/// where MIR runs it. A checked call's value comes right before its
/// success block when that block has no other way in and opens no
/// construct of its own; a value construct's value comes right before its
/// merge. The operand of `??` or of a null-safe call is read by the
/// construct's test and once more by the arm where it is present.
fn inline_parts(
    context: &Context<'_>,
    function: &mir::Function,
    references: &HashSet<LocalId>,
    held: &HashMap<LocalId, Vec<String>>,
) -> Inlining {
    use crate::mir::local_access::{statement_locals, terminator_locals, LocalAccess};
    // PHP moves a value out only through a variable: a part read that way,
    // and a writable borrow, which stays a PHP reference to its place, keep
    // their locals. (A reference binds a held part once it is assigned to
    // its local; see `bind_place`.)
    let mut pinned: HashSet<LocalId> = references
        .iter()
        .copied()
        .filter(|local| {
            function
                .locals
                .get(local.0)
                .is_some_and(|local| local.writable)
        })
        .collect();
    // A value held in fields stays in its variables.
    pinned.extend(held.keys().copied());
    let modes = |callee: mir::FunctionId, position: usize| {
        context
            .function(callee)
            .ok()
            .and_then(|callee| callee.parameter_modes.get(position).copied())
    };
    for block in &function.blocks {
        for statement in &block.statements {
            if matches!(statement, Statement::DropString { .. }) {
                continue;
            }
            statement_locals(statement, &modes, &mut |local, access| {
                if access == LocalAccess::Move {
                    pinned.insert(local);
                }
            });
        }
        terminator_locals(&block.terminator, &modes, &mut |local, access| {
            if access == LocalAccess::Move {
                pinned.insert(local);
            }
        });
    }
    let parts: HashSet<LocalId> = function
        .structure
        .expression_parts
        .iter()
        .copied()
        .filter(|part| !pinned.contains(part))
        .collect();
    if parts.is_empty() {
        return Inlining::default();
    }
    let mut made: HashMap<LocalId, Vec<Made>> = HashMap::default();
    let mut readers: HashMap<LocalId, Vec<(BlockId, Site)>> = HashMap::default();
    let mut reads: HashMap<(BlockId, Site), Vec<LocalId>> = HashMap::default();
    let mut predecessors = vec![0usize; function.blocks.len()];
    for block in &function.blocks {
        for target in block.terminator.targets() {
            if let Some(count) = predecessors.get_mut(target.0) {
                *count += 1;
            }
        }
        let mut note = |site: Site, local: LocalId, access: LocalAccess| {
            if !parts.contains(&local) {
                return;
            }
            match (access, site) {
                (LocalAccess::Write, Site::Statement(index)) => {
                    made.entry(local)
                        .or_default()
                        .push(Made::Statement(block.id, index));
                }
                (LocalAccess::Write, Site::Terminator) => {
                    made.entry(local).or_default().push(Made::Call(block.id));
                }
                _ => {
                    readers.entry(local).or_default().push((block.id, site));
                    reads.entry((block.id, site)).or_default().push(local);
                }
            }
        };
        for (index, statement) in block.statements.iter().enumerate() {
            // Dropping a string releases nothing in PHP.
            if !matches!(statement, Statement::DropString { .. }) {
                statement_locals(statement, &modes, &mut |local, access| {
                    note(Site::Statement(index), local, access)
                });
            }
        }
        terminator_locals(&block.terminator, &modes, &mut |local, access| {
            note(Site::Terminator, local, access)
        });
    }
    // Blocks where PHP opens a construct before the block's own code.
    let mut opens: HashSet<BlockId> = function
        .unsafe_regions
        .iter()
        .map(|region| region.entry)
        .collect();
    for construct in &function.structure.constructs {
        match &construct.shape {
            StructureShape::Loop { header, .. } => {
                opens.insert(*header);
            }
            StructureShape::Try { body, .. } => {
                opens.insert(*body);
            }
            StructureShape::Finalizer { protected, .. } => {
                opens.insert(*protected);
            }
            StructureShape::Labeled { body, .. } => {
                opens.insert(*body);
            }
            StructureShape::Conditional { .. }
            | StructureShape::Switch { .. }
            | StructureShape::Dispatch { .. } => {}
        }
    }
    // A checked call's value, by the success block it continues into.
    let mut calls = HashMap::default();
    for block in &function.blocks {
        if let Terminator::CheckedCall {
            result: Some(result),
            success,
            ..
        } = &block.terminator
        {
            if parts.contains(result)
                && predecessors.get(success.0) == Some(&1)
                && !opens.contains(success)
            {
                calls.insert(*result, (*success, block.id));
            }
        }
    }
    let mut inlining = Inlining::default();
    // Value constructs: each arm ends by giving the construct's value.
    let mut constructs = HashMap::default();
    for (index, construct) in function.structure.constructs.iter().enumerate() {
        let StructureShape::Conditional {
            condition,
            then_entry,
            merge: Some(merge),
            ..
        } = &construct.shape
        else {
            continue;
        };
        let operand_construct = matches!(
            construct.origin,
            mir::StructureOrigin::Coalesce | mir::StructureOrigin::NullSafe
        );
        if !operand_construct && construct.origin != mir::StructureOrigin::Logical {
            continue;
        }
        if opens.contains(merge) {
            continue;
        }
        let arms: Vec<&mir::BasicBlock> = function
            .blocks
            .iter()
            .filter(|block| block.terminator.targets().contains(merge))
            .collect();
        let given = |block: &mir::BasicBlock| {
            let last = block
                .statements
                .iter()
                .rposition(|statement| !matches!(statement, Statement::DropString { .. }))?;
            match &block.statements[last] {
                Statement::AssignLocal { target, .. } => Some((*target, last)),
                _ => None,
            }
        };
        let Some(&first) = arms.first() else {
            continue;
        };
        let Some((result, _)) = given(first) else {
            continue;
        };
        let positions: Option<Vec<Made>> = arms
            .iter()
            .map(|arm| match given(arm) {
                Some((target, position)) if target == result => {
                    Some(Made::Statement(arm.id, position))
                }
                _ => None,
            })
            .collect();
        let Some(positions) = positions else {
            continue;
        };
        if !parts.contains(&result)
            || made.get(&result).map(Vec::len) != Some(positions.len())
            || !positions
                .iter()
                .all(|position| made[&result].contains(position))
        {
            continue;
        }
        let id = StructureId(index);
        constructs.insert(result, *merge);
        inlining.results.insert(id, result);
        if operand_construct {
            let [(_, decision)] = condition.tests()[..] else {
                continue;
            };
            let Some([operand]) = reads.get(&(decision, Site::Terminator)).map(Vec::as_slice)
            else {
                continue;
            };
            // The present arm's use of the operand belongs to the construct.
            let Some(uses) = readers.get_mut(operand) else {
                continue;
            };
            if uses.len() == 2 && uses.iter().any(|(block, _)| block == then_entry) {
                uses.retain(|(block, _)| block != then_entry);
                inlining.operands.insert(id, *operand);
            }
        }
    }
    let facts = PartFacts {
        made,
        readers,
        reads,
        calls,
        constructs,
        statements: function
            .blocks
            .iter()
            .map(|block| block.statements.len())
            .collect(),
    };
    for ((block, site), read) in &facts.reads {
        let next = match site {
            Site::Statement(index) => *index,
            Site::Terminator => function.blocks[block.0].statements.len(),
        };
        facts.claim(read, &mut Some((*block, next)), &mut inlining.parts);
    }
    inlining
}

/// Where each expression part is made and read.
struct PartFacts {
    made: HashMap<LocalId, Vec<Made>>,
    readers: HashMap<LocalId, Vec<(BlockId, Site)>>,
    reads: HashMap<(BlockId, Site), Vec<LocalId>>,
    /// Each checked call's value: its success block and the call's block.
    calls: HashMap<LocalId, (BlockId, BlockId)>,
    /// Each value construct's value, by its merge.
    constructs: HashMap<LocalId, BlockId>,
    /// The statement count of each block.
    statements: Vec<usize>,
}

impl PartFacts {
    /// Claims the longest run of `parts` made right before the reader at
    /// `cursor`, in the order the reader reads them; a claimed part's own
    /// parts must be made right before it. Nothing is claimed past the
    /// start of a value construct, whose own code runs before its value.
    fn claim(
        &self,
        parts: &[LocalId],
        cursor: &mut Option<(BlockId, usize)>,
        inline: &mut HashSet<LocalId>,
    ) {
        for part in parts.iter().rev() {
            let Some((block, next)) = *cursor else {
                return;
            };
            let read_once = self
                .readers
                .get(part)
                .is_some_and(|readers| readers.len() == 1);
            if !read_once {
                return;
            }
            if let Some(merge) = self.constructs.get(part) {
                if *merge != block || next != 0 {
                    return;
                }
                inline.insert(*part);
                *cursor = None;
                return;
            }
            let Some([made]) = self.made.get(part).map(Vec::as_slice) else {
                return;
            };
            let own = match *made {
                Made::Statement(made_in, index) if made_in == block && index + 1 == next => {
                    *cursor = Some((block, index));
                    (block, Site::Statement(index))
                }
                Made::Call(call) if next == 0 && self.calls.get(part) == Some(&(block, call)) => {
                    *cursor = Some((call, self.statements[call.0]));
                    (call, Site::Terminator)
                }
                _ => return,
            };
            inline.insert(*part);
            if let Some(own) = self.reads.get(&own) {
                self.claim(own, cursor, inline);
            }
        }
    }
}

/// Whether a PHP expression needs no grouping as an operand: a variable,
/// a property of one, a call, or a grouped expression.
fn is_atom(expression: &str) -> bool {
    // `?->` reaches a member as `->` does.
    let expression = expression.replace("?->", "->");
    let name = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "_$\\:>-".contains(character))
            && !text.contains("::$")
    };
    if expression.starts_with('$') && name(&expression[1..]) {
        return true;
    }
    let Some(open) = expression.find('(') else {
        return false;
    };
    if !(open == 0 || name(&expression[..open])) {
        return false;
    }
    let Some(close) = closing(&expression, open) else {
        return false;
    };
    if close == expression.len() - 1 {
        return true;
    }
    // A call or grouped expression followed by a member access reads as a
    // variable followed by it does.
    let rest = &expression[close + 1..];
    rest.starts_with("->") && is_atom(&format!("$_{rest}"))
}

/// The position of the parenthesis closing the one at `open`.
fn closing(expression: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in expression[open..].char_indices() {
        if let Some(open_quote) = quote {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                _ if character == open_quote => quote = None,
                _ => {}
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether code besides the traversal reads a foreach plan's ordinal: a
/// sequence index binding copies it and a writable binding stores its
/// element back at it. Lowering gives the ordinal no other reader.
fn keeps_ordinal(plan: &mir::ForeachPlan) -> bool {
    (plan.iteration_kind == mir::ForeachIterationKind::SequenceIndex
        && plan.first_binding.is_some())
        || plan.value_writable
}

/// The positions in the body block of the statements that bind an
/// element, which PHP's `foreach` binds itself: the value binding, a
/// dictionary key binding, and the core collection reads they copy.
fn element_bindings(function: &mir::Function, plan: &mir::ForeachPlan) -> Emit<Vec<usize>> {
    let statements = &function.blocks[plan.body.0].statements;
    let Some(value) = statements.iter().position(|statement| {
        matches!(statement, Statement::AssignLocal { target, .. } if *target == plan.value_binding)
    }) else {
        return malformed("a foreach body binds no element");
    };
    let mut bindings = vec![value];
    for (index, statement) in statements[..value].iter().enumerate() {
        let binds = match statement {
            Statement::CoreCollection {
                collection,
                operation:
                    mir::CoreCollectionOperation::KeyAt { position, .. }
                    | mir::CoreCollectionOperation::ValueAt { position, .. },
            } => *collection == plan.collection && *position == plan.index,
            Statement::AssignLocal { target, .. } => {
                Some(*target) == plan.first_binding
                    && plan.iteration_kind == mir::ForeachIterationKind::DictionaryKey
            }
            _ => false,
        };
        if binds {
            bindings.push(index);
        }
    }
    Ok(bindings)
}

/// A writable argument that lends a byte of `Bytes`. PHP cannot hold a
/// reference into native byte storage, so the byte is read into a slot
/// before the statement and written back once the statement ends, however
/// it ends.
pub(super) struct Loan {
    pub(super) setup: Vec<String>,
    pub(super) writeback: String,
}

/// The borrow locals of `function` that bind a PHP reference to a place: a
/// borrow local some assignment gives a place, and the result of a call
/// that returns a writable borrow.
fn reference_locals(context: &Context<'_>, function: &mir::Function) -> Emit<HashSet<LocalId>> {
    let mut locals = HashSet::default();
    let borrow_home = |local: LocalId| {
        function.locals.get(local.0).is_some_and(|definition| {
            crate::native_closure_abi::local_needs_borrow_home(function, definition)
        })
    };
    for block in &function.blocks {
        for statement in &block.statements {
            if let mir::Statement::AssignLocal { target, value } = statement {
                if borrow_home(*target) && super::places::place_of(value).is_some() {
                    locals.insert(*target);
                }
            }
        }
        let (result, returns_place) = match &block.terminator {
            Terminator::CheckedCall {
                function, result, ..
            } => {
                let callee = context.function(*function)?;
                (
                    *result,
                    Context::returns_place(callee.return_borrow, callee.return_type),
                )
            }
            Terminator::IndirectCall {
                function_type,
                result,
                ..
            }
            | Terminator::CheckedIndirectCall {
                function_type,
                result,
                ..
            } => match context.program.function_types.get(function_type.0) {
                Some(definition) => (
                    *result,
                    Context::returns_place(definition.return_borrow, definition.return_type),
                ),
                None => return malformed("an indirect call names a missing function type"),
            },
            _ => (None, false),
        };
        if let (Some(result), true) = (result, returns_place) {
            locals.insert(result);
        }
    }
    Ok(locals)
}

/// The PHP defaults of a callable's declared parameters: the defaults the
/// source declares, for the trailing parameters that all have one and that
/// PHP can write as a constant expression.
///
/// PHP requires a method to keep every parameter optional that the method
/// it overrides declares optional. An override that declares no default
/// for such a parameter shows the default of the nearest method it
/// overrides; calls from MIR pass every argument, so the default only
/// keeps the declarations compatible.
fn parameter_defaults(
    context: &Context<'_>,
    function: &mir::Function,
) -> Emit<Vec<Option<String>>> {
    let defaults_of = |id: mir::FunctionId| context.program.readable.parameter_defaults.get(&id);
    let mut declared = defaults_of(function.id).cloned().unwrap_or_default();
    if let Some(method) = &function.method {
        let mut ancestor = context.class(method.class)?.parent;
        while let Some(class) = ancestor {
            let overridden = context.program.functions.iter().find(|candidate| {
                !context.skipped.contains(&candidate.id)
                    && candidate.method.as_ref().is_some_and(|identity| {
                        identity.class == class && identity.name == method.name
                    })
            });
            if let Some(inherited) = overridden.and_then(|overridden| defaults_of(overridden.id)) {
                declared.resize(declared.len().max(inherited.len()), None);
                for (own, inherited) in declared.iter_mut().zip(inherited) {
                    if own.is_none() {
                        own.clone_from(inherited);
                    }
                }
            }
            ancestor = context.class(class)?.parent;
        }
    }
    let mut defaults = vec![None; declared.len()];
    for (index, default) in declared.iter().enumerate().rev() {
        match default {
            Some(value) if !super::builds_object(value) => {
                defaults[index] = Some(super::static_value(context, value)?);
            }
            _ => break,
        }
    }
    Ok(defaults)
}

/// Whether a function takes a parameter by PHP reference: one that lends a
/// place the function may write. A closure's environment is an object that
/// holds the places itself, or nothing where the closure captures nothing.
pub(super) fn takes_reference(function: &mir::Function, index: usize) -> bool {
    let environment = function.closure.is_some() && index == 0;
    !environment
        && function.parameter_modes.get(index) == Some(&mir::FunctionParameterMode::Writable)
        && function
            .params
            .get(index)
            .is_some_and(|local| function.is_writable_borrowed_place(*local))
}

/// Writes one PHP function or method.
pub(super) fn emit_function(
    context: &Context<'_>,
    function: &mir::Function,
    output: &mut String,
) -> Emit<()> {
    let mut walk = Walk::new(context, function)?;
    let receiver = usize::from(function.receiver_mode.is_some());
    let defaults = parameter_defaults(context, function)?;
    let mut parameters = Vec::new();
    // Conversions between a parameter's object and its fields.
    let mut prologue = Vec::new();
    for (index, local) in function.params.iter().enumerate().skip(receiver) {
        let Some(definition) = function.locals.get(local.0) else {
            return malformed("parameter names a missing local");
        };
        let reference = if takes_reference(function, index) {
            "&"
        } else {
            ""
        };
        let default = defaults.get(index - receiver).and_then(Option::as_ref);
        let passed = walk
            .fields
            .get(local)
            .or_else(|| walk.parameter_fields.get(local))
            .filter(|_| context.passes_fields(function.id, index))
            .cloned();
        if let Some(variables) = passed {
            // One parameter per field. A default only keeps an override's
            // declaration compatible, so every field defaults to null.
            let layout = super::fields::fields(context, definition.ty)?;
            for (variable, field) in variables.iter().zip(&layout) {
                let hint = field
                    .hint
                    .as_deref()
                    .map(|hint| super::fields::optional(hint, default.is_some()))
                    .map(|hint| format!("{hint} "))
                    .unwrap_or_default();
                let default = if default.is_some() { " = null" } else { "" };
                parameters.push(format!("{hint}{reference}${variable}{default}"));
            }
            if !walk.fields.contains_key(local) {
                let fields: Vec<String> = variables.iter().map(|name| format!("${name}")).collect();
                prologue.push(format!(
                    "${} = {};",
                    walk.locals[local.0],
                    super::fields::boxed(context, definition.ty, &fields)?
                ));
            }
            continue;
        }
        if let Some(targets) = walk.field_variables(*local) {
            let object = format!("${}", walk.locals[local.0]);
            let fields = walk.unbox(definition.ty, &object, Some(&targets))?;
            prologue.extend(walk.assignments(&targets, fields));
        }
        let hint = context
            .names
            .type_hint(&definition.ty)
            .map(|hint| format!("{hint} "))
            .unwrap_or_default();
        let default = default
            .map(|default| format!(" = {default}"))
            .unwrap_or_default();
        parameters.push(format!(
            "{hint}{reference}${}{default}",
            walk.locals[local.0]
        ));
    }
    // A result in fields: its fields after the first go to references the
    // caller passes.
    for output in &walk.return_outputs {
        parameters.push(format!("&${output} = null"));
    }
    let lifecycle = function
        .method
        .as_ref()
        .is_some_and(|method| matches!(method.name.as_str(), "__construct" | "__destruct"));
    let return_hint = match function.return_type {
        _ if lifecycle => String::new(),
        mir::ReturnType::Void => ": void".into(),
        mir::ReturnType::Value(ty) if context.returns_fields(function.id) => {
            super::fields::fields(context, ty)?[0]
                .hint
                .as_ref()
                .map(|hint| format!(": {hint}"))
                .unwrap_or_default()
        }
        mir::ReturnType::Value(ty) => context
            .names
            .type_hint(&ty)
            .map(|hint| format!(": {hint}"))
            .unwrap_or_default(),
    };
    let reference = if Context::returns_place(function.return_borrow, function.return_type) {
        if context.returns_fields(function.id) {
            return malformed("a function returns a place in fields");
        }
        "&"
    } else {
        ""
    };
    let closure_class = function.closure.as_ref().map(|closure| {
        (
            closure.descriptor,
            context.closure_class(closure.descriptor),
        )
    });
    let (indent, declaration) = match (&function.method, closure_class) {
        (None, Some((descriptor, class))) => (
            usize::from(class.is_some()),
            format!(
                "{}function {reference}{}({}){return_hint}",
                if class.is_some() {
                    "public static "
                } else {
                    ""
                },
                context.names.closure_entry(descriptor),
                parameters.join(", ")
            ),
        ),
        (Some(method), _) => {
            let access =
                crate::codegen_php::emit_member_access(&method.access, function.source_span.source);
            let modifier = if function.receiver_mode.is_some() {
                ""
            } else {
                "static "
            };
            (
                1,
                format!(
                    "{access} {modifier}function {reference}{}({}){return_hint}",
                    context.names.method_symbol(function)?,
                    parameters.join(", ")
                ),
            )
        }
        (None, None) => (
            0,
            format!(
                "function {reference}{}({}){return_hint}",
                context.names.function_symbol(function)?,
                parameters.join(", ")
            ),
        ),
    };
    walk.indent = indent + 1;
    if walk.locals.first().map(String::as_str) == Some(RECEIVER) {
        walk.line(&format!("${RECEIVER} = $this;"));
    }
    for line in prologue {
        walk.line(&line);
    }
    let entry = context.program.selected_entry == Some(function.id);
    if walk.owns_frame {
        let site = context.site(function.source_span);
        walk.line(&format!(
            "__doria_frame_enter({}, {site});",
            emit_php_string_literal(&context.callable_name(function)?)
        ));
        walk.open("try {");
    }
    let reports = entry && function.structure.error_exit.is_some();
    if reports {
        walk.open("try {");
    }
    // A runtime-owned class's storage exists before its constructor body
    // runs.
    if let Some(method) = function
        .method
        .as_ref()
        .filter(|method| method.name == "__construct")
    {
        if let Some(payload) = context.class(method.class)?.runtime_payload {
            for line in super::runtime::constructor_prologue(context, payload)? {
                walk.line(&line);
            }
        }
    }
    // A destructor runs once per object, and its class phase's cleanup
    // follows its body however the body ends, as MIR's drop of the object
    // runs it after the destructor returns.
    let destructor_cleanup = match &function.method {
        Some(method) if method.name == "__destruct" => {
            walk.line("if (!__doria_begin_destroy($this, __CLASS__)) { return; }");
            Some(context.phase_cleanup(method.class)?).filter(|lines| !lines.is_empty())
        }
        _ => None,
    };
    if destructor_cleanup.is_some() {
        walk.open("try {");
    }
    walk.sequence(function.entry_block)?;
    walk.trim_trailing("return;");
    if let Some(lines) = destructor_cleanup {
        walk.close_open("} finally {");
        for line in lines {
            walk.line(&line);
        }
        walk.close("}");
    }
    if reports {
        // An Error the entry does not handle ends the program with its report.
        walk.close_open(&format!("}} catch (__DoriaCheckedError ${UNHANDLED}) {{"));
        walk.line(&format!("__doria_report_unhandled_error(${UNHANDLED});"));
        walk.close("}");
    }
    if walk.owns_frame {
        walk.close_open("} finally {");
        walk.line("__doria_frame_leave();");
        walk.close("}");
    }
    let pad = "    ".repeat(indent);
    output.push_str(&format!("{pad}{declaration}\n{pad}{{\n"));
    output.push_str(&walk.output);
    output.push_str(&format!("{pad}}}\n"));
    Ok(())
}

/// PHP variable names for a function's locals. A source variable, and a
/// local a source binding lowers to, keeps its name; a compiler temporary
/// gets a name no source variable in the function has.
fn local_names(function: &mir::Function) -> Vec<String> {
    // PHP's own variables, and the ones generated code declares itself.
    const RESERVED: &[&str] = &[
        "this", "GLOBALS", "_SERVER", "_GET", "_POST", "_FILES", "_COOKIE", "_SESSION", "_REQUEST",
        "_ENV", RECEIVER, UNHANDLED, FRAME,
    ];
    let source = |index: usize, local: &mir::Local| {
        let receiver = index == 0 && function.receiver_mode.is_some();
        !receiver && (!local.synthetic || local.binding.is_some())
    };
    let mut used = HashSet::default();
    let mut names = vec![String::new(); function.locals.len()];
    for (index, local) in function.locals.iter().enumerate() {
        if index == 0 && function.receiver_mode.is_some() {
            names[index] = "this".into();
            continue;
        }
        if !source(index, local) {
            continue;
        }
        let name: String = local
            .name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '_' {
                    character
                } else {
                    '_'
                }
            })
            .collect();
        let base = if RESERVED.contains(&name.as_str()) {
            format!("{name}_")
        } else {
            name
        };
        names[index] = unused(&mut used, base, index);
    }
    for (index, local) in function.locals.iter().enumerate() {
        if !names[index].is_empty() {
            continue;
        }
        let role: String = local
            .name
            .trim_start_matches('_')
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '_'
                }
            })
            .collect();
        names[index] = unused(&mut used, format!("__doria_{role}"), index);
    }
    names
}

/// `base`, or `base` with the local's index when another local has it.
fn unused(used: &mut HashSet<String>, base: String, index: usize) -> String {
    let name = if used.contains(&base) {
        format!("{base}_{index}")
    } else {
        base
    };
    used.insert(name.clone());
    name
}

/// The variable an entry's handler binds an Error it does not handle to.
const UNHANDLED: &str = "__doria_unhandled";

/// The parameter of a host operation that holds its region frame (see
/// `host`).
pub(super) const FRAME: &str = "__doriaFrame";

/// A consuming method moves its receiver, and the receiver's drop must then
/// find nothing. PHP cannot empty `$this`, so such a method holds its
/// receiver in a variable of its own from entry.
fn receiver_named(
    context: &Context<'_>,
    function: &mir::Function,
    mut names: Vec<String>,
) -> Vec<String> {
    let moves_receiver = function.receiver_mode == Some(crate::symbols::ReceiverMode::Consuming)
        && function
            .params
            .first()
            .and_then(|receiver| function.locals.get(receiver.0))
            .is_some_and(|receiver| context.has_cleanup(&receiver.ty));
    if moves_receiver {
        names[0] = RECEIVER.into();
    }
    names
}

/// The variable a consuming method holds its receiver in: a name no local
/// takes, since a compiler temporary's starts `__doria_` and a source
/// variable's that starts `__doria` gains a suffix.
const RECEIVER: &str = "__doriaReceiver";

/// What the borrows that bind PHP references bind.
#[derive(Default)]
struct BorrowBindings {
    /// The locals each borrow binds.
    bound: HashMap<LocalId, Vec<LocalId>>,
    /// The borrows that bind something else: a place other than a local
    /// of the same fields, a value of their own, or a call's result.
    opaque: HashSet<LocalId>,
}

/// What each borrow in `references` binds.
fn bound_locals(
    context: &Context<'_>,
    function: &mir::Function,
    references: &HashSet<LocalId>,
) -> Emit<BorrowBindings> {
    let mut bound: HashMap<LocalId, Vec<LocalId>> = HashMap::default();
    let mut opaque = HashSet::default();
    let shape = |local: LocalId| -> Emit<Option<Vec<String>>> {
        let Some(definition) = function.locals.get(local.0) else {
            return malformed(format!("MIR names missing local{}", local.0));
        };
        if !crate::mir::escape::is_descriptor(context.program, definition.ty) {
            return Ok(None);
        }
        Ok(Some(
            super::fields::fields(context, definition.ty)?
                .into_iter()
                .map(|field| field.suffix)
                .collect(),
        ))
    };
    for block in &function.blocks {
        for statement in &block.statements {
            let mir::Statement::AssignLocal { target, value } = statement else {
                continue;
            };
            if !references.contains(target) {
                continue;
            }
            match super::places::place_of(value) {
                Some(super::places::Place::Local(source))
                    if shape(*target)?.is_some() && shape(*target)? == shape(source)? =>
                {
                    bound.entry(*target).or_default().push(source);
                }
                _ => {
                    opaque.insert(*target);
                }
            }
        }
        match &block.terminator {
            Terminator::CheckedCall { result, .. }
            | Terminator::IndirectCall { result, .. }
            | Terminator::CheckedIndirectCall { result, .. }
            | Terminator::CheckedIo { result, .. } => {
                opaque.extend(result.filter(|result| references.contains(result)));
            }
            _ => {}
        }
    }
    Ok(BorrowBindings { bound, opaque })
}

/// Which locals a function holds in their fields, and the variables of
/// its parameters and result in fields.
#[derive(Default)]
struct FieldLayout {
    fields: HashMap<LocalId, Vec<String>>,
    parameters: HashMap<LocalId, Vec<String>>,
    returns: Vec<String>,
    declared: HashSet<String>,
}

/// The locals MIR's facts keep contained are held in their fields, except
/// where PHP binds an object itself: a foreach element binding, and a
/// borrow that binds a PHP reference to a place it cannot reach in fields.
/// A borrow that only ever binds held locals is held too, and binds a
/// reference to each of their fields; any other borrow binds an object,
/// so every local it binds is one. A writable parameter callers pass as
/// one object stays that object, which they see written.
fn held_fields(
    context: &Context<'_>,
    function: &mir::Function,
    names: &[String],
    references: &HashSet<LocalId>,
    traversals: &HashMap<BlockId, &mir::ForeachPlan>,
) -> Emit<FieldLayout> {
    let mut layout = FieldLayout::default();
    let mut used: HashSet<String> = names.iter().cloned().collect();
    let mut objects: HashSet<LocalId> = HashSet::default();
    for plan in traversals.values() {
        objects.insert(plan.value_binding);
        objects.extend(plan.first_binding);
    }
    for (position, local) in function.params.iter().enumerate() {
        let writable =
            function.parameter_modes.get(position) == Some(&mir::FunctionParameterMode::Writable);
        if writable && !context.passes_fields(function.id, position) {
            objects.insert(*local);
        }
    }
    let BorrowBindings { bound, opaque } = bound_locals(context, function, references)?;
    let contained = |local: LocalId| context.contained(function.id, local);
    loop {
        let before = objects.len();
        for borrow in references {
            let sources = bound.get(borrow).map(Vec::as_slice).unwrap_or(&[]);
            if opaque.contains(borrow)
                || !contained(*borrow)
                || sources
                    .iter()
                    .any(|source| objects.contains(source) || !contained(*source))
            {
                objects.insert(*borrow);
                objects.extend(sources.iter().copied());
            }
        }
        if objects.len() == before {
            break;
        }
    }
    for (position, local) in function.params.iter().enumerate() {
        let writable =
            function.parameter_modes.get(position) == Some(&mir::FunctionParameterMode::Writable);
        if writable && context.passes_fields(function.id, position) && objects.contains(local) {
            return malformed("a writable parameter passed in fields binds an object");
        }
    }
    let named = |local: LocalId, ty: mir::Type, used: &mut HashSet<String>| {
        let base = &names[local.0];
        super::fields::fields(context, ty).map(|fields| {
            fields
                .iter()
                .map(|field| unused(used, format!("{base}{}", field.suffix), local.0))
                .collect::<Vec<_>>()
        })
    };
    for (index, definition) in function.locals.iter().enumerate() {
        let local = LocalId(index);
        if context.contained(function.id, local) && !objects.contains(&local) {
            let variables = named(local, definition.ty, &mut used)?;
            layout.fields.insert(local, variables);
        }
    }
    for (position, local) in function.params.iter().enumerate() {
        if context.passes_fields(function.id, position) && !layout.fields.contains_key(local) {
            let Some(definition) = function.locals.get(local.0) else {
                return malformed("parameter names a missing local");
            };
            let variables = named(*local, definition.ty, &mut used)?;
            layout.parameters.insert(*local, variables);
        }
    }
    if context.returns_fields(function.id) {
        let mir::ReturnType::Value(ty) = function.return_type else {
            return malformed("a function without a result returns it in fields");
        };
        let fields = super::fields::fields(context, ty)?;
        layout.returns = fields[1..]
            .iter()
            .map(|field| unused(&mut used, format!("return{}", field.suffix), names.len()))
            .collect();
    }
    for name in names {
        used.remove(name);
    }
    layout.declared = used;
    Ok(layout)
}

impl<'c, 'a> Walk<'c, 'a> {
    fn new(context: &'c Context<'a>, function: &'a mir::Function) -> Emit<Self> {
        let plan = &function.structure;
        let mut conditionals = HashMap::default();
        let mut switches = HashMap::default();
        let mut dispatches = HashMap::default();
        let mut anchors: HashMap<BlockId, Vec<(u8, StructureId)>> = HashMap::default();
        for (index, construct) in plan.constructs.iter().enumerate() {
            let id = StructureId(index);
            match &construct.shape {
                StructureShape::Conditional { condition, .. } => {
                    let Some((_, first)) = condition.tests().first().copied() else {
                        return malformed("conditional has no test");
                    };
                    conditionals.insert(first, id);
                }
                StructureShape::Loop { header, .. } => {
                    anchors.entry(*header).or_default().push((2, id));
                }
                StructureShape::Switch { decision, .. } => {
                    switches.insert(*decision, id);
                }
                StructureShape::Try { body, .. } => {
                    anchors.entry(*body).or_default().push((1, id));
                }
                StructureShape::Finalizer { protected, .. } => {
                    anchors.entry(*protected).or_default().push((0, id));
                }
                StructureShape::Labeled { body, .. } => {
                    anchors.entry(*body).or_default().push((3, id));
                }
                StructureShape::Dispatch { tests, cases, .. } => {
                    if tests.is_empty() || tests.len() != cases.len() {
                        return malformed("a dispatch needs one test per case");
                    }
                    dispatches.insert(tests[0], id);
                }
            }
        }
        let mut exits = HashMap::default();
        for exit in &plan.exits {
            exits.insert(exit.source, *exit);
        }
        let count = function.blocks.len();
        let mut reachable = vec![false; count];
        let mut pending = vec![function.entry_block];
        while let Some(block) = pending.pop() {
            let Some(seen) = reachable.get_mut(block.0) else {
                return malformed(format!("control reaches missing block{}", block.0));
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            for target in function.blocks[block.0].terminator.targets() {
                pending.push(target);
                // The `catch` runs the statement's own dispatcher.
                pending.push(plan.handler(target));
            }
        }
        let mut traversals = HashMap::default();
        let mut skipped = HashSet::default();
        let mut elided = HashSet::default();
        for statement in function.blocks.iter().flat_map(|block| &block.statements) {
            let Statement::ControlFlowPlan(mir::ControlFlowPlan::Foreach(plan)) = statement else {
                continue;
            };
            if !function.blocks[plan.header.0].statements.is_empty() {
                return malformed("a foreach header does more than test its ordinal");
            }
            traversals.insert(plan.header, plan);
            for index in element_bindings(function, plan)? {
                skipped.insert((plan.body, index));
            }
            if !keeps_ordinal(plan) {
                elided.insert(plan.index);
                let start = function.blocks[plan.setup.0].statements.iter().position(
                    |statement| matches!(statement, Statement::AssignLocal { target, .. } if *target == plan.index),
                );
                let Some(start) = start else {
                    return malformed("a foreach ordinal has no start");
                };
                skipped.insert((plan.setup, start));
            }
        }
        let reference_locals = reference_locals(context, function)?;
        let locals = receiver_named(context, function, local_names(function));
        let layout = held_fields(context, function, &locals, &reference_locals, &traversals)?;
        let inlining = inline_parts(context, function, &reference_locals, &layout.fields);
        let callable = emit_php_string_literal(&match function.diagnostic_frame {
            mir::DiagnosticFrame::Forwarded(owner) => {
                context.callable_name(context.function(owner)?)?
            }
            mir::DiagnosticFrame::Authored | mir::DiagnosticFrame::Caller => {
                context.callable_name(function)?
            }
        });
        Ok(Self {
            context,
            function,
            plan,
            reachable,
            opened: vec![false; plan.constructs.len()],
            frames: Vec::new(),
            until: Vec::new(),
            conditionals,
            switches,
            dispatches,
            anchors: anchors
                .into_iter()
                .map(|(block, mut ids)| {
                    ids.sort();
                    (block, ids.into_iter().map(|(_, id)| id).collect())
                })
                .collect(),
            exits,
            output: String::new(),
            indent: 0,
            locals,
            callable,
            owns_frame: function.owns_diagnostic_frame(),
            pending_site: None,
            line_site: None,
            binds_reference: false,
            reference_locals,
            loans: Vec::new(),
            traversals,
            skipped,
            elided,
            inline_parts: inlining.parts,
            construct_operands: inlining.operands,
            construct_results: inlining.results,
            inlined: HashMap::default(),
            held: RefCell::new(Vec::new()),
            null_safe_operand: None,
            null_safe_call: None,
            temporaries: 0,
            fields: layout.fields,
            parameter_fields: layout.parameters,
            return_outputs: layout.returns,
            declared: layout.declared,
            host_targets: None,
        })
    }

    /// A walk that writes one host operation of `function`'s unsafe
    /// region: every local is a variable of its own, bound to the region
    /// frame, so no expression part is held for a reader, and the receiver
    /// is a variable, since the operation runs outside the object. A
    /// terminator's edges return the index of their target in `targets`.
    pub(super) fn host(
        context: &'c Context<'a>,
        function: &'a mir::Function,
        targets: Vec<BlockId>,
    ) -> Emit<Self> {
        let mut walk = Self::new(context, function)?;
        walk.inline_parts.clear();
        walk.construct_operands.clear();
        walk.construct_results.clear();
        if function.receiver_mode.is_some() {
            walk.locals[0] = RECEIVER.into();
        }
        walk.host_targets = Some(targets);
        Ok(walk)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            output: self.output.len(),
            indent: self.indent,
            temporaries: self.temporaries,
            inlined: self.inlined.clone(),
            held: self.held.borrow().clone(),
            pending_site: self.pending_site,
            line_site: self.line_site,
        }
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.output.truncate(snapshot.output);
        self.indent = snapshot.indent;
        self.temporaries = snapshot.temporaries;
        self.inlined = snapshot.inlined;
        *self.held.borrow_mut() = snapshot.held;
        self.pending_site = snapshot.pending_site;
        self.line_site = snapshot.line_site;
        self.null_safe_operand = None;
        self.null_safe_call = None;
    }

    /// Assigns a part held back for its reader to its local, for a reader
    /// that reads it more than once or binds a reference to it.
    pub(super) fn materialize(&mut self, part: LocalId) -> Emit<()> {
        if let Some(text) = self.inlined.remove(&part) {
            self.held.borrow_mut().retain(|held| *held != part);
            let name = self.local(part)?;
            self.line(&format!("{name} = {text};"));
        }
        Ok(())
    }

    /// Holds a part's PHP expression back for its reader.
    fn hold(&mut self, part: LocalId, text: String) {
        self.inlined.insert(part, text);
        self.held.borrow_mut().push(part);
    }

    pub(super) fn line(&mut self, line: &str) {
        self.line_site = None;
        if let Some(site) = self.pending_site.take() {
            self.set_site(site);
        }
        // A part this line does not read ran before it in MIR: it is
        // assigned first, so it still runs first.
        let held = std::mem::take(&mut *self.held.borrow_mut());
        for part in held {
            if let (Some(text), Some(name)) = (self.inlined.remove(&part), self.locals.get(part.0))
            {
                let assignment = format!("${name} = {text};");
                self.write(&assignment);
            }
        }
        self.write(line);
    }

    /// The site a call at `span` records, when this function owns a frame.
    pub(super) fn call_site(&self, span: crate::source::Span) -> Option<usize> {
        self.owns_frame.then(|| self.context.site(span))
    }

    fn write(&mut self, line: &str) {
        for _ in 0..self.indent {
            self.output.push_str("    ");
        }
        self.output.push_str(line);
        self.output.push('\n');
    }

    /// Records the running site. A site nothing observes before the next
    /// one replaces it is dropped.
    pub(super) fn set_site(&mut self, site: usize) {
        let body = self.output.trim_end_matches('\n');
        let last = body.rfind('\n').map_or(0, |index| index + 1);
        if body[last..].trim_start().starts_with("__doria_set_site(") {
            self.output.truncate(last);
        }
        self.write(&format!("__doria_set_site({site});"));
    }

    fn open(&mut self, line: &str) {
        self.line(line);
        self.indent += 1;
    }

    fn close(&mut self, line: &str) {
        self.indent -= 1;
        self.line(line);
    }

    fn close_open(&mut self, line: &str) {
        self.indent -= 1;
        self.line(line);
        self.indent += 1;
    }

    /// Drops `statement` when it is the last line written at the current
    /// indentation: the code that follows does the same.
    fn trim_trailing(&mut self, statement: &str) {
        let line = format!("{}{statement}\n", "    ".repeat(self.indent));
        if self.output.ends_with(&line) {
            self.output.truncate(self.output.len() - line.len());
        }
    }

    /// A source location the PHP runtime reports a diagnostic at. The span
    /// becomes a diagnostic site, so the runtime can show its excerpt. Code
    /// without a frame of its own reports at its caller's running site, as
    /// native output does: the runtime reads -1 as that site.
    pub(super) fn location(&self, span: crate::source::Span, offset: usize) -> i64 {
        if !self.owns_frame || span.source.is_compiler_owned() {
            return -1;
        }
        self.context.site(span);
        location(span, offset) as i64
    }

    /// A variable name for generated code that no local of the function has.
    pub(super) fn temporary(&mut self, purpose: &str) -> String {
        loop {
            self.temporaries += 1;
            let name = format!("__doria_{purpose}{}", self.temporaries);
            if !self.locals.contains(&name) && !self.declared.contains(&name) {
                return name;
            }
        }
    }

    pub(super) fn local(&self, local: LocalId) -> Emit<String> {
        if self.elided.contains(&local) {
            return malformed(format!(
                "local{} is a foreach ordinal only its traversal reads",
                local.0
            ));
        }
        if let Some(part) = self.inlined.get(&local) {
            self.held.borrow_mut().retain(|held| *held != local);
            return Ok(if is_atom(part) {
                part.clone()
            } else {
                format!("({part})")
            });
        }
        if self.fields.contains_key(&local) {
            return malformed(format!(
                "local{} is held in its fields and has no variable of its own",
                local.0
            ));
        }
        match self.locals.get(local.0) {
            Some(name) => Ok(format!("${name}")),
            None => malformed(format!("MIR names missing local{}", local.0)),
        }
    }

    fn block(&self, block: BlockId) -> &'a mir::BasicBlock {
        &self.function.blocks[block.0]
    }

    fn terminator(&self, block: BlockId) -> &'a Terminator {
        &self.function.blocks[block.0].terminator
    }

    fn with_frame<T>(&mut self, frame: Frame, walk: impl FnOnce(&mut Self) -> Emit<T>) -> Emit<T> {
        self.frames.push(frame);
        let result = walk(self);
        self.frames.pop();
        result
    }

    fn sequence(&mut self, start: BlockId) -> Emit<()> {
        let mut next = Some(start);
        while let Some(block) = next {
            next = self.step(block)?;
        }
        Ok(())
    }

    fn region(&mut self, entry: BlockId) -> Emit<()> {
        if let Some(entry) = self.target(None, entry)? {
            self.sequence(entry)?;
        }
        Ok(())
    }

    fn statements(&mut self, block: BlockId) -> Emit<()> {
        for (index, statement) in self.block(block).statements.iter().enumerate() {
            match statement {
                _ if self.skipped.contains(&(block, index)) => {}
                Statement::AssignLocal { target, value } if self.inline_parts.contains(target) => {
                    self.part(*target, value)?;
                }
                _ => self.statement(statement)?,
            }
        }
        Ok(())
    }

    /// An expression part: its PHP expression, for its reader to write,
    /// unless writing it needs lines of its own.
    fn part(&mut self, target: LocalId, value: &mir::Rvalue) -> Emit<()> {
        self.with_loans(|walk| {
            let mark = walk.output.len();
            let text = walk.rvalue(value)?;
            if walk.output.len() == mark && walk.loans.is_empty() {
                walk.hold(target, text);
            } else {
                let name = walk.local(target)?;
                walk.line(&format!("{name} = {text};"));
            }
            Ok(())
        })
    }

    fn step(&mut self, block: BlockId) -> Emit<Option<BlockId>> {
        if let Some(region) = self
            .function
            .unsafe_regions
            .iter()
            .find(|region| region.entry == block)
        {
            return self.unsafe_region(region);
        }
        if let Some(anchored) = self.anchors.get(&block) {
            if let Some(id) = anchored.iter().copied().find(|id| !self.opened[id.0]) {
                self.opened[id.0] = true;
                return self.anchored(id);
            }
        }
        self.statements(block)?;
        if self.until.last() == Some(&block) {
            return Ok(None);
        }
        if let Some(id) = self.conditionals.get(&block).copied() {
            return self.conditional(id);
        }
        if let Some(id) = self.switches.get(&block).copied() {
            return self.switch(id);
        }
        if let Some(id) = self.dispatches.get(&block).copied() {
            return self.dispatch(id);
        }
        self.terminate(block)
    }

    /// The PHP of `block`'s terminator, and the block control continues at.
    pub(super) fn terminate(&mut self, block: BlockId) -> Emit<Option<BlockId>> {
        match self.terminator(block) {
            Terminator::Return(value) if self.context.returns_fields(self.function.id) => {
                self.return_fields(value)?;
                Ok(None)
            }
            Terminator::Return(value) => {
                if Context::returns_place(self.function.return_borrow, self.function.return_type) {
                    // A returned writable borrow returns its place.
                    let place = self.lent_place(value)?;
                    if place.slot {
                        let slot = self.temporary("returned");
                        self.line(&format!("${slot} = {};", place.text));
                        self.line(&format!("return ${slot};"));
                    } else {
                        self.line(&format!("return {};", place.text));
                    }
                    return Ok(None);
                }
                let value = self.rvalue(value)?;
                self.line(&format!("return {value};"));
                Ok(None)
            }
            Terminator::ReturnVoid => {
                self.line("return;");
                Ok(None)
            }
            Terminator::Panic { message, span } => {
                let message = self.string(message)?;
                self.line(&format!(
                    "__doria_panic(\"P1000\", {}, {}, {message}, {});",
                    self.location(*span, span.start),
                    self.location(*span, span.end),
                    self.callable
                ));
                Ok(None)
            }
            Terminator::Unreachable => {
                // A call, so the arm builds nothing where it is written.
                self.line("__doria_unreachable();");
                Ok(None)
            }
            Terminator::PropagateError { error } => {
                let propagate = self.propagate(*error)?;
                self.line(&propagate);
                Ok(None)
            }
            Terminator::Jump(target) => self.target(Some(block), *target),
            Terminator::Branch { .. } => malformed("a branch belongs to no conditional"),
            Terminator::ErrorSwitch { .. } => malformed("an error switch belongs to no construct"),
            Terminator::IndirectCall {
                callee,
                args,
                result,
                continuation,
                span,
                ..
            } => {
                let place = self.indirect_returns_place(callee)?;
                self.with_loans(|walk| {
                    if let Some(targets) = result.and_then(|result| walk.field_variables(result)) {
                        let fields =
                            walk.indirect_call_fields(callee, args, *span, Some(&targets))?;
                        for line in walk.assignments(&targets, fields) {
                            walk.line(&line);
                        }
                        return Ok(());
                    }
                    if result.is_none() {
                        let call = walk.discarded_indirect_call(callee, args, *span)?;
                        walk.line(&format!("{call};"));
                        return Ok(());
                    }
                    let call = walk
                        .binding_reference(place, |walk| walk.indirect_call(callee, args, *span))?;
                    let line = walk.assign_call_result(*result, call, place)?;
                    walk.line(&line);
                    Ok(())
                })?;
                self.target(None, *continuation)
            }
            Terminator::CheckedIndirectCall {
                callee,
                args,
                result,
                error,
                success,
                failure,
                span,
                ..
            } => {
                let place = self.indirect_returns_place(callee)?;
                self.with_loans(|walk| {
                    if let Some(targets) = result.and_then(|result| walk.field_variables(result)) {
                        let fields =
                            walk.indirect_call_fields(callee, args, *span, Some(&targets))?;
                        let lines = walk.assignments(&targets, fields);
                        return walk.checked(&lines.join("\n"), *error, *failure, None);
                    }
                    if result.is_none() {
                        let call = walk.discarded_indirect_call(callee, args, *span)?;
                        return walk.checked(&format!("{call};"), *error, *failure, None);
                    }
                    let call = walk
                        .binding_reference(place, |walk| walk.indirect_call(callee, args, *span))?;
                    let line = walk.assign_call_result(*result, call, place)?;
                    walk.checked(&line, *error, *failure, None)
                })?;
                self.target(None, *success)
            }
            Terminator::CheckedCall {
                function,
                args,
                result,
                error,
                success,
                failure,
                span,
            } => {
                let callee = self.context.function(*function)?;
                let place = Context::returns_place(callee.return_borrow, callee.return_type);
                self.with_loans(|walk| {
                    if let Some(targets) = result.and_then(|result| walk.field_variables(result)) {
                        let fields = walk.call_fields(*function, args, *span, Some(&targets))?;
                        let lines = walk.assignments(&targets, fields);
                        return walk.checked(&lines.join("\n"), *error, *failure, None);
                    }
                    if result.is_none() {
                        let call = walk.discarded_call(*function, args, *span)?;
                        return walk.checked(&format!("{call};"), *error, *failure, None);
                    }
                    let mark = walk.output.len();
                    let call =
                        walk.binding_reference(place, |walk| walk.call(*function, args, *span))?;
                    // A call whose Error simply propagates is an operand of
                    // the expression that reads its value.
                    if let Some(result) = result.filter(|result| walk.inline_parts.contains(result))
                    {
                        if !place
                            && walk.output.len() == mark
                            && walk.loans.is_empty()
                            && walk.propagates(*error, *failure, None)
                        {
                            walk.hold(result, call);
                            return Ok(());
                        }
                    }
                    let line = walk.assign_call_result(*result, call, place)?;
                    walk.checked(&line, *error, *failure, None)
                })?;
                self.target(None, *success)
            }
            Terminator::CheckedConstruct {
                class,
                properties,
                constructor,
                args,
                result,
                error,
                success,
                failure,
                span,
            } => {
                let construction =
                    self.construct(*class, properties, Some(*constructor), args, *span)?;
                let line = self.assign_result(Some(*result), construction)?;
                self.checked(&line, *error, *failure, None)?;
                self.target(None, *success)
            }
            Terminator::CheckedIo {
                operation,
                result,
                error,
                success,
                failure,
                span,
            } => {
                if let Some((result, targets)) = result.and_then(|result| {
                    self.field_variables(result)
                        .map(|targets| (result, targets))
                }) {
                    let ty = self.local_type(result)?;
                    let fields = self.io_fields(operation, ty, Some(&targets))?;
                    let lines = self.assignments(&targets, fields);
                    self.checked(&lines.join("\n"), *error, *failure, Some(*span))?;
                    return self.target(None, *success);
                }
                let operation = self.io(operation, *span)?;
                let line = self.assign_result(*result, operation)?;
                self.checked(&line, *error, *failure, Some(*span))?;
                self.target(None, *success)
            }
            Terminator::CheckedDeadlineFromNow {
                duration,
                result,
                error,
                success,
                failure,
                span,
            } => {
                let deadline = self
                    .context
                    .names
                    .inline_symbol(crate::inline_value::InlineValueType::Deadline)?;
                let duration = self.local(*duration)?;
                let mut call = format!("{deadline}::__doriaFromNow({duration}->__doriaLowWord())");
                if let Some(site) = self.call_site(*span) {
                    call = format!("__doria_call_site({site}, null) ?? {call}");
                }
                let line = self.assign_result(*result, call)?;
                self.checked(&line, *error, *failure, None)?;
                self.target(None, *success)
            }
            Terminator::CheckedCancellationRequest {
                source,
                error,
                success,
                failure,
                span,
                ..
            } => {
                if let Some(site) = self.call_site(*span) {
                    self.set_site(site);
                }
                let source = self.local(*source)?;
                self.checked(
                    &format!("{source}->__doriaCancel();"),
                    *error,
                    *failure,
                    None,
                )?;
                self.target(None, *success)
            }
        }
    }

    /// An unsafe region, which runs as one call into the native companion
    /// library (Decision 0148 sections 22 and 23). The region frame takes
    /// each local the region reads or writes from its surroundings by
    /// reference, so what the region and its host operations write is the
    /// local's value when the call returns. The code then continues as the
    /// region's exit, or its fallthrough, does.
    fn unsafe_region(&mut self, region: &'a mir::UnsafeRegion) -> Emit<Option<BlockId>> {
        let Some(index) = self
            .context
            .program
            .companion
            .regions
            .iter()
            .position(|companion| companion.id == region.id)
        else {
            return malformed("an unsafe region has no companion entry");
        };
        let mut seeds = Vec::new();
        for input in &region.inputs {
            self.materialize(input.local)?;
            seeds.push(format!(
                "{} => &{}",
                input.local.0,
                self.local(input.local)?
            ));
        }
        let frame = format!("${}", self.temporary("region"));
        self.line(&format!(
            "{frame} = __DoriaCompanion::run({index}, [{}]);",
            seeds.join(", ")
        ));
        for (position, exit) in region.exits.iter().enumerate() {
            self.open(&format!("if ({frame}[-1] === {position}) {{"));
            match exit.target {
                Some(target) => {
                    if let Some(next) = self.target(Some(exit.source), target)? {
                        self.sequence(next)?;
                    }
                }
                // The exit's own terminator leaves the function, after the
                // region gave its outputs back.
                None => {
                    if self.terminate(exit.source)?.is_some() {
                        return malformed("an exit without a landing block continues");
                    }
                }
            }
            self.close("}");
        }
        self.target(None, region.continuation)
    }

    /// Writes `write`, a statement, inside the byte loans it takes: each
    /// loan's slot is filled before the statement and written back after
    /// it.
    pub(super) fn with_loans(&mut self, write: impl FnOnce(&mut Self) -> Emit<()>) -> Emit<()> {
        let outer = std::mem::take(&mut self.loans);
        let start = self.output.len();
        let written = write(self);
        let loans = std::mem::replace(&mut self.loans, outer);
        written?;
        if loans.is_empty() {
            return Ok(());
        }
        let body = self.output.split_off(start);
        for loan in &loans {
            for line in &loan.setup {
                self.write(line);
            }
        }
        self.write("try {");
        for line in body.lines() {
            if !line.is_empty() {
                self.output.push_str("    ");
            }
            self.output.push_str(line);
            self.output.push('\n');
        }
        self.write("} finally {");
        self.indent += 1;
        for loan in loans.iter().rev() {
            self.write(&loan.writeback);
        }
        self.indent -= 1;
        self.write("}");
        Ok(())
    }

    /// Writes `write` with `binds_reference` set when `place` holds.
    pub(super) fn binding_reference(
        &mut self,
        place: bool,
        write: impl FnOnce(&mut Self) -> Emit<String>,
    ) -> Emit<String> {
        let outer = std::mem::replace(&mut self.binds_reference, place);
        let written = write(self);
        self.binds_reference = outer;
        written
    }

    /// Whether an indirect call returns a PHP reference to a place.
    fn indirect_returns_place(&self, callee: &mir::IndirectCallee) -> Emit<bool> {
        let function_type = match callee {
            mir::IndirectCallee::Closure(value) => value.function_type(),
            mir::IndirectCallee::InterfaceMethod {
                interface, slot, ..
            } => match self
                .context
                .program
                .interface_types
                .get(interface.0)
                .and_then(|interface| interface.methods.get(*slot))
            {
                Some(method) => method.signature,
                None => return malformed("an interface call names a missing method"),
            },
        };
        match self.context.program.function_types.get(function_type.0) {
            Some(definition) => Ok(Context::returns_place(
                definition.return_borrow,
                definition.return_type,
            )),
            None => malformed("an indirect call names a missing function type"),
        }
    }

    /// Assigns a call's result, binding a reference when the call returns
    /// a place.
    fn assign_call_result(
        &self,
        result: Option<LocalId>,
        call: String,
        place: bool,
    ) -> Emit<String> {
        match result {
            Some(local) if place => Ok(format!("{} = &{call};", self.local(local)?)),
            _ => self.assign_result(result, call),
        }
    }

    fn assign_result(&self, result: Option<LocalId>, value: String) -> Emit<String> {
        Ok(match result {
            Some(local) if self.reference_locals.contains(&local) => {
                format!("{} = &__doria_value_slot({value});", self.local(local)?)
            }
            Some(local) => format!("{} = {value};", self.local(local)?),
            None => format!("{value};"),
        })
    }

    /// Carries an Error on to its handler.
    pub(super) fn propagate(&self, error: LocalId) -> Emit<String> {
        Ok(format!("__doria_propagate({});", self.local(error)?))
    }

    /// Writes an operation that can raise a checked Error. Its failure edge
    /// either goes straight to the code that handles the Error, where the
    /// PHP exception goes by itself, or runs code of its own first.
    fn checked(
        &mut self,
        operation: &str,
        error: LocalId,
        failure: BlockId,
        own_origin: Option<crate::source::Span>,
    ) -> Emit<()> {
        if let Some(index) = self.host_target(failure)? {
            // A host operation's Error crosses into the companion as the
            // failure edge the operation took.
            let caught = self.temporary("caught");
            self.open("try {");
            self.line(operation);
            self.close_open(&format!("}} catch (__DoriaCheckedError ${caught}) {{"));
            let local = self.local(error)?;
            self.line(&format!("{local} = __doria_take_error(${caught});"));
            self.line(&format!("return {index};"));
            self.close("}");
            return Ok(());
        }
        if self.propagates(error, failure, own_origin) {
            for line in operation.lines() {
                self.line(line);
            }
            return Ok(());
        }
        let caught = self.temporary("caught");
        self.open("try {");
        for line in operation.lines() {
            self.line(line);
        }
        self.close_open(&format!("}} catch (__DoriaCheckedError ${caught}) {{"));
        let local = self.local(error)?;
        self.line(&format!("{local} = __doria_take_error(${caught});"));
        self.with_frame(Frame::Arm { stop: None }, |walk| walk.region(failure))?;
        self.close("}");
        Ok(())
    }

    /// Whether an operation's Error leaves through PHP's exception alone.
    fn propagates(
        &self,
        error: LocalId,
        failure: BlockId,
        own_origin: Option<crate::source::Span>,
    ) -> bool {
        let destination = self.error_destination();
        Some(self.plan.handler(failure)) == destination
            || self.transparent(failure, error, own_origin, destination)
    }

    /// Whether a failure edge only hands the Error on to `destination`:
    /// moving it between locals and, for an operation that records its own
    /// origin, recording that same origin. PHP's exception does both.
    fn transparent(
        &self,
        failure: BlockId,
        error: LocalId,
        own_origin: Option<crate::source::Span>,
        destination: Option<BlockId>,
    ) -> bool {
        let mut holder = error;
        let mut last = failure;
        let mut statements = self.block(last).statements.iter();
        loop {
            let Some(statement) = statements.next() else {
                match self.terminator(last) {
                    Terminator::Jump(next) if self.plan.releases.contains(next) => {
                        last = *next;
                        statements = self.block(last).statements.iter();
                        continue;
                    }
                    _ => break,
                }
            };
            match statement {
                Statement::AssignLocal {
                    target,
                    value:
                        mir::Rvalue::Interface(mir::InterfaceExpression {
                            value: mir::InterfaceValue::Local { local, .. },
                            ..
                        }),
                } if *local == holder => holder = *target,
                Statement::EnsureErrorOrigin { error, origin }
                    if *error == holder
                        && own_origin.is_some_and(|span| {
                            self.context
                                .program
                                .error_origins
                                .get(origin.0)
                                .is_some_and(|origin| origin.span == span)
                        }) => {}
                statement if self.context.releases(self.function, statement) => {}
                _ => return false,
            }
        }
        matches!(
            self.terminator(last),
            Terminator::Jump(target) if Some(self.plan.handler(*target)) == destination
        ) && matches!(
            self.exits.get(&last),
            Some(StructureExit {
                kind: StructuredExitKind::CheckedError { error },
                through_finalizer: None,
                ..
            }) if *error == holder
        )
    }

    fn target(&mut self, source: Option<BlockId>, target: BlockId) -> Emit<Option<BlockId>> {
        if let Some(index) = self.host_target(target)? {
            self.line(&format!("return {index};"));
            return Ok(None);
        }
        if let Some(exit) = source.and_then(|source| self.exits.get(&source).copied()) {
            self.exit(exit, target)?;
            return Ok(None);
        }
        let mut leave = None;
        for frame in self.frames.iter().rev() {
            match frame {
                Frame::Arm { stop: Some(stop) } if *stop == target => return Ok(None),
                Frame::Labeled {
                    merge,
                    merge_label,
                    outcomes,
                } => {
                    if let Some((_, label)) =
                        outcomes.iter().find(|(outcome, _)| *outcome == target)
                    {
                        leave = Some(label.clone());
                        break;
                    }
                    if *merge == Some(target) {
                        leave = Some(merge_label.clone());
                        break;
                    }
                }
                Frame::Arm { .. } | Frame::Handler { .. } | Frame::Completion { .. } => {}
                Frame::Loop { .. } | Frame::Finalizer { .. } => break,
            }
        }
        if let Some(label) = leave {
            self.line(&format!("goto {label};"));
            return Ok(None);
        }
        if let Some((header, latch, exit, form)) = self.innermost_loop() {
            if target == header {
                // MIR validation lets only a loop's latch repeat a loop
                // that has one.
                if matches!(form, LoopForm::For | LoopForm::Foreach { .. }) {
                    return malformed("a loop body repeats its loop without the latch");
                }
                self.line("continue;");
                return Ok(None);
            }
            if Some(target) == latch {
                self.continue_loop(form);
                return Ok(None);
            }
            if Some(target) == exit {
                self.line("break;");
                return Ok(None);
            }
        }
        Ok(Some(target))
    }

    /// The index of `target` among the targets of the host operation being
    /// written; `None` outside one.
    pub(super) fn host_target(&self, target: BlockId) -> Emit<Option<usize>> {
        match &self.host_targets {
            None => Ok(None),
            Some(targets) => match targets.iter().position(|candidate| *candidate == target) {
                Some(index) => Ok(Some(index)),
                None => malformed(format!(
                    "a host operation continues at block{}, which is none of its targets",
                    target.0
                )),
            },
        }
    }

    /// Runs the innermost loop's latch and repeats it.
    fn continue_loop(&mut self, form: LoopForm) {
        match form {
            LoopForm::Labeled(label) => self.line(&format!("goto {label};")),
            LoopForm::Foreach {
                advance: Some(advance),
            } => {
                self.line(&advance);
                self.line("continue;");
            }
            LoopForm::For | LoopForm::While | LoopForm::Foreach { advance: None } => {
                self.line("continue;")
            }
        }
    }

    fn innermost_loop(&self) -> Option<(BlockId, Option<BlockId>, Option<BlockId>, LoopForm)> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Loop {
                header,
                latch,
                exit,
                form,
            } => Some((*header, *latch, *exit, form.clone())),
            _ => None,
        })
    }

    /// Where a checked Error raised here goes without crossing a
    /// finalizer: the innermost `try`'s dispatcher, or the function's error
    /// exit.
    fn error_destination(&self) -> Option<BlockId> {
        for frame in self.frames.iter().rev() {
            match frame {
                Frame::Handler { dispatcher } => return Some(*dispatcher),
                Frame::Finalizer { .. } => return None,
                _ => {}
            }
        }
        self.plan.error_exit
    }

    /// Whether `target` is where a `break` resumes after crossing the
    /// finalizer whose completion is being written, inside the current loop.
    fn resumed_break(&self, target: BlockId) -> bool {
        for frame in self.frames.iter().rev() {
            match frame {
                Frame::Completion { merge } => return *merge == Some(target),
                Frame::Loop { .. } => return false,
                _ => {}
            }
        }
        false
    }

    fn exit(&mut self, exit: StructureExit, target: BlockId) -> Emit<()> {
        if let Some(region) = exit.through_finalizer {
            // The source block recorded the pending exit; the finalizer
            // body runs next.
            let label = self.frames.iter().rev().find_map(|frame| match frame {
                Frame::Finalizer {
                    region: crossed,
                    label,
                } if *crossed == region => Some(label.clone()),
                _ => None,
            });
            let Some(label) = label else {
                return malformed(format!("an exit crosses finalizer#{} outside it", region.0));
            };
            self.line(&format!("goto {label};"));
            return Ok(());
        }
        match exit.kind {
            StructuredExitKind::Break if self.resumed_break(target) => Ok(()),
            StructuredExitKind::Break => {
                self.line("break;");
                Ok(())
            }
            StructuredExitKind::Continue => match self.innermost_loop() {
                Some((_, latch, _, form)) if Some(target) == latch => {
                    self.continue_loop(form);
                    Ok(())
                }
                Some(_) => {
                    self.line("continue;");
                    Ok(())
                }
                None => malformed("continue outside a loop"),
            },
            StructuredExitKind::Normal | StructuredExitKind::WhenYield { .. } => {
                match self.target(None, target)? {
                    None => Ok(()),
                    Some(_) => malformed("a normal exit ends no construct"),
                }
            }
            StructuredExitKind::CheckedError { error } => {
                let propagate = self.propagate(error)?;
                self.line(&propagate);
                Ok(())
            }
            StructuredExitKind::FunctionReturn { .. } => {
                malformed("a function return exit crosses no finalizer")
            }
        }
    }

    fn anchored(&mut self, id: StructureId) -> Emit<Option<BlockId>> {
        match self.plan.construct(id).shape.clone() {
            StructureShape::Loop {
                header,
                latch,
                exit,
            } => {
                self.emit_loop(header, latch.filter(|latch| self.reachable[latch.0]), exit)?;
                self.continue_after(exit)
            }
            StructureShape::Try {
                body,
                dispatcher,
                merge,
            } => {
                let reached = self.reachable[dispatcher.0];
                let error = if reached {
                    Some(self.dispatcher_error(dispatcher)?)
                } else {
                    None
                };
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    if let Some(error) = error {
                        walk.open("try {");
                        walk.with_frame(Frame::Handler { dispatcher }, |walk| walk.sequence(body))?;
                        let caught = walk.temporary("caught");
                        walk.close_open(&format!("}} catch (__DoriaCheckedError ${caught}) {{"));
                        let local = walk.local(error)?;
                        walk.line(&format!("{local} = __doria_take_error(${caught});"));
                        walk.region(dispatcher)?;
                        walk.close("}");
                    } else {
                        walk.with_frame(Frame::Handler { dispatcher }, |walk| walk.sequence(body))?;
                    }
                    Ok(())
                })?;
                self.continue_after(merge)
            }
            StructureShape::Finalizer {
                region,
                protected,
                body,
                completion,
                merge,
            } => {
                // The protected code leaves for the finalizer body by
                // `goto`, always outward; the completion resumes the
                // pending exit.
                let label = self.temporary("finally");
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    walk.with_frame(
                        Frame::Finalizer {
                            region,
                            label: label.clone(),
                        },
                        |walk| walk.sequence(protected),
                    )?;
                    if walk.reachable[body.0] {
                        walk.trim_trailing(&format!("goto {label};"));
                        walk.line(&format!("{label}:"));
                        walk.with_frame(
                            Frame::Arm {
                                stop: Some(completion),
                            },
                            |walk| walk.sequence(body),
                        )?;
                    }
                    if walk.reachable[completion.0] {
                        walk.with_frame(Frame::Completion { merge }, |walk| {
                            walk.sequence(completion)
                        })?;
                    }
                    Ok(())
                })?;
                self.continue_after(merge)
            }
            StructureShape::Labeled {
                body,
                outcomes,
                merge,
            } => {
                // The body leaves for an outcome or the merge by `goto`,
                // always outward; each outcome then continues at the merge.
                let merge_label = self.temporary("merge");
                let mut labels = Vec::new();
                for outcome in outcomes {
                    if self.reachable[outcome.0] {
                        labels.push((outcome, self.temporary("outcome")));
                    }
                }
                let outcomes = labels;
                let leave = format!("goto {merge_label};");
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    walk.with_frame(
                        Frame::Labeled {
                            merge,
                            merge_label: merge_label.clone(),
                            outcomes: outcomes.clone(),
                        },
                        |walk| walk.sequence(body),
                    )?;
                    for (outcome, label) in &outcomes {
                        walk.line(&leave);
                        walk.line(&format!("{label}:"));
                        walk.region(*outcome)?;
                    }
                    Ok(())
                })?;
                if merge.is_some_and(|merge| self.reachable[merge.0]) {
                    self.trim_trailing(&leave);
                    self.line(&format!("{merge_label}:"));
                }
                self.continue_after(merge)
            }
            _ => {
                malformed("only loops, try statements, finalizers and labeled regions are anchored")
            }
        }
    }

    /// The local a `try` statement's dispatcher reads the caught Error from.
    fn dispatcher_error(&self, dispatcher: BlockId) -> Emit<LocalId> {
        let mut locals = HashSet::default();
        for exit in &self.plan.exits {
            if let StructuredExitKind::CheckedError { error } = exit.kind {
                if matches!(self.terminator(exit.source), Terminator::Jump(target) if self.plan.handler(*target) == dispatcher)
                {
                    locals.insert(error);
                }
            }
        }
        for block in &self.function.blocks {
            if let Some(error) = checked_failure(&block.terminator, self.plan, dispatcher) {
                locals.insert(error);
            }
        }
        match locals.len() {
            1 => Ok(locals.into_iter().next().expect("one local")),
            0 => malformed("a reached dispatcher receives no Error"),
            // MIR validation admits one Error local per dispatcher.
            _ => malformed("a dispatcher receives the Error in several locals"),
        }
    }

    fn continue_after(&mut self, merge: Option<BlockId>) -> Emit<Option<BlockId>> {
        match merge.filter(|merge| self.reachable[merge.0]) {
            Some(merge) => self.target(None, merge),
            None => Ok(None),
        }
    }

    fn emit_loop(
        &mut self,
        header: BlockId,
        latch: Option<BlockId>,
        exit: Option<BlockId>,
    ) -> Emit<()> {
        if let Some(plan) = self.traversals.get(&header).copied() {
            return self.emit_foreach(plan, latch, exit);
        }
        // A latch of plain statements becomes a `for` update.
        let update = match latch {
            Some(latch)
                if !self.anchors.contains_key(&latch)
                    && !self.conditionals.contains_key(&latch)
                    && !self.switches.contains_key(&latch)
                    && matches!(self.terminator(latch), Terminator::Jump(target) if *target == header)
                    && !self.exits.contains_key(&latch) =>
            {
                self.expressions(latch)?
            }
            _ => None,
        };
        // A header that only tests its condition, leaving for the exit when
        // the test fails, becomes the loop's own condition.
        let condition = self.loop_condition(header, exit)?;
        let form = match (latch, &update) {
            (None, _) => LoopForm::While,
            (Some(_), Some(_)) => LoopForm::For,
            (Some(_), None) => LoopForm::Labeled(self.temporary("latch")),
        };
        let frame = Frame::Loop {
            header,
            latch,
            exit,
            form: form.clone(),
        };
        let test = condition
            .as_ref()
            .map_or_else(|| "true".to_string(), |(test, ..)| test.clone());
        let start = self.output.len();
        match &form {
            LoopForm::For => {
                let update = update.unwrap_or_default().join(", ");
                let test = if condition.is_some() {
                    test
                } else {
                    String::new()
                };
                self.open(&format!("for (; {test}; {update}) {{"));
            }
            LoopForm::While | LoopForm::Labeled(_) | LoopForm::Foreach { .. } => {
                self.open(&format!("while ({test}) {{"))
            }
        }
        self.with_frame(frame, |walk| {
            match &condition {
                Some((_, then_entry, merge)) => {
                    let (then_entry, merge) = (*then_entry, *merge);
                    walk.with_frame(Frame::Arm { stop: merge }, |walk| walk.region(then_entry))?;
                    if let Some(next) = walk.continue_after(merge)? {
                        walk.sequence(next)?;
                    }
                }
                None => walk.sequence(header)?,
            }
            if let LoopForm::Labeled(label) = &form {
                // Reaching the latch from the body's end runs straight on.
                let jump = format!("goto {label};");
                walk.trim_trailing(&jump);
                if walk.output[start..].contains(&jump) {
                    walk.line(&format!("{label}:"));
                }
                walk.sequence(latch.expect("labeled loops have a latch"))?;
            }
            walk.trim_trailing("continue;");
            Ok(())
        })?;
        self.close("}");
        Ok(())
    }

    /// A foreach plan's loop as PHP's `foreach`. Validation proves the loop
    /// visits each position of an exclusively borrowed collection once, in
    /// order, and PHP's `foreach` yields the elements in that order, so it
    /// binds the element (and a dictionary's key) the body reads. The
    /// ordinal stays only when the body reads it.
    fn emit_foreach(
        &mut self,
        plan: &'a mir::ForeachPlan,
        latch: Option<BlockId>,
        exit: Option<BlockId>,
    ) -> Emit<()> {
        let collection = self.local(plan.collection)?;
        let iterable = match plan.projection {
            mir::ForeachProjection::Main => collection,
            mir::ForeachProjection::Keys => {
                format!("__doria_collection_projection({collection}, true)")
            }
            mir::ForeachProjection::Values => {
                format!("__doria_collection_projection({collection}, false)")
            }
        };
        let value = self.local(plan.value_binding)?;
        let key = match (plan.iteration_kind, plan.first_binding) {
            (mir::ForeachIterationKind::DictionaryKey, Some(first)) => Some(self.local(first)?),
            _ => None,
        };
        // A writable binding that borrows its element in place binds a
        // PHP reference to it, so writes through the binding reach the
        // collection.
        let borrowed = self.reference_locals.contains(&plan.value_binding);
        // The binding outlives the loop in PHP; it stops naming the last
        // element.
        let release = borrowed.then(|| format!("unset({value});"));
        let element = if borrowed {
            format!("&{value}")
        } else {
            value.clone()
        };
        let binding = match &key {
            Some(key) => format!("{key} => {element}"),
            None => element,
        };
        self.open(&format!("foreach ({iterable} as {binding}) {{"));
        let read_key = match (key, plan.projection) {
            (Some(key), _) => Some(key),
            (None, mir::ForeachProjection::Keys) => Some(value),
            (None, _) => None,
        };
        if let Some(key) = read_key {
            if let Some(read) = self.key_out(plan.collection, &key)? {
                self.line(&format!("{key} = {read};"));
            }
        }
        let advance = if self.elided.contains(&plan.index) {
            None
        } else {
            Some(format!("{}++;", self.local(plan.index)?))
        };
        let frame = Frame::Loop {
            header: plan.header,
            latch,
            exit,
            form: LoopForm::Foreach { advance },
        };
        self.with_frame(frame, |walk| {
            walk.sequence(plan.body)?;
            walk.trim_trailing("continue;");
            Ok(())
        })?;
        self.close("}");
        if let Some(release) = release {
            self.line(&release);
        }
        Ok(())
    }

    /// The condition of a loop whose header block does nothing but test it
    /// and whose failed test leaves the loop. Returns the PHP test, the
    /// body's entry and the conditional's merge.
    fn loop_condition(
        &mut self,
        header: BlockId,
        exit: Option<BlockId>,
    ) -> Emit<Option<(String, BlockId, Option<BlockId>)>> {
        let Some(id) = self.conditionals.get(&header).copied() else {
            return Ok(None);
        };
        let StructureShape::Conditional {
            condition: StructureCondition::Test { decision, .. },
            then_entry,
            else_entry,
            merge,
        } = self.plan.construct(id).shape.clone()
        else {
            return Ok(None);
        };
        let Terminator::Branch {
            condition,
            then_block,
            else_block,
        } = self.terminator(decision)
        else {
            return Ok(None);
        };
        if decision != header
            || !self.block(header).statements.is_empty()
            || Some(*else_block) != exit
            || else_entry != *else_block
            || *then_block != then_entry
        {
            return Ok(None);
        }
        let test = self.bool(condition)?;
        if self.pending_site.is_some() {
            // A test that calls records its call sites each time it runs:
            // the loop tests inside its body.
            self.pending_site = None;
            self.line_site = None;
            return Ok(None);
        }
        Ok(Some((test, then_entry, merge)))
    }

    /// A block's statements as PHP expressions, when each is one.
    fn expressions(&mut self, block: BlockId) -> Emit<Option<Vec<String>>> {
        let saved = (std::mem::take(&mut self.output), self.indent);
        self.indent = 0;
        let result = self.statements(block);
        let (written, indent) = (std::mem::replace(&mut self.output, saved.0), saved.1);
        self.indent = indent;
        result?;
        let mut expressions = Vec::new();
        for line in written.lines() {
            let Some(expression) = line.strip_suffix(';') else {
                return Ok(None);
            };
            if expression.contains(';') || expression.starts_with("throw ") {
                return Ok(None);
            }
            expressions.push(expression.to_string());
        }
        Ok(Some(expressions))
    }

    fn conditional(&mut self, id: StructureId) -> Emit<Option<BlockId>> {
        let StructureShape::Conditional {
            condition,
            then_entry,
            else_entry,
            merge,
        } = self.plan.construct(id).shape.clone()
        else {
            return malformed("conditionals index conditional constructs");
        };
        // A value construct is one PHP expression for its reader.
        if let Some((result, value)) =
            self.value_construct(id, &condition, then_entry, else_entry, merge)?
        {
            if self.inline_parts.contains(&result) {
                self.hold(result, value);
            } else {
                let target = self.local(result)?;
                self.line(&format!("{target} = {value};"));
            }
            return self.continue_after(merge);
        }
        // Otherwise each arm assigns the construct's value, and an operand
        // both the test and an arm read is assigned once first.
        if let Some(result) = self.construct_results.get(&id) {
            self.inline_parts.remove(result);
        }
        if let Some(operand) = self.construct_operands.get(&id).copied() {
            self.materialize(operand)?;
        }
        let test = self.condition(&condition, then_entry, else_entry)?;
        let then_reached = self.reachable[then_entry.0];
        let else_reached = self.reachable[else_entry.0];
        self.with_frame(Frame::Arm { stop: merge }, |walk| {
            walk.open(&format!("if ({}) {{", test.test));
            for statement in &test.then_transfers {
                walk.statement(statement)?;
            }
            if then_reached {
                walk.region(then_entry)?;
            }
            walk.close_open("} else {");
            let before = walk.output.len();
            for statement in &test.else_transfers {
                walk.statement(statement)?;
            }
            if else_reached {
                walk.region(else_entry)?;
            }
            if walk.output.len() == before {
                // Nothing runs when the test fails.
                let opener = format!("{}}} else {{\n", "    ".repeat(walk.indent - 1));
                walk.output.truncate(walk.output.len() - opener.len());
                walk.indent -= 1;
                walk.line("}");
            } else {
                walk.close("}");
            }
            Ok(())
        })?;
        self.continue_after(merge)
    }

    /// The PHP test for a condition tree. The first test's block has been
    /// written already; later tests' blocks are written into a flag when
    /// they run code of their own.
    fn condition(
        &mut self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
    ) -> Emit<Test<'a>> {
        if let StructureCondition::Test { decision, .. } = condition {
            let (test, then_transfers, else_transfers) =
                self.decision(*decision, when_true, when_false)?;
            return Ok(Test {
                test,
                then_transfers,
                else_transfers,
            });
        }
        // A compound condition whose later tests run no code of their own
        // but operands of their test is one PHP expression, which
        // short-circuits as MIR's tests do.
        if let Some(test) = self.tentative_condition(condition, when_true, when_false)? {
            return Ok(Test {
                test,
                then_transfers: Vec::new(),
                else_transfers: Vec::new(),
            });
        }
        // Any other compound condition: evaluate it into a flag, running
        // each later test's own code only when the test is reached.
        let flag = self.temporary("condition");
        let mut first = true;
        self.condition_flag(condition, &flag, &mut first, when_true, when_false)?;
        Ok(Test {
            test: format!("${flag}"),
            then_transfers: Vec::new(),
            else_transfers: Vec::new(),
        })
    }

    /// A condition tree as one PHP expression, when it is one; nothing is
    /// written otherwise.
    fn tentative_condition(
        &mut self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
    ) -> Emit<Option<String>> {
        if !self.expressible(condition, when_true, when_false, true) {
            return Ok(None);
        }
        let snapshot = self.snapshot();
        match self.condition_expression(condition, when_true, when_false)? {
            Some(test) => Ok(Some(test)),
            None => {
                self.restore(snapshot);
                Ok(None)
            }
        }
    }

    /// The value of an `&&`, `||` or `!`, `??` or null-safe construct as
    /// one PHP expression, with the local it gives that value to.
    fn value_construct(
        &mut self,
        id: StructureId,
        condition: &StructureCondition,
        then_entry: BlockId,
        else_entry: BlockId,
        merge: Option<BlockId>,
    ) -> Emit<Option<(LocalId, String)>> {
        let origin = self.plan.construct(id).origin;
        let result = match origin {
            mir::StructureOrigin::Logical => self.logical_result(then_entry, else_entry, merge),
            mir::StructureOrigin::Coalesce | mir::StructureOrigin::NullSafe => {
                self.construct_results.get(&id).copied()
            }
            _ => None,
        };
        let (Some(result), Some(merge)) = (result, merge) else {
            return Ok(None);
        };
        // A reference stays bound to its place by its arms.
        if self.reference_locals.contains(&result) && !self.inline_parts.contains(&result) {
            return Ok(None);
        }
        if origin == mir::StructureOrigin::Logical {
            return Ok(self
                .tentative_condition(condition, then_entry, else_entry)?
                .map(|value| (result, value)));
        }
        let Some(operand) = self.construct_operands.get(&id).copied() else {
            return Ok(None);
        };
        let StructureCondition::Test { decision, .. } = condition else {
            return Ok(None);
        };
        let Terminator::Branch {
            condition: test,
            then_block,
            else_block,
        } = self.terminator(*decision)
        else {
            return Ok(None);
        };
        if *then_block != then_entry || *else_block != else_entry {
            return Ok(None);
        }
        let snapshot = self.snapshot();
        let value =
            self.operand_construct(origin, operand, test, then_entry, else_entry, merge, result)?;
        if value.is_none() {
            self.restore(snapshot);
        }
        Ok(value.map(|value| (result, value)))
    }

    /// `??` or a null-safe call on `operand`, which PHP tests for null as
    /// MIR's presence test does.
    #[allow(clippy::too_many_arguments)]
    fn operand_construct(
        &mut self,
        origin: mir::StructureOrigin,
        operand: LocalId,
        test: &mir::BoolExpression,
        then_entry: BlockId,
        else_entry: BlockId,
        merge: BlockId,
        result: LocalId,
    ) -> Emit<Option<String>> {
        let subject = self.local(operand)?;
        if self.bool(test)? != format!("{subject} !== null") {
            return Ok(None);
        }
        if origin == mir::StructureOrigin::Coalesce {
            // The present arm gives the operand itself.
            if self.arm_value(then_entry, merge, result)?.as_deref() != Some(subject.as_str()) {
                return Ok(None);
            }
            let Some(fallback) = self.arm_value(else_entry, merge, result)? else {
                return Ok(None);
            };
            let fallback = if is_atom(&fallback) {
                fallback
            } else {
                format!("({fallback})")
            };
            return Ok(Some(format!("{subject} ?? {fallback}")));
        }
        // The present arm gives the value of one method call on the
        // operand, which `?->` skips with its arguments when the operand is
        // null; the absent arm gives null.
        self.null_safe_operand = Some(operand);
        self.null_safe_call = None;
        let present = self.arm_value(then_entry, merge, result)?;
        let call = self.null_safe_call.take();
        self.null_safe_operand = None;
        let (Some(present), Some(call)) = (present, call) else {
            return Ok(None);
        };
        if present != call && present != format!("({call})") {
            return Ok(None);
        }
        if self.arm_value(else_entry, merge, result)?.as_deref() != Some("null") {
            return Ok(None);
        }
        Ok(Some(call))
    }

    /// The value an arm gives `result` on its way to `merge`, when the arm
    /// runs nothing else.
    fn arm_value(
        &mut self,
        entry: BlockId,
        merge: BlockId,
        result: LocalId,
    ) -> Emit<Option<String>> {
        let mark = self.output.len();
        let added = self.inline_parts.insert(result);
        let written = self.with_frame(Frame::Arm { stop: Some(merge) }, |walk| walk.region(entry));
        if added {
            self.inline_parts.remove(&result);
        }
        written?;
        let value = self.inlined.remove(&result);
        self.held.borrow_mut().retain(|part| *part != result);
        Ok(value.filter(|_| self.output.len() == mark && self.held.borrow().is_empty()))
    }

    /// The local a logical value's arms assign `true` and `false`, when
    /// each arm does only that before reaching `merge`.
    fn logical_result(
        &self,
        then_entry: BlockId,
        else_entry: BlockId,
        merge: Option<BlockId>,
    ) -> Option<LocalId> {
        let assigned = |entry: BlockId, expected: bool| {
            let block = self.block(entry);
            if !matches!(block.terminator, Terminator::Jump(next) if Some(next) == merge) {
                return None;
            }
            match block.statements.as_slice() {
                [Statement::AssignLocal {
                    target,
                    value:
                        mir::Rvalue::Value(mir::ValueExpression::Bool(mir::BoolExpression::Use {
                            operand: mir::Operand::Scalar(mir::ScalarValue::Bool(value)),
                        })),
                }] if *value == expected => Some(*target),
                _ => None,
            }
        };
        let result = assigned(then_entry, true)?;
        (assigned(else_entry, false)? == result).then_some(result)
    }

    /// Whether a condition tree may be one PHP expression: each test
    /// branches straight to its outcomes, and each test after the first
    /// runs no code before it but operands of its test.
    fn expressible(
        &self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
        first: bool,
    ) -> bool {
        match condition {
            StructureCondition::Test { entry, decision } => {
                let quiet = first || self.operands_only(*entry, *decision);
                let direct = |from: BlockId, to: BlockId| {
                    self.transfers(from, to)
                        .is_ok_and(|statements| statements.is_empty())
                };
                // A test MIR decided already jumps to its outcome.
                quiet
                    && match self.terminator(*decision) {
                        Terminator::Branch {
                            then_block,
                            else_block,
                            ..
                        } => direct(*then_block, when_true) && direct(*else_block, when_false),
                        Terminator::Jump(target) => {
                            direct(*target, when_true) || direct(*target, when_false)
                        }
                        _ => false,
                    }
            }
            StructureCondition::Not(inner) => self.expressible(inner, when_false, when_true, first),
            StructureCondition::And(left, right) => {
                self.expressible(left, right.entry(), when_false, first)
                    && self.expressible(right, when_true, when_false, false)
            }
            StructureCondition::Or(left, right) => {
                self.expressible(left, when_true, right.entry(), first)
                    && self.expressible(right, when_true, when_false, false)
            }
        }
    }

    /// Whether a test's code from `entry` to `decision` only records sites
    /// and makes the parts its test reads: plain parts, and checked calls
    /// each continuing straight on to the next block.
    fn operands_only(&self, entry: BlockId, decision: BlockId) -> bool {
        let mut block = entry;
        loop {
            if !self.reachable[block.0]
                || self.anchors.contains_key(&block)
                || self
                    .function
                    .unsafe_regions
                    .iter()
                    .any(|region| region.entry == block)
                || self.switches.contains_key(&block)
                || self.dispatches.contains_key(&block)
                || (block != decision && self.conditionals.contains_key(&block))
            {
                return false;
            }
            let quiet = self
                .block(block)
                .statements
                .iter()
                .all(|statement| match statement {
                    Statement::SetDiagnosticSite { .. } | Statement::ControlFlowPlan(_) => true,
                    Statement::AssignLocal { target, .. } => self.inline_parts.contains(target),
                    _ => false,
                });
            if !quiet {
                return false;
            }
            if block == decision {
                return true;
            }
            block = match self.terminator(block) {
                Terminator::Jump(next) => *next,
                Terminator::CheckedCall {
                    result: Some(result),
                    success,
                    ..
                } if self.inline_parts.contains(result) => *success,
                _ => return false,
            };
        }
    }

    /// Whether a later test runs code of its own before its decision.
    fn runs_code(&self, entry: BlockId, decision: BlockId) -> bool {
        entry != decision
            || self
                .block(entry)
                .statements
                .iter()
                .any(|statement| matches!(statement, Statement::AssignLocal { .. }))
    }

    /// The PHP expression of a condition tree `expressible` accepts, when
    /// each later test's operands are PHP expressions too. Part of it may
    /// be written when it is not.
    fn condition_expression(
        &mut self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
    ) -> Emit<Option<String>> {
        self.condition_expression_from(condition, when_true, when_false, true)
    }

    fn condition_expression_from(
        &mut self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
        first: bool,
    ) -> Emit<Option<String>> {
        Ok(Some(match condition {
            StructureCondition::Test { entry, decision } => {
                if !first && self.runs_code(*entry, *decision) {
                    // The test's operands, held for the test to read.
                    let mark = self.output.len();
                    self.until.push(*decision);
                    let result = self.sequence(*entry);
                    self.until.pop();
                    result?;
                    if self.output.len() != mark {
                        return Ok(None);
                    }
                }
                match self.terminator(*decision) {
                    Terminator::Branch { condition, .. } => self.bool(condition)?,
                    Terminator::Jump(target) => {
                        // An outcome may itself be a decided test that leads
                        // on to the other outcome, so the nearer one decides.
                        let holds = *target == when_true
                            || (*target != when_false
                                && self
                                    .transfers(*target, when_true)
                                    .is_ok_and(|statements| statements.is_empty()));
                        holds.to_string()
                    }
                    _ => return malformed("an expressible test does not branch"),
                }
            }
            StructureCondition::Not(inner) => {
                let Some(inner) =
                    self.condition_expression_from(inner, when_false, when_true, first)?
                else {
                    return Ok(None);
                };
                format!("!({inner})")
            }
            StructureCondition::And(left, right) => {
                let Some(left) =
                    self.condition_expression_from(left, right.entry(), when_false, first)?
                else {
                    return Ok(None);
                };
                let Some(right) =
                    self.condition_expression_from(right, when_true, when_false, false)?
                else {
                    return Ok(None);
                };
                format!("(({left}) && ({right}))")
            }
            StructureCondition::Or(left, right) => {
                let Some(left) =
                    self.condition_expression_from(left, when_true, right.entry(), first)?
                else {
                    return Ok(None);
                };
                let Some(right) =
                    self.condition_expression_from(right, when_true, when_false, false)?
                else {
                    return Ok(None);
                };
                format!("(({left}) || ({right}))")
            }
        }))
    }

    /// Evaluates a compound condition into `flag`. Each test leads to
    /// `when_true` or `when_false`: the next test's entry or an arm.
    fn condition_flag(
        &mut self,
        condition: &StructureCondition,
        flag: &str,
        first: &mut bool,
        when_true: BlockId,
        when_false: BlockId,
    ) -> Emit<()> {
        match condition {
            StructureCondition::Test { entry, decision } => {
                if !*first && !self.reachable[entry.0] {
                    return Ok(());
                }
                if !std::mem::replace(first, false) {
                    self.until.push(*decision);
                    let result = self.sequence(*entry);
                    self.until.pop();
                    result?;
                }
                let (test, then_transfers, else_transfers) =
                    self.decision(*decision, when_true, when_false)?;
                self.line(&format!("${flag} = {test};"));
                // What an outcome runs on its way to the next test or arm
                // runs right after the test.
                match (then_transfers.is_empty(), else_transfers.is_empty()) {
                    (true, true) => {}
                    (false, true) => {
                        self.open(&format!("if (${flag}) {{"));
                        self.transfer_statements(&then_transfers)?;
                        self.close("}");
                    }
                    (true, false) => {
                        self.open(&format!("if (!${flag}) {{"));
                        self.transfer_statements(&else_transfers)?;
                        self.close("}");
                    }
                    (false, false) => {
                        self.open(&format!("if (${flag}) {{"));
                        self.transfer_statements(&then_transfers)?;
                        self.close_open("} else {");
                        self.transfer_statements(&else_transfers)?;
                        self.close("}");
                    }
                }
                Ok(())
            }
            StructureCondition::Not(inner) => {
                self.condition_flag(inner, flag, first, when_false, when_true)?;
                self.line(&format!("${flag} = !${flag};"));
                Ok(())
            }
            StructureCondition::And(left, right) => {
                self.condition_flag(left, flag, first, right.entry(), when_false)?;
                self.open(&format!("if (${flag}) {{"));
                self.condition_flag(right, flag, first, when_true, when_false)?;
                self.close("}");
                Ok(())
            }
            StructureCondition::Or(left, right) => {
                self.condition_flag(left, flag, first, when_true, right.entry())?;
                self.open(&format!("if (!${flag}) {{"));
                self.condition_flag(right, flag, first, when_true, when_false)?;
                self.close("}");
                Ok(())
            }
        }
    }

    fn transfer_statements(&mut self, statements: &[&'a Statement]) -> Emit<()> {
        for statement in statements {
            self.statement(statement)?;
        }
        Ok(())
    }

    /// A single test: its PHP condition and the statements each outcome's
    /// transfer blocks run before the arm.
    #[allow(clippy::type_complexity)]
    fn decision(
        &mut self,
        decision: BlockId,
        when_true: BlockId,
        when_false: BlockId,
    ) -> Emit<(String, Vec<&'a Statement>, Vec<&'a Statement>)> {
        match self.terminator(decision) {
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => {
                let test = self.bool(condition)?;
                let then_transfers = self.transfers(*then_block, when_true)?;
                let else_transfers = self.transfers(*else_block, when_false)?;
                Ok((test, then_transfers, else_transfers))
            }
            Terminator::Jump(target) => {
                let (taken, transfers) = if *target == when_true {
                    (true, Vec::new())
                } else if *target == when_false {
                    (false, Vec::new())
                } else if let Ok(transfers) = self.transfers(*target, when_true) {
                    (true, transfers)
                } else {
                    (false, self.transfers(*target, when_false)?)
                };
                Ok(if taken {
                    ("true".into(), transfers, Vec::new())
                } else {
                    ("false".into(), Vec::new(), transfers)
                })
            }
            _ => malformed("a test does not branch"),
        }
    }

    /// The statements of the blocks that lead from a test's outcome to
    /// `expected` by jumping alone.
    fn transfers(&self, mut target: BlockId, expected: BlockId) -> Emit<Vec<&'a Statement>> {
        let mut statements = Vec::new();
        let mut seen = HashSet::default();
        while target != expected {
            match self.terminator(target) {
                Terminator::Jump(next)
                    if seen.insert(target) && !self.anchors.contains_key(&target) =>
                {
                    statements.extend(self.block(target).statements.iter());
                    target = *next;
                }
                _ => return malformed("a test's outcome does not reach its arm"),
            }
        }
        Ok(statements)
    }

    /// A dispatch over pending cases: an `if` chain over its tests.
    fn dispatch(&mut self, id: StructureId) -> Emit<Option<BlockId>> {
        let StructureShape::Dispatch {
            tests,
            cases,
            merge,
            ..
        } = self.plan.construct(id).shape.clone()
        else {
            return malformed("dispatches index dispatch constructs");
        };
        // `chained`: an `if` of the chain is open and the next case can
        // continue it; `nested`: `else` blocks opened for tests that run
        // statements of their own before testing.
        let mut chained = false;
        let mut nested = 0;
        for (index, (test, case)) in tests.iter().copied().zip(cases.iter().copied()).enumerate() {
            if index > 0 && !self.block(test).statements.is_empty() {
                if chained {
                    self.close_open("} else {");
                    nested += 1;
                    chained = false;
                }
                self.statements(test)?;
            }
            match self.terminator(test) {
                Terminator::Branch {
                    condition,
                    then_block,
                    else_block,
                } if *then_block == case && tests.get(index + 1) == Some(else_block) => {
                    let condition = self.bool(condition)?;
                    if chained && self.pending_site.is_some() {
                        // The test's call sites are recorded where it runs.
                        self.close_open("} else {");
                        nested += 1;
                        chained = false;
                    }
                    if chained {
                        self.close_open(&format!("}} elseif ({condition}) {{"));
                    } else {
                        self.open(&format!("if ({condition}) {{"));
                    }
                    chained = true;
                }
                Terminator::Jump(target) if *target == case && index + 1 == tests.len() => {
                    if chained {
                        self.close_open("} else {");
                    }
                }
                _ => return malformed("a dispatch test does not select its case"),
            }
            if self.reachable[case.0] {
                self.with_frame(Frame::Arm { stop: merge }, |walk| walk.region(case))?;
            }
        }
        if chained {
            self.close("}");
        }
        for _ in 0..nested {
            self.close("}");
        }
        self.continue_after(merge)
    }

    fn switch(&mut self, id: StructureId) -> Emit<Option<BlockId>> {
        let StructureShape::Switch { decision, merge } = self.plan.construct(id).shape.clone()
        else {
            return malformed("switches index switch constructs");
        };
        // MIR validation decides a switch by an Error switch only.
        let Terminator::ErrorSwitch {
            error,
            cases,
            fallback,
        } = self.terminator(decision)
        else {
            return malformed("a switch decides by a terminator other than an Error switch");
        };
        let error = self.local(*error)?;
        self.with_frame(Frame::Arm { stop: merge }, |walk| {
            let mut keyword = "if";
            for (descriptor, target) in cases {
                let Some(descriptor) = walk.context.program.error_descriptors.get(descriptor.0)
                else {
                    return malformed("an error switch names a missing descriptor");
                };
                let class = walk.context.names.class_symbol(descriptor.class)?;
                walk.open(&format!("{keyword} ({error} instanceof {class}) {{"));
                walk.region(*target)?;
                walk.indent -= 1;
                keyword = "} elseif";
            }
            if keyword == "if" {
                walk.region(*fallback)?;
            } else {
                walk.open("} else {");
                walk.region(*fallback)?;
                walk.close("}");
            }
            Ok(())
        })?;
        self.continue_after(merge)
    }
}

/// The local a checked terminator gives its Error when it fails to `target`.
fn checked_failure(
    terminator: &Terminator,
    plan: &mir::StructurePlan,
    dispatcher: BlockId,
) -> Option<LocalId> {
    match terminator {
        Terminator::CheckedCall { error, failure, .. }
        | Terminator::CheckedIndirectCall { error, failure, .. }
        | Terminator::CheckedConstruct { error, failure, .. }
        | Terminator::CheckedIo { error, failure, .. }
        | Terminator::CheckedDeadlineFromNow { error, failure, .. }
        | Terminator::CheckedCancellationRequest { error, failure, .. }
            if plan.handler(*failure) == dispatcher =>
        {
            Some(*error)
        }
        _ => None,
    }
}

/// A test written as PHP, with the statements each outcome runs first.
struct Test<'a> {
    test: String,
    then_transfers: Vec<&'a Statement>,
    else_transfers: Vec<&'a Statement>,
}

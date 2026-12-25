//! Which locals can hold a value of their own at each point of a function, and
//! which must start out empty.
//!
//! A frame gives up what a local holds when another value replaces it and when
//! the function ends. Most locals are temporaries that hold something for a few
//! statements. Everywhere else they are empty, so there is nothing to give up,
//! and a backend emits no release. A local that nothing reads before it gets a
//! value needs no empty value at the start of the function either.
//!
//! An answer errs toward holding and toward starting empty: a local holds
//! nothing only when no path from its last drop, or from the function's start,
//! gives it a value.

use super::local_access::{statement_locals, terminator_locals, LocalAccess, ParameterModes};
use super::*;

/// The facts of one function, and the point a backend has reached in it.
#[derive(Debug, Clone, Default)]
pub struct LocalValues {
    /// By `LocalId`, whether assignments and results are the only things that
    /// give the local a value. A parameter arrives with one, and a local that
    /// a callee, a closure or the runtime can write may have one at any time.
    tracked: Vec<bool>,
    /// By `LocalId`, whether something may read the local before it has a
    /// value.
    starts_empty: Vec<bool>,
    /// What the body does with each parameter.
    parameters: Vec<ParameterUse>,
    /// What may be held where each block starts.
    held: BlockSets,
    now: Vec<u64>,
}

/// What a function's body does with a parameter's own copy of its argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterUse {
    Unused,
    /// The parameter names the caller's argument until the function returns.
    Read,
    /// The body gives the parameter another value or gives its value away.
    Changed,
}

impl LocalValues {
    pub fn of(function: &Function, modes: ParameterModes<'_>) -> Self {
        let uses = Uses::of(function, modes);
        let held = BlockSets::solve(
            function,
            |_| false,
            |now, block, _| {
                for statement in &block.statements {
                    pass(now, statement);
                }
                for local in results(&block.terminator).into_iter().flatten() {
                    set(now, local, true);
                }
            },
        );
        let mut values = Self {
            tracked: uses.tracked(function),
            starts_empty: Vec::new(),
            parameters: uses.parameters(function),
            now: vec![0; held.words],
            held,
        };
        values.starts_empty = values.read_before_written(function, &uses);
        values
    }

    /// Moves to the start of `block`.
    pub fn enter(&mut self, block: BlockId) {
        self.now.copy_from_slice(self.held.at(block));
    }

    /// Moves past `statement`, the next one of the block.
    pub fn pass(&mut self, statement: &Statement) {
        if !self.now.is_empty() {
            pass(&mut self.now, statement);
        }
    }

    /// Whether `local` may hold a value where the next statement starts. In a
    /// function without facts every local may.
    pub fn may_hold(&self, local: LocalId) -> bool {
        !self.tracked.get(local.0).is_some_and(|tracked| *tracked) || has(&self.now, local)
    }

    /// Whether `local` needs the empty value of its type before the first
    /// statement runs.
    pub fn starts_empty(&self, local: LocalId) -> bool {
        self.starts_empty.get(local.0).is_none_or(|starts| *starts)
    }

    pub fn parameters(&self) -> &[ParameterUse] {
        &self.parameters
    }

    /// The local whose string `returned` hands to the caller. The function
    /// ends there, so the string changes hands with the claim the local has on
    /// it: no claim is taken and none is given up.
    pub fn handed_over(&self, returned: &Rvalue) -> Option<LocalId> {
        let local = match returned {
            Rvalue::String(value)
            | Rvalue::NullableString(NullableStringExpression::String(value)) => match value {
                StringExpression::Local(local)
                | StringExpression::NullableLocalAssumeNonNull(local) => *local,
                _ => return None,
            },
            Rvalue::NullableString(NullableStringExpression::Local(local)) => *local,
            _ => return None,
        };
        self.tracked
            .get(local.0)
            .is_some_and(|tracked| *tracked)
            .then_some(local)
    }

    fn read_before_written(&mut self, function: &Function, uses: &Uses) -> Vec<bool> {
        // An owned value, and any string, is given up when it is replaced and
        // when the function ends.
        let given_up = |local: LocalId| {
            let local = &function.locals[local.0];
            local.owned || local.claims_string()
        };
        let parameter = |local: usize| function.params.iter().any(|given| given.0 == local);
        // What may still be without a value where each block starts.
        let unwritten = BlockSets::solve(
            function,
            |local| !parameter(local),
            |now, block, target| {
                for local in block.statements.iter().flat_map(assigned) {
                    set(now, *local, false);
                }
                if let Some(local) = target.and_then(|target| result_at(&block.terminator, target))
                {
                    set(now, local, false);
                }
            },
        );
        let mut early = vec![false; function.locals.len()];
        for block in &function.blocks {
            let mut now = unwritten.at(block.id).to_vec();
            self.enter(block.id);
            for (statement, uses) in block.statements.iter().zip(&uses.statements[block.id.0]) {
                for local in uses.iter().map(|(local, _)| local) {
                    early[local.0] |= has(&now, *local);
                }
                for local in assigned(statement) {
                    // The assignment gives up what the local holds.
                    early[local.0] |=
                        has(&now, *local) && given_up(*local) && self.may_hold(*local);
                    set(&mut now, *local, false);
                }
                self.pass(statement);
            }
            for (local, _) in &uses.terminators[block.id.0] {
                early[local.0] |= has(&now, *local);
            }
            if block.terminator.targets().is_empty() {
                // The end of the function gives up what every local holds.
                for local in (0..function.locals.len()).map(LocalId) {
                    early[local.0] |= has(&now, local) && given_up(local) && self.may_hold(local);
                }
            } else {
                for local in results(&block.terminator).into_iter().flatten() {
                    early[local.0] |= has(&now, local) && given_up(local) && self.may_hold(local);
                }
            }
        }
        early
    }
}

/// A set of locals for each block of a function: what may be true of them where
/// the block starts, by any path that leads there.
#[derive(Debug, Clone, Default)]
struct BlockSets {
    words: usize,
    bits: Vec<u64>,
}

impl BlockSets {
    /// `start` says what is true where the function starts. `step` takes a set
    /// through a block to one of its targets, or to all of them alike.
    fn solve(
        function: &Function,
        start: impl Fn(usize) -> bool,
        step: impl Fn(&mut [u64], &BasicBlock, Option<BlockId>),
    ) -> Self {
        let words = function.locals.len().div_ceil(64);
        let mut sets = Self {
            words,
            bits: vec![0; words * function.blocks.len()],
        };
        let entry = &mut sets.bits[function.entry_block.0 * words..][..words];
        for local in (0..function.locals.len()).filter(|local| start(*local)) {
            set(entry, LocalId(local), true);
        }
        let mut reached = vec![false; function.blocks.len()];
        let mut waiting = vec![false; function.blocks.len()];
        let mut work = std::collections::VecDeque::from([function.entry_block]);
        reached[function.entry_block.0] = true;
        let mut now = vec![0; words];
        while let Some(id) = work.pop_front() {
            waiting[id.0] = false;
            let block = &function.blocks[id.0];
            let split = results(&block.terminator).iter().any(Option::is_some);
            let targets = block.terminator.targets();
            for (index, next) in targets.iter().enumerate() {
                if index == 0 || split {
                    now.copy_from_slice(sets.at(id));
                    step(&mut now, block, Some(*next));
                }
                let mut grew = !std::mem::replace(&mut reached[next.0], true);
                for (known, now) in sets.bits[next.0 * words..].iter_mut().zip(&now) {
                    grew |= *now & !*known != 0;
                    *known |= *now;
                }
                if grew && !std::mem::replace(&mut waiting[next.0], true) {
                    work.push_back(*next);
                }
            }
        }
        // A backend also emits the blocks nothing reaches.
        for (block, _) in reached.iter().enumerate().filter(|(_, reached)| !**reached) {
            sets.bits[block * words..][..words].fill(u64::MAX);
        }
        sets
    }

    fn at(&self, block: BlockId) -> &[u64] {
        &self.bits[block.0 * self.words..][..self.words]
    }
}

fn has(set: &[u64], local: LocalId) -> bool {
    set[local.0 / 64] & (1 << (local.0 % 64)) != 0
}

fn set(set: &mut [u64], local: LocalId, member: bool) {
    let bit = 1 << (local.0 % 64);
    if member {
        set[local.0 / 64] |= bit;
    } else {
        set[local.0 / 64] &= !bit;
    }
}

/// Takes the set of locals that hold a value past `statement`.
fn pass(held: &mut [u64], statement: &Statement) {
    for local in assigned(statement) {
        set(held, *local, true);
    }
    if let Some(local) = dropped(statement) {
        set(held, local, false);
    }
}

/// Every access to a local except the one that assigns it, by block and
/// statement.
struct Uses {
    statements: Vec<Vec<Vec<(LocalId, LocalAccess)>>>,
    terminators: Vec<Vec<(LocalId, LocalAccess)>>,
}

impl Uses {
    fn of(function: &Function, modes: ParameterModes<'_>) -> Self {
        let mut uses = Self {
            statements: Vec::with_capacity(function.blocks.len()),
            terminators: Vec::with_capacity(function.blocks.len()),
        };
        for block in &function.blocks {
            uses.statements.push(
                block
                    .statements
                    .iter()
                    .map(|statement| {
                        let mut found = Vec::new();
                        statement_locals(statement, modes, &mut |local, access| {
                            found.push((local, access));
                        });
                        leave_out(&mut found, assigned(statement).iter().copied());
                        found
                    })
                    .collect(),
            );
            let mut found = Vec::new();
            terminator_locals(&block.terminator, modes, &mut |local, access| {
                found.push((local, access));
            });
            leave_out(&mut found, results(&block.terminator).into_iter().flatten());
            uses.terminators.push(found);
        }
        uses
    }

    fn tracked(&self, function: &Function) -> Vec<bool> {
        let mut tracked = vec![true; function.locals.len()];
        let captures = function
            .closure
            .iter()
            .flat_map(|closure| closure.capture_locals.iter().map(|(_, local)| *local));
        for local in function.params.iter().copied().chain(captures) {
            tracked[local.0] = false;
        }
        let uses = self.statements.iter().flatten().chain(&self.terminators);
        for (local, access) in uses.flatten() {
            tracked[local.0] &= *access != LocalAccess::Write;
        }
        tracked
    }
}

impl Uses {
    fn parameters(&self, function: &Function) -> Vec<ParameterUse> {
        let mut parameters = vec![ParameterUse::Unused; function.locals.len()];
        let uses = self.statements.iter().flatten().chain(&self.terminators);
        for (local, access) in uses.flatten() {
            let found = &mut parameters[local.0];
            *found = match (*found, access) {
                (ParameterUse::Unused | ParameterUse::Read, LocalAccess::Read) => {
                    ParameterUse::Read
                }
                _ => ParameterUse::Changed,
            };
        }
        for block in &function.blocks {
            let results = results(&block.terminator).into_iter().flatten();
            let written = block.statements.iter().flat_map(assigned).copied();
            for local in written.chain(results) {
                parameters[local.0] = ParameterUse::Changed;
            }
        }
        function
            .params
            .iter()
            .map(|local| parameters[local.0])
            .collect()
    }
}

/// Removes the write that gives each local in `assigned` its value.
fn leave_out(accesses: &mut Vec<(LocalId, LocalAccess)>, assigned: impl Iterator<Item = LocalId>) {
    for local in assigned {
        if let Some(at) = accesses
            .iter()
            .rposition(|access| *access == (local, LocalAccess::Write))
        {
            accesses.swap_remove(at);
        }
    }
}

/// The locals a statement gives a whole new value.
fn assigned(statement: &Statement) -> &[LocalId] {
    match statement {
        Statement::AssignLocal { target, .. } => std::slice::from_ref(target),
        Statement::AssignLocalGroup { targets, .. } => targets,
        _ => &[],
    }
}

/// The local that receives `terminator`'s result or error where it continues
/// at `target`.
fn result_at(terminator: &Terminator, target: BlockId) -> Option<LocalId> {
    let [result, error] = results(terminator);
    match terminator {
        Terminator::CheckedCall {
            success, failure, ..
        }
        | Terminator::CheckedIndirectCall {
            success, failure, ..
        }
        | Terminator::CheckedConstruct {
            success, failure, ..
        }
        | Terminator::CheckedIo {
            success, failure, ..
        }
        | Terminator::CheckedDeadlineFromNow {
            success, failure, ..
        }
        | Terminator::CheckedCancellationRequest {
            success, failure, ..
        } => match (target == *success, target == *failure) {
            (true, false) => result,
            (false, true) => error,
            _ => None,
        },
        _ => result,
    }
}

/// The local a statement drops, which it leaves empty.
fn dropped(statement: &Statement) -> Option<LocalId> {
    match statement {
        Statement::DropClass { local, .. }
        | Statement::DropSharedReference { local, .. }
        | Statement::DropWeakReference { local, .. }
        | Statement::DropWritableSharedReference { local, .. }
        | Statement::DropWritableWeakReference { local, .. }
        | Statement::DropSharedReferenceAccess { local, .. }
        | Statement::DropString { local }
        | Statement::DropMixed { local }
        | Statement::DropError { local }
        | Statement::DropCollection { local, .. }
        | Statement::DropPayloadEnum { local, .. }
        | Statement::DropInlineValue { local, .. }
        | Statement::DropFunction { local, .. } => Some(*local),
        _ => None,
    }
}

/// The locals that receive a terminator's result and its error.
fn results(terminator: &Terminator) -> [Option<LocalId>; 2] {
    match terminator {
        Terminator::CheckedCall { result, error, .. }
        | Terminator::CheckedIndirectCall { result, error, .. }
        | Terminator::CheckedIo { result, error, .. }
        | Terminator::CheckedDeadlineFromNow { result, error, .. }
        | Terminator::CheckedCancellationRequest { result, error, .. } => [*result, Some(*error)],
        Terminator::CheckedConstruct { result, error, .. } => [Some(*result), Some(*error)],
        Terminator::IndirectCall { result, .. } => [*result, None],
        Terminator::Return(_)
        | Terminator::ReturnVoid
        | Terminator::Panic { .. }
        | Terminator::Unreachable
        | Terminator::Jump(_)
        | Terminator::Branch { .. }
        | Terminator::ErrorSwitch { .. }
        | Terminator::PropagateError { .. } => [None, None],
    }
}

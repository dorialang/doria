//! Checks a function's structure plan against its control-flow graph.
//!
//! The check walks the graph the way a structured backend emits it: each
//! construct opens where the plan anchors it, conditionals evaluate their
//! condition tree and then each arm, loops run their body and latch, and
//! every jump either continues straight on, ends an arm at its merge,
//! repeats or leaves a loop, or is a recorded structured exit. The plan is
//! complete and consistent exactly when that walk reaches every reachable
//! block once.

use crate::collections::HashMap;

use super::malformed_mir;
use crate::backend::BackendError;
use crate::mir::{
    self, BlockId, Statement, StructureCondition, StructureExit, StructureId, StructureShape,
    StructuredExitKind, Terminator,
};

pub(super) fn validate(function: &mir::Function) -> Result<(), BackendError> {
    Walk::new(function)?.run()?;
    validate_dispatchers(function)
}

/// Every checked Error a `try` statement's dispatcher receives arrives in
/// one local, which the dispatcher reads: the raising call writes it, or a
/// structured exit carries it there.
fn validate_dispatchers(function: &mir::Function) -> Result<(), BackendError> {
    let plan = &function.structure;
    for construct in &plan.constructs {
        let StructureShape::Try { dispatcher, .. } = construct.shape else {
            continue;
        };
        let mut locals = Vec::new();
        for exit in &plan.exits {
            if let StructuredExitKind::CheckedError { error } = exit.kind {
                let jumps_there = function.blocks.get(exit.source.0).is_some_and(|block| {
                    matches!(block.terminator, Terminator::Jump(target) if plan.handler(target) == dispatcher)
                });
                if jumps_there {
                    locals.push(error);
                }
            }
        }
        for block in &function.blocks {
            match &block.terminator {
                Terminator::CheckedCall { error, failure, .. }
                | Terminator::CheckedIndirectCall { error, failure, .. }
                | Terminator::CheckedConstruct { error, failure, .. }
                | Terminator::CheckedIo { error, failure, .. }
                | Terminator::CheckedDeadlineFromNow { error, failure, .. }
                | Terminator::CheckedCancellationRequest { error, failure, .. }
                    if plan.handler(*failure) == dispatcher =>
                {
                    locals.push(*error);
                }
                _ => {}
            }
        }
        locals.sort_by_key(|local| local.0);
        locals.dedup();
        if locals.len() > 1 {
            return Err(structure_error(
                dispatcher,
                "its dispatcher receives the Error in more than one local",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Frame {
    /// An arm, body or case that ends where control reaches `stop`.
    Arm { stop: Option<BlockId> },
    /// A loop. With a latch, only the latch repeats the loop: every
    /// iteration's end runs it, so the body reaches the header through it.
    Loop {
        header: BlockId,
        latch: Option<BlockId>,
        exit: Option<BlockId>,
        in_latch: bool,
    },
    /// A `try` body: checked Errors go to `dispatcher`.
    Handler { dispatcher: BlockId },
    /// Code a finalizer protects: crossing exits go to `body`.
    Finalizer {
        region: mir::FinalizerRegionId,
        body: BlockId,
    },
    /// The body of a labeled region, which ends at any of its outcomes.
    Labeled { construct: StructureId },
    /// A finalizer's completion, which resumes pending exits. A `break` that
    /// crossed a finalizer attached to its loop resumes at `merge`, where
    /// the loop and its finalizer continue.
    Completion { merge: Option<BlockId> },
}

struct Walk<'function> {
    function: &'function mir::Function,
    plan: &'function mir::StructurePlan,
    reachable: Vec<bool>,
    visited: Vec<bool>,
    opened: Vec<bool>,
    frames: Vec<Frame>,
    /// Decision blocks of condition tests being walked to their decision.
    until: Vec<BlockId>,
    conditionals: HashMap<BlockId, StructureId>,
    switches: HashMap<BlockId, StructureId>,
    dispatches: HashMap<BlockId, StructureId>,
    /// Constructs that open where control enters a block, outermost first.
    anchors: HashMap<BlockId, Vec<StructureId>>,
    exits: HashMap<BlockId, StructureExit>,
    /// Where an Error goes from each release block the walk has reached.
    releases: HashMap<BlockId, Option<BlockId>>,
}

fn structure_error(block: BlockId, message: impl Into<String>) -> BackendError {
    malformed_mir(format!(
        "structure plan does not describe block{}: {}",
        block.0,
        message.into()
    ))
}

/// Whether `statement` gives up something a function holds: it ends a borrow,
/// destroys an owner, or writes an iterated element back to its place.
fn releases(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::EndBorrow { .. }
            | Statement::DropString { .. }
            | Statement::DropClass { .. }
            | Statement::DropSharedReference { .. }
            | Statement::DropWeakReference { .. }
            | Statement::DropWritableSharedReference { .. }
            | Statement::DropWritableWeakReference { .. }
            | Statement::DropSharedReferenceAccess { .. }
            | Statement::DropMixed { .. }
            | Statement::DropError { .. }
            | Statement::DropCollection { .. }
            | Statement::DropPayloadEnum { .. }
            | Statement::DropInlineValue { .. }
            | Statement::DropFunction { .. }
            | Statement::AssignCollectionIndex {
                positional: true,
                ..
            }
            | Statement::AssignRegionIndex { .. }
    )
}

impl<'function> Walk<'function> {
    fn new(function: &'function mir::Function) -> Result<Self, BackendError> {
        let count = function.blocks.len();
        let plan = &function.structure;
        let block_in = |block: BlockId| {
            if block.0 < count {
                Ok(())
            } else {
                Err(malformed_mir(format!(
                    "structure plan names missing block{}",
                    block.0
                )))
            }
        };
        let mut conditionals = HashMap::default();
        let mut switches = HashMap::default();
        let mut dispatches = HashMap::default();
        let mut anchors: HashMap<BlockId, Vec<(u8, StructureId)>> = HashMap::default();
        let mut decisions = HashMap::default();
        for (index, construct) in plan.constructs.iter().enumerate() {
            let id = StructureId(index);
            let mut decision = |block: BlockId| {
                block_in(block)?;
                if decisions.insert(block, id).is_some() {
                    return Err(structure_error(block, "two constructs decide here"));
                }
                Ok(())
            };
            match &construct.shape {
                StructureShape::Conditional {
                    condition,
                    then_entry,
                    else_entry,
                    merge,
                } => {
                    for (entry, test) in condition.tests() {
                        block_in(entry)?;
                        decision(test)?;
                    }
                    let (_, first) = condition.tests()[0];
                    conditionals.insert(first, id);
                    block_in(*then_entry)?;
                    block_in(*else_entry)?;
                    merge.map(block_in).transpose()?;
                }
                StructureShape::Loop {
                    header,
                    latch,
                    exit,
                } => {
                    block_in(*header)?;
                    latch.map(block_in).transpose()?;
                    exit.map(block_in).transpose()?;
                    anchors.entry(*header).or_default().push((2, id));
                }
                StructureShape::Switch {
                    decision: block,
                    merge,
                } => {
                    decision(*block)?;
                    merge.map(block_in).transpose()?;
                    switches.insert(*block, id);
                }
                StructureShape::Try {
                    body,
                    dispatcher,
                    merge,
                } => {
                    block_in(*body)?;
                    block_in(*dispatcher)?;
                    merge.map(block_in).transpose()?;
                    anchors.entry(*body).or_default().push((1, id));
                }
                StructureShape::Finalizer {
                    protected,
                    body,
                    completion,
                    merge,
                    ..
                } => {
                    block_in(*protected)?;
                    block_in(*body)?;
                    block_in(*completion)?;
                    merge.map(block_in).transpose()?;
                    anchors.entry(*protected).or_default().push((0, id));
                }
                StructureShape::Labeled {
                    body,
                    outcomes,
                    merge,
                } => {
                    block_in(*body)?;
                    for outcome in outcomes {
                        block_in(*outcome)?;
                    }
                    merge.map(block_in).transpose()?;
                    anchors.entry(*body).or_default().push((3, id));
                }
                StructureShape::Dispatch {
                    tests,
                    cases,
                    merge,
                    ..
                } => {
                    if tests.is_empty() || tests.len() != cases.len() {
                        return Err(malformed_mir(
                            "structure dispatch needs one test block per case",
                        ));
                    }
                    for test in tests {
                        decision(*test)?;
                    }
                    for case in cases {
                        block_in(*case)?;
                    }
                    merge.map(block_in).transpose()?;
                    dispatches.insert(tests[0], id);
                }
            }
        }
        let mut exits = HashMap::default();
        for exit in &plan.exits {
            block_in(exit.source)?;
            if exits.insert(exit.source, *exit).is_some() {
                return Err(structure_error(exit.source, "two exits leave here"));
            }
        }
        plan.error_exit.map(block_in).transpose()?;
        for release in &plan.releases {
            block_in(*release)?;
            if !matches!(function.blocks[release.0].terminator, Terminator::Jump(_)) {
                return Err(structure_error(
                    *release,
                    "a release block goes on to one place",
                ));
            }
            if !function.blocks[release.0].statements.iter().all(releases) {
                return Err(structure_error(
                    *release,
                    "a release block does more than release",
                ));
            }
            if anchors.contains_key(release) {
                return Err(structure_error(
                    *release,
                    "a construct starts at a release block",
                ));
            }
        }

        for (arrival, dispatcher) in &plan.arrivals {
            block_in(*arrival)?;
            block_in(*dispatcher)?;
            if anchors.contains_key(arrival) || decisions.contains_key(arrival) {
                return Err(structure_error(
                    *arrival,
                    "a construct starts at a dispatcher of a `try` statement",
                ));
            }
        }

        let mut reachable = vec![false; count];
        let mut pending = vec![function.entry_block];
        block_in(function.entry_block)?;
        while let Some(block) = pending.pop() {
            if std::mem::replace(&mut reachable[block.0], true) {
                continue;
            }
            for target in function.blocks[block.0].terminator.targets() {
                block_in(target)?;
                pending.push(target);
                // Structured output runs the statement's own dispatcher for
                // an Error that arrives at any of them.
                pending.push(plan.handler(target));
            }
        }

        Ok(Self {
            function,
            plan,
            reachable,
            visited: vec![false; count],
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
            releases: HashMap::default(),
        })
    }

    fn run(mut self) -> Result<(), BackendError> {
        self.sequence(self.function.entry_block)?;
        if let Some(block) = self.plan.error_exit.filter(|block| self.reachable[block.0]) {
            self.visit(block)?;
            if !matches!(self.terminator(block), Terminator::PropagateError { .. }) {
                return Err(structure_error(block, "the error exit does not leave"));
            }
        }
        if let Some(block) =
            (0..self.visited.len()).find(|block| self.reachable[*block] && !self.visited[*block])
        {
            return Err(structure_error(
                BlockId(block),
                "no construct, arm or exit reaches it",
            ));
        }
        Ok(())
    }

    fn terminator(&self, block: BlockId) -> &'function Terminator {
        &self.function.blocks[block.0].terminator
    }

    fn visit(&mut self, block: BlockId) -> Result<(), BackendError> {
        if std::mem::replace(&mut self.visited[block.0], true) {
            return Err(structure_error(block, "the walk reaches it twice"));
        }
        Ok(())
    }

    fn with_frame<T>(
        &mut self,
        frame: Frame,
        walk: impl FnOnce(&mut Self) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        self.frames.push(frame);
        let result = walk(self);
        self.frames.pop();
        result
    }

    /// Walks straight-line control from `start` until its region ends.
    fn sequence(&mut self, start: BlockId) -> Result<(), BackendError> {
        let mut next = Some(start);
        while let Some(block) = next {
            next = self.step(block)?;
        }
        Ok(())
    }

    /// Walks the region starting at `entry`, unless entering it already
    /// ends the region (an empty arm, a loop edge or a loop exit).
    fn region(&mut self, entry: BlockId) -> Result<(), BackendError> {
        if let Some(entry) = self.target(None, entry)? {
            self.sequence(entry)?;
        }
        Ok(())
    }

    fn step(&mut self, block: BlockId) -> Result<Option<BlockId>, BackendError> {
        if let Some(anchored) = self.anchors.get(&block) {
            if let Some(id) = anchored.iter().copied().find(|id| !self.opened[id.0]) {
                self.opened[id.0] = true;
                return self.anchored(id);
            }
        }
        if self.plan.releases.contains(&block) {
            // Failures share the rest of the way to one handler.
            let destination = self.error_destination();
            if let Some(walked) = self.releases.insert(block, destination) {
                return if walked == destination && destination.is_some() {
                    Ok(None)
                } else {
                    Err(structure_error(
                        block,
                        "failures with different handlers share its release",
                    ))
                };
            }
        }
        self.visit(block)?;
        if self.until.last() == Some(&block) {
            return Ok(None);
        }
        if let Some(id) = self.conditionals.get(&block).copied() {
            return self.conditional(id);
        }
        if let Some(id) = self.dispatches.get(&block).copied() {
            return self.dispatch(id);
        }
        if let Some(id) = self.switches.get(&block).copied() {
            return self.switch(id);
        }
        match self.terminator(block) {
            Terminator::Return(_)
            | Terminator::ReturnVoid
            | Terminator::Panic { .. }
            | Terminator::Unreachable
            | Terminator::PropagateError { .. } => Ok(None),
            Terminator::Jump(target) => self.target(Some(block), *target),
            Terminator::Branch { .. } => Err(structure_error(
                block,
                "its branch belongs to no conditional",
            )),
            Terminator::ErrorSwitch { .. } => Err(structure_error(
                block,
                "its error switch belongs to no construct",
            )),
            Terminator::IndirectCall { continuation, .. } => self.target(None, *continuation),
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
            } => {
                let (success, failure) = (*success, *failure);
                // The failure edge raises the Error: straight to the code
                // that handles it, or through cleanup to the exit that
                // routes it there.
                if Some(self.plan.handler(failure)) != self.error_destination() {
                    self.with_frame(Frame::Arm { stop: None }, |walk| walk.region(failure))?;
                }
                self.target(None, success)
            }
        }
    }

    /// Where control continues after reaching `target`: `None` when that
    /// ends the current region, otherwise the block to walk next.
    fn target(
        &mut self,
        source: Option<BlockId>,
        target: BlockId,
    ) -> Result<Option<BlockId>, BackendError> {
        if let Some(exit) = source.and_then(|source| self.exits.get(&source).copied()) {
            self.exit(exit, target)?;
            return Ok(None);
        }
        // An arm ends where its construct continues, or where an enclosing
        // conditional continues when nothing follows in between.
        for frame in self.frames.iter().rev() {
            match frame {
                Frame::Arm { stop: Some(stop) } if *stop == target => return Ok(None),
                Frame::Labeled { construct } if self.is_outcome(*construct, target) => {
                    return Ok(None);
                }
                // Leaving a `try` body ends it normally; leaving a loop or
                // a finalizer's protected code needs a recorded exit.
                Frame::Arm { .. }
                | Frame::Labeled { .. }
                | Frame::Completion { .. }
                | Frame::Handler { .. } => {}
                Frame::Loop { .. } | Frame::Finalizer { .. } => break,
            }
        }
        if let Some((header, latch, exit)) = self.innermost_loop() {
            if target == header && latch.is_some() && !self.in_latch() {
                return Err(structure_error(
                    source.unwrap_or(target),
                    format!("it repeats the loop at block{} without its latch", header.0),
                ));
            }
            if target == header || Some(target) == latch || Some(target) == exit {
                return Ok(None);
            }
        }
        Ok(Some(target))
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

    /// Whether reaching `target` ends an enclosing arm.
    fn ends_arm(&self, target: BlockId) -> bool {
        self.frames
            .iter()
            .any(|frame| matches!(frame, Frame::Arm { stop: Some(stop) } if *stop == target))
    }

    /// Whether `target` is where a `break` resumes after crossing the
    /// finalizer whose completion is being walked, inside the current loop.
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

    fn is_outcome(&self, construct: StructureId, target: BlockId) -> bool {
        matches!(
            &self.plan.construct(construct).shape,
            StructureShape::Labeled { outcomes, .. } if outcomes.contains(&target)
        )
    }

    fn innermost_loop(&self) -> Option<(BlockId, Option<BlockId>, Option<BlockId>)> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Loop {
                header,
                latch,
                exit,
                ..
            } => Some((*header, *latch, *exit)),
            _ => None,
        })
    }

    /// Whether the walk is in the latch of the innermost loop.
    fn in_latch(&self) -> bool {
        self.frames
            .iter()
            .rev()
            .find_map(|frame| match frame {
                Frame::Loop { in_latch, .. } => Some(*in_latch),
                _ => None,
            })
            .unwrap_or(false)
    }

    fn exit(&self, exit: StructureExit, target: BlockId) -> Result<(), BackendError> {
        let source = exit.source;
        if let Some(region) = exit.through_finalizer {
            let crossed = self.frames.iter().rev().find_map(|frame| match frame {
                Frame::Finalizer { region, body } => Some((*region, *body)),
                _ => None,
            });
            return match crossed {
                Some((crossed, body)) if crossed == region && body == target => Ok(()),
                _ => Err(structure_error(
                    source,
                    format!("its exit does not reach finalizer#{}", region.0),
                )),
            };
        }
        let valid = match exit.kind {
            StructuredExitKind::Break => {
                self.innermost_loop().and_then(|(_, _, exit)| exit) == Some(target)
                    || self.resumed_break(target)
            }
            StructuredExitKind::Continue => self
                .innermost_loop()
                .is_some_and(|(header, latch, _)| latch.unwrap_or(header) == target),
            StructuredExitKind::Normal | StructuredExitKind::WhenYield { .. } => {
                self.ends_arm(target)
            }
            StructuredExitKind::CheckedError { .. } => {
                self.error_destination() == Some(self.plan.handler(target))
            }
            StructuredExitKind::FunctionReturn { .. } => false,
        };
        if valid {
            Ok(())
        } else {
            Err(structure_error(
                source,
                format!(
                    "its {:?} exit to block{} has no destination",
                    exit.kind, target.0
                ),
            ))
        }
    }

    fn anchored(&mut self, id: StructureId) -> Result<Option<BlockId>, BackendError> {
        match self.plan.construct(id).shape.clone() {
            StructureShape::Loop {
                header,
                latch,
                exit,
            } => {
                self.with_frame(
                    Frame::Loop {
                        header,
                        latch,
                        exit,
                        in_latch: false,
                    },
                    |walk| {
                        walk.sequence(header)?;
                        if let Some(latch) = latch.filter(|latch| walk.reachable[latch.0]) {
                            if let Some(Frame::Loop { in_latch, .. }) = walk.frames.last_mut() {
                                *in_latch = true;
                            }
                            walk.sequence(latch)?;
                        }
                        Ok(())
                    },
                )?;
                self.continue_after(exit)
            }
            StructureShape::Try {
                body,
                dispatcher,
                merge,
            } => {
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    walk.with_frame(Frame::Handler { dispatcher }, |walk| walk.sequence(body))?;
                    if walk.reachable[dispatcher.0] {
                        walk.region(dispatcher)?;
                    }
                    for (arrival, own) in &walk.plan.arrivals {
                        if *own == dispatcher && walk.reachable[arrival.0] {
                            walk.arrival(*arrival, dispatcher)?;
                        }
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
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    walk.with_frame(Frame::Finalizer { region, body }, |walk| {
                        walk.sequence(protected)
                    })?;
                    if walk.reachable[body.0] {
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
                self.with_frame(Frame::Arm { stop: merge }, |walk| {
                    walk.with_frame(Frame::Labeled { construct: id }, |walk| walk.sequence(body))?;
                    for outcome in outcomes {
                        if walk.reachable[outcome.0] {
                            walk.region(outcome)?;
                        }
                    }
                    Ok(())
                })?;
                self.continue_after(merge)
            }
            StructureShape::Conditional { .. }
            | StructureShape::Switch { .. }
            | StructureShape::Dispatch { .. } => {
                unreachable!("only loops, try, finalizers and labeled regions are anchored")
            }
        }
    }

    /// Walks a further dispatcher of the statement `dispatcher` belongs to.
    /// Its tests are some of that dispatcher's, in the same order, and lead
    /// to the same clauses. An Error none of them takes goes on where that
    /// dispatcher sends it, or leaves the statement by code of its own.
    fn arrival(&mut self, arrival: BlockId, dispatcher: BlockId) -> Result<(), BackendError> {
        let mut block = arrival;
        let mut own = dispatcher;
        loop {
            self.visit(block)?;
            if !self.function.blocks[block.0].statements.is_empty() {
                return Err(structure_error(block, "a dispatcher does more than test"));
            }
            match self.terminator(block) {
                Terminator::Branch {
                    condition,
                    then_block,
                    else_block,
                } => {
                    loop {
                        let Terminator::Branch {
                            condition: tested,
                            then_block: entry,
                            else_block: next,
                        } = self.terminator(own)
                        else {
                            return Err(structure_error(
                                block,
                                "its statement's dispatcher makes no such test",
                            ));
                        };
                        own = *next;
                        if tested == condition && entry == then_block {
                            break;
                        }
                    }
                    block = *else_block;
                }
                Terminator::Jump(target) => {
                    return if self.dispatcher_leads_to(own, *target) {
                        Ok(())
                    } else {
                        self.region(*target)
                    };
                }
                Terminator::Unreachable => return Ok(()),
                _ => return Err(structure_error(block, "a dispatcher chooses a clause")),
            }
        }
    }

    /// Whether the tests from `own` on enter `target` for some Error.
    fn dispatcher_leads_to(&self, mut own: BlockId, target: BlockId) -> bool {
        loop {
            if own == target {
                return true;
            }
            match self.terminator(own) {
                Terminator::Branch {
                    then_block,
                    else_block,
                    ..
                } => {
                    if *then_block == target {
                        return true;
                    }
                    own = *else_block;
                }
                Terminator::Jump(last) => return *last == target,
                _ => return false,
            }
        }
    }

    /// Continues after a construct at `merge`, when control reaches it.
    fn continue_after(&mut self, merge: Option<BlockId>) -> Result<Option<BlockId>, BackendError> {
        match merge.filter(|merge| self.reachable[merge.0]) {
            Some(merge) => self.target(None, merge),
            None => Ok(None),
        }
    }

    fn conditional(&mut self, id: StructureId) -> Result<Option<BlockId>, BackendError> {
        let StructureShape::Conditional {
            condition,
            then_entry,
            else_entry,
            merge,
        } = self.plan.construct(id).shape.clone()
        else {
            unreachable!("conditionals index conditional constructs");
        };
        let mut first = true;
        self.condition(&condition, then_entry, else_entry, &mut first)?;
        self.with_frame(Frame::Arm { stop: merge }, |walk| {
            for arm in [then_entry, else_entry] {
                if walk.reachable[arm.0] {
                    walk.region(arm)?;
                }
            }
            Ok(())
        })?;
        self.continue_after(merge)
    }

    /// Walks a condition tree whose outcomes continue at `when_true` and
    /// `when_false`. The first test has already been walked to its decision.
    fn condition(
        &mut self,
        condition: &StructureCondition,
        when_true: BlockId,
        when_false: BlockId,
        first: &mut bool,
    ) -> Result<(), BackendError> {
        match condition {
            StructureCondition::Test { entry, decision } => {
                // An operand a constant operand before it skips never runs.
                if !*first && !self.reachable[entry.0] {
                    return Ok(());
                }
                if !std::mem::replace(first, false) {
                    self.until.push(*decision);
                    let result = self.sequence(*entry);
                    self.until.pop();
                    result?;
                    if !self.visited[decision.0] {
                        return Err(structure_error(
                            *decision,
                            "its test does not lead from its entry to its decision",
                        ));
                    }
                }
                match self.terminator(*decision) {
                    Terminator::Branch {
                        then_block,
                        else_block,
                        ..
                    } => {
                        let (then_block, else_block) = (*then_block, *else_block);
                        self.outcome(*decision, then_block, when_true)?;
                        self.outcome(*decision, else_block, when_false)
                    }
                    // A constant test jumps to one outcome. Its target is
                    // that outcome itself or a transfer block leading to it.
                    Terminator::Jump(target) if *target == when_true || *target == when_false => {
                        Ok(())
                    }
                    Terminator::Jump(target) => {
                        let target = *target;
                        self.outcome(*decision, target, when_true)
                            .or_else(|_| self.outcome(*decision, target, when_false))
                    }
                    _ => Err(structure_error(*decision, "its test does not branch")),
                }
            }
            StructureCondition::Not(inner) => self.condition(inner, when_false, when_true, first),
            StructureCondition::And(left, right) => {
                self.condition(left, right.entry(), when_false, first)?;
                self.condition(right, when_true, when_false, first)
            }
            StructureCondition::Or(left, right) => {
                self.condition(left, when_true, right.entry(), first)?;
                self.condition(right, when_true, when_false, first)
            }
        }
    }

    /// Checks that one outcome of a test reaches `expected`, through blocks
    /// that only transfer control (destroying the condition's temporaries).
    fn outcome(
        &mut self,
        decision: BlockId,
        mut target: BlockId,
        expected: BlockId,
    ) -> Result<(), BackendError> {
        let mut transfers = Vec::new();
        while target != expected {
            match self.terminator(target) {
                Terminator::Jump(next)
                    if !self.visited[target.0]
                        && !transfers.contains(&target)
                        && !self.anchors.contains_key(&target) =>
                {
                    transfers.push(target);
                    target = *next;
                }
                _ => {
                    return Err(structure_error(
                        decision,
                        format!("its outcome does not reach block{}", expected.0),
                    ));
                }
            }
        }
        for transfer in transfers {
            self.visit(transfer)?;
        }
        Ok(())
    }

    fn dispatch(&mut self, id: StructureId) -> Result<Option<BlockId>, BackendError> {
        let StructureShape::Dispatch {
            tests,
            cases,
            merge,
            ..
        } = self.plan.construct(id).shape.clone()
        else {
            unreachable!("dispatches index dispatch constructs");
        };
        for (index, test) in tests.iter().copied().enumerate() {
            if index > 0 {
                self.visit(test)?;
            }
            let valid = match self.terminator(test) {
                Terminator::Branch {
                    then_block,
                    else_block,
                    ..
                } => *then_block == cases[index] && tests.get(index + 1) == Some(else_block),
                Terminator::Jump(target) => index + 1 == tests.len() && *target == cases[index],
                _ => false,
            };
            if !valid {
                return Err(structure_error(
                    test,
                    "its dispatch test does not select its case",
                ));
            }
        }
        self.with_frame(Frame::Arm { stop: merge }, |walk| {
            for case in cases {
                if walk.reachable[case.0] {
                    walk.region(case)?;
                }
            }
            Ok(())
        })?;
        self.continue_after(merge)
    }

    fn switch(&mut self, id: StructureId) -> Result<Option<BlockId>, BackendError> {
        let StructureShape::Switch { decision, merge } = self.plan.construct(id).shape.clone()
        else {
            unreachable!("switches index switch constructs");
        };
        // A switch is MIR's one multi-way decision, the Error switch.
        if !matches!(self.terminator(decision), Terminator::ErrorSwitch { .. }) {
            return Err(structure_error(
                decision,
                "its switch decides by a terminator other than an Error switch",
            ));
        }
        let targets = self.terminator(decision).targets();
        self.with_frame(Frame::Arm { stop: merge }, |walk| {
            for target in targets {
                walk.region(target)?;
            }
            Ok(())
        })?;
        self.continue_after(merge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
class Box
{
    function __construct(int $value)
    {
    }
}

function work(): void throws Doria\Std\Io\IoError
{
    let $outer = new Box(1);
    echo "first {$outer->value}\n";
    try {
        let $inner = new Box(2);
        echo "second {$inner->value}\n";
    } catch (Doria\Std\Io\IoError) {
    }
    echo "third {$outer->value}\n";
}

function main(): void
{
    try {
        work();
    } catch (Doria\Std\Io\IoError) {
    }
}
"#;

    fn work() -> mir::Function {
        let program = crate::lower_source_to_mir("releases.doria", SOURCE).unwrap();
        let function = program
            .functions
            .into_iter()
            .find(|function| function.name == "work")
            .unwrap();
        validate(&function).unwrap();
        function
    }

    /// The first block of the failure of each operation, in source order.
    fn failures(function: &mir::Function) -> Vec<BlockId> {
        function
            .blocks
            .iter()
            .filter_map(|block| match block.terminator {
                Terminator::CheckedIo { failure, .. } => Some(failure),
                _ => None,
            })
            .collect()
    }

    fn next(function: &mir::Function, block: BlockId) -> BlockId {
        let Terminator::Jump(next) = function.blocks[block.0].terminator else {
            panic!("block{} goes on to one place", block.0);
        };
        next
    }

    #[test]
    fn failures_with_one_handler_share_their_releases() {
        let function = work();
        let [first, second, third] = failures(&function)[..] else {
            panic!("three writes can fail");
        };
        assert_eq!(next(&function, first), next(&function, third));
        assert_ne!(next(&function, first), next(&function, second));
        assert_eq!(function.structure.releases.len(), 2);
    }

    #[test]
    fn failures_with_different_handlers_share_no_release() {
        let mut function = work();
        let failures = failures(&function);
        let shared = next(&function, failures[0]);
        function.blocks[failures[1].0].terminator = Terminator::Jump(shared);
        let error = validate(&function).unwrap_err();
        assert!(
            error
                .message
                .contains("failures with different handlers share its release"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_release_starts_no_construct() {
        let mut function = work();
        let release = *function.structure.releases.first().unwrap();
        for construct in &mut function.structure.constructs {
            if let StructureShape::Try { body, .. } = &mut construct.shape {
                *body = release;
            }
        }
        let error = validate(&function).unwrap_err();
        assert!(
            error
                .message
                .contains("a construct starts at a release block"),
            "{}",
            error.message
        );
    }

    /// A function whose first call raises only what its second clause takes,
    /// and the dispatcher that tests only that clause.
    fn chosen() -> (mir::Function, BlockId) {
        let program = crate::lower_source_to_mir(
            "arrivals.doria",
            r#"
class First implements Error { function __construct(string $message) {} }
class Second implements Error { function __construct(string $message) {} }
function first(): void throws First { throw new First("first"); }
function second(): void throws Second { throw new Second("second"); }
function work(): void
{
    try { second(); first(); } catch (First $error) { } catch (Second $error) { }
}
function main(): void { work(); }
"#,
        )
        .unwrap();
        let function = program
            .functions
            .into_iter()
            .find(|function| function.name == "work")
            .unwrap();
        validate(&function).unwrap();
        let arrival = *function.structure.arrivals.keys().next().unwrap();
        (function, arrival)
    }

    #[test]
    fn a_dispatcher_tests_only_clauses_of_its_statement() {
        let (mut function, arrival) = chosen();
        let Terminator::Branch {
            then_block,
            else_block,
            ..
        } = &mut function.blocks[arrival.0].terminator
        else {
            panic!("the call's Error needs one test");
        };
        std::mem::swap(then_block, else_block);
        let error = validate(&function).unwrap_err();
        assert!(
            error.message.contains("makes no such test"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_dispatcher_belongs_to_the_statement_around_its_failures() {
        let (mut function, arrival) = chosen();
        function.structure.arrivals.remove(&arrival);
        assert!(validate(&function).is_err());
    }
}

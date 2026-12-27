//! Where a checked Error raised in a `try` body enters its `catch` clauses.
//!
//! The places of one body rarely raise the same Errors. Each place enters a
//! dispatcher that tests only the clauses its Errors can match, so a clause
//! is reached from exactly the places it handles. Places whose Errors lead to the same clauses
//! and go on to the same place outside share a dispatcher.

use std::collections::BTreeSet;

use super::*;
use crate::checked_effects::CatchCoverage;

/// The dispatchers of the `try` statement whose body is being lowered.
pub(super) struct CatchScope {
    /// Every clause of the statement in source order, with the position of
    /// its handler when this specialization can enter it.
    clauses: Vec<(Span, Option<usize>)>,
    /// The arrival of the enclosing statement that every Error this one
    /// does not handle goes on to.
    outer: usize,
    /// The first is the statement's own dispatcher, which tests every clause.
    arrivals: Vec<Arrival>,
}

struct Arrival {
    handlers: Vec<usize>,
    onward: Onward,
    /// The Errors that go on past the statement.
    unhandled: Vec<ResolvedType>,
    /// The dispatcher, once a place enters it.
    block: Option<mir::BlockId>,
}

/// Where an Error no clause takes goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Onward {
    /// A clause takes every Error.
    Handled,
    /// Where the statement's own dispatcher sends it.
    Shared,
    /// To another dispatcher of the enclosing statement.
    Outer(usize),
}

/// The blocks a statement's dispatchers lead to.
pub(super) struct Handlers<'a> {
    pub(super) error: mir::LocalId,
    /// Each clause's type and body, in source order.
    pub(super) entries: &'a [(mir::Type, mir::BlockId)],
    /// Sends an Error no clause takes outward.
    pub(super) fallback: mir::BlockId,
}

impl<'semantic> LoweringContext<'semantic> {
    /// Opens the dispatchers of `statement`, before its body is lowered.
    pub(super) fn open_catches(&mut self, statement: &hir::TryStmt) -> usize {
        let mut handlers = 0;
        let clauses = statement
            .catches
            .iter()
            .map(|clause| {
                let handler = self.catch_reachable(clause.span).then_some(handlers);
                handlers += usize::from(handler.is_some());
                (clause.span, handler)
            })
            .collect();
        let handled = self.try_has_no_uncovered_effects(statement);
        let outer = match self.error_targets.len().checked_sub(1) {
            Some(outer) if !handled => self.arrival(outer, &statement.uncovered_effects),
            _ => 0,
        };
        self.catch_scopes.push(CatchScope {
            clauses,
            outer,
            arrivals: vec![Arrival {
                handlers: (0..handlers).collect(),
                onward: if handled {
                    Onward::Handled
                } else {
                    Onward::Shared
                },
                unhandled: statement.uncovered_effects.clone(),
                block: None,
            }],
        });
        self.catch_scopes.len() - 1
    }

    /// The arrival at the target at `depth` for a place that raises
    /// `effects`. A target without clauses has only the first.
    fn arrival(&mut self, depth: usize, effects: &[ResolvedType]) -> usize {
        let Some(id) = self.error_targets[depth].catches else {
            return 0;
        };
        let scope = &self.catch_scopes[id];
        let handled = scope.arrivals[0].onward == Onward::Handled;
        let coverage = &self.semantic_info.catch_coverage;
        let mut handlers = BTreeSet::new();
        let mut unhandled = Vec::new();
        for effect in effects {
            let mut taken = false;
            for (clause, handler) in &scope.clauses {
                let coverage = crate::checked_effects::catch_coverage(coverage, *clause, effect);
                if coverage != CatchCoverage::None {
                    handlers.extend(*handler);
                }
                if coverage == CatchCoverage::Complete {
                    taken = true;
                    break;
                }
            }
            if !taken {
                unhandled.push(effect.clone());
            }
        }
        let handlers = handlers.into_iter().collect::<Vec<_>>();
        let onward = if handled || unhandled.is_empty() {
            Onward::Handled
        } else {
            let shared = scope.outer;
            match depth.checked_sub(1) {
                Some(outer) => match self.arrival(outer, &unhandled) {
                    outer if outer == shared => Onward::Shared,
                    outer => Onward::Outer(outer),
                },
                None => Onward::Shared,
            }
        };
        if handlers.is_empty() && onward == Onward::Handled {
            // Nothing this specialization raises here.
            return 0;
        }
        let arrivals = &mut self.catch_scopes[id].arrivals;
        if let Some(known) = arrivals
            .iter()
            .position(|arrival| arrival.handlers == handlers && arrival.onward == onward)
        {
            return known;
        }
        arrivals.push(Arrival {
            handlers,
            onward,
            unhandled,
            block: None,
        });
        arrivals.len() - 1
    }

    /// The block where the innermost target takes an Error raised by a place
    /// that raises `effects`, or any Error when they are not known.
    pub(super) fn error_arrival(&mut self, effects: Option<&[ResolvedType]>) -> mir::BlockId {
        let depth = self.error_targets.len() - 1;
        let target = self.error_targets[depth];
        let (Some(id), Some(effects)) = (target.catches, effects) else {
            return target.destination;
        };
        let index = self.arrival(depth, effects);
        if index == 0 {
            return target.destination;
        }
        if let Some(block) = self.catch_scopes[id].arrivals[index].block {
            return block;
        }
        // The statement owns its dispatchers, also when the place that
        // needs one first is in an unsafe region.
        let region = self.active_unsafe_region.take();
        let block = self.create_block();
        self.active_unsafe_region = region;
        self.structure.arrivals.insert(block, target.destination);
        self.catch_scopes[id].arrivals[index].block = Some(block);
        block
    }

    /// The Errors the operation at `span` can raise, when they include all
    /// of `contract`, what its callee declares.
    pub(super) fn raised_effects(
        &self,
        span: Span,
        contract: &[mir::CheckedEffect],
    ) -> Option<&'semantic [ResolvedType]> {
        self.error_targets.last()?.catches?;
        let effects = self.semantic_info.checked_effect_sites.get(&span)?;
        if effects.is_empty() {
            return None;
        }
        let known = effects
            .iter()
            .map(|effect| match self.mir_resolved_type(effect)? {
                mir::Type::ERROR => Some(mir::CheckedEffect::Any),
                mir::Type::Interface(interface) => Some(mir::CheckedEffect::Interface(interface)),
                mir::Type::Class(class) => self
                    .error_descriptor_ids
                    .get(&class)
                    .copied()
                    .map(mir::CheckedEffect::Concrete),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        (known.contains(&mir::CheckedEffect::Any)
            || contract.iter().all(|effect| known.contains(effect)))
        .then_some(effects.as_slice())
    }

    /// Writes the dispatchers that places in the statement's body entered,
    /// other than its own.
    pub(super) fn close_catches(&mut self, id: usize, handlers: &Handlers<'_>) {
        let arrivals = std::mem::take(&mut self.catch_scopes[id].arrivals);
        for arrival in arrivals {
            let Some(block) = arrival.block else {
                continue;
            };
            self.current_block = Some(block);
            for handler in arrival.handlers {
                let (ty, entry) = handlers.entries[handler];
                if ty == mir::Type::ERROR {
                    self.terminate_current(mir::Terminator::Jump(entry));
                    break;
                }
                let next = self.create_block();
                self.terminate_current(mir::Terminator::Branch {
                    condition: mir::BoolExpression::NominalIs {
                        local: handlers.error,
                        target: ty,
                    },
                    then_block: entry,
                    else_block: next,
                });
                self.current_block = Some(next);
            }
            if self.current_block.is_none() {
                continue;
            }
            match arrival.onward {
                Onward::Handled => self.terminate_current(mir::Terminator::Unreachable),
                Onward::Shared => {
                    self.terminate_current(mir::Terminator::Jump(handlers.fallback));
                }
                Onward::Outer(_) => {
                    let onward = self.create_block();
                    self.terminate_current(mir::Terminator::Jump(onward));
                    self.current_block = Some(onward);
                    self.route_checked_error(handlers.error, Some(&arrival.unhandled));
                }
            }
        }
    }
}

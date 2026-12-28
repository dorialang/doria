//! Finds what a loop only adds up.
//!
//! Whether a sum overflows depends on the numbers, so no test in front of the
//! loop can tell. When nothing in the loop reads the sum, the copy can add
//! without looking and find out afterwards: it also joins the bits of all
//! numbers, and small numbers cannot have added up to too much on the way. If
//! one was larger, the original loop runs. It starts again from the
//! beginning, so it has to be a loop that writes nothing.

use crate::collections::{HashMap, HashSet};

use super::ir::{Block, Opcode, Operation, Value};
use super::shape::Shape;

/// A value the loop does nothing with but add to it and take away from it.
pub(super) struct Sum {
    /// What the loop carries of it from round to round.
    pub carried: Value,
    /// The calls that change it, and which operand is the number.
    pub terms: HashMap<Value, u32>,
}

impl Sum {
    /// The blocks that go on only when a change fits.
    pub(super) fn checking_blocks(&self, shape: &Shape) -> HashSet<Block> {
        self.terms
            .keys()
            .flat_map(|call| call.users())
            .filter_map(|user| overflow_ends(user, shape))
            .collect()
    }
}

/// How many operations one sum may have in a round.
const MAXIMUM_STEPS: usize = 32;

/// The sums of a loop that writes nothing.
pub(super) fn find(shape: &Shape) -> Vec<Sum> {
    if !shape.stores.is_empty() {
        return Vec::new();
    }
    let numbers = shape
        .header
        .phis()
        .filter(|phi| phi.ty().bits() == Some(64));
    numbers
        .filter_map(|phi| {
            let next = phi.incoming_from(shape.latch)?;
            let mut search = Search {
                shape,
                phi,
                parts: HashMap::default(),
                terms: HashMap::default(),
            };
            let found = search.is_part(next)? && search.is_only_added_to();
            (found && !search.terms.is_empty()).then_some(Sum {
                carried: phi,
                terms: search.terms,
            })
        })
        .collect()
}

struct Search<'a> {
    shape: &'a Shape,
    phi: Value,
    /// Whether a value is the sum at some point of the round.
    parts: HashMap<Value, bool>,
    terms: HashMap<Value, u32>,
}

impl Search<'_> {
    /// `None` when the loop does something else with the sum.
    fn is_part(&mut self, value: Value) -> Option<bool> {
        if value == self.phi {
            return Some(true);
        }
        if !self.shape.contains(value) {
            return Some(false);
        }
        if let Some(known) = self.parts.get(&value) {
            return Some(*known);
        }
        if self.parts.len() > MAXIMUM_STEPS {
            return None;
        }
        self.parts.insert(value, false);
        let part = match value.opcode() {
            Opcode::LLVMPHI if value.block() != Some(self.shape.header) => {
                let incoming: Vec<Value> = value
                    .incoming()
                    .into_iter()
                    .filter(|(_, from)| self.shape.usual_set.contains(from))
                    .map(|(value, _)| value)
                    .collect();
                self.all_or_none(&incoming)?
            }
            Opcode::LLVMSelect => self.all_or_none(&[value.operand(1), value.operand(2)])?,
            Opcode::LLVMExtractValue if value.extracted_index() == Some(0) => {
                self.is_step(value.operand(0))?
            }
            _ => false,
        };
        self.parts.insert(value, part);
        Some(part)
    }

    fn all_or_none(&mut self, values: &[Value]) -> Option<bool> {
        let mut parts = 0;
        for value in values {
            parts += usize::from(self.is_part(*value)?);
        }
        match parts {
            0 => Some(false),
            _ => (parts == values.len()).then_some(true),
        }
    }

    fn is_step(&mut self, call: Value) -> Option<bool> {
        let Some(checked) = call.checked().filter(|checked| checked.signed) else {
            return Some(false);
        };
        let (left, right) = (call.operand(0), call.operand(1));
        let term = match (checked.operation, self.is_part(left)?, self.is_part(right)?) {
            (_, false, false) => return Some(false),
            (Operation::Add | Operation::Sub, true, false) => 1,
            (Operation::Add, false, true) => 0,
            _ => return None,
        };
        self.terms.insert(call, term);
        Some(true)
    }

    /// Whether every use of the sum in the usual rounds makes the next one or
    /// tests whether it overflows.
    fn is_only_added_to(&self) -> bool {
        let usual = |user: &Value| {
            user.block()
                .is_some_and(|block| self.shape.usual_set.contains(&block))
        };
        let is_sum = |value: &Value| {
            *value == self.phi
                || self.parts.get(value) == Some(&true)
                || self.terms.contains_key(value)
        };
        let parts = self
            .parts
            .iter()
            .filter(|(_, part)| **part)
            .map(|(value, _)| *value);
        parts
            .chain([self.phi])
            .chain(self.terms.keys().copied())
            .all(|value| {
                value.users().iter().filter(|user| usual(user)).all(|user| {
                    if user.opcode() == Opcode::LLVMSelect && user.operand(0) == value {
                        return false;
                    }
                    is_sum(user)
                        || self.terms.contains_key(&value)
                            && overflow_ends(*user, self.shape).is_some()
                })
            })
    }
}

/// The block that `overflowed`, the second result of a checked operation,
/// ends when it holds.
fn overflow_ends(overflowed: Value, shape: &Shape) -> Option<Block> {
    if overflowed.opcode() != Opcode::LLVMExtractValue || overflowed.extracted_index() != Some(1) {
        return None;
    }
    let mut users: Vec<Value> = overflowed.users();
    users.retain(|user| {
        user.block()
            .is_some_and(|block| shape.usual_set.contains(&block))
    });
    match users[..] {
        [only] if only.opcode() == Opcode::LLVMBr => only.block(),
        _ => None,
    }
}

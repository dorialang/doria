//! Tests, once before a loop, what the loop would check in every round.
//!
//! Round `k` of a loop, counted from zero, sees `start + k * step` in an
//! index. Such a value moves one way, so a comparison that holds in the first
//! round and in the last holds in every round between, as long as nothing
//! wraps around on the way. The guard writes those tests in front of the
//! loop. When one of them fails the original loop runs, and reports the
//! failure in the round it belongs to.

use crate::collections::{HashMap, HashSet};

use super::ir::{Block, Checked, Opcode, Operation, Predicate, Type, Value, Writer};
use super::memory::{base, may_overlap, Class};
use super::shape::Shape;
use super::sums;

/// A loop of fewer rounds than this gains less than its tests cost.
const SHORTEST_LAST_ROUND: i64 = 7;

/// What a value is in round `k`: `start + k * step`, wrapping.
#[derive(Clone, Copy)]
struct Moving {
    start: Value,
    step: Step,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    None,
    By(i64),
    /// A value the loop does not change. The guard tests that it is not
    /// negative.
    Unknown(Value),
}

/// What the copy does where the original has a check.
#[derive(Clone)]
pub(super) enum Turn {
    /// The block ends as it did.
    Same,
    /// The guard showed that the block always goes here.
    To(Block),
    /// The check stays, and what happens when it fails stays too.
    Checked,
}

/// Sums whose steps are tested together when the loop is done.
pub(super) struct Deferred {
    /// See [`sums::Sum`].
    pub terms: HashMap<Value, u32>,
    /// Numbers from the negative of this up to it are small enough.
    pub half: Value,
}

/// Numbers have to be allowed this many bits, or most sums would run twice.
const FEWEST_BITS: i64 = 16;

pub(super) struct Guard<'a> {
    writer: &'a Writer,
    shape: &'a Shape,
    /// Runs the original loop.
    fallback: Block,
    /// The blocks written so far. The next test goes into the last, which
    /// ends open.
    pub blocks: Vec<Block>,
    /// Whether the tests of the current block hold.
    holds: Option<Value>,
    /// Values of the loop that are the same in every round, as computed in
    /// front of it.
    pub fixed: HashMap<Value, Value>,
    /// First value of each value the loop carries from round to round.
    pub first: HashMap<Value, Value>,
    /// Operations the guard showed to fit.
    pub fits: HashSet<Value>,
    /// Loads the first round has reached by now.
    reached: HashSet<Value>,
    /// Collections whose header can be read.
    headers: HashSet<Value>,
    /// Whether the first round is known to run the block being looked at.
    certain: bool,
    /// Whether a check that stays has been passed.
    after_check: bool,
    /// Whether the block being looked at comes after the test that counts the
    /// rounds. The last round does not get there.
    after_counting: bool,
    impossible: bool,
    pub deferred: Option<Deferred>,
    moving: HashMap<Value, Option<Moving>>,
    ranges: HashMap<(Value, bool), (Value, Value)>,
    last_round: Option<Option<Value>>,
    counters: HashMap<Value, bool>,
}

impl<'a> Guard<'a> {
    pub(super) fn new(
        writer: &'a Writer,
        shape: &'a Shape,
        entry: Block,
        fallback: Block,
        first: HashMap<Value, Value>,
    ) -> Self {
        Self {
            writer,
            shape,
            fallback,
            blocks: vec![entry],
            holds: None,
            fixed: HashMap::default(),
            first,
            fits: HashSet::default(),
            reached: HashSet::default(),
            headers: HashSet::default(),
            certain: true,
            after_check: false,
            after_counting: false,
            impossible: false,
            deferred: None,
            moving: HashMap::default(),
            ranges: HashMap::default(),
            last_round: None,
            counters: HashMap::default(),
        }
    }

    /// Walks the usual path and tests its checks. `None` when the copy would
    /// leave out nothing, or has a check that neither can be tested in front
    /// nor may stay.
    pub(super) fn turns(&mut self) -> Option<HashMap<Block, Turn>> {
        let mut turns = HashMap::default();
        let mut left_out = 0;
        for block in &self.shape.usual {
            self.certain = !self.after_check && self.shape.every_round.contains(block);
            for value in block.instructions() {
                if value.opcode() == Opcode::LLVMLoad {
                    self.reached.insert(value);
                    let _ = self.fix(value);
                }
            }
            let turn = if *block == self.shape.counting {
                Turn::Same
            } else {
                self.turn(*block)?
            };
            match turn {
                Turn::To(_) if block.successors().len() > 1 => left_out += 1,
                Turn::Checked => self.after_check = true,
                _ => {}
            }
            turns.insert(*block, turn);
            if *block == self.shape.counting && *block != self.shape.latch {
                self.pass_counting();
            }
        }
        if self.after_check {
            left_out += self.defer_sums(&mut turns);
        }
        let short = self
            .last_round
            .flatten()
            .and_then(Value::constant)
            .is_some_and(|last| (0..SHORTEST_LAST_ROUND).contains(&last));
        if left_out == 0 || self.impossible || short {
            return None;
        }
        self.end_tests();
        Some(turns)
    }

    /// Leaves the checks that stay to the end of the loop, when all of them
    /// are for sums, and returns how many those are.
    ///
    /// A sum that starts within a quarter of all numbers may still change by a
    /// quarter. Each of at most `last + 1` rounds takes some steps, so a power
    /// of two that takes both counts into account limits the numbers.
    fn defer_sums(&mut self, turns: &mut HashMap<Block, Turn>) -> usize {
        let checked: Vec<Block> = self
            .shape
            .usual
            .iter()
            .copied()
            .filter(|block| matches!(turns[block], Turn::Checked))
            .collect();
        let mut sums = sums::find(self.shape);
        let mut covered: HashSet<Block> = HashSet::default();
        sums.retain(|sum| {
            let checking = sum.checking_blocks(self.shape);
            let needed = checked.iter().any(|block| checking.contains(block));
            if needed {
                covered.extend(checking);
            }
            needed
        });
        if sums.is_empty() || !checked.iter().all(|block| covered.contains(block)) {
            return 0;
        }
        let ty = sums[0].carried.ty();
        let Some(last) = self.last_round_as(ty) else {
            return 0;
        };
        // The original can stop before it needs `last`.
        let last = self.writer.freeze(last);
        let steps: usize = sums.iter().map(|sum| sum.terms.len()).sum();
        let steps = steps.next_power_of_two().trailing_zeros();
        let bits = self.writer.arithmetic(
            Operation::Sub,
            self.writer.leading_zeros(last),
            ty.constant(2 + i64::from(steps)),
        );
        self.require_that(Predicate::LLVMIntSGE, bits, ty.constant(FEWEST_BITS));
        for sum in &sums {
            let start = self.first[&sum.carried];
            let moved = self
                .writer
                .arithmetic(Operation::Add, start, ty.constant(1 << 62));
            self.require_that(Predicate::LLVMIntSGE, moved, ty.constant(0));
        }
        // In front of the loop, where the test of `bits` may still fail.
        self.end_tests();
        let half = self.writer.shift_left(ty.constant(1), bits);
        for block in &checked {
            let usual = block
                .successors()
                .into_iter()
                .find(|next| self.shape.usual_set.contains(next))
                .expect("a check in the usual path can hold");
            turns.insert(*block, Turn::To(usual));
        }
        self.deferred = Some(Deferred {
            terms: sums.into_iter().flat_map(|sum| sum.terms).collect(),
            half,
        });
        checked.len()
    }

    /// Goes on to the part of a round that the last round does not run.
    fn pass_counting(&mut self) {
        match self.last_round() {
            Some(last) => self.require_that(Predicate::LLVMIntNE, last, last.ty().constant(0)),
            None => self.after_check = true,
        }
        self.after_counting = true;
        self.ranges.clear();
    }

    fn turn(&mut self, block: Block) -> Option<Turn> {
        let successors = block.successors();
        let usual: HashSet<Block> = successors
            .iter()
            .copied()
            .filter(|next| self.shape.usual_set.contains(next))
            .collect();
        if usual.len() == successors.iter().copied().collect::<HashSet<_>>().len() {
            return Some(Turn::Same);
        }
        let end = block.terminator();
        if let [only] = usual.iter().copied().collect::<Vec<_>>()[..] {
            // An attempt that fails may leave tests behind. They stay, because
            // what is remembered of the attempt can rest on them.
            let shown = match end.opcode() {
                Opcode::LLVMBr => self.always(end.operand(0), successors[0] == only, 0),
                Opcode::LLVMSwitch => self.always_case(end, only),
                _ => false,
            };
            if shown {
                return Some(Turn::To(only));
            }
        }
        let may_stay = successors.iter().all(|next| {
            usual.contains(next)
                || *next == self.shape.exit
                || (!self.shape.blocks.contains(next) && next.never_returns())
        });
        may_stay.then_some(Turn::Checked)
    }

    /// Adds a test. The copy runs only when all of them hold.
    fn require(&mut self, condition: Value) {
        match condition.constant() {
            Some(0) => self.impossible = true,
            Some(_) => return,
            None => {}
        }
        // The original may not compute the value at all, and then it can be
        // poison, which a branch may not depend on.
        let condition = if self.certain {
            condition
        } else {
            self.writer.freeze(condition)
        };
        self.holds = Some(match self.holds {
            Some(holds) => self.writer.and(holds, condition),
            None => condition,
        });
    }

    fn require_that(&mut self, predicate: Predicate, left: Value, right: Value) {
        let condition = self.writer.compare(predicate, left, right);
        self.require(condition);
    }

    fn require_not(&mut self, condition: Value) {
        let condition = self.writer.not(condition);
        self.require(condition);
    }

    /// Ends the current block, so that what follows runs only when every test
    /// before it holds.
    fn end_tests(&mut self) {
        let Some(holds) = self.holds.take() else {
            return;
        };
        let next = self.writer.block_before(self.fallback, c"loop.guard");
        self.writer.branch(holds, next, self.fallback);
        self.writer.at_end(next);
        self.blocks.push(next);
    }

    /// An address that is the same in every round.
    pub(super) fn fixed_address(&mut self, address: Value) -> Option<Value> {
        self.fix(address)
    }

    /// `value` as it is in every round, computed in front of the loop.
    fn fix(&mut self, value: Value) -> Option<Value> {
        self.fix_within(value, 8)
    }

    fn fix_within(&mut self, value: Value, depth: u32) -> Option<Value> {
        if !self.shape.contains(value) {
            return Some(value);
        }
        if let Some(fixed) = self.fixed.get(&value) {
            return Some(*fixed);
        }
        let depth = depth.checked_sub(1)?;
        match value.opcode() {
            Opcode::LLVMLoad => {}
            Opcode::LLVMAdd
            | Opcode::LLVMSub
            | Opcode::LLVMMul
            | Opcode::LLVMShl
            | Opcode::LLVMLShr
            | Opcode::LLVMAShr
            | Opcode::LLVMAnd
            | Opcode::LLVMOr
            | Opcode::LLVMXor
            | Opcode::LLVMICmp
            | Opcode::LLVMSelect
            | Opcode::LLVMTrunc
            | Opcode::LLVMZExt
            | Opcode::LLVMSExt
            | Opcode::LLVMGetElementPtr => {}
            _ => return None,
        }
        let operands = value
            .operands()
            .map(|operand| self.fix_within(operand, depth))
            .collect::<Option<Vec<_>>>()?;
        let copy = if value.opcode() == Opcode::LLVMLoad {
            let class = Class::of(value, self.writer);
            let changes = self
                .shape
                .stores
                .iter()
                .any(|store| may_overlap(class, Class::of(*store, self.writer)));
            // A header that was read before is still there. Any other load
            // waits until the first round is sure to make it.
            let in_header = class.is_some_and(Class::is_collection_header);
            let collection = base(operands[0]);
            let known = in_header && self.headers.contains(&collection);
            let made = self.certain && self.reached.contains(&value);
            if changes || !(known || made) {
                return None;
            }
            self.end_tests();
            if in_header {
                self.headers.insert(collection);
            }
            self.writer.load_ahead(value, operands[0])
        } else {
            let copy = self.writer.copy_ahead(value);
            for (index, operand) in operands.into_iter().enumerate() {
                copy.set_operand(index as u32, operand);
            }
            copy
        };
        self.fixed.insert(value, copy);
        Some(copy)
    }

    fn moving(&mut self, value: Value) -> Option<Moving> {
        if let Some(known) = self.moving.get(&value) {
            return *known;
        }
        if let Some(start) = self.fix(value) {
            return Some(Moving {
                start,
                step: Step::None,
            });
        }
        // A value that depends on itself in another way stays unknown.
        self.moving.insert(value, None);
        let found = self.find_moving(value);
        self.moving.insert(value, found);
        found
    }

    fn find_moving(&mut self, value: Value) -> Option<Moving> {
        value.ty().bits().filter(|bits| *bits <= 64)?;
        if let Some(start) = self.first.get(&value).copied() {
            let next = value.incoming_from(self.shape.latch)?;
            let (operation, left, right) = arithmetic(next)?;
            let by = match (operation, left == value, right == value) {
                (Operation::Add, true, false) => right,
                (Operation::Add, false, true) | (Operation::Sub, true, false) => {
                    if operation == Operation::Add {
                        left
                    } else {
                        right
                    }
                }
                _ => return None,
            };
            let step = match (self.fix(by)?, operation) {
                (by, Operation::Sub) => Step::By(by.constant()?.checked_neg()?),
                (by, _) => by.constant().map_or(Step::Unknown(by), Step::By),
            };
            return Some(Moving { start, step });
        }
        if let Some((operation, left, right)) = arithmetic(value) {
            let (left, right) = (self.moving(left)?, self.moving(right)?);
            return self.combine(operation, left, right);
        }
        match value.opcode() {
            Opcode::LLVMShl => {
                let by = value.operand(1).constant()?;
                let factor = value
                    .ty()
                    .constant(1_i64.checked_shl(u32::try_from(by).ok()?)?);
                let left = self.moving(value.operand(0))?;
                let right = Moving {
                    start: factor,
                    step: Step::None,
                };
                self.combine(Operation::Mul, left, right)
            }
            Opcode::LLVMSExt | Opcode::LLVMZExt => {
                let signed = value.opcode() == Opcode::LLVMSExt;
                let narrow = value.operand(0);
                let step = self.moving(narrow)?.step;
                let (start, _) = self.range(narrow, signed)?;
                let ty = value.ty();
                Some(Moving {
                    start: self.writer.widen(start, ty, signed),
                    step: match step {
                        Step::Unknown(by) => Step::Unknown(self.writer.widen(by, ty, signed)),
                        step => step,
                    },
                })
            }
            _ => None,
        }
    }

    fn combine(&self, operation: Operation, left: Moving, right: Moving) -> Option<Moving> {
        let bits = left.start.ty().bits()?;
        let narrow = |by: Option<i64>| {
            by.filter(|by| bits == 64 || (*by >> (bits - 1)) == (*by >> 63))
                .map(Step::By)
        };
        let step = match (operation, left.step, right.step) {
            (_, Step::None, Step::None) => Step::None,
            (Operation::Add, step, Step::None) | (Operation::Add, Step::None, step) => step,
            (Operation::Sub, step, Step::None) => step,
            (Operation::Sub, Step::None, Step::By(by)) => narrow(by.checked_neg())?,
            (Operation::Add, Step::By(left), Step::By(right)) => narrow(left.checked_add(right))?,
            (Operation::Sub, Step::By(left), Step::By(right)) => narrow(left.checked_sub(right))?,
            (Operation::Mul, step, Step::None) => self.scale(step, right.start, bits)?,
            (Operation::Mul, Step::None, step) => self.scale(step, left.start, bits)?,
            _ => return None,
        };
        Some(Moving {
            start: self.writer.arithmetic(operation, left.start, right.start),
            step,
        })
    }

    fn scale(&self, step: Step, by: Value, bits: u32) -> Option<Step> {
        let ty = by.ty();
        Some(match (step, by.constant()) {
            (Step::None, _) => Step::None,
            (Step::By(step), Some(by)) => Step::By(
                step.checked_mul(by)
                    .filter(|by| bits == 64 || (*by >> (bits - 1)) == (*by >> 63))?,
            ),
            (Step::By(step), None) => Step::Unknown(self.writer.arithmetic(
                Operation::Mul,
                by,
                ty.constant(step),
            )),
            (Step::Unknown(step), _) => {
                Step::Unknown(self.writer.arithmetic(Operation::Mul, step, by))
            }
        })
    }

    /// `value` in the first and in the last round, after testing that it does
    /// not wrap around between them.
    fn range(&mut self, value: Value, signed: bool) -> Option<(Value, Value)> {
        if let Some(known) = self.ranges.get(&(value, signed)) {
            return Some(*known);
        }
        let found = self.find_range(value, signed)?;
        self.ranges.insert((value, signed), found);
        Some(found)
    }

    fn find_range(&mut self, value: Value, signed: bool) -> Option<(Value, Value)> {
        let Moving { start, step } = self.moving(value)?;
        let ty = start.ty();
        let (distance, down) = match step {
            Step::None => return Some((start, start)),
            Step::By(by) => (ty.constant(by.checked_abs()?), by < 0),
            Step::Unknown(by) => {
                self.require_that(Predicate::LLVMIntSGE, by, ty.constant(0));
                (by, false)
            }
        };
        let mut rounds = self.last_round_as(ty)?;
        if self.after_counting {
            rounds = self
                .writer
                .arithmetic(Operation::Sub, rounds, ty.constant(1));
        }
        let distance = if distance.constant() == Some(1) {
            rounds
        } else {
            self.fitting(Operation::Mul, false, rounds, distance)
        };
        if signed {
            self.require_that(Predicate::LLVMIntSGE, distance, ty.constant(0));
        }
        let operation = if down { Operation::Sub } else { Operation::Add };
        let last = self.fitting(operation, signed, start, distance);
        Some((start, last))
    }

    /// The result of an operation, after testing that it fits.
    fn fitting(&mut self, operation: Operation, signed: bool, left: Value, right: Value) -> Value {
        if operation == Operation::Add && left.constant() == Some(0) {
            return right;
        }
        let (result, too_large) =
            self.writer
                .checked_arithmetic(Checked { operation, signed }, left, right);
        self.require_not(too_large);
        result
    }

    /// The number of the last round, which is one less than their count.
    fn last_round(&mut self) -> Option<Value> {
        if let Some(known) = self.last_round {
            return known;
        }
        // The test that ends the loop must not wait for itself.
        self.last_round = Some(None);
        let found = self.find_last_round();
        self.last_round = Some(found);
        found
    }

    fn last_round_as(&mut self, ty: Type) -> Option<Value> {
        let rounds = self.last_round()?;
        let (from, to) = (rounds.ty().bits()?, ty.bits()?);
        Some(match from.cmp(&to) {
            std::cmp::Ordering::Equal => rounds,
            std::cmp::Ordering::Less => self.writer.widen(rounds, ty, false),
            std::cmp::Ordering::Greater => {
                let narrow = self.writer.narrow(rounds, ty);
                let same = self.writer.widen(narrow, rounds.ty(), false);
                self.require_that(Predicate::LLVMIntEQ, same, rounds);
                narrow
            }
        })
    }

    fn find_last_round(&mut self) -> Option<Value> {
        use Predicate::*;
        let test = self.shape.counting.terminator().operand(0);
        if !self.shape.contains(test) || test.opcode() != Opcode::LLVMICmp {
            return None;
        }
        let ends_when = self.shape.counting.successors()[0] == self.shape.exit;
        let mut predicate = test.predicate();
        if !ends_when {
            predicate = opposite(predicate);
        }
        let (left, right) = (test.operand(0), test.operand(1));
        let (left, right) = (self.moving(left)?, self.moving(right)?);
        let (index, limit) = match (left.step, right.step) {
            (Step::None, _) => {
                predicate = swapped(predicate);
                (right, left.start)
            }
            (_, Step::None) => (left, right.start),
            _ => return None,
        };
        let ty = limit.ty();
        ty.bits().filter(|bits| *bits <= 64)?;
        let (by, down) = match index.step {
            Step::None => return None,
            Step::By(by) => (ty.constant(by.checked_abs()?), by < 0),
            Step::Unknown(by) => (by, false),
        };
        let one = ty.constant(1);
        let subtract =
            |guard: &Self, from, what| guard.writer.arithmetic(Operation::Sub, from, what);
        let way = if down {
            subtract(self, index.start, limit)
        } else {
            subtract(self, limit, index.start)
        };
        // The loop ends in the first round whose index the test accepts. For
        // an equality that is the first to land on the limit, and counting
        // the way there needs no other test: it holds modulo the width.
        let (passed_at_limit, already) = match (predicate, down) {
            (LLVMIntEQ, _) => {
                return match by.constant() {
                    Some(1) => Some(way),
                    Some(_) => {
                        let (rounds, rest) = self.writer.divide(way, by);
                        self.require_that(LLVMIntEQ, rest, ty.constant(0));
                        Some(rounds)
                    }
                    None => None,
                };
            }
            (LLVMIntSGE, false) => (true, LLVMIntSGE),
            (LLVMIntUGE, false) => (true, LLVMIntUGE),
            (LLVMIntSGT, false) => (false, LLVMIntSGT),
            (LLVMIntUGT, false) => (false, LLVMIntUGT),
            (LLVMIntSLE, true) => (true, LLVMIntSLE),
            (LLVMIntULE, true) => (true, LLVMIntULE),
            (LLVMIntSLT, true) => (false, LLVMIntSLT),
            (LLVMIntULT, true) => (false, LLVMIntULT),
            _ => return None,
        };
        if by.constant().is_none() {
            self.require_that(LLVMIntSGT, by, ty.constant(0));
            self.end_tests();
        }
        let way = if passed_at_limit {
            subtract(self, way, one)
        } else {
            way
        };
        let rounds = if by.constant() == Some(1) {
            way
        } else {
            self.writer.divide(way, by).0
        };
        let rounds = self.writer.arithmetic(Operation::Add, rounds, one);
        let at_once = self.writer.compare(already, index.start, limit);
        let rounds = self.writer.select(at_once, ty.constant(0), rounds);
        // The count is right when the index does not wrap around before the
        // last round.
        let signed = !matches!(already, LLVMIntUGE | LLVMIntUGT | LLVMIntULE | LLVMIntULT);
        self.last_round = Some(Some(rounds));
        let index = if left.step == Step::None {
            test.operand(1)
        } else {
            test.operand(0)
        };
        debug_assert!(!self.after_counting);
        self.range(index, signed)?;
        Some(rounds)
    }

    /// Tests that `condition` is `wanted` in every round.
    fn always(&mut self, condition: Value, wanted: bool, depth: u32) -> bool {
        if depth > 4 {
            return false;
        }
        if let Some(fixed) = self.fix(condition) {
            if wanted {
                self.require(fixed);
            } else {
                self.require_not(fixed);
            }
            return true;
        }
        let both = |guard: &mut Self, left, right| {
            guard.always(left, wanted, depth + 1) && guard.always(right, wanted, depth + 1)
        };
        // The second part means nothing in a round where the first decides.
        let both_in_turn = |guard: &mut Self, left, right| {
            let certain = guard.certain;
            let left = guard.always(left, wanted, depth + 1);
            guard.certain = false;
            let shown = left && guard.always(right, wanted, depth + 1);
            guard.certain = certain;
            shown
        };
        match condition.opcode() {
            Opcode::LLVMAnd if wanted => both(self, condition.operand(0), condition.operand(1)),
            Opcode::LLVMOr if !wanted => both(self, condition.operand(0), condition.operand(1)),
            Opcode::LLVMXor if condition.operand(1).constant() == Some(-1) => {
                self.always(condition.operand(0), !wanted, depth + 1)
            }
            // `a && b` and `a || b` without evaluating `b` when `a` decides.
            Opcode::LLVMSelect if wanted && condition.operand(2).constant() == Some(0) => {
                both_in_turn(self, condition.operand(0), condition.operand(1))
            }
            Opcode::LLVMSelect
                if !wanted && condition.operand(1).constant().is_some_and(|one| one != 0) =>
            {
                both_in_turn(self, condition.operand(0), condition.operand(2))
            }
            Opcode::LLVMICmp => self.always_compares(condition, wanted),
            Opcode::LLVMExtractValue if !wanted && condition.extracted_index() == Some(1) => {
                self.always_fits(condition.operand(0))
            }
            _ => false,
        }
    }

    fn always_compares(&mut self, condition: Value, wanted: bool) -> bool {
        use Predicate::*;
        let mut predicate = condition.predicate();
        if !wanted {
            predicate = opposite(predicate);
        }
        let (left, right) = (condition.operand(0), condition.operand(1));
        if left.ty().bits().is_none() || predicate == LLVMIntEQ {
            return false;
        }
        let signed = matches!(predicate, LLVMIntSLT | LLVMIntSLE | LLVMIntSGT | LLVMIntSGE);
        let (Some(left), Some(right)) = (self.range(left, signed), self.range(right, signed))
        else {
            return false;
        };
        // Both sides may move. The comparison then holds between the rounds
        // too, because so does the difference of the two sides.
        match predicate {
            LLVMIntNE => {
                let side = |guard: &Self, predicate| {
                    let first = guard.writer.compare(predicate, left.0, right.0);
                    let last = guard.writer.compare(predicate, left.1, right.1);
                    guard.writer.and(first, last)
                };
                let (below, above) = (side(self, LLVMIntULT), side(self, LLVMIntUGT));
                let differs = self.writer.or(below, above);
                self.require(differs);
                true
            }
            _ => {
                self.require_that(predicate, left.0, right.0);
                self.require_that(predicate, left.1, right.1);
                true
            }
        }
    }

    /// Tests that an operation that reports whether it fits does so in every
    /// round.
    fn always_fits(&mut self, call: Value) -> bool {
        if self.fits.contains(&call) {
            return true;
        }
        let Some(checked) = call.checked() else {
            return false;
        };
        let (left, right) = (call.operand(0), call.operand(1));
        let fits = self.ends_fit(checked, left, right) || self.is_counting(call);
        if fits {
            self.fits.insert(call);
        }
        fits
    }

    fn ends_fit(&mut self, checked: Checked, left: Value, right: Value) -> bool {
        let (Some(left), Some(right)) = (
            self.range(left, checked.signed),
            self.range(right, checked.signed),
        ) else {
            return false;
        };
        // The product of two moving values can be largest between the ends.
        if checked.operation == Operation::Mul && left.0 != left.1 && right.0 != right.1 {
            return false;
        }
        self.fitting(checked.operation, checked.signed, left.0, right.0);
        self.fitting(checked.operation, checked.signed, left.1, right.1);
        true
    }

    /// Whether `call` adds a constant to a count that only such additions
    /// change, and the count cannot pass its limit in all rounds together.
    fn is_counting(&mut self, call: Value) -> bool {
        let carried: Vec<Value> = self
            .shape
            .header
            .phis()
            .filter(|phi| phi.ty() == call.operand(0).ty())
            .collect();
        for phi in carried {
            let Some((changes, by)) = self.changes_of(phi) else {
                continue;
            };
            if !changes.contains(&call) {
                continue;
            }
            if let Some(known) = self.counters.get(&phi) {
                return *known;
            }
            let shown = self.count_fits(phi, by).is_some();
            self.counters.insert(phi, shown);
            return shown;
        }
        false
    }

    /// The operations that change what the loop carries in `phi`, and the
    /// most they add up to in one round. All go the same way.
    fn changes_of(&self, phi: Value) -> Option<(HashSet<Value>, i64)> {
        let mut changes = HashSet::default();
        let mut total = 0_i64;
        let mut seen = HashSet::default();
        let mut open = vec![phi.incoming_from(self.shape.latch)?];
        while let Some(value) = open.pop() {
            if value == phi || !seen.insert(value) {
                continue;
            }
            if !self.shape.contains(value) || seen.len() > 32 {
                return None;
            }
            if value.opcode() == Opcode::LLVMPHI {
                if value.block() == Some(self.shape.header) {
                    return None;
                }
                open.extend(
                    value
                        .incoming()
                        .into_iter()
                        .filter(|(_, from)| self.shape.usual_set.contains(from))
                        .map(|(value, _)| value),
                );
                continue;
            }
            if value.opcode() == Opcode::LLVMSelect {
                open.extend([value.operand(1), value.operand(2)]);
                continue;
            }
            // Only an operation that reports overflow, so that the total is
            // that of the numbers and not of what is left after wrapping.
            if value.opcode() != Opcode::LLVMExtractValue || value.extracted_index() != Some(0) {
                return None;
            }
            let call = value.operand(0);
            let checked = call.checked().filter(|checked| checked.signed)?;
            let by = call.operand(1).constant()?;
            let by = match checked.operation {
                Operation::Add => by,
                Operation::Sub => by.checked_neg()?,
                Operation::Mul => return None,
            };
            if total != 0 && (total < 0) != (by < 0) {
                return None;
            }
            total = total.checked_add(by)?;
            changes.insert(call);
            open.push(call.operand(0));
        }
        Some((changes, total))
    }

    fn count_fits(&mut self, phi: Value, by: i64) -> Option<()> {
        let start = *self.first.get(&phi)?;
        let ty = phi.ty();
        let bits = ty.bits().filter(|bits| (16..=64).contains(bits))?;
        let most = by.checked_abs().filter(|by| *by < 1 << (bits - 2))?;
        let last = self.last_round_as(ty)?;
        self.require_that(
            Predicate::LLVMIntULT,
            last,
            ty.constant(1_i64 << (bits - 2)),
        );
        let rounds = self.writer.arithmetic(Operation::Add, last, ty.constant(1));
        let total = if most == 1 {
            rounds
        } else {
            self.fitting(Operation::Mul, true, rounds, ty.constant(most))
        };
        let operation = if by < 0 {
            Operation::Sub
        } else {
            Operation::Add
        };
        self.fitting(operation, true, start, total);
        Some(())
    }

    /// Tests that a switch always takes the cases that lead to `only`.
    fn always_case(&mut self, switch: Value, only: Block) -> bool {
        let Some(value) = self.fix(switch.operand(0)) else {
            return false;
        };
        // The operands are the value and the default, then each case with
        // its block, in the order of the successors.
        let successors = switch.block().expect("a switch is in a block").successors();
        let default_usual = successors[0] == only;
        let mut taken: Option<Value> = None;
        for (index, successor) in successors.iter().enumerate().skip(1) {
            if (*successor == only) == default_usual {
                continue;
            }
            let case = switch.operand(2 * index as u32);
            let is_case = self.writer.compare(Predicate::LLVMIntEQ, value, case);
            taken = Some(match taken {
                Some(taken) => self.writer.or(taken, is_case),
                None => is_case,
            });
        }
        match taken {
            Some(taken) if default_usual => self.require_not(taken),
            Some(taken) => self.require(taken),
            None => return default_usual,
        }
        true
    }
}

/// An operation on two numbers, whether or not it reports overflow.
fn arithmetic(value: Value) -> Option<(Operation, Value, Value)> {
    value.block()?;
    let operation = match value.opcode() {
        Opcode::LLVMAdd => Operation::Add,
        Opcode::LLVMOr if value.is_disjoint() => Operation::Add,
        Opcode::LLVMSub => Operation::Sub,
        Opcode::LLVMMul => Operation::Mul,
        Opcode::LLVMExtractValue if value.extracted_index() == Some(0) => {
            let call = value.operand(0);
            call.block()?;
            return Some((call.checked()?.operation, call.operand(0), call.operand(1)));
        }
        _ => return None,
    };
    Some((operation, value.operand(0), value.operand(1)))
}

fn opposite(predicate: Predicate) -> Predicate {
    use Predicate::*;
    match predicate {
        LLVMIntEQ => LLVMIntNE,
        LLVMIntNE => LLVMIntEQ,
        LLVMIntUGT => LLVMIntULE,
        LLVMIntUGE => LLVMIntULT,
        LLVMIntULT => LLVMIntUGE,
        LLVMIntULE => LLVMIntUGT,
        LLVMIntSGT => LLVMIntSLE,
        LLVMIntSGE => LLVMIntSLT,
        LLVMIntSLT => LLVMIntSGE,
        LLVMIntSLE => LLVMIntSGT,
    }
}

fn swapped(predicate: Predicate) -> Predicate {
    use Predicate::*;
    match predicate {
        LLVMIntEQ | LLVMIntNE => predicate,
        LLVMIntUGT => LLVMIntULT,
        LLVMIntUGE => LLVMIntULE,
        LLVMIntULT => LLVMIntUGT,
        LLVMIntULE => LLVMIntUGE,
        LLVMIntSGT => LLVMIntSLT,
        LLVMIntSGE => LLVMIntSLE,
        LLVMIntSLT => LLVMIntSGT,
        LLVMIntSLE => LLVMIntSGE,
    }
}

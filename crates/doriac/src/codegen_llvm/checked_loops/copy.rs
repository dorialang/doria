//! Copies the usual path of a loop without the checks its guard tested.

use crate::collections::{HashMap, HashSet};

use super::guard::{Deferred, Guard, Turn};
use super::ir::{Block, Opcode, Operation, Predicate, Value, Writer};
use super::memory::{base, Class};
use super::shape::Shape;

/// The word of a diagnostic frame that names the active source site. The copy
/// keeps it in a register and writes it where somebody can read it: before a
/// failed check ends the program, and after the loop.
struct Site {
    address: Value,
    /// A store to it, as the pattern for the ones the copy makes.
    pattern: Value,
    word: Word,
    before: Value,
}

/// A value the copy carries from block to block that the original has none of.
struct Word {
    /// By the original of each block.
    at_end: HashMap<Block, Value>,
    /// At the start of a round.
    carried: Value,
}

/// What the copy keeps of the numbers it adds up without looking: the bits of
/// all of them, each moved up so that small ones have no high bits.
struct Seen {
    sums: Deferred,
    word: Word,
}

struct Copier<'a> {
    writer: &'a Writer,
    shape: &'a Shape,
    turns: &'a HashMap<Block, Turn>,
    fits: &'a HashSet<Value>,
    /// Whether the test that counts the rounds goes to the end of the copy.
    tests_last: bool,
    blocks: HashMap<Block, Block>,
    values: HashMap<Value, Value>,
    sites: Vec<Site>,
    seen: Option<Seen>,
}

/// Copies the loop if a guard in front of it can take over checks.
pub(super) fn copy_without_checks(writer: &Writer, shape: &Shape) -> bool {
    let sites = match active_sites(writer, shape) {
        Some(sites) => sites,
        None => return false,
    };
    let entries = shape.entries();
    let entry = writer.block_before(shape.header, c"loop.guard");
    let fallback = writer.block_before(shape.header, c"loop.checked");
    writer.at_end(entry);
    let mut first = HashMap::default();
    for phi in shape.header.phis() {
        let from_outside: Vec<(Value, Block)> = phi
            .incoming()
            .into_iter()
            .filter(|(_, from)| !shape.blocks.contains(from))
            .collect();
        let value = match from_outside[..] {
            [(value, _)] => value,
            _ => {
                let joined = writer.phi(phi.ty());
                for (value, from) in from_outside {
                    joined.add_incoming(value, from);
                }
                joined
            }
        };
        first.insert(phi, value);
    }

    let mut guard = Guard::new(writer, shape, entry, fallback, first);
    let turns = guard.turns();
    let addresses = turns.as_ref().and_then(|_| {
        sites
            .iter()
            .map(|store| guard.fixed_address(store.operand(1)))
            .collect::<Option<Vec<_>>>()
    });
    let (Some(turns), Some(addresses)) = (turns, addresses) else {
        delete_new_blocks(&guard.blocks);
        fallback.delete();
        return false;
    };

    // From here on the loop is changed. First the way in: every entry leads
    // to the guard, and the original loop is entered from the fallback.
    let ready = *guard.blocks.last().expect("a guard has a block");
    let Guard {
        fixed,
        first,
        fits,
        deferred,
        ..
    } = guard;
    for from in &entries {
        from.redirect(shape.header, entry);
    }
    writer.at_end(fallback);
    writer.jump(shape.header);
    for phi in shape.header.phis().collect::<Vec<_>>() {
        let next = phi
            .incoming_from(shape.latch)
            .expect("a loop carries a value from its latch");
        rebuild_phi(writer, phi, &[(first[&phi], fallback), (next, shape.latch)]);
    }
    // Rebuilding replaced the phis that the maps name.
    let first: HashMap<Value, Value> = shape
        .header
        .phis()
        .map(|phi| {
            let value = phi
                .incoming_from(fallback)
                .expect("the fallback enters the loop");
            (phi, value)
        })
        .collect();

    let mut copier = Copier {
        writer,
        shape,
        turns: &turns,
        fits: &fits,
        tests_last: only_computes_after_counting(shape, &turns),
        blocks: HashMap::default(),
        values: fixed,
        sites: Vec::new(),
        seen: None,
    };
    copier.begin(ready, &first, &sites, &addresses, deferred);
    for block in &shape.usual {
        copier.copy_block(*block);
    }
    copier.finish(&first, fallback);
    true
}

/// One store to each active-site word the usual path writes. `None` when two
/// addresses might be the same word.
fn active_sites(writer: &Writer, shape: &Shape) -> Option<Vec<Value>> {
    let mut sites: Vec<Value> = Vec::new();
    for value in shape.usual.iter().flat_map(|block| block.instructions()) {
        if !is_site_store(value, writer) {
            continue;
        }
        let address = value.operand(1);
        if !base(address).is_alloca() {
            return None;
        }
        if sites
            .iter()
            .all(|site| base(site.operand(1)) != base(address))
        {
            sites.push(value);
        }
    }
    Some(sites)
}

fn is_site_store(value: Value, writer: &Writer) -> bool {
    value.opcode() == Opcode::LLVMStore
        && Class::of(value, writer).is_some_and(Class::is_active_site)
}

/// Deletes blocks that nothing leads to, the last one first, because a block
/// uses only values of the ones before it.
fn delete_new_blocks(blocks: &[Block]) {
    for block in blocks {
        if let Some(end) = block
            .instructions()
            .last()
            .filter(|last| matches!(last.opcode(), Opcode::LLVMBr))
        {
            end.erase();
        }
    }
    for block in blocks.iter().rev() {
        block.delete();
    }
}

/// Whether what follows the test that counts the rounds only computes values
/// for the next round. The copy then runs it in the last round too, where
/// nothing reads them, and tests at its end, which is the form of loop that
/// LLVM's passes know best.
fn only_computes_after_counting(shape: &Shape, turns: &HashMap<Block, Turn>) -> bool {
    let after = shape
        .usual
        .iter()
        .skip_while(|block| **block != shape.counting)
        .skip(1);
    shape.counting != shape.latch
        && after.into_iter().all(|block| {
            let goes_one_way = matches!(turns[block], Turn::To(_)) || block.successors().len() == 1;
            goes_one_way
                && block.instructions().all(|value| {
                    !matches!(
                        value.opcode(),
                        Opcode::LLVMLoad
                            | Opcode::LLVMStore
                            | Opcode::LLVMUDiv
                            | Opcode::LLVMSDiv
                            | Opcode::LLVMURem
                            | Opcode::LLVMSRem
                    )
                })
        })
}

/// Gives a phi other incoming edges, which LLVM's C interface can only do
/// with a new one.
fn rebuild_phi(writer: &Writer, phi: Value, incoming: &[(Value, Block)]) {
    writer.before(phi);
    let new = writer.phi(phi.ty());
    for (value, from) in incoming {
        new.add_incoming(if *value == phi { new } else { *value }, *from);
    }
    phi.replace_uses_with(new);
    phi.erase();
}

impl Copier<'_> {
    fn value(&self, original: Value) -> Value {
        self.values.get(&original).copied().unwrap_or(original)
    }

    fn begin(
        &mut self,
        ready: Block,
        first: &HashMap<Value, Value>,
        sites: &[Value],
        addresses: &[Value],
        deferred: Option<Deferred>,
    ) {
        let writer = self.writer;
        for block in &self.shape.usual {
            let copy = writer.block_before(self.shape.header, c"loop.unchecked");
            self.blocks.insert(*block, copy);
        }
        writer.at_end(ready);
        let befores: Vec<Value> = sites
            .iter()
            .zip(addresses)
            .map(|(store, address)| writer.load_replaced(*store, *address))
            .collect();
        writer.jump(self.blocks[&self.shape.header]);
        writer.at_end(self.blocks[&self.shape.header]);
        for phi in self.shape.header.phis() {
            let copy = writer.phi(phi.ty());
            copy.add_incoming(first[&phi], ready);
            self.values.insert(phi, copy);
        }
        for ((pattern, address), before) in sites.iter().zip(addresses).zip(befores) {
            let carried = writer.phi(before.ty());
            carried.add_incoming(before, ready);
            self.sites.push(Site {
                address: *address,
                pattern: *pattern,
                word: Word {
                    at_end: HashMap::default(),
                    carried,
                },
                before,
            });
        }
        self.seen = deferred.map(|sums| {
            let carried = writer.phi(sums.half.ty());
            carried.add_incoming(sums.half.ty().constant(0), ready);
            Seen {
                sums,
                word: Word {
                    at_end: HashMap::default(),
                    carried,
                },
            }
        });
    }

    /// The blocks of the copy that lead to the copy of `block`.
    fn copied_predecessors(&self, block: Block) -> Vec<Block> {
        self.shape
            .usual
            .iter()
            .copied()
            .filter(|from| match self.turns[from].clone() {
                Turn::To(only) => only == block,
                Turn::Same | Turn::Checked => from.successors().contains(&block),
            })
            .collect()
    }

    fn copy_block(&mut self, block: Block) {
        let writer = self.writer;
        let copy = self.blocks[&block];
        writer.at_end(copy);
        let is_header = block == self.shape.header;
        let predecessors = if is_header {
            Vec::new()
        } else {
            self.copied_predecessors(block)
        };
        if !is_header {
            for phi in block.phis() {
                let joined = writer.phi(phi.ty());
                for (value, from) in phi.incoming() {
                    if predecessors.contains(&from) {
                        joined.add_incoming(self.value(value), self.blocks[&from]);
                    }
                }
                self.values.insert(phi, joined);
            }
        }
        let at_start = |word: &Word| {
            if is_header {
                word.carried
            } else {
                self.word_after(word, &predecessors)
            }
        };
        let mut current: Vec<Value> = self.sites.iter().map(|site| at_start(&site.word)).collect();
        let mut seen = self.seen.as_ref().map(|seen| at_start(&seen.word));
        for value in block.instructions().filter(|value| !value.is_phi()) {
            if value == block.terminator() || self.values.contains_key(&value) {
                continue;
            }
            if is_site_store(value, writer) {
                let index = self
                    .sites
                    .iter()
                    .position(|site| base(site.address) == base(value.operand(1)))
                    .expect("every active site was collected");
                current[index] = self.value(value.operand(0));
                continue;
            }
            self.copy_value(value);
            if let (Some(before), Some(Seen { sums, .. })) = (seen, &self.seen) {
                if let Some(term) = sums.terms.get(&value) {
                    let term = self.value(value.operand(*term));
                    let moved = writer.arithmetic(Operation::Add, term, sums.half);
                    seen = Some(writer.or(before, moved));
                }
            }
        }
        for (site, value) in self.sites.iter_mut().zip(current) {
            site.word.at_end.insert(block, value);
        }
        if let (Some(value), Some(seen)) = (seen, &mut self.seen) {
            seen.word.at_end.insert(block, value);
        }
        self.copy_end(block);
    }

    /// The value of `word` where `predecessors` meet.
    fn word_after(&self, word: &Word, predecessors: &[Block]) -> Value {
        let values: Vec<Value> = predecessors.iter().map(|from| word.at_end[from]).collect();
        if values.iter().all(|value| *value == values[0]) {
            return values[0];
        }
        let joined = self.writer.phi(values[0].ty());
        for (value, from) in values.into_iter().zip(predecessors) {
            joined.add_incoming(value, self.blocks[from]);
        }
        joined
    }

    fn copy_value(&mut self, value: Value) {
        let writer = self.writer;
        // An operation that fits is copied too, because code after the loop can
        // read both of its results together.
        if value.opcode() == Opcode::LLVMExtractValue {
            let call = value.operand(0);
            let deferred = self
                .seen
                .as_ref()
                .is_some_and(|seen| seen.sums.terms.contains_key(&call));
            if deferred || self.fits.contains(&call) {
                let result = if value.extracted_index() == Some(0) {
                    let checked = call.checked().expect("only such calls are left out");
                    let (left, right) = (self.value(call.operand(0)), self.value(call.operand(1)));
                    if deferred {
                        writer.arithmetic(checked.operation, left, right)
                    } else {
                        writer.exact_arithmetic(checked, left, right)
                    }
                } else {
                    writer.truth(false)
                };
                self.values.insert(value, result);
                return;
            }
        }
        let copy = writer.copy(value);
        for index in 0..value.operand_count() {
            let operand = value.operand(index);
            let new = self.value(operand);
            if new != operand {
                copy.set_operand(index, new);
            }
        }
        self.values.insert(value, copy);
    }

    fn copy_end(&mut self, block: Block) {
        let writer = self.writer;
        let shape = self.shape;
        if self.tests_last && block == shape.counting {
            let next = block
                .successors()
                .into_iter()
                .find(|next| *next != shape.exit)
                .expect("the loop goes on after its test");
            writer.jump(self.blocks[&next]);
            return;
        }
        if self.tests_last && block == shape.latch {
            let test = writer.copy(shape.counting.terminator());
            let condition = test.operand(0);
            test.set_operand(0, self.value(condition));
            let latch = self.blocks[&block];
            for next in shape.counting.successors() {
                if next != shape.exit {
                    latch.redirect(next, self.blocks[&shape.header]);
                }
            }
            return;
        }
        let end = block.terminator();
        match &self.turns[&block] {
            Turn::To(only) => writer.jump(self.blocks[only]),
            Turn::Same | Turn::Checked => {
                let copy = writer.copy(end);
                for index in 0..end.operand_count() {
                    if let Some(new) = self.values.get(&end.operand(index)) {
                        copy.set_operand(index, *new);
                    }
                }
                let from = self.blocks[&block];
                let successors: HashSet<Block> = block.successors().into_iter().collect();
                for successor in successors {
                    if let Some(new) = self.blocks.get(&successor) {
                        from.redirect(successor, *new);
                    }
                }
            }
        }
    }

    fn finish(mut self, first: &HashMap<Value, Value>, fallback: Block) {
        let writer = self.writer;
        let shape = self.shape;
        let latch = self.blocks[&shape.latch];
        for phi in first.keys() {
            let next = phi
                .incoming_from(shape.latch)
                .expect("a loop carries a value from its latch");
            self.values[phi].add_incoming(self.value(next), latch);
        }
        let words = self.sites.iter().map(|site| &site.word);
        for word in words.chain(self.seen.as_ref().map(|seen| &seen.word)) {
            word.carried.add_incoming(word.at_end[&shape.latch], latch);
        }
        self.copy_endings();

        // Both loops leave through one new block, where their results meet.
        let exit = writer.block_before(shape.exit, c"loop.exit");
        let mut left_from = Vec::new();
        for block in &shape.ways_out {
            let ends_in = if self.tests_last && *block == shape.counting {
                shape.latch
            } else {
                *block
            };
            let Some(copy) = self.blocks.get(&ends_in).copied() else {
                continue;
            };
            if matches!(self.turns[block], Turn::To(_)) {
                continue;
            }
            let mut done = writer.block_before(shape.header, c"loop.unchecked.done");
            copy.redirect(shape.exit, done);
            writer.at_end(done);
            if let Some(Seen { sums, word }) = &self.seen {
                // Nothing was written yet, so the original can start over.
                let limit = writer.arithmetic(Operation::Add, sums.half, sums.half);
                let small = writer.compare(Predicate::LLVMIntULT, word.at_end[block], limit);
                let right = writer.block_before(shape.header, c"loop.unchecked.right");
                writer.branch(small, right, fallback);
                writer.at_end(right);
                done = right;
            }
            for site in &self.sites {
                writer.store_like(site.pattern, site.word.at_end[block], site.address);
            }
            writer.jump(exit);
            left_from.push((*block, done));
        }
        for block in &shape.ways_out {
            block.redirect(shape.exit, exit);
        }
        for site in self.sites.drain(..) {
            // Not carried when every round sets it before it is read.
            let carried = site.word.carried;
            let read = carried.users().into_iter().any(|user| user != carried);
            if !read {
                carried.erase();
                if !site.before.is_used() {
                    site.before.erase();
                }
            }
        }
        writer.at_end(exit);
        // The value that `original` gives for each way out of the loop.
        let join = |ty, original: &dyn Fn(Block) -> Value| {
            writer.at_end(exit);
            let joined = writer.phi(ty);
            for block in &shape.ways_out {
                joined.add_incoming(original(*block), *block);
            }
            for (block, done) in &left_from {
                joined.add_incoming(self.value(original(*block)), *done);
            }
            joined
        };
        for phi in shape.exit.phis().collect::<Vec<_>>() {
            let from_loop = join(phi.ty(), &|block| {
                phi.incoming_from(block)
                    .expect("a phi has a value for each way in")
            });
            let mut incoming: Vec<(Value, Block)> = phi
                .incoming()
                .into_iter()
                .filter(|(_, from)| !shape.blocks.contains(from))
                .collect();
            incoming.push((from_loop, exit));
            rebuild_phi(writer, phi, &incoming);
        }
        let mut results = HashMap::default();
        let leave = |results: &mut HashMap<Value, Value>, value: Value| {
            *results
                .entry(value)
                .or_insert_with(|| join(value.ty(), &|_| value))
        };
        self.results_after(exit, &mut results, leave);
        writer.at_end(exit);
        writer.jump(shape.exit);
        self.leave_out_unused();
    }

    /// Deletes what only the checks read. LLVM's estimate of what a loop
    /// costs counts instructions that nothing uses, and a comparison of two
    /// large integers can make vector instructions look too expensive.
    fn leave_out_unused(&self) {
        for block in self.shape.usual.iter().rev() {
            let copied: Vec<Value> = self.blocks[block].instructions().collect();
            for value in copied.into_iter().rev() {
                let acts = matches!(
                    value.opcode(),
                    Opcode::LLVMStore | Opcode::LLVMBr | Opcode::LLVMSwitch
                );
                if !acts && !value.is_used() {
                    value.erase();
                }
            }
        }
    }

    /// Makes the code after the loop read the results of whichever loop ran.
    fn results_after(
        &self,
        exit: Block,
        results: &mut HashMap<Value, Value>,
        leave: impl Fn(&mut HashMap<Value, Value>, Value) -> Value,
    ) {
        let shape = self.shape;
        let own = |block: Block| {
            block == exit || shape.blocks.contains(&block) || shape.endings.contains(&block)
        };
        let values: Vec<Value> = shape
            .usual
            .iter()
            .flat_map(|block| block.instructions())
            .collect();
        for value in values {
            for user in value.users() {
                let Some(block) = user.block() else { continue };
                if user.is_phi() {
                    let incoming = user.incoming();
                    let changes = block != exit
                        && !shape.blocks.contains(&block)
                        && incoming
                            .iter()
                            .any(|(incoming, from)| *incoming == value && !own(*from));
                    if changes {
                        let result = leave(results, value);
                        for (index, (incoming, from)) in incoming.into_iter().enumerate() {
                            if incoming == value && !own(from) {
                                user.set_operand(index as u32, result);
                            }
                        }
                    }
                } else if !own(block) {
                    let result = leave(results, value);
                    for index in 0..user.operand_count() {
                        if user.operand(index) == value {
                            user.set_operand(index, result);
                        }
                    }
                }
            }
        }
    }

    /// Copies the blocks where a check that stays ends the program.
    fn copy_endings(&mut self) {
        let writer = self.writer;
        let mut endings: Vec<(Block, Vec<Block>)> = Vec::new();
        for block in &self.shape.usual {
            if !matches!(self.turns[block], Turn::Checked) {
                continue;
            }
            for next in block.successors() {
                if self.shape.blocks.contains(&next) || next == self.shape.exit {
                    continue;
                }
                match endings.iter_mut().find(|(ending, _)| *ending == next) {
                    Some((_, from)) if from.contains(block) => {}
                    Some((_, from)) => from.push(*block),
                    None => endings.push((next, vec![*block])),
                }
            }
        }
        for (ending, predecessors) in endings {
            let copy = writer.block_before(self.shape.header, c"loop.unchecked.end");
            for from in &predecessors {
                self.blocks[from].redirect(ending, copy);
            }
            writer.at_end(copy);
            let mut values = Vec::new();
            for phi in ending.phis() {
                let joined = writer.phi(phi.ty());
                for (value, from) in phi.incoming() {
                    if predecessors.contains(&from) {
                        joined.add_incoming(self.value(value), self.blocks[&from]);
                    }
                }
                values.push((phi, joined));
            }
            let sites: Vec<Value> = self
                .sites
                .iter()
                .map(|site| self.word_after(&site.word, &predecessors))
                .collect();
            for (site, value) in self.sites.iter().zip(sites) {
                writer.store_like(site.pattern, value, site.address);
            }
            self.values.extend(values);
            for value in ending.instructions().filter(|value| !value.is_phi()) {
                self.copy_value(value);
            }
        }
    }
}

//! Finds the loops the pass can copy, and the part of each that runs when no
//! check fails.

use crate::collections::{HashMap, HashSet};

use super::ir::{Block, Opcode, Value, Writer};
use super::memory::Class;

/// Instructions the usual path may hold. A larger loop gains little from
/// leaving out its checks, and a copy of it costs build time.
const MAXIMUM_INSTRUCTIONS: usize = 400;
/// Blocks that may follow a failed check until the program ends.
const MAXIMUM_ENDING_BLOCKS: usize = 16;

/// A loop that holds no other, with one way back to its start.
pub(super) struct Loop {
    pub header: Block,
    pub latch: Block,
    /// Each block before the blocks it leads to.
    pub blocks: Vec<Block>,
}

/// A loop that continues in one place when it is done, and the blocks its
/// usual path runs.
pub(super) struct Shape {
    pub header: Block,
    pub latch: Block,
    /// Where the program goes on after the loop.
    pub exit: Block,
    /// The blocks of the loop that lead to `exit`.
    pub ways_out: Vec<Block>,
    /// The way out whose test counts the rounds. Every round comes past it.
    pub counting: Block,
    pub blocks: HashSet<Block>,
    /// The usual path, each block before the blocks it leads to. It makes no
    /// calls. Every other block of the loop is left to the original.
    pub usual: Vec<Block>,
    pub usual_set: HashSet<Block>,
    /// Blocks of the usual path that every round runs.
    pub every_round: HashSet<Block>,
    /// Blocks outside the loop that only end the program.
    pub endings: HashSet<Block>,
    pub stores: Vec<Value>,
}

pub(super) fn innermost_loops(blocks: &[Block]) -> Vec<Loop> {
    let order = reverse_postorder(blocks[0]);
    let position: HashMap<Block, usize> = order
        .iter()
        .enumerate()
        .map(|(index, block)| (*block, index))
        .collect();
    let edges: Vec<Vec<usize>> = order
        .iter()
        .map(|block| {
            block
                .successors()
                .iter()
                .map(|successor| position[successor])
                .collect()
        })
        .collect();
    let backward: Vec<(usize, usize)> = edges
        .iter()
        .enumerate()
        .flat_map(|(from, to)| {
            to.iter()
                .filter(move |to| **to <= from)
                .map(move |to| (from, *to))
        })
        .collect();
    if backward.is_empty() {
        return Vec::new();
    }
    let mut predecessors = vec![Vec::new(); order.len()];
    for (from, to) in edges.iter().enumerate() {
        for to in to {
            predecessors[*to].push(from);
        }
    }
    let mut loops = Vec::new();
    for (latch, header) in &backward {
        let (latch, header) = (*latch, *header);
        // The body is what reaches the latch without passing the header. Only
        // a header that every path into the body passes keeps it between the
        // two in this order.
        let mut body = vec![header];
        let mut seen: HashSet<usize> = [header, latch].into_iter().collect();
        let mut open = if latch == header { vec![] } else { vec![latch] };
        let mut whole = true;
        while let Some(block) = open.pop() {
            body.push(block);
            for predecessor in &predecessors[block] {
                if *predecessor < header {
                    whole = false;
                } else if seen.insert(*predecessor) {
                    open.push(*predecessor);
                }
            }
        }
        let innermost = backward
            .iter()
            .filter(|(from, to)| seen.contains(from) && seen.contains(to))
            .count()
            == 1;
        if whole && innermost && entered_only_at(header, &body, &predecessors, &seen) {
            body.sort_unstable();
            loops.push(Loop {
                header: order[header],
                latch: order[latch],
                blocks: body.into_iter().map(|index| order[index]).collect(),
            });
        }
    }
    loops
}

fn entered_only_at(
    header: usize,
    body: &[usize],
    predecessors: &[Vec<usize>],
    inside: &HashSet<usize>,
) -> bool {
    body.iter().filter(|block| **block != header).all(|block| {
        predecessors[*block]
            .iter()
            .all(|from| inside.contains(from))
    })
}

fn reverse_postorder(entry: Block) -> Vec<Block> {
    let mut seen: HashSet<Block> = [entry].into_iter().collect();
    let mut order = Vec::new();
    let mut open = vec![(entry, entry.successors())];
    while let Some((block, rest)) = open.last_mut() {
        if let Some(next) = rest.pop() {
            if seen.insert(next) {
                open.push((next, next.successors()));
            }
        } else {
            order.push(*block);
            open.pop();
        }
    }
    order.reverse();
    order
}

impl Shape {
    /// `None` when the loop has no check to leave out, or a form that the
    /// pass does not copy.
    pub(super) fn of(found: &Loop, writer: &Writer) -> Option<Self> {
        let blocks: HashSet<Block> = found.blocks.iter().copied().collect();
        let (exit, endings) = after(found, &blocks)?;
        let ways_out: Vec<Block> = found
            .blocks
            .iter()
            .copied()
            .filter(|block| block.successors().contains(&exit))
            .collect();
        if ways_out.len() < 2 && endings.is_empty() {
            return None;
        }

        let usual_set = usual_path(found, &blocks)?;
        let usual: Vec<Block> = found
            .blocks
            .iter()
            .copied()
            .filter(|block| usual_set.contains(block))
            .collect();
        if usual
            .iter()
            .map(|block| block.instructions().count())
            .sum::<usize>()
            > MAXIMUM_INSTRUCTIONS
        {
            return None;
        }
        let stores = usual
            .iter()
            .flat_map(|block| block.instructions())
            .filter(|value| {
                value.opcode() == Opcode::LLVMStore
                    && !Class::of(*value, writer).is_some_and(Class::is_diagnostic)
            })
            .collect();
        let every_round: HashSet<Block> = usual
            .iter()
            .copied()
            .filter(|block| is_on_every_path(*block, found, &usual_set))
            .collect();
        let counting = ways_out.iter().copied().find(|block| {
            every_round.contains(block)
                && block.terminator().opcode() == Opcode::LLVMBr
                && compares_round(block.terminator().operand(0), found.header)
        })?;
        let shape = Self {
            header: found.header,
            latch: found.latch,
            exit,
            ways_out,
            counting,
            blocks,
            usual,
            usual_set,
            every_round,
            endings,
            stores,
        };
        shape.results_leave_by_the_exit().then_some(shape)
    }

    pub(super) fn contains(&self, value: Value) -> bool {
        value
            .block()
            .is_some_and(|block| self.blocks.contains(&block))
    }

    /// The predecessors outside the loop, once for each edge.
    pub(super) fn entries(&self) -> Vec<Block> {
        let mut entries = Vec::new();
        for user in self.header.users() {
            let Some(from) = user.block().filter(|from| !self.blocks.contains(from)) else {
                continue;
            };
            if !entries.contains(&from) {
                entries.push(from);
            }
        }
        entries
    }

    /// The copy gives its results to the code after the loop. A block that
    /// ends the program after a failed check keeps those of the original, so
    /// it must not also be reached from the code after the loop.
    fn results_leave_by_the_exit(&self) -> bool {
        let shared: HashSet<Block> = self
            .endings
            .iter()
            .copied()
            .filter(|ending| {
                ending.users().iter().any(|user| {
                    user.block().is_some_and(|from| {
                        !self.blocks.contains(&from) && !self.endings.contains(&from)
                    })
                })
            })
            .collect();
        shared.is_empty()
            || self
                .blocks
                .iter()
                .flat_map(|block| block.instructions())
                .flat_map(|value| value.users())
                .all(|user| {
                    user.is_phi() || user.block().is_none_or(|block| !shared.contains(&block))
                })
    }
}

/// The blocks between the header and the latch that make no call.
fn usual_path(found: &Loop, blocks: &HashSet<Block>) -> Option<HashSet<Block>> {
    let open: HashSet<Block> = found
        .blocks
        .iter()
        .copied()
        .filter(|block| block.instructions().all(is_copied))
        .collect();
    if !open.contains(&found.header) || !open.contains(&found.latch) {
        return None;
    }
    let mut from_header: HashSet<Block> = [found.header].into_iter().collect();
    for block in &found.blocks {
        if from_header.contains(block) && *block != found.latch {
            from_header.extend(
                block
                    .successors()
                    .into_iter()
                    .filter(|next| open.contains(next)),
            );
        }
    }
    let mut usual: HashSet<Block> = [found.latch].into_iter().collect();
    for block in found.blocks.iter().rev() {
        if from_header.contains(block)
            && block
                .successors()
                .iter()
                .any(|next| *next != found.header && usual.contains(next))
        {
            usual.insert(*block);
        }
    }
    debug_assert!(usual.iter().all(|block| blocks.contains(block)));
    (from_header.contains(&found.latch) && usual.contains(&found.header)).then_some(usual)
}

fn is_on_every_path(block: Block, found: &Loop, usual: &HashSet<Block>) -> bool {
    if block == found.header || block == found.latch {
        return true;
    }
    let mut reached: HashSet<Block> = [found.header].into_iter().collect();
    for from in &found.blocks {
        if reached.contains(from) && *from != block {
            reached.extend(
                from.successors()
                    .into_iter()
                    .filter(|next| usual.contains(next)),
            );
        }
    }
    !reached.contains(&found.latch)
}

/// Whether `test` compares a value that the loop starting at `header` counts.
fn compares_round(test: Value, header: Block) -> bool {
    let carried = |value: Value| value.is_phi() && value.block() == Some(header);
    test.block().is_some()
        && test.opcode() == Opcode::LLVMICmp
        && test.operands().any(|side| {
            carried(side)
                || side.block().is_some()
                    && match side.opcode() {
                        Opcode::LLVMExtractValue => {
                            side.operand(0).block().is_some()
                                && side.operand(0).checked().is_some()
                                && side.operand(0).operands().any(carried)
                        }
                        Opcode::LLVMAdd | Opcode::LLVMSub => side.operands().any(carried),
                        _ => false,
                    }
        })
}

/// The one block where the program goes on after the loop, and the blocks
/// outside it that only end the program.
fn after(found: &Loop, blocks: &HashSet<Block>) -> Option<(Block, HashSet<Block>)> {
    let mut exit = None;
    let mut endings = HashSet::default();
    for block in &found.blocks {
        let mut ways_to_exit = 0;
        for next in block.successors() {
            if blocks.contains(&next) || endings.contains(&next) {
                continue;
            }
            match ending(next, blocks) {
                Some(ending) if exit != Some(next) => endings.extend(ending),
                _ if exit.is_none_or(|exit| exit == next) => {
                    exit = Some(next);
                    ways_to_exit += 1;
                }
                _ => return None,
            }
        }
        if ways_to_exit > 1 {
            return None;
        }
    }
    let exit = exit?;
    (!endings.contains(&exit)).then_some((exit, endings))
}

/// The blocks that run from `start` until the program ends. `None` when they
/// come back to other code.
fn ending(start: Block, blocks: &HashSet<Block>) -> Option<HashSet<Block>> {
    let mut reached = HashSet::default();
    let mut open = vec![start];
    while let Some(block) = open.pop() {
        if blocks.contains(&block) || reached.len() > MAXIMUM_ENDING_BLOCKS {
            return None;
        }
        if reached.insert(block) {
            let successors = block.successors();
            if successors.is_empty() && !block.never_returns() {
                return None;
            }
            open.extend(successors);
        }
    }
    Some(reached)
}

/// Whether the copy of a loop may hold this instruction.
fn is_copied(value: Value) -> bool {
    match value.opcode() {
        Opcode::LLVMLoad | Opcode::LLVMStore => value.is_plain_access(),
        Opcode::LLVMCall => value.intrinsic().is_some_and(computes_only),
        Opcode::LLVMAdd
        | Opcode::LLVMSub
        | Opcode::LLVMMul
        | Opcode::LLVMUDiv
        | Opcode::LLVMSDiv
        | Opcode::LLVMURem
        | Opcode::LLVMSRem
        | Opcode::LLVMShl
        | Opcode::LLVMLShr
        | Opcode::LLVMAShr
        | Opcode::LLVMAnd
        | Opcode::LLVMOr
        | Opcode::LLVMXor
        | Opcode::LLVMFAdd
        | Opcode::LLVMFSub
        | Opcode::LLVMFMul
        | Opcode::LLVMFDiv
        | Opcode::LLVMFRem
        | Opcode::LLVMFNeg
        | Opcode::LLVMICmp
        | Opcode::LLVMFCmp
        | Opcode::LLVMSelect
        | Opcode::LLVMPHI
        | Opcode::LLVMFreeze
        | Opcode::LLVMGetElementPtr
        | Opcode::LLVMExtractValue
        | Opcode::LLVMInsertValue
        | Opcode::LLVMTrunc
        | Opcode::LLVMZExt
        | Opcode::LLVMSExt
        | Opcode::LLVMFPToUI
        | Opcode::LLVMFPToSI
        | Opcode::LLVMUIToFP
        | Opcode::LLVMSIToFP
        | Opcode::LLVMFPTrunc
        | Opcode::LLVMFPExt
        | Opcode::LLVMBitCast
        | Opcode::LLVMPtrToInt
        | Opcode::LLVMIntToPtr
        | Opcode::LLVMBr
        | Opcode::LLVMSwitch => true,
        _ => false,
    }
}

/// Whether an intrinsic reads and writes no memory.
fn computes_only(name: &str) -> bool {
    const COMPUTES: [&str; 30] = [
        "abs",
        "bitreverse",
        "bswap",
        "ceil",
        "copysign",
        "ctlz",
        "ctpop",
        "cttz",
        "fabs",
        "floor",
        "fma",
        "fmuladd",
        "fshl",
        "fshr",
        "maxnum",
        "minnum",
        "nearbyint",
        "rint",
        "round",
        "roundeven",
        "sadd.sat",
        "smax",
        "smin",
        "sqrt",
        "ssub.sat",
        "trunc",
        "uadd.sat",
        "umax",
        "umin",
        "usub.sat",
    ];
    name.strip_prefix("llvm.").is_some_and(|name| {
        name.ends_with(".with.overflow")
            || name.starts_with("fptosi.sat")
            || name.starts_with("fptoui.sat")
            || COMPUTES.contains(&name)
    })
}

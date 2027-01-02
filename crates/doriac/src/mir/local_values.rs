//! Which locals can hold a value of their own at each point of a function, and
//! which must start out empty.
//!
//! A frame gives up what a local holds when another value replaces it and when
//! the function ends. Most locals are temporaries that hold something for a few
//! statements. Everywhere else they are empty, so there is nothing to give up,
//! and a backend emits no release. A local that nothing reads before it gets a
//! value needs no empty value at the start of the function either.
//!
//! Nothing can tell when a string is given up, so a string local gives up its
//! value as soon as nothing reads it again. A long function then holds a few
//! strings at a time where it would otherwise hold them all until it ends.
//!
//! An answer errs toward holding and toward starting empty: a local holds
//! nothing only when no path from its last drop, or from the function's start,
//! gives it a value.

use super::local_access::{
    statement_uses, terminator_uses, DescriptorUse, DescriptorValue, LocalAccess, ParameterModes,
};
use super::*;
use crate::collections::HashSet;

/// The facts of one function, and the point a backend has reached in it.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LocalValues {
    /// By `LocalId`, whether assignments and results are the only things that
    /// give the local a value. A parameter arrives with one, and a local that
    /// a callee, a closure or the runtime can write may have one at any time.
    tracked: Vec<bool>,
    /// By `LocalId`, whether something may read the local before it has a
    /// value.
    starts_empty: Vec<bool>,
    /// By `BlockId`, the strings to give up, each after how many of the
    /// block's statements.
    due: Vec<Vec<(usize, LocalId)>>,
    /// What may be held where each block starts.
    held: BlockSets,
    now: Vec<u64>,
    /// The block, the statements passed in it and the strings given up in it.
    place: (usize, usize, usize),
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
    /// `borrowed` are the strings that only name what something else holds.
    /// `holds_views` says whether a value of a type can point into a string
    /// that it holds no claim on.
    pub fn of(
        function: &Function,
        uses: &Uses,
        borrowed: &HashSet<LocalId>,
        holds_views: impl Fn(Type) -> bool,
    ) -> Self {
        let tracked = uses.tracked(function);
        let releasable = Releasable::of(function, uses, &tracked, borrowed, holds_views);
        let LastUses {
            mut due,
            meeting,
            unneeded,
        } = releasable.last_uses(function, uses);
        let held = BlockSets::forward(
            function,
            |_| false,
            |now, block, target| {
                if meeting[block.id.0] {
                    for (now, unneeded) in now.iter_mut().zip(unneeded.at(block.id)) {
                        *now &= !unneeded;
                    }
                }
                let mut due = due[block.id.0].iter().peekable();
                give_up(now, 0, &mut due);
                for (at, statement) in block.statements.iter().enumerate() {
                    pass(now, statement);
                    give_up(now, at + 1, &mut due);
                }
                for local in arriving_at(&block.terminator, target).into_iter().flatten() {
                    set(now, local, true);
                }
            },
        );
        // A string that never got a value on the way there is not held.
        for block in &function.blocks {
            let mut now = held.at(block.id).to_vec();
            let mut passed = 0;
            due[block.id.0].retain(|(after, local)| {
                for statement in &block.statements[passed..*after] {
                    pass(&mut now, statement);
                }
                passed = *after;
                let holds = has(&now, *local);
                set(&mut now, *local, false);
                holds
            });
            if meeting[block.id.0] {
                let held = held.at(block.id).iter().zip(unneeded.at(block.id));
                let given_up: Vec<u64> = held.map(|(held, unneeded)| held & unneeded).collect();
                due[block.id.0].splice(0..0, members(&given_up).map(|local| (0, local)));
            }
        }
        let mut values = Self {
            tracked,
            starts_empty: Vec::new(),
            due,
            now: vec![0; held.words],
            held,
            place: (0, 0, 0),
        };
        values.starts_empty = values.read_before_written(function, uses);
        values
    }

    /// Moves to the start of `block`.
    pub fn enter(&mut self, block: BlockId) {
        self.now.copy_from_slice(self.held.at(block));
        self.place = (block.0, 0, 0);
    }

    /// Moves past `statement`, the next one of the block.
    pub fn pass(&mut self, statement: &Statement) {
        if !self.now.is_empty() {
            pass(&mut self.now, statement);
        }
        self.place.1 += 1;
    }

    /// The next string local to give up here, before anything else runs. It
    /// is empty afterwards.
    pub fn next_due(&mut self) -> Option<LocalId> {
        let (block, passed, given_up) = self.place;
        let (after, local) = *self.due.get(block)?.get(given_up)?;
        if after != passed {
            return None;
        }
        self.place.2 += 1;
        set(&mut self.now, local, false);
        Some(local)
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

    /// Giving up a string reads the local, which `unwritten` ones have to
    /// start empty for.
    fn give_up_due(&mut self, unwritten: &[u64], early: &mut [bool]) {
        while let Some(local) = self.next_due() {
            early[local.0] |= has(unwritten, local);
        }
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
        let unwritten = BlockSets::forward(
            function,
            |local| !parameter(local),
            |now, block, target| {
                for local in block.statements.iter().flat_map(assigned) {
                    set(now, *local, false);
                }
                if let Some(local) = result_at(&block.terminator, target) {
                    set(now, local, false);
                }
            },
        );
        let mut early = vec![false; function.locals.len()];
        for block in &function.blocks {
            let mut now = unwritten.at(block.id).to_vec();
            self.enter(block.id);
            self.give_up_due(&now, &mut early);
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
                self.give_up_due(&now, &mut early);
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
#[derive(Debug, Clone, Default, serde::Serialize)]
struct BlockSets {
    words: usize,
    bits: Vec<u64>,
}

impl BlockSets {
    /// `start` says what is true where the function starts. `step` takes a set
    /// through a block to one of its targets, or to all of them alike.
    fn forward(
        function: &Function,
        start: impl Fn(usize) -> bool,
        step: impl Fn(&mut [u64], &BasicBlock, BlockId),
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
        reached[function.entry_block.0] = true;
        let mut now = vec![0; words];
        let mut order = finishing_order(function);
        order.reverse();
        let mut work = Work::new(order);
        work.add(function.entry_block);
        while let Some(id) = work.next() {
            let block = &function.blocks[id.0];
            let split = results(&block.terminator).iter().any(Option::is_some);
            let targets = block.terminator.targets();
            for (index, next) in targets.iter().enumerate() {
                if index == 0 || split {
                    now.copy_from_slice(sets.at(id));
                    step(&mut now, block, *next);
                }
                let mut grew = !std::mem::replace(&mut reached[next.0], true);
                for (known, now) in sets.bits[next.0 * words..].iter_mut().zip(&now) {
                    grew |= *now & !*known != 0;
                    *known |= *now;
                }
                if grew {
                    work.add(*next);
                }
            }
        }
        // A backend also emits the blocks nothing reaches.
        for (block, _) in reached.iter().enumerate().filter(|(_, reached)| !**reached) {
            sets.bits[block * words..][..words].fill(u64::MAX);
        }
        sets
    }

    /// What may be true after each block starts, by any path that leads on
    /// from it. `step` takes what is true where a block ends back to where it
    /// starts, and `arrives` what is true at a target back to the block.
    fn backward(
        function: &Function,
        step: impl Fn(&mut [u64], &BasicBlock),
        arrives: impl Fn(&mut [u64], &BasicBlock, BlockId),
    ) -> Self {
        let words = function.locals.len().div_ceil(64);
        let mut sets = Self {
            words,
            bits: vec![0; words * function.blocks.len()],
        };
        let mut sources = vec![Vec::new(); function.blocks.len()];
        for block in &function.blocks {
            for target in block.terminator.targets() {
                sources[target.0].push(block.id);
            }
        }
        let mut work = Work::new(finishing_order(function));
        for block in &function.blocks {
            work.add(block.id);
        }
        let (mut now, mut arriving) = (vec![0; words], vec![0; words]);
        while let Some(id) = work.next() {
            let block = &function.blocks[id.0];
            now.fill(0);
            for target in block.terminator.targets() {
                arriving.copy_from_slice(sets.at(target));
                arrives(&mut arriving, block, target);
                for (now, arriving) in now.iter_mut().zip(&arriving) {
                    *now |= arriving;
                }
            }
            step(&mut now, block);
            if now != sets.at(id) {
                sets.bits[id.0 * words..][..words].copy_from_slice(&now);
                for source in &sources[id.0] {
                    work.add(*source);
                }
            }
        }
        sets
    }

    fn at(&self, block: BlockId) -> &[u64] {
        &self.bits[block.0 * self.words..][..self.words]
    }
}

/// The blocks still to visit, in the order that settles most of them at once:
/// a block comes after the blocks it learns from, except around a loop. Release
/// blocks run from the last to the first, so the order of their ids would
/// settle one of them in each round.
struct Work {
    order: Vec<BlockId>,
    /// By `BlockId`, the block's place in `order`.
    places: Vec<usize>,
    waiting: std::collections::BinaryHeap<std::cmp::Reverse<usize>>,
    /// By `BlockId`, whether the block is waiting.
    is_waiting: Vec<bool>,
}

impl Work {
    fn new(order: Vec<BlockId>) -> Self {
        let mut places = vec![0; order.len()];
        for (place, block) in order.iter().enumerate() {
            places[block.0] = place;
        }
        Self {
            is_waiting: vec![false; order.len()],
            waiting: Default::default(),
            places,
            order,
        }
    }

    fn add(&mut self, block: BlockId) {
        if !std::mem::replace(&mut self.is_waiting[block.0], true) {
            self.waiting.push(std::cmp::Reverse(self.places[block.0]));
        }
    }

    fn next(&mut self) -> Option<BlockId> {
        let std::cmp::Reverse(place) = self.waiting.pop()?;
        let block = self.order[place];
        self.is_waiting[block.0] = false;
        Some(block)
    }
}

/// Every block, each after the blocks it leads to, except around a loop. The
/// blocks of a loop stand together, after what follows the loop, so a loop is
/// settled before anything that comes from it goes on.
fn finishing_order(function: &Function) -> Vec<BlockId> {
    let depths = loop_depths(function);
    let targets = |block: BlockId| {
        let mut targets = function.blocks[block.0].terminator.targets();
        // The way out of a loop first, and into an inner loop last.
        targets.sort_by_key(|target| depths[target.0]);
        targets.into_iter()
    };
    let mut order = Vec::with_capacity(function.blocks.len());
    let mut seen = vec![false; function.blocks.len()];
    let starts = function.blocks.iter().map(|block| block.id);
    for start in std::iter::once(function.entry_block).chain(starts) {
        if std::mem::replace(&mut seen[start.0], true) {
            continue;
        }
        let mut path = vec![(start, targets(start))];
        while let Some((block, next)) = path.last_mut() {
            match next.next() {
                Some(target) if !std::mem::replace(&mut seen[target.0], true) => {
                    path.push((target, targets(target)));
                }
                Some(_) => {}
                None => {
                    order.push(*block);
                    path.pop();
                }
            }
        }
    }
    order
}

/// By `BlockId`, how many loops the block is in. One walk along the paths of
/// the function finds the first block of the innermost loop around each block.
fn loop_depths(function: &Function) -> Vec<usize> {
    let count = function.blocks.len();
    // By `BlockId`: the first block of the innermost loop around the block,
    // whether the block starts a loop itself, and the block's place on the
    // current path, from 1.
    let mut around: Vec<Option<usize>> = vec![None; count];
    let mut starts_loop = vec![false; count];
    let mut place = vec![0; count];
    let mut seen = vec![false; count];
    let mut finished = Vec::with_capacity(count);
    let targets = |block: usize| function.blocks[block].terminator.targets().into_iter();
    // Puts `block` into the loop that `header` starts.
    let enclose = |around: &mut [Option<usize>], place: &[usize], block: usize, header: usize| {
        let (mut block, mut header) = (block, header);
        while block != header {
            match around[block] {
                Some(known) if known == header => return,
                Some(known) if place[known] >= place[header] => block = known,
                known => {
                    around[block] = Some(header);
                    let Some(known) = known else { return };
                    (block, header) = (header, known);
                }
            }
        }
    };
    for start in std::iter::once(function.entry_block.0).chain(0..count) {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        place[start] = 1;
        let mut path = vec![(start, targets(start))];
        while let Some((block, next)) = path.last_mut() {
            let block = *block;
            let Some(target) = next.next().map(|target| target.0) else {
                place[block] = 0;
                finished.push(block);
                path.pop();
                if let (Some((before, _)), Some(header)) = (path.last(), around[block]) {
                    enclose(&mut around, &place, *before, header);
                }
                continue;
            };
            if !std::mem::replace(&mut seen[target], true) {
                place[target] = path.len() + 1;
                path.push((target, targets(target)));
            } else if place[target] > 0 {
                starts_loop[target] = true;
                enclose(&mut around, &place, block, target);
            } else {
                // The innermost loop around the target that is still open.
                let mut header = around[target];
                while let Some(first) = header.filter(|first| place[*first] == 0) {
                    header = around[first];
                }
                if let Some(header) = header {
                    enclose(&mut around, &place, block, header);
                }
            }
        }
    }
    // A loop's first block finishes after the blocks of the loop.
    let mut depths = vec![0; count];
    for block in finished.into_iter().rev() {
        depths[block] =
            around[block].map_or(0, |header| depths[header]) + usize::from(starts_loop[block]);
    }
    depths
}

/// The string locals that can give up their value once nothing reads it again.
struct Releasable {
    /// By `LocalId`.
    strings: Vec<bool>,
    /// By `LocalId`, the string local that holds what a borrowed string names.
    holder: Vec<Option<LocalId>>,
}

impl Releasable {
    fn of(
        function: &Function,
        uses: &Uses,
        tracked: &[bool],
        borrowed: &HashSet<LocalId>,
        holds_views: impl Fn(Type) -> bool,
    ) -> Self {
        let mut strings: Vec<bool> = function
            .locals
            .iter()
            .zip(tracked)
            .map(|(local, tracked)| {
                *tracked && local.claims_string() && !borrowed.contains(&local.id)
            })
            .collect();
        let mut holder = vec![None; function.locals.len()];
        for block in &function.blocks {
            for statement in &block.statements {
                if let Statement::AssignLocal { target, value } = statement {
                    if borrowed.contains(target) {
                        holder[target.0] = named_local(value);
                    }
                }
            }
        }
        let views: Vec<bool> = function
            .locals
            .iter()
            .map(|local| holds_views(local.ty))
            .collect();
        let mut releasable = Self {
            strings: Vec::new(),
            holder,
        };
        // Whatever can hold a view may have taken one of any string beside it.
        let mut keep = |region: bool, uses: &[(LocalId, LocalAccess)], written: Vec<LocalId>| {
            if region
                || uses.iter().any(|(local, _)| views[local.0])
                || written.iter().any(|local| views[local.0])
            {
                for (local, _) in uses {
                    strings[releasable.held_by(*local).0] = false;
                }
            }
        };
        for block in &function.blocks {
            let regions = &uses.regions[block.id.0];
            let statements = block.statements.iter().zip(&uses.statements[block.id.0]);
            for ((statement, uses), region) in statements.zip(regions) {
                keep(*region, uses, assigned(statement).to_vec());
            }
            keep(
                regions[block.statements.len()],
                &uses.terminators[block.id.0],
                results(&block.terminator).into_iter().flatten().collect(),
            );
        }
        releasable.strings = strings;
        releasable
    }

    /// The local whose value a use of `local` needs.
    fn held_by(&self, mut local: LocalId) -> LocalId {
        while let Some(holder) = self.holder[local.0] {
            local = holder;
        }
        local
    }

    /// By `BlockId`, the strings that nothing reads again, each after how many
    /// of the block's statements.
    ///
    /// A string that only some of the ways out of a block still need stays
    /// where the others go, until they meet again outside a loop or the
    /// function ends. Every way would otherwise need code to give it up.
    fn last_uses(&self, function: &Function, uses: &Uses) -> LastUses {
        let mut due = vec![Vec::new(); function.blocks.len()];
        if !self.strings.contains(&true) {
            return LastUses {
                due,
                meeting: vec![false; function.blocks.len()],
                unneeded: BlockSets::default(),
            };
        }
        let read = |now: &mut [u64], uses: &[(LocalId, LocalAccess)]| {
            for (local, _) in uses {
                set(now, self.held_by(*local), true);
            }
        };
        let arrives = |now: &mut [u64], block: &BasicBlock, target: BlockId| {
            if let Some(result) = result_at(&block.terminator, target) {
                set(now, result, false);
            }
        };
        let needed = BlockSets::backward(
            function,
            |now, block| {
                read(now, &uses.terminators[block.id.0]);
                let statements = block.statements.iter().zip(&uses.statements[block.id.0]);
                for (statement, uses) in statements.rev() {
                    for local in assigned(statement) {
                        set(now, *local, false);
                    }
                    read(now, uses);
                }
            },
            arrives,
        );
        let repeated = repeated_blocks(function);
        let mut sources = vec![Vec::new(); function.blocks.len()];
        for block in &function.blocks {
            for target in block.terminator.targets() {
                // One source or several is all that matters.
                if sources[target.0].len() < 2 && !sources[target.0].contains(&block.id) {
                    sources[target.0].push(block.id);
                }
            }
        }
        let mut now = vec![0; needed.words];
        let mut arriving = vec![0; needed.words];
        for block in &function.blocks {
            let due = &mut due[block.id.0];
            now.fill(0);
            for target in block.terminator.targets() {
                arriving.copy_from_slice(needed.at(target));
                arrives(&mut arriving, block, target);
                for (now, arriving) in now.iter_mut().zip(&arriving) {
                    *now |= arriving;
                }
            }
            read(&mut now, &uses.terminators[block.id.0]);
            let statements = block.statements.iter().zip(&uses.statements[block.id.0]);
            for (at, (statement, uses)) in statements.enumerate().rev() {
                let used = uses.iter().map(|(local, _)| self.held_by(*local));
                let mut last: Vec<LocalId> = used
                    .chain(assigned(statement).iter().copied())
                    .filter(|local| self.strings[local.0] && !has(&now, *local))
                    .collect();
                last.sort_by_key(|local| local.0);
                last.dedup();
                due.extend(last.into_iter().rev().map(|local| (at + 1, local)));
                for local in assigned(statement) {
                    set(&mut now, *local, false);
                }
                read(&mut now, uses);
            }
            if let [source] = sources[block.id.0].as_slice() {
                let terminator = &function.blocks[source.0].terminator;
                let mut last: Vec<LocalId> = uses.terminators[source.0]
                    .iter()
                    .map(|(local, _)| self.held_by(*local))
                    .chain(result_at(terminator, block.id))
                    .filter(|local| self.strings[local.0] && !has(&now, *local))
                    .collect();
                last.sort_by_key(|local| local.0);
                last.dedup();
                due.extend(last.into_iter().rev().map(|local| (0, local)));
            }
            due.reverse();
        }
        let mut strings = vec![0; needed.words];
        for (local, _) in self
            .strings
            .iter()
            .enumerate()
            .filter(|(_, string)| **string)
        {
            set(&mut strings, LocalId(local), true);
        }
        let mut unneeded = needed;
        for (needed, strings) in unneeded.bits.iter_mut().zip(strings.iter().cycle()) {
            *needed = strings & !*needed;
        }
        LastUses {
            due,
            meeting: sources
                .iter()
                .zip(&repeated)
                .map(|(sources, repeated)| sources.len() > 1 && !repeated)
                .collect(),
            unneeded,
        }
    }
}

/// Where string locals are read for the last time.
struct LastUses {
    /// By `BlockId`, the strings to give up if they are held, each after how
    /// many of the block's statements.
    due: Vec<Vec<(usize, LocalId)>>,
    /// By `BlockId`, whether ways that parted meet there for good.
    meeting: Vec<bool>,
    /// The strings nothing reads from the start of each block on.
    unneeded: BlockSets,
}

/// The string local whose value `value` is.
fn named_local(value: &Rvalue) -> Option<LocalId> {
    match value {
        Rvalue::String(
            StringExpression::Local(local) | StringExpression::NullableLocalAssumeNonNull(local),
        ) => Some(*local),
        _ => None,
    }
}

/// By `BlockId`, whether the block may run more than once: it lies on a way
/// back to a block that led to it.
fn repeated_blocks(function: &Function) -> Vec<bool> {
    let count = function.blocks.len();
    // The blocks that jump back to each block.
    let mut returns = vec![Vec::new(); count];
    let mut sources = vec![Vec::new(); count];
    let (mut seen, mut open) = (vec![false; count], vec![false; count]);
    let mut path = vec![(
        function.entry_block,
        function.blocks[function.entry_block.0].terminator.targets(),
        0,
    )];
    seen[function.entry_block.0] = true;
    open[function.entry_block.0] = true;
    while let Some((block, targets, next)) = path.last_mut() {
        let Some(target) = targets.get(*next).copied() else {
            open[block.0] = false;
            path.pop();
            continue;
        };
        *next += 1;
        sources[target.0].push(*block);
        if open[target.0] {
            returns[target.0].push(*block);
        }
        if !std::mem::replace(&mut seen[target.0], true) {
            open[target.0] = true;
            path.push((target, function.blocks[target.0].terminator.targets(), 0));
        }
    }
    let mut repeated = vec![false; count];
    let mut reached = vec![usize::MAX; count];
    for (header, returns) in returns.into_iter().enumerate() {
        if returns.is_empty() {
            continue;
        }
        repeated[header] = true;
        reached[header] = header;
        let mut waiting = returns;
        while let Some(block) = waiting.pop() {
            if std::mem::replace(&mut reached[block.0], header) != header {
                repeated[block.0] = true;
                waiting.extend(&sources[block.0]);
            }
        }
    }
    repeated
}

/// Takes the strings due after `passed` statements out of what is held.
fn give_up(
    held: &mut [u64],
    passed: usize,
    due: &mut std::iter::Peekable<std::slice::Iter<'_, (usize, LocalId)>>,
) {
    while let Some((_, local)) = due.next_if(|(after, _)| *after == passed) {
        set(held, *local, false);
    }
}

fn has(set: &[u64], local: LocalId) -> bool {
    set[local.0 / 64] & (1 << (local.0 % 64)) != 0
}

fn members(set: &[u64]) -> impl Iterator<Item = LocalId> + '_ {
    set.iter().enumerate().flat_map(|(word, bits)| {
        std::iter::successors(Some(*bits), |bits| Some(bits & (bits.wrapping_sub(1))))
            .take_while(|bits| *bits != 0)
            .map(move |bits| LocalId(word * 64 + bits.trailing_zeros() as usize))
    })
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
    if let Some(local) = moved(statement) {
        set(held, local, false);
    }
    for local in assigned(statement) {
        set(held, *local, true);
    }
    if let Some(local) = dropped(statement) {
        set(held, local, false);
    }
}

/// Every access to a local except the one that assigns it, by block and
/// statement.
pub struct Uses {
    statements: Vec<Vec<Vec<(LocalId, LocalAccess)>>>,
    terminators: Vec<Vec<(LocalId, LocalAccess)>>,
    /// By block and statement, with the terminator last, whether a region is
    /// formed there.
    regions: Vec<Vec<bool>>,
}

impl Uses {
    pub fn of(function: &Function, modes: ParameterModes<'_>) -> Self {
        let mut uses = Self {
            statements: Vec::with_capacity(function.blocks.len()),
            terminators: Vec::with_capacity(function.blocks.len()),
            regions: Vec::with_capacity(function.blocks.len()),
        };
        let is_region = |used: DescriptorUse<'_>| {
            matches!(
                used,
                DescriptorUse::Value(
                    DescriptorValue::Region(_) | DescriptorValue::NullableRegion(_),
                    _
                )
            )
        };
        for block in &function.blocks {
            let mut regions = vec![false; block.statements.len() + 1];
            uses.statements.push(
                block
                    .statements
                    .iter()
                    .zip(&mut regions)
                    .map(|(statement, region)| {
                        let mut found = Vec::new();
                        let mut find = |local, access| found.push((local, access));
                        statement_uses(statement, modes, &mut find, &mut |used| {
                            *region |= is_region(used);
                        });
                        leave_out(&mut found, assigned(statement).iter().copied());
                        if let Some(object) = changed_object(statement) {
                            leave_out(&mut found, std::iter::once(object));
                            found.push((object, LocalAccess::Read));
                        }
                        found
                    })
                    .collect(),
            );
            let mut found = Vec::new();
            let mut find = |local, access| found.push((local, access));
            terminator_uses(&block.terminator, modes, &mut find, &mut |used| {
                regions[block.statements.len()] |= is_region(used);
            });
            uses.regions.push(regions);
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

    /// What the body does with each parameter.
    pub fn parameters(&self, function: &Function) -> Vec<ParameterUse> {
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

/// The local that refers to the object a statement changes. The local itself
/// keeps its value.
fn changed_object(statement: &Statement) -> Option<LocalId> {
    match statement {
        Statement::AssignProperty { object, .. } => Some(*object),
        Statement::EnsureErrorOrigin { error, .. } => Some(*error),
        _ => None,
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
    match outcomes(terminator) {
        Some((success, failure)) => match (target == success, target == failure) {
            (true, false) => result,
            (false, true) => error,
            _ => None,
        },
        None => result,
    }
}

/// The locals that may have received `terminator`'s result or error where it
/// continues at `target`.
fn arriving_at(terminator: &Terminator, target: BlockId) -> [Option<LocalId>; 2] {
    let [result, error] = results(terminator);
    match outcomes(terminator) {
        Some((success, failure)) => [
            result.filter(|_| target == success),
            error.filter(|_| target == failure),
        ],
        None => [result, error],
    }
}

/// Where `terminator` continues with its result and where with its error.
fn outcomes(terminator: &Terminator) -> Option<(BlockId, BlockId)> {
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
        } => Some((*success, *failure)),
        _ => None,
    }
}

/// The local whose value a statement hands to another one, which leaves it
/// empty.
fn moved(statement: &Statement) -> Option<LocalId> {
    match statement {
        Statement::AssignLocal { value, .. } => value.transferred_owned_local(),
        _ => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// An error releases what the function holds, one block for each value and
    /// the last value first. Visiting blocks by their ids once settled one of
    /// them in each round, so the time grew with the square of their number.
    #[test]
    fn a_chain_of_releases_is_settled_in_one_round() {
        let lists: String = (0..50)
            .map(|index| format!("let $list{index} = [{index}]; $total += $list{index}->count;\n"))
            .collect();
        let source = format!(
            "function main(): void {{
                 writable int $total = 0;
                 {lists}
                 echo $total;
             }}"
        );
        let program = crate::lower_source_to_mir("releases.doria", source).unwrap();
        let function = (program.functions.iter())
            .find(|function| function.blocks.len() > 50)
            .expect("`main` has a block for each release");
        // Something has to be carried through the whole chain each way.
        let marked = LocalId(0);
        let end = function
            .blocks
            .iter()
            .position(|block| matches!(block.terminator, Terminator::PropagateError { .. }))
            .expect("`main` passes an error on");

        let visits = Cell::new(0);
        let forward = BlockSets::forward(
            function,
            |local| local == marked.0,
            |_, _, _| visits.set(visits.get() + 1),
        );
        assert!(has(forward.at(BlockId(end)), marked));
        assert!(visits.get() <= function.blocks.len());

        visits.set(0);
        let backward = BlockSets::backward(
            function,
            |now, block| {
                visits.set(visits.get() + 1);
                if block.id.0 == end {
                    set(now, marked, true);
                }
            },
            |_, _, _| {},
        );
        assert!(has(backward.at(function.entry_block), marked));
        assert_eq!(visits.get(), function.blocks.len());
    }

    /// What a loop adds goes on once the loop is settled. Following the way
    /// out of each loop before its body took it through the rest of the
    /// function once for every loop.
    #[test]
    fn loops_one_after_another_are_settled_one_at_a_time() {
        let loops: String = (0..40)
            .map(|index| {
                format!(
                    "foreach ([{index}, 2] as int $x{index}) {{
                         for (let writable $i = 0; $i < $x{index}; $i++) {{ $total += $i; }}
                     }}
                     while ($total > 9) {{ $total -= 7; if ($total == 5) {{ break; }} }}\n"
                )
            })
            .collect();
        let source = format!(
            "function main(): void {{
                 writable int $total = 0;
                 {loops}
                 echo $total;
             }}"
        );
        let program = crate::lower_source_to_mir("loops.doria", source).unwrap();
        let function = (program.functions.iter())
            .find(|function| function.blocks.len() > 40)
            .expect("`main` has the loops");
        // Every block adds something of its own.
        let own = |block: &BasicBlock| LocalId(block.id.0 % function.locals.len());
        let visits = Cell::new(0);
        BlockSets::forward(
            function,
            |_| false,
            |now, block, _| {
                visits.set(visits.get() + 1);
                set(now, own(block), true);
            },
        );
        let forward = visits.replace(0);
        BlockSets::backward(
            function,
            |now, block| {
                visits.set(visits.get() + 1);
                set(now, own(block), true);
            },
            |_, _, _| {},
        );
        // A block in two loops is visited at most once more for each.
        let most = 4 * function.blocks.len();
        assert!(forward <= most, "{forward} of {most}");
        assert!(visits.get() <= most, "{} of {most}", visits.get());
    }
}

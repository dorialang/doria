//! Decides which parts of a program are optimized together.
//!
//! LLVM optimizes functions callees first, and what it knows of a callee is
//! what the caller gains from it. A unit is therefore a function together
//! with the functions that only it uses, which LLVM may dissolve into it, and
//! with every function in a cycle of calls with it. A function that several
//! units use has a unit of its own, and they receive its optimized body.
//!
//! The plan depends on the program alone, so every machine makes the same
//! units from it.

use super::super::declarations::{Data, Item};
use super::super::inlining;
use super::survey::{Surveyed, Use};
use crate::collections::{HashMap, HashSet};

/// The instructions, before optimization, up to which a unit gathers functions
/// that only one of its own uses. A larger unit keeps other cores waiting.
const GATHERED_INSTRUCTIONS: usize = 4_000;

pub(super) struct Plan {
    /// Every unit follows the units whose functions it uses, except where the
    /// uses form a cycle.
    pub(super) units: Vec<Unit>,
    /// The data that no unit keeps to itself, and what it says of functions.
    pub(super) shared_data: Vec<Data>,
    /// The unit that defines each function, by its symbol.
    pub(super) owners: HashMap<String, usize>,
}

pub(super) struct Unit {
    pub(super) members: Vec<Member>,
    /// Data that only this unit names.
    pub(super) own_data: HashSet<Data>,
    /// The earlier units whose functions it uses.
    pub(super) dependencies: Vec<usize>,
}

pub(super) struct Member {
    pub(super) item: Item,
    /// Where the survey describes it.
    pub(super) place: usize,
    /// Whether another unit, or data that units share, names it.
    pub(super) shared: bool,
    /// Whether every use of it is a call.
    pub(super) called: bool,
    /// Whether it stays out of the function that calls it.
    pub(super) separate: bool,
}

pub(super) fn plan(surveyed: &[Surveyed]) -> Plan {
    let places = (surveyed.iter().enumerate())
        .map(|(place, surveyed)| (surveyed.item, place))
        .collect::<HashMap<_, _>>();
    let live = reached(surveyed, &places);
    // By item, the items it uses directly, those it uses in any way, and the
    // items that use it.
    let mut direct = vec![Vec::new(); surveyed.len()];
    let mut used = vec![Vec::new(); surveyed.len()];
    let mut users = vec![Vec::new(); surveyed.len()];
    for (user, item) in surveyed.iter().enumerate().filter(|(user, _)| live[*user]) {
        for (named, usage) in &item.uses {
            let named = places[named];
            if *usage != Use::ThroughData {
                direct[user].push(named);
            }
            used[user].push(named);
            if named != user {
                users[named].push((user, *usage));
            }
        }
    }
    let sizes = (surveyed.iter())
        .map(|item| item.instructions)
        .collect::<Vec<_>>();
    let only_user = |accept: fn(Use) -> bool| {
        (users.iter().enumerate())
            .map(|(item, users)| match users[..] {
                [(user, usage)] if accept(usage) && !used[item].contains(&item) => Some(user),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let called_once = only_user(|usage| usage == Use::Call);
    let separate = inlining::separate(sizes.clone(), &called_once, inlining::MERGED_INSTRUCTIONS);
    // LLVM takes in a function with several calls only when it is small. It
    // stays with its only user for what the calls have in common, as long as
    // the unit does not grow too large.
    let apart = inlining::separate(sizes, &only_user(|_| true), GATHERED_INSTRUCTIONS);
    // The process entry holds the length of the source, which every edit
    // changes. It stays alone, so nothing else changes with it.
    let entry = places[&Item::ProcessMain];
    let mut groups = Groups::new(surveyed.len());
    let components = crate::graph::components(&direct);
    let mut first = HashMap::<usize, usize>::default();
    for (item, component) in components.iter().enumerate() {
        match first.get(component) {
            Some(first) => groups.join(*first, item),
            None => drop(first.insert(*component, item)),
        }
    }
    for (item, users) in users.iter().enumerate() {
        if let [(user, _)] = users[..] {
            if user != entry && !separate[item] && !apart[item] {
                groups.join(user, item);
            }
        }
    }
    order(surveyed, &live, &used, &users, &separate, groups)
}

/// Whether running the program can reach each item.
fn reached(surveyed: &[Surveyed], places: &HashMap<Item, usize>) -> Vec<bool> {
    let mut live = vec![false; surveyed.len()];
    let mut waiting = vec![places[&Item::ProcessMain]];
    while let Some(item) = waiting.pop() {
        if !std::mem::replace(&mut live[item], true) {
            waiting.extend((surveyed[item].uses.iter()).map(|(named, _)| places[named]));
        }
    }
    live
}

/// Puts the groups in order, callees first, and describes each as a unit.
fn order(
    surveyed: &[Surveyed],
    live: &[bool],
    used: &[Vec<usize>],
    users: &[Vec<(usize, Use)>],
    separate: &[bool],
    mut groups: Groups,
) -> Plan {
    // Groups are numbered by their first item.
    let group_of = (0..surveyed.len())
        .map(|item| groups.of(item))
        .collect::<Vec<_>>();
    let mut members = vec![Vec::new(); surveyed.len()];
    for (item, group) in group_of.iter().enumerate().filter(|(item, _)| live[*item]) {
        members[*group].push(item);
    }
    let needs = (members.iter().enumerate())
        .map(|(group, members)| {
            let mut needs = (members.iter().flat_map(|item| &used[*item]))
                .map(|item| group_of[*item])
                .filter(|other| *other != group)
                .collect::<Vec<_>>();
            needs.sort_unstable();
            needs.dedup();
            needs
        })
        .collect::<Vec<_>>();
    let mut ordered = Vec::new();
    let mut visited = vec![false; surveyed.len()];
    for root in (0..surveyed.len()).filter(|group| !members[*group].is_empty()) {
        let mut waiting = vec![(root, false)];
        while let Some((group, done)) = waiting.pop() {
            if done {
                ordered.push(group);
            } else if !std::mem::replace(&mut visited[group], true) {
                waiting.push((group, true));
                waiting.extend(needs[group].iter().rev().map(|need| (*need, false)));
            }
        }
    }
    let mut unit_of = vec![0; surveyed.len()];
    for (unit, group) in ordered.iter().enumerate() {
        unit_of[*group] = unit;
    }
    let mut data_owners = HashMap::<Data, Option<usize>>::default();
    let mut data = Vec::new();
    for (item, group) in group_of.iter().enumerate().filter(|(item, _)| live[*item]) {
        for named in &surveyed[item].data {
            data_owners
                .entry(*named)
                .and_modify(|owner| {
                    if *owner != Some(*group) {
                        *owner = None;
                    }
                })
                .or_insert_with(|| {
                    data.push(*named);
                    // What describes the source changes with every edit.
                    (!named.describes_source()).then_some(*group)
                });
        }
    }
    let mut units = ordered
        .iter()
        .enumerate()
        .map(|(unit, group)| Unit {
            members: members[*group]
                .iter()
                .map(|item| Member {
                    item: surveyed[*item].item,
                    place: *item,
                    shared: (users[*item].iter()).any(|(user, _)| group_of[*user] != *group),
                    called: (users[*item].iter())
                        .all(|(_, usage)| matches!(usage, Use::Call | Use::Calls)),
                    separate: separate[*item],
                })
                .collect(),
            own_data: HashSet::default(),
            dependencies: (needs[*group].iter())
                .map(|need| unit_of[*need])
                .filter(|need| *need < unit)
                .collect(),
        })
        .collect::<Vec<_>>();
    for unit in &mut units {
        unit.dependencies.sort_unstable();
    }
    let mut shared_data = Vec::new();
    for data in data {
        match data_owners[&data] {
            Some(group) => drop(units[unit_of[group]].own_data.insert(data)),
            None => shared_data.push(data),
        }
    }
    let owners = (surveyed.iter().enumerate())
        .filter(|(item, _)| live[*item])
        .map(|(item, surveyed)| (surveyed.symbol.clone(), unit_of[group_of[item]]))
        .collect();
    Plan {
        units,
        shared_data,
        owners,
    }
}

/// Sets of items, each known by its first.
struct Groups(Vec<usize>);

impl Groups {
    fn new(count: usize) -> Self {
        Self((0..count).collect())
    }

    fn of(&mut self, mut item: usize) -> usize {
        while self.0[item] != item {
            self.0[item] = self.0[self.0[item]];
            item = self.0[item];
        }
        item
    }

    fn join(&mut self, one: usize, other: usize) {
        let (one, other) = (self.of(one), self.of(other));
        self.0[one.max(other)] = one.min(other);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::FunctionId;
    use crate::saved_results::Home;

    fn function(id: usize) -> Item {
        Item::Function(FunctionId(id))
    }

    /// Function 0 is the program's `main`. Each function has a size and what
    /// it uses.
    fn program(functions: &[(usize, &[(usize, Use)])]) -> Vec<Surveyed> {
        let entry = [(function(0), Use::Calls)];
        let items = (functions.iter().enumerate()).map(|(id, (size, uses))| {
            let uses = uses.iter().map(|(id, usage)| (function(*id), *usage));
            (function(id), *size, uses.collect())
        });
        items
            .chain([(Item::ProcessMain, 10, entry.to_vec())])
            .map(|(item, instructions, uses)| Surveyed {
                item,
                symbol: format!("{item:?}"),
                instructions,
                uses,
                data: Vec::new(),
                active_sites: None,
                key: None,
                home: Home::Project,
            })
            .collect()
    }

    fn units(plan: &Plan) -> Vec<Vec<usize>> {
        (plan.units.iter())
            .map(|unit| {
                (unit.members.iter())
                    .filter_map(|member| match member.item {
                        Item::Function(id) => Some(id.0),
                        _ => None,
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_function_stays_with_its_only_user() {
        let program = program(&[
            (10, &[(1, Use::Call), (3, Use::Call)]),
            (10, &[(2, Use::Call), (3, Use::Calls)]),
            (10, &[]),
            (10, &[]),
            (10, &[(3, Use::Call)]),
        ]);
        let plan = plan(&program);
        // Function 4 is never reached. The process entry is a unit of its own.
        assert_eq!(units(&plan), [vec![3], vec![0, 1, 2], vec![]]);
        let shared = |unit: usize| (plan.units[unit].members.iter()).map(|member| member.shared);
        assert!(shared(0).eq([true]));
        assert!(shared(1).eq([true, false, false]));
        assert_eq!(plan.units[1].dependencies, [0]);
    }

    #[test]
    fn a_cycle_of_calls_is_one_unit_and_a_cycle_through_data_is_cut() {
        let cycle = program(&[
            (10, &[(1, Use::Call), (2, Use::Call)]),
            (10, &[(2, Use::Call)]),
            (10, &[(1, Use::Calls)]),
        ]);
        assert_eq!(units(&plan(&cycle)), [vec![1, 2], vec![0], vec![]]);
        let through_data = program(&[
            (10, &[(1, Use::Call), (2, Use::Call)]),
            (10, &[(2, Use::Call)]),
            (10, &[(1, Use::ThroughData)]),
        ]);
        let plan = plan(&through_data);
        assert_eq!(units(&plan), [vec![2], vec![1], vec![0], vec![]]);
        for (index, unit) in plan.units.iter().enumerate() {
            assert!(unit.dependencies.iter().all(|earlier| *earlier < index));
        }
    }

    #[test]
    fn a_function_does_not_gather_everything_that_only_it_uses() {
        let mut functions = vec![(600, &[][..]); 21];
        let uses = (1..21).map(|id| (id, Use::Calls)).collect::<Vec<_>>();
        functions[0] = (10, &uses);
        let plan = plan(&program(&functions));
        assert!(plan.units.len() > 14, "{}", plan.units.len());
        // LLVM still decides what `main` takes in.
        let members = (plan.units.iter()).flat_map(|unit| &unit.members);
        assert!(members.into_iter().all(|member| !member.separate));
    }

    #[test]
    fn large_functions_with_one_caller_are_separate_units() {
        let program = program(&[
            (10, &[(1, Use::Call), (2, Use::Call)]),
            (1_500, &[]),
            (1_600, &[]),
        ]);
        let plan = plan(&program);
        assert_eq!(units(&plan), [vec![2], vec![0, 1], vec![]]);
        assert!(plan.units[0].members[0].separate);
    }
}

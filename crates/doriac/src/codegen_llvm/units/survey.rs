//! Finds what each part of a program names, by lowering it once.

use inkwell::context::Context;
use inkwell::module::Linkage;
use inkwell::values::AsValueRef;

use super::super::declarations::{Data, Declarations, Item, Source};
use super::super::machine_code::{for_each_user, instruction_count, User};
use super::super::{backend_failure, c_entry, empty_module, mir};
use super::names::Names;
use super::unchanged::Unchanged;
use super::Target;
use crate::backend::BackendError;
use crate::collections::{HashMap, HashSet};
use crate::saved_results::key::Key;
use crate::saved_results::Home;

/// How an item uses another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum Use {
    /// One call and nothing else.
    Call,
    /// Several calls and nothing else.
    Calls,
    /// Its address, and maybe calls.
    Address,
    /// Only through constant data that it names.
    ThroughData,
}

#[derive(Debug, PartialEq)]
pub(super) struct Surveyed {
    pub(super) item: Item,
    pub(super) symbol: String,
    /// The size of its code before optimization.
    pub(super) instructions: usize,
    pub(super) uses: Vec<(Item, Use)>,
    /// The data it names, directly or through other data.
    pub(super) data: Vec<Data>,
    /// The sites its callable record lists.
    pub(super) active_sites: Option<Vec<u64>>,
    /// The key of what it brings to a unit, if it has one.
    pub(super) key: Option<Key>,
    /// Where a result belongs that is made from it.
    pub(super) home: Home,
}

/// The items lowered in one module. Smaller batches repeat more declarations,
/// and larger ones leave cores waiting for the last batch.
const BATCH: usize = 32;

/// Surveys every function of the program, its entry points, and what they
/// need besides. The order depends on the program alone.
pub(super) fn survey(
    source: Source<'_>,
    target: Target<'_>,
    names: &Names,
    unchanged: Option<&Unchanged<'_>>,
) -> Result<Vec<Surveyed>, BackendError> {
    let program = source.program;
    let mut items = (program.functions.iter())
        .map(|function| Item::Function(function.id))
        .chain((c_entry::functions(program, None).into_iter()).map(Item::CEntry))
        .chain([Item::ProcessMain])
        .collect::<Vec<_>>();
    let mut known = items.iter().copied().collect::<HashSet<_>>();
    let mut surveyed = Vec::<Surveyed>::with_capacity(items.len());
    while !items.is_empty() {
        let batches = items.chunks(BATCH).collect::<Vec<_>>();
        let found = crate::parallel::map_each(batches.len(), |batch| {
            find_or_survey(source, target, names, unchanged, batches[batch])
        });
        let first = surveyed.len();
        for batch in found {
            surveyed.extend(batch?);
        }
        items = (surveyed[first..].iter())
            .flat_map(|item| &item.uses)
            .map(|(item, _)| *item)
            .filter(|item| known.insert(*item))
            .collect();
    }
    Ok(surveyed)
}

/// Surveys `items`, except those that `unchanged` knows.
fn find_or_survey(
    source: Source<'_>,
    target: Target<'_>,
    names: &Names,
    unchanged: Option<&Unchanged<'_>>,
    items: &[Item],
) -> Result<Vec<Surveyed>, BackendError> {
    let Some(unchanged) = unchanged else {
        return survey_batch(source, target, names, items);
    };
    let keys = (items.iter())
        .map(|item| unchanged.key(*item))
        .collect::<Vec<_>>();
    let found = (items.iter().zip(&keys))
        .map(|(item, key)| unchanged.find(*item, key.as_ref()?))
        .collect::<Vec<_>>();
    if cfg!(debug_assertions) && !items.is_empty() {
        let surveyed = survey_batch(source, target, names, items)?;
        for (found, surveyed) in found.iter().zip(&surveyed) {
            if let Some(found) = found {
                assert_eq!(found, surveyed, "a saved survey does not fit");
            }
        }
    }
    let missing = (items.iter().zip(&found))
        .filter_map(|(item, found)| found.is_none().then_some(*item))
        .collect::<Vec<_>>();
    let mut surveyed = match missing.is_empty() {
        true => Vec::new(),
        false => survey_batch(source, target, names, &missing)?,
    }
    .into_iter();
    (found.into_iter().zip(&keys))
        .map(|(found, key)| {
            let mut item = match found {
                Some(found) => found,
                None => {
                    let item = surveyed.next();
                    let item = item.ok_or_else(|| backend_failure("an item was not surveyed"))?;
                    if let Some(key) = key {
                        unchanged.save(&item, key);
                    }
                    item
                }
            };
            if let Some((code, mentions)) = key {
                item.key = Some(unchanged.key_in_unit(&item, *code));
                item.home = unchanged.home(mentions);
            }
            Ok(item)
        })
        .collect()
}

fn survey_batch(
    source: Source<'_>,
    target: Target<'_>,
    names: &Names,
    items: &[Item],
) -> Result<Vec<Surveyed>, BackendError> {
    let machine = target()?;
    let context = Context::create();
    let module = empty_module(&context, &machine, None);
    let target_data = machine.get_target_data();
    let declarations = Declarations::new(&context, &module, &target_data, source, false);
    let mut owners = HashMap::<usize, usize>::default();
    let mut places = HashMap::<mir::FunctionId, usize>::default();
    let mut surveyed = Vec::with_capacity(items.len());
    for (place, item) in items.iter().enumerate() {
        declarations.define(*item)?;
        let function = declarations.item(*item)?;
        owners.insert(function.as_value_ref() as usize, place);
        if let Item::Function(id) = item {
            places.insert(*id, place);
        }
        surveyed.push(Surveyed {
            item: *item,
            symbol: String::new(),
            instructions: instruction_count(function),
            uses: Vec::new(),
            data: Vec::new(),
            active_sites: None,
            key: None,
            home: Home::Project,
        });
    }
    names.apply(&declarations, &module);
    for (place, item) in items.iter().enumerate() {
        let function = declarations.item(*item)?;
        surveyed[place].symbol = function.get_name().to_string_lossy().into_owned();
    }
    for (_, function) in declarations.items() {
        if function.count_basic_blocks() == 0 {
            function.set_linkage(Linkage::External);
        }
    }
    module
        .verify()
        .map_err(|error| backend_failure(format!("LLVM verification failed: {error}")))?;
    for (function, body) in declarations.nested() {
        owners.insert(body.as_value_ref() as usize, places[&function]);
        surveyed[places[&function]].instructions += instruction_count(body);
    }
    for (function, sites) in declarations.active_sites() {
        surveyed[places[&function]].active_sites = Some(sites);
    }
    // In the order of their symbols, which does not depend on the batch.
    let mut named = declarations.items();
    named.sort_by_cached_key(|(_, function)| function.get_name().to_owned());
    for (item, function) in named {
        for (user, usage) in users(function.as_value_ref(), &owners) {
            surveyed[user].uses.push((item, usage));
        }
    }
    let mut data = declarations.data();
    data.sort_by_cached_key(|(_, global)| global.get_name().to_owned());
    for (data, global) in data {
        for (user, _) in users(global.as_value_ref(), &owners) {
            surveyed[user].data.push(data);
        }
    }
    Ok(surveyed)
}

/// The items whose code leads to `value`, and how. `owners` holds the item
/// that each function belongs to.
fn users(
    value: inkwell::llvm_sys::prelude::LLVMValueRef,
    owners: &HashMap<usize, usize>,
) -> HashMap<usize, Use> {
    let mut found = HashMap::<usize, Use>::default();
    let mut visited = HashSet::<usize>::default();
    let mut waiting = Vec::new();
    for_each_user(value, &mut |user| match user {
        User::Caller(function) => {
            (found.entry(owners[&function]))
                .and_modify(|usage| {
                    if *usage == Use::Call {
                        *usage = Use::Calls;
                    }
                })
                .or_insert(Use::Call);
        }
        User::Function(function) => {
            found.insert(owners[&function], Use::Address);
        }
        User::Variable(variable) => waiting.push(variable),
    });
    while let Some(variable) = waiting.pop() {
        if !visited.insert(variable) {
            continue;
        }
        for_each_user(variable as _, &mut |user| match user {
            User::Caller(function) | User::Function(function) => {
                (found.entry(owners[&function]))
                    .and_modify(|usage| {
                        if *usage != Use::ThroughData {
                            *usage = Use::Address;
                        }
                    })
                    .or_insert(Use::ThroughData);
            }
            User::Variable(next) => waiting.push(next),
        });
    }
    found
}

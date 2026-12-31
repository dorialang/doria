//! Recognizes what an edit left alone, before it is lowered.
//!
//! What LLVM works on is made from the MIR of a function, from the
//! declarations that it leads to, and from the names, facts and tables listed
//! here. A digest of all of that is the key of what an item uses, and the
//! keys of its members lead to the module of a unit. Where one is known,
//! the unit is not lowered again.
//!
//! A compiler with debug assertions lowers everything all the same, and
//! stops if what it knew differs.

use super::super::collection_access::AppendForm;
use super::super::declarations::{Data, Item, Source};
use super::super::shared_control::{self, Family};
use super::names::Names;
use super::plan::Unit;
use super::survey::{Surveyed, Use};
use crate::class_layout::ClassId;
use crate::collections::HashSet;
use crate::compiler_known_stream::StreamOperation;
use crate::mir;
use crate::native_closure_abi;
use crate::saved_results::declarations::{Declaration, Program, Table};
use crate::saved_results::key::{Key, Mentions};
use crate::saved_results::{self, SavedResults};

pub(super) struct Unchanged<'a> {
    source: Source<'a>,
    names: &'a Names,
    saved: &'a SavedResults,
    program: Program,
    /// What every item depends on besides what it leads to.
    tables: Key,
}

/// An [`Item`] by what stays the same when an edit changes the numbers of
/// functions. The key covers the numbers of everything else.
#[derive(serde::Serialize, serde::Deserialize)]
enum KnownItem {
    Function(Key),
    ClassDrop(ClassId),
    ClassContentsDrop(ClassId),
    CollectionDrop(mir::CollectionTypeId),
    ClosureDrop(mir::ClosureDescriptorId),
    Append(AppendForm),
    SharedOperation(String),
    SharedInitialize(Family),
    CEntry(Key),
    StreamCallback(mir::Type, StreamOperation),
}

#[derive(serde::Serialize, serde::Deserialize)]
enum KnownData {
    ClosureDescriptor(mir::ClosureDescriptorId),
    ClassDescriptor(ClassId),
    InterfaceVtable(mir::InterfaceVtableId),
    Static(mir::StaticId),
    /// By its place among the origins that the function names.
    ErrorOrigin(u32),
    Callable(Key),
}

/// What a [`Surveyed`] says besides which item it is about.
#[derive(serde::Serialize, serde::Deserialize)]
struct Known {
    symbol: String,
    instructions: usize,
    uses: Vec<(KnownItem, Use)>,
    data: Vec<KnownData>,
    active_sites: Option<Vec<u64>>,
}

impl<'a> Unchanged<'a> {
    pub(super) fn new(source: Source<'a>, names: &'a Names, saved: &'a SavedResults) -> Self {
        let program = source.program;
        Self {
            source,
            names,
            saved,
            // A class descriptor has a place for every class and interface.
            tables: digest(&(
                program.classes.len().div_ceil(8),
                program.interface_types.len(),
            )),
            program: Program::new(program),
        }
    }

    /// The key of the code of `item`, and what the key covers. The process
    /// entry, C entries and stream callbacks have none: they read
    /// declarations that nothing names.
    pub(super) fn key(&self, item: Item) -> Option<(Key, Mentions)> {
        let row = match item {
            Item::Function(id) => {
                let function = self.source.program.functions.get(id.0)?;
                let facts = &self.source.facts.functions[id.0];
                let stored = stored_types(self.source, function);
                let (key, mentions) = self.program.key_with(function, facts, stored);
                return Some((Key::of([self.tables, key]), mentions));
            }
            Item::ClassDrop(id) | Item::ClassContentsDrop(id) => Table::Classes.row(id.0),
            Item::CollectionDrop(id) => Table::CollectionTypes.row(id.0),
            Item::ClosureDrop(id) => Table::ClosureDescriptors.row(id.0),
            Item::Append(_) | Item::SharedOperation(_) | Item::SharedInitialize(_) => {
                let form = saved_results::digest(format!("{item:?}").as_bytes());
                return Some((Key::of([self.tables, form]), Mentions::default()));
            }
            Item::CEntry(_) | Item::StreamCallback(..) | Item::ProcessMain => return None,
        };
        let (key, mentions) = self.program.key_of_declaration(row);
        let contents = matches!(item, Item::ClassContentsDrop(_));
        let kind = Key([u64::from(contents), 1]);
        Some((Key::of([self.tables, kind, key]), mentions))
    }

    pub(super) fn find(&self, item: Item, (key, mentions): &(Key, Mentions)) -> Option<Surveyed> {
        let known = self.saved.find::<Known>(*key)?;
        let uses = (known.uses.into_iter())
            .map(|(item, usage)| Some((self.item(item)?, usage)))
            .collect::<Option<_>>()?;
        let data = (known.data.into_iter())
            .map(|data| self.data(data, mentions))
            .collect::<Option<_>>()?;
        Some(Surveyed {
            item,
            // The name of an item counts those that are called the same.
            symbol: (self.names.item(self.source.program, item)).unwrap_or(known.symbol),
            instructions: known.instructions,
            uses,
            data,
            active_sites: known.active_sites,
            key: None,
        })
    }

    pub(super) fn save(&self, surveyed: &Surveyed, (key, mentions): &(Key, Mentions)) {
        let uses = (surveyed.uses.iter())
            .map(|(item, usage)| Some((self.known_item(*item)?, *usage)))
            .collect::<Option<_>>();
        let data = (surveyed.data.iter())
            .map(|data| self.known_data(*data, mentions))
            .collect::<Option<_>>();
        if let (Some(uses), Some(data)) = (uses, data) {
            let known = Known {
                symbol: surveyed.symbol.clone(),
                instructions: surveyed.instructions,
                uses,
                data,
                active_sites: surveyed.active_sites.clone(),
            };
            self.saved.save(*key, &known);
        }
    }

    /// The key of `surveyed` in the module of a unit: that of its code, and
    /// what the declarations beside it say.
    pub(super) fn key_in_unit(&self, surveyed: &Surveyed, code: Key) -> Key {
        let program = self.source.program;
        let uses = (surveyed.uses.iter())
            .map(|(item, _)| {
                let parameters = match item {
                    Item::Function(id) => &self.source.facts.functions[id.0].parameters[..],
                    _ => &[],
                };
                (self.names.item(program, *item), parameters)
            })
            .collect::<Vec<_>>();
        let data = (surveyed.data.iter())
            .map(|data| self.names.data(*data))
            .collect::<Vec<_>>();
        Key::of([code, digest(&(&surveyed.symbol, uses, data))])
    }

    /// The key under which the module of `unit` is known, unless one of its
    /// members has none.
    pub(super) fn unit(
        &self,
        unit: &Unit,
        surveyed: &[Surveyed],
        used: bool,
        received: impl Iterator<Item = Key>,
    ) -> Option<Key> {
        let members = (unit.members.iter())
            .map(|member| surveyed[member.place].key)
            .collect::<Option<Vec<_>>>()?;
        let roles = (unit.members.iter())
            .map(|member| (member.shared, member.called, member.separate))
            .collect::<Vec<_>>();
        let mut own_data = (unit.own_data.iter())
            .map(|data| self.names.data(*data))
            .collect::<Vec<_>>();
        own_data.sort_unstable();
        let rest = digest(&(roles, own_data, used));
        Some(Key::of(
            std::iter::once(rest)
                .chain([Key([members.len() as u64, 2])])
                .chain(members)
                .chain(received),
        ))
    }

    fn known_item(&self, item: Item) -> Option<KnownItem> {
        Some(match item {
            Item::Function(id) => KnownItem::Function(self.program.identity(id)),
            Item::ClassDrop(id) => KnownItem::ClassDrop(id),
            Item::ClassContentsDrop(id) => KnownItem::ClassContentsDrop(id),
            Item::CollectionDrop(id) => KnownItem::CollectionDrop(id),
            Item::ClosureDrop(id) => KnownItem::ClosureDrop(id),
            Item::Append(form) => KnownItem::Append(form),
            Item::SharedOperation(symbol) => KnownItem::SharedOperation(symbol.to_string()),
            Item::SharedInitialize(family) => KnownItem::SharedInitialize(family),
            Item::CEntry(id) => KnownItem::CEntry(self.program.identity(id)),
            Item::StreamCallback(receiver, operation) => {
                KnownItem::StreamCallback(receiver, operation)
            }
            Item::ProcessMain => return None,
        })
    }

    fn item(&self, item: KnownItem) -> Option<Item> {
        Some(match item {
            KnownItem::Function(identity) => Item::Function(self.program.function(identity)?),
            KnownItem::ClassDrop(id) => Item::ClassDrop(id),
            KnownItem::ClassContentsDrop(id) => Item::ClassContentsDrop(id),
            KnownItem::CollectionDrop(id) => Item::CollectionDrop(id),
            KnownItem::ClosureDrop(id) => Item::ClosureDrop(id),
            KnownItem::Append(form) => Item::Append(form),
            KnownItem::SharedOperation(symbol) => {
                Item::SharedOperation(shared_control::operation(&symbol)?.0)
            }
            KnownItem::SharedInitialize(family) => Item::SharedInitialize(family),
            KnownItem::CEntry(identity) => Item::CEntry(self.program.function(identity)?),
            KnownItem::StreamCallback(receiver, operation) => {
                Item::StreamCallback(receiver, operation)
            }
        })
    }

    fn known_data(&self, data: Data, mentions: &Mentions) -> Option<KnownData> {
        Some(match data {
            Data::ClosureDescriptor(id) => KnownData::ClosureDescriptor(id),
            Data::ClassDescriptor(id) => KnownData::ClassDescriptor(id),
            Data::InterfaceVtable(id) => KnownData::InterfaceVtable(id),
            Data::Static(id) => KnownData::Static(id),
            Data::ErrorOrigin(id) => KnownData::ErrorOrigin(mentions.place_of_origin(id)?),
            Data::Callable(id) => KnownData::Callable(self.program.identity(id)),
            Data::SourcePath(_) | Data::SourceText(_) => return None,
        })
    }

    fn data(&self, data: KnownData, mentions: &Mentions) -> Option<Data> {
        Some(match data {
            KnownData::ClosureDescriptor(id) => Data::ClosureDescriptor(id),
            KnownData::ClassDescriptor(id) => Data::ClassDescriptor(id),
            KnownData::InterfaceVtable(id) => Data::InterfaceVtable(id),
            KnownData::Static(id) => Data::Static(id),
            KnownData::ErrorOrigin(place) => Data::ErrorOrigin(mentions.origin_at(place)?),
            KnownData::Callable(identity) => Data::Callable(self.program.function(identity)?),
        })
    }
}

/// The types that the places `function` reads values from may store. Its code
/// compares the place with each.
fn stored_types(source: Source<'_>, function: &mir::Function) -> Vec<Declaration> {
    let read = (function.locals.iter())
        .filter(|local| native_closure_abi::local_reads_borrow_home(function, local))
        .map(|local| local.ty)
        .filter(|ty| native_closure_abi::has_nominal_borrow_home(*ty))
        .collect::<HashSet<_>>();
    let mut rows = (read.into_iter())
        .flat_map(|ty| source.borrow_homes.projection_types(source.program, ty))
        .filter_map(|ty| match ty {
            mir::Type::Class(id) => Some(Table::Classes.row(id.0)),
            mir::Type::Scalar(mir::ScalarType::Inline(ty)) => {
                ty.nominal_class().map(|id| Table::Classes.row(id.0))
            }
            mir::Type::Interface(id) => Some(Table::InterfaceTypes.row(id.0)),
            mir::Type::Collection(id) => Some(Table::CollectionTypes.row(id.0)),
            _ => None,
        })
        .collect::<Vec<_>>();
    rows.sort_unstable();
    rows
}

fn digest(value: &impl serde::Serialize) -> Key {
    let bytes = postcard::to_allocvec(value).expect("a value in memory has an encoding");
    saved_results::digest(&bytes)
}

#[cfg(test)]
mod tests {
    use super::super::super::declarations::Declarations;
    use super::super::super::{empty_module, host_target_machine, mir_validation};
    use super::super::survey;
    use super::*;
    use crate::native_closure_abi::BorrowHomeIndex;
    use crate::saved_results::uncovered::{examples, for_each, Uncovered};

    fn source_of<'a>(
        program: &'a mir::Program,
        facts: &'a mir_validation::OptimizationFacts,
        borrow_homes: &'a BorrowHomeIndex,
    ) -> Source<'a> {
        Source {
            program,
            facts,
            borrow_homes,
            companion: None,
        }
    }

    /// Lowers every item of `program` with everything changed that its key
    /// leaves out. Other code needs another key.
    fn assert_lowers_from_what_keys_cover(program: &mir::Program) {
        let machine = host_target_machine().unwrap();
        let facts = &mir_validation::optimization_facts_with_metrics(program, None);
        let names = Names::new(program);
        let lower = |program: &mir::Program, item: Item| {
            let context = inkwell::context::Context::create();
            let module = empty_module(&context, &machine, None);
            let borrow_homes = BorrowHomeIndex::new(program);
            let data = machine.get_target_data();
            let source = source_of(program, facts, &borrow_homes);
            let declarations = Declarations::new(&context, &module, &data, source, false);
            declarations.define(item)?;
            names.apply(&declarations, &module);
            Ok::<_, crate::backend::BackendError>(module.print_to_string().to_string())
        };
        let borrow_homes = BorrowHomeIndex::new(program);
        let source = source_of(program, facts, &borrow_homes);
        let surveyed = survey::survey(source, &host_target_machine, &names, None).unwrap();
        let saved = SavedResults::open(std::path::Path::new(""), "none", b"");
        let unchanged = Unchanged::new(source, &names, &saved);
        let mut uncovered = Uncovered::new(program, |changed| {
            changed.classes.truncate(program.classes.len());
            // A class cannot be its own ancestor.
            for (changed, class) in changed.classes.iter_mut().zip(&program.classes) {
                changed.parent = class.parent;
            }
            (changed.interface_types).truncate(program.interface_types.len());
            // The key of a type says which tables it has.
            (changed.interface_vtables).truncate(program.interface_vtables.len());
            for (changed, table) in
                (changed.interface_vtables.iter_mut()).zip(&program.interface_vtables)
            {
                changed.implementing_type = table.implementing_type;
            }
        });
        for item in surveyed {
            let Some((_, mentions)) = unchanged.key(item.item) else {
                continue;
            };
            let function = match item.item {
                Item::Function(id) => Some(&program.functions[id.0]),
                _ => None,
            };
            let expected = lower(program, item.item).unwrap();
            uncovered.lower(&mentions, function, |program| {
                let actual = lower(program, item.item);
                let actual = actual.unwrap_or_else(|error| format!("{error:?}"));
                if actual == expected {
                    return;
                }
                // An interface that has another type covers that one as well.
                let borrow_homes = BorrowHomeIndex::new(program);
                let changed = source_of(program, facts, &borrow_homes);
                let other_types = function.is_some_and(|function| {
                    stored_types(changed, function) != stored_types(source, function)
                });
                let mut lines = actual.lines().zip(expected.lines());
                assert!(
                    other_types,
                    "{} depends on more than its key covers: {:#?}",
                    item.symbol,
                    lines.find(|(actual, expected)| actual != expected)
                );
            });
        }
    }

    #[test]
    fn the_examples_lower_from_what_keys_cover() {
        for_each(&examples(), assert_lowers_from_what_keys_cover);
    }
}

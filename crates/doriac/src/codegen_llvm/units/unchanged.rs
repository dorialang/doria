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
use crate::inline_value::InlineValueKind;
use crate::mir;
use crate::native_closure_abi;
use crate::saved_results::declarations::{Declaration, Program, Table};
use crate::saved_results::key::{Key, Mentions};
use crate::saved_results::{self, Home, SavedResults};

pub(super) struct Unchanged<'a> {
    source: Source<'a>,
    names: &'a Names,
    saved: &'a SavedResults,
    program: Program<'a>,
}

/// An [`Item`] by what stays the same when the numbers of declarations change.
#[derive(serde::Serialize, serde::Deserialize)]
enum KnownItem {
    Function(Key),
    ClassDrop(Key),
    ClassContentsDrop(Key),
    CollectionDrop(Key),
    ClosureDrop(Key),
    Append(AppendForm),
    SharedOperation(String),
    SharedInitialize(Family),
    IoError,
    CEntry(Key),
    StreamCallback(KnownReceiver, StreamOperation),
}

#[derive(serde::Serialize, serde::Deserialize)]
enum KnownReceiver {
    Class(Key),
    Interface(Key),
    /// A value of a compiler-known class, by the name of the class.
    Inline(String, Key),
}

#[derive(serde::Serialize, serde::Deserialize)]
enum KnownData {
    ClosureDescriptor(Key),
    ClassDescriptor(Key),
    InterfaceVtable(Key),
    Static(Key),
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
        Self {
            source,
            names,
            saved,
            program: Program::new(
                source.program,
                &source.types.identities,
                saved.homes(source.program),
            ),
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
                return Some((key, mentions));
            }
            Item::ClassDrop(id) | Item::ClassContentsDrop(id) => Table::Classes.row(id.0),
            Item::CollectionDrop(id) => Table::CollectionTypes.row(id.0),
            Item::ClosureDrop(id) => Table::ClosureDescriptors.row(id.0),
            Item::Append(_) | Item::SharedOperation(_) | Item::SharedInitialize(_) => {
                let form = saved_results::digest(format!("{item:?}").as_bytes());
                return Some((form, Mentions::default()));
            }
            Item::IoError => {
                let form = saved_results::digest(format!("{item:?}").as_bytes());
                let (key, mentions) = self.program.key_of_standard_errors();
                return Some((Key::of([form, key]), mentions));
            }
            Item::CEntry(_) | Item::StreamCallback(..) | Item::ProcessMain => return None,
        };
        let (key, mentions) = self.program.key_of_declaration(row);
        let contents = matches!(item, Item::ClassContentsDrop(_));
        let kind = Key([u64::from(contents), 1]);
        Some((Key::of([kind, key]), mentions))
    }

    pub(super) fn home(&self, mentions: &Mentions) -> Home {
        self.program.home(mentions)
    }

    pub(super) fn find(&self, item: Item, (key, mentions): &(Key, Mentions)) -> Option<Surveyed> {
        let known = (self.saved).find::<Known>(self.home(mentions), *key)?;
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
            home: Home::Project,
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
            self.saved.save(self.home(mentions), *key, &known);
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

    fn key_of(&self, table: Table, row: usize) -> Key {
        self.source.types.identities.of(table, row)
    }

    fn class(&self, key: Key) -> Option<ClassId> {
        self.program.row(Table::Classes, key).map(ClassId)
    }

    fn known_receiver(&self, receiver: mir::Type) -> Option<KnownReceiver> {
        Some(match receiver {
            mir::Type::Class(id) => KnownReceiver::Class(self.key_of(Table::Classes, id.0)),
            mir::Type::Interface(id) => {
                KnownReceiver::Interface(self.key_of(Table::InterfaceTypes, id.0))
            }
            mir::Type::Scalar(mir::ScalarType::Inline(ty)) => KnownReceiver::Inline(
                ty.name().to_string(),
                self.key_of(Table::Classes, ty.nominal_class()?.0),
            ),
            _ => return None,
        })
    }

    fn receiver(&self, receiver: KnownReceiver) -> Option<mir::Type> {
        Some(match receiver {
            KnownReceiver::Class(key) => mir::Type::Class(self.class(key)?),
            KnownReceiver::Interface(key) => {
                let row = self.program.row(Table::InterfaceTypes, key)?;
                mir::Type::Interface(mir::InterfaceTypeId(row))
            }
            KnownReceiver::Inline(name, key) => {
                let ty = InlineValueKind::for_name(&name)?.specialize(self.class(key)?);
                mir::Type::Scalar(mir::ScalarType::Inline(ty))
            }
        })
    }

    fn known_item(&self, item: Item) -> Option<KnownItem> {
        Some(match item {
            Item::Function(id) => KnownItem::Function(self.program.identity(id)),
            Item::ClassDrop(id) => KnownItem::ClassDrop(self.key_of(Table::Classes, id.0)),
            Item::ClassContentsDrop(id) => {
                KnownItem::ClassContentsDrop(self.key_of(Table::Classes, id.0))
            }
            Item::CollectionDrop(id) => {
                KnownItem::CollectionDrop(self.key_of(Table::CollectionTypes, id.0))
            }
            Item::ClosureDrop(id) => {
                KnownItem::ClosureDrop(self.key_of(Table::ClosureDescriptors, id.0))
            }
            Item::Append(form) => KnownItem::Append(form),
            Item::SharedOperation(symbol) => KnownItem::SharedOperation(symbol.to_string()),
            Item::SharedInitialize(family) => KnownItem::SharedInitialize(family),
            Item::IoError => KnownItem::IoError,
            Item::CEntry(id) => KnownItem::CEntry(self.program.identity(id)),
            Item::StreamCallback(receiver, operation) => {
                KnownItem::StreamCallback(self.known_receiver(receiver)?, operation)
            }
            Item::ProcessMain => return None,
        })
    }

    fn item(&self, item: KnownItem) -> Option<Item> {
        Some(match item {
            KnownItem::Function(identity) => Item::Function(self.program.function(identity)?),
            KnownItem::ClassDrop(key) => Item::ClassDrop(self.class(key)?),
            KnownItem::ClassContentsDrop(key) => Item::ClassContentsDrop(self.class(key)?),
            KnownItem::CollectionDrop(key) => {
                let row = self.program.row(Table::CollectionTypes, key)?;
                Item::CollectionDrop(mir::CollectionTypeId(row))
            }
            KnownItem::ClosureDrop(key) => {
                let row = self.program.row(Table::ClosureDescriptors, key)?;
                Item::ClosureDrop(mir::ClosureDescriptorId(row))
            }
            KnownItem::Append(form) => Item::Append(form),
            KnownItem::SharedOperation(symbol) => {
                Item::SharedOperation(shared_control::operation(&symbol)?.0)
            }
            KnownItem::SharedInitialize(family) => Item::SharedInitialize(family),
            KnownItem::IoError => Item::IoError,
            KnownItem::CEntry(identity) => Item::CEntry(self.program.function(identity)?),
            KnownItem::StreamCallback(receiver, operation) => {
                Item::StreamCallback(self.receiver(receiver)?, operation)
            }
        })
    }

    fn known_data(&self, data: Data, mentions: &Mentions) -> Option<KnownData> {
        Some(match data {
            Data::ClosureDescriptor(id) => {
                KnownData::ClosureDescriptor(self.key_of(Table::ClosureDescriptors, id.0))
            }
            Data::ClassDescriptor(id) => {
                KnownData::ClassDescriptor(self.key_of(Table::Classes, id.0))
            }
            Data::InterfaceVtable(id) => {
                KnownData::InterfaceVtable(self.key_of(Table::InterfaceVtables, id.0))
            }
            Data::Static(id) => KnownData::Static(self.key_of(Table::Statics, id.0)),
            Data::ErrorOrigin(id) => KnownData::ErrorOrigin(mentions.place_of_origin(id)?),
            Data::Callable(id) => KnownData::Callable(self.program.identity(id)),
            Data::SourcePath(_) | Data::SourceText(_) => return None,
        })
    }

    fn data(&self, data: KnownData, mentions: &Mentions) -> Option<Data> {
        Some(match data {
            KnownData::ClosureDescriptor(key) => {
                let row = self.program.row(Table::ClosureDescriptors, key)?;
                Data::ClosureDescriptor(mir::ClosureDescriptorId(row))
            }
            KnownData::ClassDescriptor(key) => Data::ClassDescriptor(self.class(key)?),
            KnownData::InterfaceVtable(key) => {
                let row = self.program.row(Table::InterfaceVtables, key)?;
                Data::InterfaceVtable(mir::InterfaceVtableId(row))
            }
            KnownData::Static(key) => {
                Data::Static(mir::StaticId(self.program.row(Table::Statics, key)?))
            }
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
        .flat_map(|ty| source.types.projection_types(source.program, ty))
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
    use crate::native_types::NativeTypes;
    use crate::saved_results::identity::Identities;
    use crate::saved_results::uncovered::{examples, for_each, Uncovered};

    fn source_of<'a>(
        program: &'a mir::Program,
        facts: &'a mir_validation::OptimizationFacts,
        types: &'a NativeTypes,
    ) -> Source<'a> {
        Source {
            program,
            facts,
            types,
            companion: None,
        }
    }

    /// Lowers every item of `program` with everything changed that its key
    /// leaves out. Other code needs another key.
    fn assert_lowers_from_what_keys_cover(program: &mir::Program) {
        let machine = host_target_machine().unwrap();
        let facts = &mir_validation::optimization_facts_with_metrics(program, None);
        let names = Names::new(program);
        let lower = |program: &mir::Program, identities: Identities, item: Item| {
            let context = inkwell::context::Context::create();
            let module = empty_module(&context, &machine, None);
            let types = NativeTypes::with_identities(program, identities);
            let data = machine.get_target_data();
            let source = source_of(program, facts, &types);
            let declarations = Declarations::new(&context, &module, &data, source, false);
            declarations.define(item)?;
            names.apply(&declarations, &module);
            Ok::<_, crate::backend::BackendError>(module.print_to_string().to_string())
        };
        let types = NativeTypes::new(program);
        let source = source_of(program, facts, &types);
        let surveyed = survey::survey(source, &host_target_machine, &names, None).unwrap();
        let saved = SavedResults::open(&saved_results::folder("".into()), "none", b"");
        let unchanged = Unchanged::new(source, &names, &saved);
        let mut uncovered = Uncovered::new(program, &types.identities, |changed| {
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
            let expected = lower(program, types.identities.clone(), item.item).unwrap();
            uncovered.lower(&mentions, function, |program, identities| {
                let actual = lower(program, identities.clone(), item.item);
                let actual = actual.unwrap_or_else(|error| format!("{error:?}"));
                if actual == expected {
                    return;
                }
                // An interface that has another type covers that one as well.
                let types = NativeTypes::with_identities(program, identities);
                let changed = source_of(program, facts, &types);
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

//! Digests of what the functions of a program may read besides themselves.
//!
//! Compiling a function reads the headers of the functions it names, the
//! table rows it names, and what those name in turn. So each header and each
//! row has a digest of its own content and of everything it leads to. A
//! function's key holds the digests of what the function names, and stays the
//! same when a declaration that it cannot reach is added, changed or removed.
//!
//! Some code reads rows that nothing names. [`Program::key`] and the rows
//! below name them on its behalf:
//!
//! - a class or collection leads to its interface tables, which are found by
//!   searching for the type;
//! - reading or dropping a `mixed` value compares it with every enum, so it
//!   takes the digest of the whole table;
//! - writing a class, interface or collection back to a caller's place
//!   compares the place with every type it may be stored as, so it takes the
//!   digests of all classes and all interface tables;
//! - an operation that raises an `Error` of the standard library finds the
//!   class by its name, so it takes the digests of all those classes.

use serde::Serialize;

use super::identity::Identities;
use super::key::{Digester, Key, Mentions};
use super::{Home, Homes};
use crate::collections::{HashMap, HashSet};
use crate::graph;
use crate::mir;
use crate::native_closure_abi::NativeCallableSignaturePlan;

/// The functions of a program and its tables. A function's row is its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Table {
    Functions,
    Classes,
    Enums,
    CollectionTypes,
    InterfaceTypes,
    InterfaceVtables,
    Statics,
    Constants,
    ErrorDescriptors,
    FunctionTypes,
    ClosureDescriptors,
    ClosureEnvironmentLayouts,
    ForeignAggregates,
    PointerTypes,
}

pub(super) const TABLES: usize = Table::PointerTypes as usize + 1;

impl Table {
    pub(super) const ALL: [Self; TABLES] = [
        Self::Functions,
        Self::Classes,
        Self::Enums,
        Self::CollectionTypes,
        Self::InterfaceTypes,
        Self::InterfaceVtables,
        Self::Statics,
        Self::Constants,
        Self::ErrorDescriptors,
        Self::FunctionTypes,
        Self::ClosureDescriptors,
        Self::ClosureEnvironmentLayouts,
        Self::ForeignAggregates,
        Self::PointerTypes,
    ];

    pub(super) fn length(self, program: &mir::Program) -> usize {
        match self {
            Self::Functions => program.functions.len(),
            Self::Classes => program.classes.len(),
            Self::Enums => program.enums.len(),
            Self::CollectionTypes => program.collection_types.len(),
            Self::InterfaceTypes => program.interface_types.len(),
            Self::InterfaceVtables => program.interface_vtables.len(),
            Self::Statics => program.statics.len(),
            Self::Constants => program.constants.len(),
            Self::ErrorDescriptors => program.error_descriptors.len(),
            Self::FunctionTypes => program.function_types.len(),
            Self::ClosureDescriptors => program.closure_descriptors.len(),
            Self::ClosureEnvironmentLayouts => program.closure_environment_layouts.len(),
            Self::ForeignAggregates => program.foreign_aggregates.len(),
            Self::PointerTypes => program.pointer_types.len(),
        }
    }

    /// The table whose rows a number of the type `id` counts.
    pub(super) fn numbered_by(id: &str) -> Option<Self> {
        Some(match id {
            "FunctionId" => Self::Functions,
            "ClassId" => Self::Classes,
            "EnumId" => Self::Enums,
            "CollectionTypeId" => Self::CollectionTypes,
            "InterfaceTypeId" => Self::InterfaceTypes,
            "InterfaceVtableId" => Self::InterfaceVtables,
            "StaticId" => Self::Statics,
            "ConstantId" => Self::Constants,
            "ErrorDescriptorId" => Self::ErrorDescriptors,
            "FunctionTypeId" => Self::FunctionTypes,
            "ClosureDescriptorId" => Self::ClosureDescriptors,
            "ClosureEnvironmentLayoutId" => Self::ClosureEnvironmentLayouts,
            "ForeignAggregateId" => Self::ForeignAggregates,
            "PointerTypeId" => Self::PointerTypes,
            _ => return None,
        })
    }

    pub(crate) const fn row(self, number: usize) -> Declaration {
        Declaration {
            table: self,
            row: Some(number),
        }
    }

    /// The table with all its rows, for what depends on every one.
    pub(crate) const fn whole(self) -> Declaration {
        Declaration {
            table: self,
            row: None,
        }
    }
}

/// A row of a table, or the whole table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Declaration {
    pub(super) table: Table,
    pub(super) row: Option<usize>,
}

pub(crate) struct Program<'a> {
    identities: &'a Identities,
    /// The row that has an identity.
    rows: [HashMap<Key, usize>; TABLES],
    /// Where each table starts among the declarations, and where the last one
    /// ends. The whole table follows its rows.
    starts: [usize; TABLES + 1],
    leads_to: Vec<Vec<usize>>,
    /// The digest of each declaration and everything it leads to.
    digests: Vec<Key>,
    /// Where what is made from each declaration, and so from everything it
    /// leads to, belongs.
    homes: Vec<Home>,
    sources: Homes,
    /// The classes that compiled code finds by their names.
    standard_errors: Vec<Declaration>,
}

impl<'a> Program<'a> {
    pub(crate) fn new(program: &mir::Program, identities: &'a Identities, sources: Homes) -> Self {
        let own = own_digests(program, identities);
        let mut starts = [0; TABLES + 1];
        for (table, rows) in own.iter().enumerate() {
            starts[table + 1] = starts[table] + rows.len() + 1;
        }
        let mut leads_to = Vec::with_capacity(starts[TABLES]);
        let mut contents = Vec::with_capacity(starts[TABLES]);
        let mut homes = Vec::with_capacity(starts[TABLES]);
        for (table, rows) in own.into_iter().enumerate() {
            let whole = starts[table]..starts[table] + rows.len();
            for (content, mentions) in rows {
                let declarations = mentions.declarations.items().iter();
                leads_to.push(declarations.map(|item| place(&starts, *item)).collect());
                contents.push(content);
                homes.push(sources.of(mentions.sources()));
            }
            leads_to.push(whole.collect());
            contents.push(Key([table as u64, 0]));
            homes.push(Home::default());
        }
        let components = graph::components(&leads_to);
        Self {
            rows: Table::ALL.map(|table| {
                let rows = identities.rows(table).iter().enumerate();
                rows.map(|(row, identity)| (*identity, row)).collect()
            }),
            identities,
            starts,
            digests: digests(&contents, &leads_to, &components),
            homes: joined(homes, &leads_to, &components),
            sources,
            leads_to,
            standard_errors: (program.classes.iter())
                .filter(|class| {
                    class.error_descriptor.is_some() && class.source_span.source.is_compiler_owned()
                })
                .map(|class| Table::Classes.row(class.id.0))
                .collect(),
        }
    }

    /// The digest of `declaration` and of everything it leads to.
    pub(crate) fn digest(&self, declaration: Declaration) -> Key {
        self.digests[place(&self.starts, declaration)]
    }

    /// What `id` stands for in a digest, whatever its number is.
    pub(crate) fn identity(&self, id: mir::FunctionId) -> Key {
        self.identities.of(Table::Functions, id.0)
    }

    pub(crate) fn function(&self, identity: Key) -> Option<mir::FunctionId> {
        self.row(Table::Functions, identity).map(mir::FunctionId)
    }

    /// The row of `table` that has this identity.
    pub(crate) fn row(&self, table: Table, identity: Key) -> Option<usize> {
        self.rows[table as usize].get(&identity).copied()
    }

    #[cfg(test)]
    pub(super) fn identities(&self) -> &'a Identities {
        self.identities
    }

    /// The key of `function` as `facts` let it be compiled, and what the key
    /// covers.
    pub(crate) fn key(&self, function: &mir::Function, facts: &impl Serialize) -> (Key, Mentions) {
        self.key_with(function, facts, [])
    }

    /// The key of `function` for a backend whose code also reads `rows`.
    pub(crate) fn key_with(
        &self,
        function: &mir::Function,
        facts: &impl Serialize,
        rows: impl IntoIterator<Item = Declaration>,
    ) -> (Key, Mentions) {
        let base = (function.source_span.source.0, function.source_span.start);
        let mut digester = Digester::new(Some(self.identities), Some(base));
        digester.value(&function.id);
        digester.value(function);
        digester.value(facts);
        if raises_standard_errors(function) {
            for error in &self.standard_errors {
                digester.mentions.declarations.add(*error);
            }
        }
        if writes_nominal_place(function) {
            for table in [Table::Classes, Table::InterfaceVtables] {
                digester.mentions.declarations.add(table.whole());
            }
        }
        for row in rows {
            digester.mentions.declarations.add(row);
        }
        let (own, mentions) = digester.finish();
        let named = mentions.declarations.items().iter();
        let key = Key::of(std::iter::once(own).chain(named.map(|item| self.digest(*item))));
        (key, mentions)
    }

    /// The key of what is made from `declaration` alone.
    pub(crate) fn key_of_declaration(&self, declaration: Declaration) -> (Key, Mentions) {
        let mut mentions = Mentions::default();
        mentions.declarations.add(declaration);
        (self.digest(declaration), mentions)
    }

    /// Where a result belongs whose key has these `mentions`.
    pub(crate) fn home(&self, mentions: &Mentions) -> Home {
        let named = mentions.declarations.items().iter();
        named
            .map(|declaration| self.homes[place(&self.starts, *declaration)])
            .fold(self.sources.of(mentions.sources()), Home::max)
    }

    /// The key of what is made from the standard library's Error classes.
    pub(crate) fn key_of_standard_errors(&self) -> (Key, Mentions) {
        let mut mentions = Mentions::default();
        for error in &self.standard_errors {
            mentions.declarations.add(*error);
        }
        let errors = self.standard_errors.iter();
        (Key::of(errors.map(|error| self.digest(*error))), mentions)
    }

    /// The places of the declarations that `mentions` leads to.
    fn reached(&self, mentions: &Mentions) -> Vec<bool> {
        let mut reached = vec![false; self.digests.len()];
        let named = mentions.declarations.items().iter();
        let mut pending = named
            .map(|declaration| place(&self.starts, *declaration))
            .collect::<Vec<_>>();
        while let Some(declaration) = pending.pop() {
            if !std::mem::replace(&mut reached[declaration], true) {
                pending.extend(&self.leads_to[declaration]);
            }
        }
        reached
    }

    /// Whether a key with these `mentions` covers what a caller may know about
    /// `function`.
    pub(crate) fn covers(&self, mentions: &Mentions, function: mir::FunctionId) -> bool {
        self.reached(mentions)[place(&self.starts, Table::Functions.row(function.0))]
    }

    /// The rows of `table` that a key with these `mentions` covers, and at the
    /// end whether it covers the whole table.
    #[cfg(test)]
    pub(crate) fn covered_rows(&self, mentions: &Mentions) -> impl Fn(Table) -> Vec<bool> {
        let (starts, reached) = (self.starts, self.reached(mentions));
        move |table| reached[starts[table as usize]..starts[table as usize + 1]].to_vec()
    }
}

fn place(starts: &[usize; TABLES + 1], declaration: Declaration) -> usize {
    let table = declaration.table as usize;
    let place = match declaration.row {
        Some(row) => starts[table] + row,
        None => starts[table + 1] - 1,
    };
    debug_assert!(place < starts[table + 1]);
    place
}

/// For each declaration, the digest of `contents` and of everything it leads
/// to.
fn digests(contents: &[Key], leads_to: &[Vec<usize>], components: &[usize]) -> Vec<Key> {
    let count = components.iter().max().map_or(0, |last| last + 1);
    let mut members = vec![Vec::new(); count];
    for (declaration, component) in components.iter().enumerate() {
        members[*component].push(declaration);
    }
    // A component has a lower number than every component it leads to.
    let mut totals = vec![Key::default(); count];
    for (component, members) in members.iter().enumerate().rev() {
        let mut own = members
            .iter()
            .map(|item| contents[*item])
            .collect::<Vec<_>>();
        let mut others = (members.iter())
            .flat_map(|member| &leads_to[*member])
            .map(|target| components[*target])
            .filter(|target| *target != component)
            .map(|target| totals[target])
            .collect::<Vec<_>>();
        own.sort_unstable();
        others.sort_unstable();
        others.dedup();
        let length = Key([own.len() as u64, 0]);
        totals[component] = Key::of(std::iter::once(length).chain(own).chain(others));
    }
    (contents.iter().zip(components))
        .map(|(content, component)| Key::of([*content, totals[*component]]))
        .collect()
}

/// For each declaration, the greatest of its home and those of everything it
/// leads to.
fn joined(homes: Vec<Home>, leads_to: &[Vec<usize>], components: &[usize]) -> Vec<Home> {
    // A component has a lower number than every component it leads to.
    let mut order = (0..homes.len()).collect::<Vec<_>>();
    order.sort_unstable_by_key(|declaration| std::cmp::Reverse(components[*declaration]));
    let mut totals = vec![Home::default(); homes.len()];
    for declaration in order {
        let targets = leads_to[declaration].iter();
        let home = targets
            .map(|target| totals[components[*target]])
            .fold(homes[declaration], Home::max);
        let total = &mut totals[components[declaration]];
        *total = home.max(*total);
    }
    components
        .iter()
        .map(|component| totals[*component])
        .collect()
}

/// The content of every row of every table, and what the row names.
fn own_digests(program: &mir::Program, identities: &Identities) -> [Vec<(Key, Mentions)>; TABLES] {
    let mir::Program {
        // The data that shows source to a reader is written on every build,
        // and so is the process entry that names the program.
        sources: _,
        source: _,
        packages: _,
        selected_target: _,
        compilation_context: _,
        namespace: _,
        global_symbols: _,
        readable: _,
        holds_native_storage: _,
        operates_standard_device: _,
        // The MIR of a function already says what never escapes from it.
        escape: _,
        selected_entry: _,
        entry: _,
        // Only the C entries read it, which every build compiles.
        companion: _,
        // A function names its origins itself.
        error_origins: _,
        functions,
        classes,
        enums,
        collection_types,
        interface_types,
        interface_vtables,
        statics,
        constants,
        error_descriptors,
        function_types,
        closure_descriptors,
        closure_environment_layouts,
        foreign_aggregates,
        pointer_types,
        c_entries,
    } = program;
    let mut views = HashMap::<mir::ImplementingType, Vec<mir::InterfaceVtableId>>::default();
    for table in interface_vtables {
        let views = views.entry(table.implementing_type).or_default();
        views.push(table.id);
    }
    let views_of = |ty: mir::ImplementingType| views.get(&ty);
    let c_entries = c_entries.iter().collect::<HashSet<_>>();
    let rows = Rows { identities };
    let mut digests: [_; TABLES] = std::array::from_fn(|_| Vec::new());
    digests[Table::Functions as usize] =
        rows.of(Table::Functions, functions, |digester, function| {
            header(digester, function);
            digester.value(&c_entries.contains(&function.id));
        });
    digests[Table::Classes as usize] = rows.of(Table::Classes, classes, |digester, class| {
        digester.value(class);
        digester.value(&views_of(mir::ImplementingType::Class(class.id)));
    });
    digests[Table::CollectionTypes as usize] = rows.of(
        Table::CollectionTypes,
        collection_types,
        |digester, collection| {
            digester.value(collection);
            digester.value(&views_of(mir::ImplementingType::Collection(collection.id)));
            digester.value(&views_of(mir::ImplementingType::CollectionIterator(
                collection.id,
            )));
        },
    );
    digests[Table::InterfaceTypes as usize] = rows.of(
        Table::InterfaceTypes,
        interface_types,
        |digester, interface| {
            digester.value(interface);
            // Which requirement a method answers follows from where the standard
            // library declares it, and a digest leaves positions out.
            for slot in 0..interface.methods.len() {
                let operation = interface.stream_operation(slot);
                digester.value(&operation.map(|operation| operation as u8));
            }
        },
    );
    digests[Table::Enums as usize] = rows.plain(Table::Enums, enums);
    digests[Table::InterfaceVtables as usize] =
        rows.plain(Table::InterfaceVtables, interface_vtables);
    digests[Table::Statics as usize] = rows.plain(Table::Statics, statics);
    digests[Table::Constants as usize] = rows.plain(Table::Constants, constants);
    digests[Table::ErrorDescriptors as usize] =
        rows.plain(Table::ErrorDescriptors, error_descriptors);
    digests[Table::FunctionTypes as usize] = rows.plain(Table::FunctionTypes, function_types);
    digests[Table::ClosureDescriptors as usize] = rows.of(
        Table::ClosureDescriptors,
        closure_descriptors,
        |digester, closure| {
            let mir::ClosureDescriptor {
                id,
                source_closure: _,
                source_instance,
                function_type,
                entry_function,
                environment_layout,
                environment_placement,
                invocation_mode,
                source_span: _,
                // It says at which line the closure is. Only the records that
                // describe the source hold it, which every build writes.
                debug_identity: _,
            } = closure;
            digester.value(&(id, source_instance, function_type, entry_function));
            digester.value(&(environment_layout, environment_placement, invocation_mode));
        },
    );
    digests[Table::ClosureEnvironmentLayouts as usize] = rows.plain(
        Table::ClosureEnvironmentLayouts,
        closure_environment_layouts,
    );
    digests[Table::ForeignAggregates as usize] =
        rows.plain(Table::ForeignAggregates, foreign_aggregates);
    digests[Table::PointerTypes as usize] = rows.plain(Table::PointerTypes, pointer_types);
    digests
}

struct Rows<'a> {
    identities: &'a Identities,
}

impl Rows<'_> {
    fn of<T>(
        &self,
        table: Table,
        rows: &[T],
        digest: impl Fn(&mut Digester, &T),
    ) -> Vec<(Key, Mentions)> {
        (rows.iter().enumerate())
            .map(|(number, row)| {
                let mut digester = Digester::new(Some(self.identities), None);
                digester.value(&self.identities.number(table, number));
                digest(&mut digester, row);
                digester.finish()
            })
            .collect()
    }

    fn plain<T: Serialize>(&self, table: Table, rows: &[T]) -> Vec<(Key, Mentions)> {
        self.of(table, rows, |digester, row| digester.value(row))
    }
}

/// What a caller may know about `function`. Its body is not part of it, so an
/// edit inside a function leaves its callers' code valid.
fn header(digester: &mut Digester, function: &mir::Function) {
    let mir::Function {
        id,
        name,
        source_span: _,
        diagnostic_frame,
        method,
        type_arguments,
        virtual_slot,
        receiver_mode,
        closure,
        params,
        parameter_modes,
        return_type,
        return_borrow,
        required_checked_effects,
        ambient_checked_effects,
        test_assertion_checked_effects,
        checked_effects,
        locals,
        blocks: _,
        entry_block: _,
        unsafe_regions: _,
        structure: _,
    } = function;
    digester.value(id);
    digester.value(name);
    digester.value(diagnostic_frame);
    digester.value(method);
    digester.value(type_arguments);
    digester.value(virtual_slot);
    digester.value(receiver_mode);
    digester.value(closure);
    digester.value(params);
    digester.value(parameter_modes);
    digester.value(return_type);
    digester.value(return_borrow);
    digester.value(required_checked_effects);
    digester.value(ambient_checked_effects);
    digester.value(test_assertion_checked_effects);
    digester.value(checked_effects);
    for parameter in params {
        digester.value(&locals[parameter.0]);
    }
    let NativeCallableSignaturePlan {
        hidden_inputs,
        checked,
    } = NativeCallableSignaturePlan::direct(function);
    digester.value(&format!("{hidden_inputs:?}"));
    digester.value(&checked);
}

fn raises_standard_errors(function: &mir::Function) -> bool {
    function.blocks.iter().any(|block| {
        matches!(
            block.terminator,
            mir::Terminator::CheckedIo { .. }
                | mir::Terminator::CheckedDeadlineFromNow { .. }
                | mir::Terminator::CheckedCancellationRequest { .. }
        )
    })
}

/// Whether `function` assigns to a parameter or capture whose storage may
/// belong to another type of the same object.
fn writes_nominal_place(function: &mir::Function) -> bool {
    let captures = function.closure.iter();
    let lent = (function.params.iter().copied())
        .chain(captures.flat_map(|closure| closure.capture_locals.iter().map(|(_, local)| *local)))
        .filter(|local| {
            matches!(
                function.locals[local.0].ty,
                mir::Type::Class(_)
                    | mir::Type::NullableClass(_)
                    | mir::Type::Interface(_)
                    | mir::Type::NullableInterface(_)
                    | mir::Type::Collection(_)
                    | mir::Type::NullableCollection(_)
            )
        })
        .collect::<HashSet<_>>();
    !lent.is_empty()
        && (function.blocks.iter())
            .flat_map(|block| &block.statements)
            .any(|statement| {
                matches!(statement, mir::Statement::AssignLocal { target, .. } if lent.contains(target))
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
class Point { function __construct(int $x) {} }
class Label { function __construct(string $text) {} }
function across(Point $point): int { return $point->x; }
function text(Label $label): string { return $label->text; }
function twice(int $value): int { return $value * 2; }
function main(): void {
    echo "{across(new Point(1))} {text(new Label("a"))} {twice(2)}\n";
}
"#;

    /// The functions of [`SOURCE`] whose keys `to` in place of `from` changes.
    fn changed_keys(from: &str, to: &str) -> Vec<String> {
        let keys = |source: &str| {
            let program = crate::lower_source_to_mir("keys.doria", source).unwrap();
            let identities = Identities::new(&program);
            let digests = Program::new(&program, &identities, Homes::default());
            (program.functions.iter())
                .map(|function| (function.name.clone(), digests.key(function, &()).0))
                .collect::<HashMap<_, _>>()
        };
        let edited = SOURCE.replacen(from, to, 1);
        assert_ne!(edited, SOURCE);
        let edited = keys(&edited);
        let mut changed = (keys(SOURCE).into_iter())
            .filter(|(name, key)| edited.get(name) != Some(key))
            .map(|(name, _)| name)
            .filter(|name| !name.contains('\\'))
            .collect::<Vec<_>>();
        changed.sort();
        changed
    }

    #[test]
    fn a_new_declaration_leaves_the_keys_of_functions_that_do_not_use_it() {
        let class = "class Added { function __construct(int $y) {} }\nfunction main";
        assert!(changed_keys("function main", class).is_empty());
        let list = "function added(): int { return [1.5]->count; }\nfunction main";
        assert!(changed_keys("function main", list).is_empty());
    }

    #[test]
    fn a_changed_declaration_changes_the_keys_of_the_functions_that_use_it() {
        assert_eq!(
            changed_keys("(string $text)", "(string $text, int $size = 1)"),
            ["Label::__construct", "main", "text"]
        );
        assert_eq!(
            changed_keys(
                "twice(int $value): int {",
                "twice(int $value, int $by = 2): int {"
            ),
            ["main", "twice"]
        );
    }

    #[test]
    fn a_class_that_moves_leaves_all_keys() {
        assert!(changed_keys("class Label", "class Added {}\nclass Label").is_empty());
    }

    #[test]
    fn an_edit_inside_a_function_changes_only_its_own_key() {
        assert_eq!(changed_keys("$value * 2", "$value * 3"), ["twice"]);
    }
}

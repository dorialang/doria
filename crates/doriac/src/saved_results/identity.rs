//! What tells the declarations of a program apart, whatever their numbers in
//! the tables are.
//!
//! An edit that adds a declaration moves the ones after it to other rows, and
//! another program that uses the same package has other rows before it. An
//! identity is made from what the source declares, such as the name of a class
//! and its type arguments, so it stays the same in both.
//!
//! Machine code has to compare types while it runs, and a whole identity is
//! too long for that. [`Identities::number`] gives each row a short number that
//! follows from its identity. Two identities with the same short number are
//! rare: the later one then takes the next free number. The digest of a row
//! holds its number, so saved code with another number is not found.

use super::declarations::{Declaration, Table, TABLES};
use super::key::{Digester, Key};
use crate::collections::{HashMap, HashSet};
use crate::mir;

/// A number has at most this many bits. A place that machine code compares
/// holds a number and a few bits more, and together they fit an instruction.
pub(crate) const NUMBER_BITS: u32 = 25;

/// The numbers below this one are not those of a declaration.
const FIRST_NUMBER: u32 = 4;

/// The identity and the number of every row of every table.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct Identities {
    rows: [Vec<Key>; TABLES],
    numbers: [Vec<u32>; TABLES],
    sources: Vec<Key>,
}

impl Identities {
    pub(crate) fn new(program: &mir::Program) -> Self {
        let rows = Resolver::new(program).resolve().map(distinct);
        Self {
            numbers: std::array::from_fn(|table| numbers(&rows[table])),
            rows,
            sources: (program.sources.iter())
                .map(|source| {
                    let mut digester = Digester::new(None, None);
                    digester.value(&(&source.package, &source.identity));
                    digester.finish().0
                })
                .collect(),
        }
    }

    /// The identities of a program in which only the rows that `covered` tells
    /// of are as they were. The others have another identity and number.
    #[cfg(test)]
    pub(super) fn uncovered(
        &self,
        program: &mir::Program,
        covered: &impl Fn(Table) -> Vec<bool>,
    ) -> Self {
        let mut identities = self.clone();
        for table in Table::ALL {
            let covered = covered(table);
            let (rows, numbers) = (
                &mut identities.rows[table as usize],
                &mut identities.numbers[table as usize],
            );
            let mut taken = numbers.iter().copied().collect::<HashSet<_>>();
            let length = table.length(program).max(rows.len());
            for row in 0..length {
                if row < rows.len() && covered[row] {
                    continue;
                }
                let (key, number) = (Key([row as u64, u64::MAX - 1]), row as u32);
                let number = (number + FIRST_NUMBER..).find(|number| taken.insert(*number));
                let number = number.expect("a number is free");
                if row < rows.len() {
                    (rows[row], numbers[row]) = (key, number);
                } else {
                    rows.push(key);
                    numbers.push(number);
                }
            }
        }
        identities
    }

    pub(crate) fn of(&self, table: Table, row: usize) -> Key {
        self.rows[table as usize][row]
    }

    pub(crate) fn number(&self, table: Table, row: usize) -> u32 {
        self.numbers[table as usize][row]
    }

    pub(super) fn rows(&self, table: Table) -> &[Key] {
        &self.rows[table as usize]
    }

    /// The identity of the source with the number `source`. Code that no
    /// source holds has a number of its own.
    pub(super) fn source(&self, source: u64) -> Key {
        let known = usize::try_from(source).ok();
        (known.and_then(|source| self.sources.get(source)).copied())
            .unwrap_or(Key([source, u64::MAX]))
    }
}

/// Finds out what identifies each row. Rows with equal parts are still equal
/// here.
struct Resolver<'a> {
    program: &'a mir::Program,
    known: [Vec<Option<Key>>; TABLES],
    /// By layout, the closure that uses it.
    closures: HashMap<mir::ClosureEnvironmentLayoutId, mir::ClosureDescriptorId>,
    /// By function, the table whose entry it is.
    entries: HashMap<mir::FunctionId, mir::InterfaceVtableId>,
}

impl<'a> Resolver<'a> {
    fn new(program: &'a mir::Program) -> Self {
        let mut known: [Vec<_>; TABLES] = std::array::from_fn(|_| Vec::new());
        for (table, rows) in known.iter_mut().enumerate() {
            rows.resize(Table::ALL[table].length(program), None);
        }
        Self {
            program,
            known,
            closures: (program.closure_descriptors.iter())
                .filter_map(|closure| Some((closure.environment_layout?, closure.id)))
                .collect(),
            entries: (program.interface_vtables.iter())
                .flat_map(|table| table.methods.iter().map(|function| (*function, table.id)))
                .collect(),
        }
    }

    fn resolve(mut self) -> [Vec<Key>; TABLES] {
        Table::ALL.map(|table| {
            (0..table.length(self.program))
                .map(|row| self.identity(table.row(row)))
                .collect()
        })
    }

    fn identity(&mut self, declaration: Declaration) -> Key {
        let table = declaration.table;
        let row = declaration.row.expect("a whole table has no identity");
        if let Some(known) = self.known[table as usize][row] {
            return known;
        }
        // A program that no source declares could name itself here.
        self.known[table as usize][row] = Some(Key([row as u64, table as u64]));
        let program = self.program;
        let mut digester = Digester::new(None, None);
        match table {
            Table::Functions => {
                let function = &program.functions[row];
                digester.value(&(&function.name, &function.type_arguments));
                // A function that no source names has its name from the one
                // that creates it, or from what it enters. Another one can
                // have the same.
                let closure = (function.closure.as_ref()).map(|closure| {
                    program.closure_descriptors[closure.descriptor.0].source_instance
                });
                let entry = (function.method.is_none())
                    .then(|| self.entries.get(&function.id))
                    .flatten();
                digester.value(&(closure, entry));
            }
            Table::Classes => {
                let class = &program.classes[row];
                digester.value(&(&class.name, &class.declaration_name, &class.arguments));
            }
            Table::Enums => {
                let item = &program.enums[row];
                digester.value(&(&item.name, &item.declaration_name, &item.arguments));
            }
            Table::CollectionTypes => {
                let mir::CollectionType {
                    id: _,
                    kind,
                    key,
                    value,
                    comparator,
                } = &program.collection_types[row];
                digester.value(&(kind, key, value, comparator));
            }
            Table::InterfaceTypes => {
                let interface = &program.interface_types[row];
                let names = (&interface.name, &interface.declaration_name);
                digester.value(&(names, &interface.arguments));
            }
            Table::InterfaceVtables => {
                let table = &program.interface_vtables[row];
                digester.value(&(table.implementing_type, table.interface));
            }
            Table::Statics => {
                let property = &program.statics[row];
                digester.value(&(property.class, &property.name));
            }
            Table::Constants => {
                let constant = &program.constants[row];
                digester.value(&(constant.class, &constant.name));
            }
            Table::ErrorDescriptors => digester.value(&program.error_descriptors[row].class),
            Table::FunctionTypes => {
                let mir::FunctionType {
                    id: _,
                    invocation_mode,
                    parameters,
                    return_type,
                    checked_effects,
                    ambient_checked_effects,
                    test_assertion_checked_effects,
                    return_borrow,
                } = &program.function_types[row];
                digester.value(&(invocation_mode, parameters, return_type, return_borrow));
                let other_effects = (ambient_checked_effects, test_assertion_checked_effects);
                digester.value(&(checked_effects, other_effects));
            }
            Table::ClosureDescriptors => {
                digester.value(&program.closure_descriptors[row].entry_function);
            }
            Table::ClosureEnvironmentLayouts => {
                let layout = &program.closure_environment_layouts[row];
                digester.value(&self.closures.get(&layout.id));
            }
            Table::ForeignAggregates => digester.value(&program.foreign_aggregates[row].name),
            Table::PointerTypes => digester.value(&program.pointer_types[row].name),
        }
        let (own, mentions) = digester.finish();
        // What makes a row this one is never a table as a whole.
        let named = mentions.declarations.items().iter().copied();
        let named = named
            .filter(|named| named.row.is_some())
            .collect::<Vec<_>>();
        let named = named.into_iter().map(|named| self.identity(named));
        let identity = Key::of([Key([table as u64, 0]), own].into_iter().chain(named));
        self.known[table as usize][row] = Some(identity);
        identity
    }
}

/// Counts the rows that are equal, so that no two have the same identity.
fn distinct(rows: Vec<Key>) -> Vec<Key> {
    let mut equals = HashMap::<Key, u64>::default();
    (rows.into_iter())
        .map(|row| {
            let count = equals.entry(row).or_default();
            *count += 1;
            match *count {
                1 => row,
                count => Key::of([row, Key([count, 0])]),
            }
        })
        .collect()
}

/// A number for each identity. No two are the same.
fn numbers(rows: &[Key]) -> Vec<u32> {
    let mut taken = HashSet::<u32>::default();
    (rows.iter())
        .map(|row| {
            let mut number = row.0[0] as u32 % (1 << NUMBER_BITS);
            while number < FIRST_NUMBER || !taken.insert(number) {
                number = (number + 1) % (1 << NUMBER_BITS);
            }
            number
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
enum Mood { case Happy; case Calm; }
interface Named { function name(): string; }
class Point implements Named {
    static int $made = 0;
    function __construct(int $x) {}
    function name(): string { return "point {$this->x}"; }
}
class Holder<T> { function __construct(take T $value) {} }
function apply(function(int): int $change): int { return $change(3); }
function main(): void {
    let $held = new Holder<Point>(new Point(1));
    let $point = new Point(2);
    let $mood = new Holder<Mood>(Mood::Calm);
    let $size = $point->x + $held->value->x;
    List<Point> $points = [new Point(3)];
    echo "{apply(fn(int $x) with ($size) => $x + $size)} {$points->count}\n";
}
"#;

    /// The identities of the rows of `table`, with their number and place.
    fn rows(program: &mir::Program, table: Table) -> HashMap<Key, (u32, usize)> {
        let identities = Identities::new(program);
        let rows = identities.rows(table).iter().enumerate();
        rows.map(|(row, key)| (*key, (identities.number(table, row), row)))
            .collect()
    }

    #[test]
    fn declarations_before_them_leave_all_rows_with_their_identities() {
        let added = r#"
enum Early { case First; case Second(int $value); }
interface Sooner { function sooner(): int; }
class Before implements Sooner {
    static int $count = 2;
    function __construct(float $y) {}
    function sooner(): int { return 1; }
}
function before(): int {
    let $held = new Holder<Before>(new Before(1.5));
    List<Before> $all = [new Before(2.5)];
    let $base = Before::count;
    return apply(fn(int $x) with ($base) => $x * $base) + $all->count + $held->value->sooner();
}
"#;
        let edited = SOURCE.replace("echo \"", "echo \"{before()} ");
        let edited = format!("{added}{edited}");
        let lower = |source: &str| crate::lower_source_to_mir("identity.doria", source).unwrap();
        let (before, after) = (lower(SOURCE), lower(&edited));
        for table in Table::ALL {
            let (old, new) = (rows(&before, table), rows(&after, table));
            for (key, (number, row)) in &old {
                let function = (table == Table::Functions).then(|| &before.functions[*row].name);
                let found = new.get(key).map(|(number, _)| number);
                assert_eq!(found, Some(number), "{table:?} {row} {function:?}");
            }
        }
    }

    #[test]
    fn equal_numbers_are_told_apart() {
        let same = Key([7, 1]);
        let rows = distinct(vec![same, same, Key([7, 2]), Key([0, 0])]);
        assert_eq!(rows.iter().collect::<HashSet<_>>().len(), 4);
        let numbers = numbers(&rows);
        assert_eq!((numbers[0], numbers[2], numbers[3]), (7, 8, FIRST_NUMBER));
    }
}

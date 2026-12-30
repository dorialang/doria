//! Saved code is used again when its key is the same, so no code may depend
//! on anything its key leaves out: more of another function than its header,
//! or a declaration that the key does not cover. Every program that a unit
//! test lowers is checked for that.

use std::sync::{Mutex, PoisonError};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

use super::parallel::{Added, FunctionModule};
use super::{lower_body, saved_code, DeclaredNativeItems, NativeBody};
use crate::collections::HashSet;
use crate::mir;
use crate::mir_validation::OptimizationFacts;
use crate::native_closure_abi::BorrowHomeIndex;
use crate::saved_results::declarations::{Program, Table};
use cranelift_module::FuncId;
use cranelift_object::ObjectModule;

/// `function` without what `saved_results` leaves out of its header.
fn header(function: &mir::Function) -> mir::Function {
    let named = (function.params.iter()).map(|parameter| parameter.0 + 1);
    let named = named.max().unwrap_or(0);
    let mut header = function.clone();
    header.source_span = Default::default();
    header.locals.truncate(named);
    header.blocks.clear();
    header.unsafe_regions.clear();
    header.structure = Default::default();
    header
}

/// Changes every value in `value`. What is empty takes the value that `other`,
/// a row of the same table, has there.
fn change(value: &mut Value, other: Option<&Value>, unchanged: &HashSet<String>) {
    let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
    if let (true, Some(other)) = (empty, other) {
        *value = other.clone();
        return;
    }
    match value {
        Value::Null => {}
        Value::Bool(value) => *value = !*value,
        Value::Number(number) => {
            *number = match (number.as_u64(), number.as_i64()) {
                (Some(0), _) => 1.into(),
                (Some(number), _) => (number - 1).into(),
                (None, Some(number)) => (number + 1).into(),
                (None, None) => serde_json::Number::from_f64(0.5).unwrap(),
            }
        }
        Value::String(text) if !unchanged.contains(text) => text.push('~'),
        Value::String(_) => {}
        Value::Array(items) => {
            for item in items {
                change(item, None, unchanged);
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                change(field, other.and_then(|other| other.get(name)), unchanged);
            }
        }
    }
}

/// Every row with other contents, and one row more.
fn changed<T: Serialize + DeserializeOwned>(rows: &[T]) -> Vec<T> {
    /// The names of variants, which are strings too and must stay.
    static VARIANTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut values = (rows.iter().map(serde_json::to_value))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    if let Some(mut added) = values.last().cloned() {
        added["id"] = values.len().into();
        values.push(added);
    }
    (values.iter().enumerate())
        .map(|(row, value)| loop {
            let mut variants = VARIANTS.lock().unwrap_or_else(PoisonError::into_inner);
            let variants = variants.get_or_insert_default();
            let mut value = value.clone();
            change(&mut value, values.get(row ^ 1), variants);
            // A row holds its own number, wherever it is.
            value["id"] = values[row]["id"].clone();
            match serde_json::from_value(value) {
                Ok(row) => break row,
                Err(error) => {
                    let error = error.to_string();
                    let name = (error.strip_prefix("unknown variant `"))
                        .and_then(|rest| rest.split_once("~`"))
                        .unwrap_or_else(|| panic!("{error}"));
                    assert!(variants.insert(name.0.to_owned()), "{error}");
                }
            }
        })
        .collect()
}

/// Copies the rows that `covered` tells of, and the length of a table that is
/// covered as a whole.
fn copy_rows(to: &mut mir::Program, from: &mir::Program, covered: &impl Fn(Table) -> Vec<bool>) {
    fn copy<T: Clone>(to: &mut Vec<T>, from: &[T], covered: Vec<bool>) {
        let (whole, rows) = covered.split_last().expect("a table has a place");
        for (row, _) in rows.iter().enumerate().filter(|(_, covered)| **covered) {
            to[row] = from[row].clone();
        }
        if *whole {
            to.truncate(from.len());
            to.extend_from_slice(&from[to.len()..]);
        }
    }
    macro_rules! copy {
        ($($rows:ident $table:ident;)*) => {
            $(copy(&mut to.$rows, &from.$rows, covered(Table::$table));)*
        };
    }
    copy! {
        functions Functions;
        classes Classes;
        enums Enums;
        collection_types CollectionTypes;
        interface_types InterfaceTypes;
        interface_vtables InterfaceVtables;
        statics Statics;
        constants Constants;
        error_descriptors ErrorDescriptors;
        function_types FunctionTypes;
        closure_descriptors ClosureDescriptors;
        closure_environment_layouts ClosureEnvironmentLayouts;
        foreign_aggregates ForeignAggregates;
        pointer_types PointerTypes;
    }
}

/// `program` with every declaration changed.
fn with_changed_declarations(program: &mir::Program) -> mir::Program {
    let mut changed = mir::Program {
        functions: changed(&program.functions),
        classes: changed(&program.classes),
        enums: changed(&program.enums),
        collection_types: changed(&program.collection_types),
        interface_types: changed(&program.interface_types),
        interface_vtables: changed(&program.interface_vtables),
        statics: changed(&program.statics),
        constants: changed(&program.constants),
        error_descriptors: changed(&program.error_descriptors),
        function_types: changed(&program.function_types),
        closure_descriptors: changed(&program.closure_descriptors),
        closure_environment_layouts: changed(&program.closure_environment_layouts),
        foreign_aggregates: changed(&program.foreign_aggregates),
        pointer_types: changed(&program.pointer_types),
        ..program.clone()
    };
    // The declared data is numbered after these two tables. Saved code refers
    // to it by its name.
    changed.statics.truncate(program.statics.len());
    (changed.interface_vtables).truncate(program.interface_vtables.len());
    changed
}

fn describe(id: FuncId, context: &cranelift_codegen::Context, added: &Added) -> String {
    format!("{id} {} {added:?}", context.func.display())
}

pub(super) fn assert_lowers_from_what_keys_cover(
    module: &ObjectModule,
    program: &mir::Program,
    declarations: &DeclaredNativeItems<'_>,
    optimization: &OptimizationFacts,
    bodies: &[NativeBody<'_>],
) {
    let isa = cranelift_module::Module::isa(module);
    let mut headers = program.clone();
    headers.sources.clear();
    headers.readable = Default::default();
    headers.escape = Default::default();
    headers.functions = program.functions.iter().map(header).collect();
    let lower = |program: &mir::Program, body: &NativeBody<'_>| {
        let functions = FunctionModule::new(isa, module);
        let declarations = DeclaredNativeItems {
            borrow_homes: &BorrowHomeIndex::new(program),
            ..*declarations
        };
        let (id, context) = lower_body(&functions, program, &declarations, optimization, body)?;
        Ok::<_, super::BackendError>(describe(id, &context, &functions.into_added()))
    };
    let keys = Program::new(program);
    let changed = with_changed_declarations(&headers);
    let mut others_changed = changed.clone();
    for body in bodies {
        // A program that does not lower is reported where it is compiled.
        let Ok(expected) = lower(program, body) else {
            continue;
        };
        let actual = match saved_code::key(&keys, optimization, body) {
            Some((_, mentions)) => {
                let covered = keys.covered_rows(&mentions);
                copy_rows(&mut others_changed, &headers, &covered);
                if let NativeBody::Function(function) = body {
                    others_changed.functions[function.id.0] = (*function).clone();
                }
                let actual = lower(&others_changed, body);
                copy_rows(&mut others_changed, &changed, &covered);
                actual
            }
            // Code that is never saved may read every declaration.
            None => lower(&headers, body),
        };
        assert_eq!(
            actual.unwrap_or_else(|error| format!("{error:?}")),
            expected,
            "{} depends on more than its key covers",
            match body {
                NativeBody::Function(function) => &function.name,
                _ => "a function that drops a value",
            }
        );
    }
}

#[test]
fn the_examples_lower_from_what_keys_cover() {
    let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/native");
    let programs = (std::fs::read_dir(examples).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "doria")
        })
        .filter_map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            crate::lower_source_to_mir(path.display().to_string(), source).ok()
        })
        .collect::<Vec<_>>();
    assert!(programs.len() > 100, "{} examples", programs.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(program) =
                    programs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    super::lower_mir_to_object(program).unwrap();
                }
            });
        }
    });
}

#[test]
fn a_replaced_view_covers_what_its_place_may_store() {
    let source = r#"
interface Shape { function area(): int; }
interface Named { function name(): string; }
class Square implements Shape { function area(): int { return 4; } }
class Circle implements Shape, Named {
    function area(): int { return 3; }
    function name(): string { return "circle"; }
}
open class Animal { open function legs(): int { return 0; } }
class Dog extends Animal { override function legs(): int { return 4; } }
function replaceShape(writable Shape $shape): void { $shape = new Square(); }
function replaceAnimal(writable Animal $animal): void { $animal = new Animal(); }
function replaceNames(writable List<string> $names): void { $names = ["new"]; }
function main(): void {
    writable Shape $shape = new Circle();
    replaceShape($shape);
    writable Animal $animal = new Dog();
    replaceAnimal($animal);
    writable List<string> $names = ["old"];
    replaceNames($names);
    echo "{$shape->area()} {$animal->legs()} {$names[0]}\n";
}
"#;
    let program = crate::lower_source_to_mir("replaced.doria", source).unwrap();
    super::lower_mir_to_object(&program).unwrap();
}

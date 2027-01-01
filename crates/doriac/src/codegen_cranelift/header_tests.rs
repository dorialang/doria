//! Saved code is used again when its key is the same, so no code may depend
//! on anything its key leaves out: more of another function than its header,
//! or a declaration that the key does not cover. Every program that a unit
//! test lowers is checked for that.

use super::parallel::{Added, FunctionModule};
use super::{lower_body, saved_code, DeclaredNativeItems, NativeBody};
use crate::mir;
use crate::mir_validation::OptimizationFacts;
use crate::native_types::NativeTypes;
use crate::saved_results::declarations::Program;
use crate::saved_results::identity::Identities;
use crate::saved_results::uncovered::{examples, for_each, Uncovered};
use crate::saved_results::Homes;
use cranelift_module::FuncId;
use cranelift_object::ObjectModule;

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
    let lower = |program: &mir::Program, identities: Identities, body: &NativeBody<'_>| {
        let functions = FunctionModule::new(isa, module);
        let declarations = DeclaredNativeItems {
            types: &NativeTypes::with_identities(program, identities),
            ..*declarations
        };
        let (id, context) = lower_body(&functions, program, &declarations, optimization, body)?;
        Ok::<_, super::BackendError>(describe(id, &context, &functions.into_added()))
    };
    let identities = &declarations.types.identities;
    let keys = Program::new(program, identities, Homes::default());
    let mut uncovered = Uncovered::new(program, identities, |changed| {
        // The declared data is numbered after these two tables. Saved code
        // refers to it by its name.
        changed.statics.truncate(program.statics.len());
        (changed.interface_vtables).truncate(program.interface_vtables.len());
    });
    for body in bodies {
        // A program that does not lower is reported where it is compiled.
        let Ok(expected) = lower(program, identities.clone(), body) else {
            continue;
        };
        let actual = match saved_code::key(&keys, optimization, body) {
            Some((_, mentions)) => {
                let function = match body {
                    NativeBody::Function(function) => Some(*function),
                    _ => None,
                };
                uncovered.lower(&mentions, function, |program, identities| {
                    lower(program, identities, body)
                })
            }
            // Code that is never saved may read every declaration.
            None => lower(&uncovered.headers, identities.clone(), body),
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
    for_each(&examples(), |program| {
        super::lower_mir_to_object(program).unwrap();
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

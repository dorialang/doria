//! Which concrete types a program needs is worked out until nothing new
//! appears. A build with debug assertions collects them once more and stops
//! where that finds another, so each program here has a type that only a
//! callable found late asks for.

use doriac::types::{IntegerType, ResolvedType};

/// The arguments with which the program uses `class`.
fn uses(source: &str, class: &str) -> Vec<Vec<ResolvedType>> {
    let (_, analysis) = doriac::analyze_source_for_ide("instances.doria", source.to_string())
        .unwrap_or_else(|diagnostics| panic!("{source}\n{diagnostics:#?}"));
    assert_eq!(analysis.diagnostics, Vec::new(), "{source}");
    (analysis.info.classes.iter())
        .filter(|info| info.declaration_name == class)
        .map(|info| info.arguments.clone())
        .collect()
}

#[test]
fn a_subclass_can_answer_a_generic_call_through_its_base() {
    let source = r#"
        class Box<T> {}
        open class Base
        {
            open function inspect<T>(T $value): int { return 1; }
        }
        class Child extends Base
        {
            override function inspect<U>(U $value): int
            {
                let $box = new Box<U>();
                return 2;
            }
        }
        function inspectBase(Base $source): int { return $source->inspect(7); }
        function main(): void { echo inspectBase(new Child()); }
    "#;
    assert_eq!(
        uses(source, "Box"),
        [[ResolvedType::Integer(IntegerType::Int64)]]
    );
}

#[test]
fn a_member_of_a_type_found_late_asks_for_another() {
    let source = r#"
        class Last<T> {}
        class Middle<T>
        {
            function count(): int { let $last = new Last<T>(); return 1; }
        }
        class First<T>
        {
            function count(): int { let $middle = new Middle<T>(); return $middle->count(); }
        }
        function main(): void { let $first = new First<string>(); echo $first->count(); }
    "#;
    assert_eq!(uses(source, "Last"), [[ResolvedType::String]]);
}

#[test]
fn a_conformance_of_a_generic_type_brings_its_interface_method() {
    let source = r#"
        class Box<T> {}
        interface Measured<T> { function measure(T $value): int; }
        class Scale<T> implements Measured<T>
        {
            function measure(T $value): int { let $box = new Box<T>(); return 3; }
        }
        function measured(Measured<int> $measured): int { return $measured->measure(4); }
        function main(): void { echo measured(new Scale<int>()); }
    "#;
    assert_eq!(
        uses(source, "Box"),
        [[ResolvedType::Integer(IntegerType::Int64)]]
    );
}

#[test]
fn a_conformance_found_late_answers_a_generic_call_through_its_interface() {
    let source = r#"
        class Box<T> {}
        interface Shown { function show<U>(U $value): int; }
        class Scale<T> implements Shown
        {
            function show<U>(U $value): int { let $box = new Box<U>(); return 3; }
        }
        function shown(Shown $shown): int { return $shown->show(4); }
        function main(): void { echo shown(new Scale<string>()); }
    "#;
    assert_eq!(
        uses(source, "Box"),
        [[ResolvedType::Integer(IntegerType::Int64)]]
    );
}

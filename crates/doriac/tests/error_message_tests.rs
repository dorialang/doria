//! What an error says: one error for one mistake, in the words of the
//! language, with a remedy.

use doriac::diagnostics::{Diagnostic, DiagnosticSeverity};

fn errors(source: &str) -> Vec<Diagnostic> {
    let diagnostics = match doriac::analyze_source_for_ide("message.doria", source) {
        Ok((_, analysis)) => analysis.diagnostics,
        Err(diagnostics) => diagnostics,
    };
    diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .collect()
}

fn in_main(body: &str) -> String {
    format!("function main(): void {{ {body} }}")
}

/// The one error of `source`, as its code and its message.
fn assert_only_error(source: &str, code: &str, message: &str) -> Diagnostic {
    let mut errors = errors(source);
    let found: Vec<_> = errors
        .iter()
        .map(|error| (error.code, &*error.message))
        .collect();
    assert_eq!(found, [(code, message)], "{source}");
    errors.remove(0)
}

fn assert_help(source: &str, code: &str, message: &str, help: &str) {
    let error = assert_only_error(source, code, message);
    assert!(
        error.helps.iter().any(|found| found.contains(help)),
        "{source}\n{:?}",
        error.helps
    );
}

#[test]
fn elements_that_disagree_are_one_error_at_the_literal() {
    for body in [
        r#"let $values = [1, "two"];"#,
        r#"let $values = [1, "two"]; foreach ($values as $value) { echo $value; }"#,
        r#"let $values = [1, "two"]; echo $values->count;"#,
        r#"let $values = ["a" => 1, "b" => "two"];"#,
        r#"foreach ([1, "two"] as $value) { echo $value; }"#,
    ] {
        let source = in_main(body);
        let errors = errors(&source);
        assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
        assert_eq!(errors[0].code, "E0539", "{source}");
    }
}

#[test]
fn an_element_that_does_not_fit_is_named() {
    let source = in_main(r#"List<int> $values = [1, "two", 3];"#);
    let errors = errors(&source);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(
        &source[errors[0].span.start..errors[0].span.end],
        r#""two""#
    );
}

#[test]
fn a_failed_operator_does_not_fail_its_surroundings() {
    for (source, code) in [
        (in_main("echo 1 and 2;"), "E0419"),
        (in_main(r#"echo 1 == "one";"#), "E0420"),
        (in_main("if (1 and true) { echo 1; }"), "E0419"),
        (
            "function sum(?int $a): int { return $a + 1; }".to_string(),
            "E0441",
        ),
    ] {
        let errors = errors(&source);
        assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
        assert_eq!(errors[0].code, code, "{source}");
    }
}

#[test]
fn a_misspelled_name_suggests_the_declared_one() {
    for (source, code, message, help) in [
        (
            in_main("let $count = 1; echo $cuont;"),
            "E0101",
            "cannot use undeclared variable `$cuont`",
            "did you mean `$count`?",
        ),
        (
            in_main("let writable $count = 1; $cuont = 2;"),
            "E0101",
            "cannot assign to undeclared variable `$cuont`",
            "did you mean `$count`?",
        ),
        (
            in_main("$zebra = 1;"),
            "E0101",
            "cannot assign to undeclared variable `$zebra`",
            "use `let $zebra = ...`",
        ),
        (
            format!("function publish(): void {{}} {}", in_main("publsh();")),
            "E0309",
            "unknown function `publsh`",
            "did you mean `publish`?",
        ),
        (
            format!("class Counter {{}} {}", in_main("let $c = new Countr();")),
            "E0305",
            "unknown class `Countr`",
            "did you mean `Counter`?",
        ),
        (
            "class Counter {} function show(Countr $c): void {}".to_string(),
            "E0401",
            "unknown type `Countr`",
            "did you mean `Counter`?",
        ),
        (
            "const LIMIT = 1; const TOTAL = LIMTI;".to_string(),
            "E0491",
            "unknown constant `LIMTI`",
            "did you mean `LIMIT`?",
        ),
    ] {
        assert_help(&source, code, message, help);
    }
}

#[test]
fn an_error_without_its_own_remedy_shows_the_first_step_of_its_entry() {
    let source = in_main("if (1) { echo 1; }");
    let found = errors(&source);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].helps.is_empty());
    let prepared = doriac::diagnostics::prepare_diagnostics(&found);
    assert_eq!(prepared[0].helps.len(), 1, "{:#?}", prepared[0]);
}

#[test]
fn a_keyword_in_the_place_of_a_name_is_named() {
    for source in [
        "function uses(): void {}",
        "class A { function uses(): void {} }",
        "class A { static function match(): void {} }",
        "class class {}",
    ] {
        let errors = errors(source);
        assert!(
            errors[0].message.contains(", found the keyword `"),
            "{source}\n{errors:#?}"
        );
        assert!(source.starts_with("class class") || errors.len() == 1);
    }
}

#[test]
fn a_character_outside_ascii_is_named_whole() {
    let errors = errors("function main(): void { let $a = 1 \u{2013} 2; }");
    assert_eq!(errors[0].code, "L0001");
    assert!(errors[0].message.contains('\u{2013}'), "{errors:#?}");
}

#[test]
fn one_code_stands_for_one_mistake() {
    for (source, code) in [
        (
            format!(
                "class Node {{}} {}",
                in_main("let $n = shared writable new Node();")
            ),
            "E0541",
        ),
        (
            in_main("foreach (1..3 as writable $n) { echo $n; }"),
            "E0522",
        ),
        ("class Displayable {}".to_string(), "E0310"),
        (in_main(r#"let $x = print("a");"#), "E0461"),
        (in_main(r#"echo "a"->size;"#), "E0303"),
    ] {
        let errors = errors(&source);
        assert!(
            errors.iter().any(|error| error.code == code),
            "{source}\n{errors:#?}"
        );
    }
}

#[test]
fn one_mistake_is_one_error() {
    for (source, code) in [
        (
            in_main("let $x = match (1) { default => 1, 2 => 3 };"),
            "E0589",
        ),
        (in_main("mixed $m = 1; echo $m;"), "E0433"),
        (in_main(r#"let $x = true ? 1 : panic("x");"#), "E0436"),
        (
            "enum A: float { case B = 1.0; case C = 2.0; } function main(): void {}".to_string(),
            "E0566",
        ),
        (
            "interface R { function render(): string; string $render { get; } }".to_string(),
            "E0753",
        ),
        ("const A = B;".to_string(), "E0491"),
        (
            "class A { static consuming function f(): void {} } function main(): void { A::f(); }"
                .to_string(),
            "E0497",
        ),
        ("class A { function match(): void {} }".to_string(), "P0001"),
        (
            "class Used {} class Holder { Usde $value; }".to_string(),
            "E0401",
        ),
        (
            "class Holder { int $first; Usde $value; function __construct(int $given) { $this->first = 1; $this->value = $given; } }".to_string(),
            "E0401",
        ),
    ] {
        let errors = errors(&source);
        assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
        assert_eq!(errors[0].code, code, "{source}");
    }
}

#[test]
fn a_program_may_declare_a_class_named_shared() {
    let source = format!(
        "class Shared {{}} {}",
        in_main("Shared $value = new Shared();")
    );
    assert!(errors(&source).is_empty(), "{:#?}", errors(&source));
    assert_help(
        "function show(Shared<int> $value): void {}",
        "E0547",
        "unknown type `Shared`",
        "SharedReference<T>",
    );
}

#[test]
fn what_stands_after_implements_is_an_interface() {
    assert_help(
        "interface Drawable {} class A implements Drawabel {}",
        "E0750",
        "unknown interface `Drawabel`",
        "did you mean `Drawable`?",
    );
    assert_help(
        "class B {} class D implements B {}",
        "E0750",
        "`B` is not an interface",
        "extends",
    );
}

#[test]
fn a_built_in_function_keeps_its_spelling_in_a_title() {
    let error = &errors(&in_main(r#"write_file("a");"#))[0];
    assert_eq!(
        error.title,
        "`write_file` Expects Exactly 2 Arguments, Got 1"
    );
}

#[test]
fn the_element_a_loop_lends_cannot_be_replaced() {
    for (declaration, element, value) in [
        ("class A {}", "A", "new A()"),
        ("", "List<int>", "[2]"),
        ("interface I {} class A implements I {}", "I", "new A()"),
        ("class A {}", "?A", "null"),
    ] {
        let source = format!(
            "{declaration} {}",
            in_main(&format!(
                "writable List<{element}> $all = [{value}]; foreach ($all as writable {element} $one) {{ $one = {value}; }}"
            ))
        );
        assert_only_error(
            &source,
            "E0505",
            "`$one` is the element the loop lends and cannot be replaced",
        );
    }
}

#[test]
fn a_readonly_place_is_one_error() {
    for (declarations, body, codes) in [
        (
            "class A { int $v = 1; } function f(writable int $x): void {}",
            "let $a = new A(); f($a->v);",
            &["E0204"][..],
        ),
        (
            "class A { writable int $v = 1; }",
            "let $a = new A(); $a->v = 2;",
            &["E0201"],
        ),
        (
            "class A { writable List<int> $l = [1]; }",
            "let $a = new A(); $a->l->add(2);",
            &["E0201"],
        ),
        ("", "let $l = [1]; $l->add(2);", &["E0201"]),
    ] {
        let source = format!("{declarations} {}", in_main(body));
        let errors = errors(&source);
        let found: Vec<_> = errors.iter().map(|error| error.code).collect();
        assert_eq!(found, codes, "{source}\n{errors:#?}");
    }
}

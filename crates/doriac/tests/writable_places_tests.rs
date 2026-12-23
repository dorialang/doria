//! Writable access reaches the place a chosen or nested value names, and
//! nothing else.

#[path = "common/execution_directory.rs"]
mod execution_directory;

#[path = "common/native_execution.rs"]
mod native_execution;

#[path = "common/php_execution.rs"]
mod php_execution;

use doriac::mir::{self, Statement};

const DECLARATIONS: &str = r#"
class Lists {
    function __construct(take List<int> $fixed, take writable List<int> $open) {}
}
function append(writable List<int> $items): void { $items->add(9); }
function appendIfPresent(writable ?List<int> $items): void {
    if ($items != null) { $items->add(9); }
}
function appendCount(writable List<int> $items, List<int> $counted): void {
    $items->add($counted->count);
}
function make(int $size): List<int> {
    writable List<int> $made = [];
    for (let writable $step = 0; $step < $size; $step++) { $made->add($step); }
    return $made;
}
function maybe(bool $present): ?List<int> { return $present ? [1] : null; }
function setFirst(writable WritableArrayRegion<int> $region): void { $region[0] = 9; }
function setElement(writable int[] $items): void { $items[0] = 9; }
function view(writable int[] $items): WritableArrayRegion<int> {
    return $items->getWritableRegion(0, 1);
}
function keep(writable List<WritableArrayRegion<int>> $kept, writable int[] $items): void {
    $kept->add($items->getWritableRegion(0, 1));
}
"#;

const LOCALS: &str = "
    writable List<int> $a = [1];
    writable List<int> $b = [2];
    List<int> $fixed = [3];
    writable int[] $m = [1];
    writable int[] $o = [2];
    let writable $lists = new Lists([1], [2]);
    let $closed = new Lists([1], [2]);
    writable List<WritableArrayRegion<int>> $kept = [];
";

fn program(body: &str) -> String {
    format!("{DECLARATIONS}\nfunction main(): void {{\n{LOCALS}\n{body}\n}}\n")
}

fn lower(source: &str) -> Result<mir::Program, Vec<doriac::diagnostics::Diagnostic>> {
    let hir = doriac::lower_source("places.doria", source)?;
    doriac::mir_lowering::lower_program(&hir)
}

fn assert_execution(body: &str, expected: &str) {
    let source = program(body);
    let program = lower(&source).unwrap_or_else(|error| panic!("{body}\n{error:#?}"));
    doriac::mir_validation::validate_program(&program)
        .unwrap_or_else(|error| panic!("{body}\n{error:?}"));
    let result = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        expected,
        "{body}"
    );
    for &profile in doriac::backend::NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&program, profile, expected);
    }
    if std::process::Command::new("php")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("PHP unavailable; compatibility execution skipped");
        return;
    }
    let php = doriac::codegen_php::generate(&program).unwrap();
    let script = format!(
        "{}\n__DoriaFunction_6d61696e();",
        php.strip_prefix("<?php").unwrap()
    );
    let result = php_execution::Script::new(&script)
        .command(&[])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{body}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        expected,
        "{body}"
    );
}

fn assert_refused(body: &str, code: &str) {
    let source = program(body);
    let (_, analysis) = doriac::analyze_source_for_ide("places.doria", &source).unwrap();
    let codes = analysis
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect::<Vec<_>>();
    assert_eq!(codes, [code], "{body}\n{:#?}", analysis.diagnostics);
}

#[test]
fn writing_through_a_chosen_value_changes_the_chosen_one() {
    assert_execution(
        r#"
    append(1 == 1 ? $a : $b);
    echo "conditional {$a->count},{$b->count}\n";
    append(1 == 2 ? $a : (1 == 1 ? $b : $a));
    echo "nested {$a->count},{$b->count}\n";
    append(match (true) { 1 == 2 => $a, default => $b });
    echo "match {$a->count},{$b->count}\n";
    append(when (1 == 1) { return $a; } else { return $b; });
    echo "when {$a->count},{$b->count}\n";
    append(1 == 1 ? $lists->open : $a);
    echo "property {$lists->open->count},{$a->count}\n";
    appendIfPresent(1 == 1 ? $a : null);
    appendIfPresent(1 == 2 ? $a : null);
    for (let writable $turn = 0; $turn < 4; $turn++) {
        appendIfPresent($turn == 1 ? $b : null);
        appendIfPresent($turn == 2 ? $lists->open : null);
        appendIfPresent($turn == 3 ? make(2) : null);
    }
    echo "present {$b->count},{$lists->open->count}\n";
    echo "nullable {$a->count}\n";
    appendCount(1 == 1 ? $a : $b, $fixed);
    echo "beside {$a->count},{$b->count}\n";
    setElement(1 == 2 ? $m : $o);
    echo "array {$m[0]},{$o[0]}\n";
    setFirst(1 == 1 ? $m->getWritableRegion(0, 1) : $o->getWritableRegion(0, 1));
    echo "region {$m[0]},{$o[0]}\n";
    for (let writable $step = 5; $step < 7; $step++) {
        let writable $chosen = view($step == 5 ? $m : $o);
        $chosen[0] = $step;
    }
    echo "returned {$m[0]},{$o[0]}\n";
"#,
        "conditional 2,1\nnested 2,2\nmatch 2,3\nwhen 3,3\nproperty 2,3\npresent 4,3\nnullable 4\n\
         beside 5,4\narray 1,9\nregion 9,9\nreturned 5,6\n",
    );
}

#[test]
fn a_chosen_value_that_a_branch_makes_can_be_written() {
    assert_execution(
        r#"
    for (let writable $turn = 0; $turn < 3; $turn++) {
        append($turn == 0 ? [1] : [2]);
        append($turn == 1 ? make(2) : $a);
        append(maybe($turn == 2) ?? $b);
        append(match ($turn) { 0 => make(1), default => $b });
        append(when ($turn == 0) { return $a; } else { return make(3); });
    }
    echo "{$a->count},{$b->count}\n";
"#,
        "4,5\n",
    );
}

#[test]
fn every_branch_of_a_written_choice_must_be_writable() {
    for (body, code) in [
        ("append(1 == 1 ? $a : $fixed);", "E0479"),
        ("append(1 == 1 ? $lists->fixed : $a);", "E0479"),
        ("append(1 == 1 ? $a : $closed->open);", "E0479"),
        ("append(maybe(false) ?? $lists->fixed);", "E0479"),
        (
            "append(match (true) { 1 == 2 => $a, default => $lists->fixed });",
            "E0479",
        ),
        (
            "append(when (1 == 2) { return $a; } else { return $lists->fixed; });",
            "E0479",
        ),
        (
            "append(1 == 1 ? $a : (1 == 2 ? $b : $lists->fixed));",
            "E0479",
        ),
        ("appendCount(1 == 1 ? $a : $b, $a);", "E0477"),
        ("appendCount(1 == 1 ? $a : $b, $b);", "E0477"),
        (
            "foreach ($b as int $value) { append(1 == 1 ? $a : $b); }",
            "E0477",
        ),
    ] {
        assert_refused(body, code);
    }
}

#[test]
fn a_borrow_kept_from_a_choice_keeps_every_candidate() {
    for (body, code) in [
        (
            "keep($kept, 1 == 1 ? $m : $o); $m[0] = 3; echo $kept[0][0];",
            "E0763",
        ),
        (
            "keep($kept, 1 == 1 ? $m : $o); $o[0] = 3; echo $kept[0][0];",
            "E0763",
        ),
        (
            "{ writable int[] $inner = [4]; keep($kept, 1 == 1 ? $m : $inner); } echo $kept[0][0];",
            "E0762",
        ),
        (
            "let writable $seen = view(1 == 1 ? $m : $o); $o[0] = 3; echo $seen[0];",
            "E0763",
        ),
    ] {
        assert_refused(body, code);
    }
}

#[test]
fn a_writable_loop_reaches_a_region_nested_in_other_collections() {
    assert_execution(
        r#"
    writable int[] $n = [1, 1];
    {
        writable Dictionary<string, List<WritableArrayRegion<int>>> $named =
            ["a" => [$n->getWritableRegion(0, 2)]];
        foreach ($named["a"][0] as writable int $value) { $value += 1; }
        foreach ($named["a"][0]->getWritableRegion(0, 1) as writable int $value) { $value += 5; }
        foreach ($named["a"][0] as int $value) { echo "{$value};"; }
    }
    echo "{$n[0]},{$n[1]}\n";
"#,
        "7;2;7,2\n",
    );
}

#[test]
fn a_writable_branch_result_needs_a_writable_source_in_every_branch() {
    let valid = lower(&program("append(1 == 1 ? $a : $b);")).unwrap();
    doriac::mir_validation::validate_program(&valid).unwrap();
    let main = valid
        .functions
        .iter()
        .position(|function| function.name == "main")
        .unwrap();
    let result = valid.functions[main]
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { result, .. } => Some(*result),
            _ => None,
        })
        .unwrap();
    assert!(valid.functions[main].locals[result.0].writable);

    let refusal = |change: &dyn Fn(&mut Vec<mir::Local>)| {
        let mut changed = valid.clone();
        change(&mut changed.functions[main].locals);
        doriac::mir_validation::validate_program(&changed)
            .unwrap_err()
            .message
    };
    let readonly_source = refusal(&|locals| {
        let source = locals.iter_mut().find(|local| local.name == "b").unwrap();
        source.writable = false;
    });
    assert!(readonly_source.contains("writable"), "{readonly_source}");
    let named = refusal(&|locals| locals[result.0].synthetic = false);
    assert!(
        named.contains("match result plan must target a synthetic local"),
        "{named}"
    );
}

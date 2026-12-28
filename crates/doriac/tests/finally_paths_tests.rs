//! The ways through `finally` blocks: loops, errors a `finally` raises, and
//! blocks inside each other.

#[path = "common/execution_directory.rs"]
mod execution_directory;
#[path = "common/native_execution.rs"]
mod native_execution;

use doriac::backend::{BackendTarget, NativeProfile};
use doriac::mir;

const DECLARATIONS: &str = r#"
class Bad implements Error { function __construct(string $message) {} }
function hit(int $number, int $at): void throws Bad
{
    if ($number == $at) { throw new Bad("bad {$number}"); }
}
"#;

fn assert_parity(body: &str, expected: &str) {
    let source = format!("{DECLARATIONS}\n{body}");
    let program = doriac::lower_source_to_mir("finally-paths.doria", &source).unwrap();
    let output = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(output.exit_status, 0, "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    for &profile in NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&program, profile, expected);
    }
    let output = doriac::compile_source("finally-paths.doria", source, BackendTarget::Php).unwrap();
    let directory = native_execution::ExecutionDirectory::new();
    let path = directory.path().join("paths.php");
    doriac::backend::publish_output(&path, output).unwrap();
    let result = std::process::Command::new("php")
        .arg(path)
        .current_dir(directory.path())
        .output()
        .expect("PHP is required for finally parity");
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(String::from_utf8_lossy(&result.stdout), expected);
}

fn finalizers(program: &mir::Program) -> Vec<&mir::FinalizerRegionPlan> {
    program
        .functions
        .iter()
        .flat_map(|function| &function.blocks)
        .flat_map(|block| &block.statements)
        .filter_map(|statement| match statement {
            mir::Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => Some(plan),
            _ => None,
        })
        .collect()
}

#[test]
fn loops_go_on_and_stop_through_finally_blocks() {
    let mut body = String::new();
    let mut calls = String::new();
    let mut expected = String::new();
    for (index, (open, close)) in [
        ("foreach ([1, 2, 3] as int $n) {", "}"),
        ("for (let writable $n = 1; $n <= 3; $n++) {", "}"),
        ("let writable $n = 0; while ($n < 3) { $n++;", "}"),
        ("let writable $n = 0; do { $n++;", "} while ($n < 3);"),
    ]
    .into_iter()
    .enumerate()
    {
        for (kind, control, output) in [
            ("On", "continue", "1. f. g. | f. g. | 3. f. g. | "),
            ("Out", "break", "1. f. g. | f. g. | "),
        ] {
            let name = format!("loop{kind}{index}");
            // The first form leaves two blocks. The second is itself inside a
            // `finally`, which the loop does not leave.
            let inner = format!(
                "{open}
        try {{
            try {{
                if ($n == 2) {{ {control}; }}
                echo \"{{$n}}. \";
            }} finally {{ echo \"f. \"; }}
        }} finally {{ echo \"g. | \"; }}
    {close}"
            );
            body.push_str(&format!(
                "function {name}(): void {{\n    {inner}\n}}\nfunction {name}Inside(): void {{\n    try {{ echo \"t \"; }} finally {{ {inner} }}\n}}\n"
            ));
            calls.push_str(&format!(
                "{name}(); echo \"\\n\"; {name}Inside(); echo \"\\n\";\n"
            ));
            expected.push_str(&format!("{output}\nt {output}\n"));
        }
    }
    assert_parity(
        &format!("{body}\nfunction main(): void {{ {calls} }}"),
        &expected,
    );
}

#[test]
fn a_loop_starts_its_try_again_after_a_finally_failed() {
    assert_parity(
        r#"
function main(): void
{
    foreach ([1, 2, 3] as int $n) {
        try {
            try {
                echo "try {$n}, ";
            } finally {
                hit($n, 2);
                echo "done {$n}, ";
            }
        } catch (Bad $error) {
            echo "{$error->message}, ";
        } finally {
            echo "end {$n}\n";
        }
    }
}
"#,
        "try 1, done 1, end 1\ntry 2, bad 2, end 2\ntry 3, done 3, end 3\n",
    );
}

#[test]
fn an_error_passes_every_finally_around_the_one_that_raised_it() {
    assert_parity(
        r#"
function run(int $at): void throws Bad
{
    try {
        hit(1, $at);
        hit(2, $at);
    } catch (Bad $error) {
        try {
            echo "caught {$error->message}, ";
        } finally {
            try {
                hit(1, $at);
                echo "kept, ";
            } finally {
                echo "inner, ";
            }
        }
    } finally {
        echo "outer, ";
    }
}
function main(): void
{
    foreach ([0, 1, 2] as int $at) {
        try { run($at); echo "ended\n"; } catch (Bad $error) { echo "{$error->message}\n"; }
    }
}
"#,
        "outer, ended\n\
         caught bad 1, inner, outer, bad 1\n\
         caught bad 2, kept, inner, outer, ended\n",
    );
}

#[test]
fn blocks_inside_each_other_grow_evenly() {
    let blocks = |levels: usize| {
        let source = format!(
            "function main(): void {{ {}echo \"in\";{} }}",
            "try { ".repeat(levels),
            " } finally { echo \".\"; }".repeat(levels),
        );
        let program = doriac::lower_source_to_mir("nested.doria", &source).unwrap();
        assert!(finalizers(&program)
            .iter()
            .all(|finalizer| finalizer.exits.len() == 2));
        program
            .functions
            .iter()
            .map(|function| function.blocks.len())
            .sum::<usize>()
    };
    let (ten, twenty, thirty) = (blocks(10), blocks(20), blocks(30));
    assert_eq!(thirty - twenty, twenty - ten);
}

#[test]
fn blocks_inside_the_finally_of_another_do_not_multiply() {
    let blocks = |levels: usize| {
        let source = format!(
            "function main(): void {{ {}echo \"in\";{} }}",
            "try { echo \"on\"; } finally { ".repeat(levels),
            " }".repeat(levels),
        );
        let program = doriac::lower_source_to_mir("nested.doria", &source).unwrap();
        program
            .functions
            .iter()
            .map(|function| function.blocks.len())
            .sum::<usize>() as i64
    };
    // The failure of one block passes every block around it once, so a level
    // adds a little more than the one before, and always the same amount more.
    let counts = (2..8).map(blocks).collect::<Vec<_>>();
    let added = counts
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect::<Vec<_>>();
    let more = added
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect::<Vec<_>>();
    assert!(more.iter().all(|step| *step == more[0]), "{counts:?}");
}

#[test]
fn a_failing_finally_destroys_everything_that_was_pending() {
    assert_parity(
        r#"
class Item
{
    function __construct(string $name) {}
    function __destruct(): void { try { echo "-{$this->name} "; } catch (Error $error) {} }
}
class Lost implements Error
{
    function __construct(string $message) {}
    function __destruct(): void { try { echo "-{$this->message} "; } catch (Error $error) {} }
}
function lose(string $name, bool $now): void throws Lost { if ($now) { throw new Lost($name); } }
function run(int $at): Item throws Bad, Lost
{
    try {
        lose("first", $at % 2 == 1);
        return new Item("result");
    } finally {
        let $outer = new Item("outer");
        try {
            lose("second", $at % 4 >= 2);
        } finally {
            let $inner = new Item("inner");
            hit(1, $at / 4);
            echo "done ";
        }
    }
}
function main(): void
{
    for (let writable $at = 0; $at < 8; $at++) {
        try { let $item = run($at); echo "got "; }
        catch (Bad $error) { echo "{$error->message} "; }
        catch (Lost $error) { echo "lost {$error->message} "; }
        echo "\n";
    }
}
"#,
        "done -inner -outer got -result \n\
         done -inner -outer lost first -first \n\
         -result done -inner -outer lost second -second \n\
         -first done -inner -outer lost second -second \n\
         -result -inner -outer bad 1 \n\
         -first -inner -outer bad 1 \n\
         -result -second -inner -outer bad 1 \n\
         -first -second -inner -outer bad 1 \n",
    );
}

#[test]
fn a_finally_is_checked_for_each_state_it_is_entered_in() {
    let codes = |first: &str, second: &str| {
        let source = format!(
            r#"
{DECLARATIONS}
class Item {{ function __construct(string $name) {{}} }}
function keep(take Item $item): void {{}}
function run(int $at): void throws Bad
{{
    let $item = new Item("item");
    try {{
        hit(1, $at);
        {first}
        hit(2, $at);
        {second}
        hit(3, $at);
    }} finally {{
        echo $item->name;
    }}
}}
function main(): void {{}}
"#
        );
        match doriac::check_source("finally-states.doria", &source) {
            Ok(_) => Vec::new(),
            Err(diagnostics) => diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
        }
    };
    // Only some of the ways into the block have given the value away.
    assert!(codes("", "").is_empty());
    let last = codes("", "keep($item);");
    assert_eq!(last.len(), 1, "{last:?}");
    assert_eq!(codes("keep($item);", ""), last);
}

#[test]
fn the_cases_of_a_failing_finally_join_before_its_error_goes_on() {
    let program = doriac::lower_source_to_mir(
        "joined-cases.doria",
        "function main(): void { try { echo \"a\"; } finally { echo \"b\"; } }",
    )
    .unwrap();
    let replacement = &finalizers(&program)[0].replacements[0];
    let entries = replacement
        .cases
        .iter()
        .map(|case| case.entry)
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    let function = program
        .functions
        .iter()
        .position(|function| function.name == "main")
        .unwrap();
    let mir::Terminator::Jump(joined) = program.functions[function].blocks[entries[0].0].terminator
    else {
        panic!("a case goes on to the block they share");
    };
    let refused = |change: &dyn Fn(&mut mir::Function)| {
        let mut program = program.clone();
        change(&mut program.functions[function]);
        doriac::mir_validation::validate_program(&program)
            .expect_err("cases that do not join must be refused")
            .message
    };
    let apart = refused(&|function| {
        let copy = mir::BlockId(function.blocks.len());
        let mut block = function.blocks[joined.0].clone();
        block.id = copy;
        function.blocks.push(block);
        function.blocks[entries[1].0].terminator = mir::Terminator::Jump(copy);
    });
    assert!(apart.contains("cases do not join"), "{apart}");
    let kept = refused(&|function| {
        function.blocks[joined.0]
            .statements
            .retain(|statement| !matches!(statement, mir::Statement::AssignLocal { .. }));
    });
    assert!(kept.contains("is not forwarded"), "{kept}");
}

#[test]
fn places_that_leave_alike_share_one_exit() {
    let source = r#"
function main(): void
{
    foreach ([1, 2, 3] as int $n) {
        try {
            if ($n == 1) { continue; }
            if ($n == 2) { continue; }
            echo "last";
        } finally {
            echo ".";
        }
    }
}
"#;
    let program = doriac::lower_source_to_mir("shared-exits.doria", source).unwrap();
    let plans = finalizers(&program);
    let sources = plans[0]
        .exits
        .iter()
        .map(|exit| (exit.kind, exit.sources.len()))
        .collect::<Vec<_>>();
    assert!(
        matches!(
            sources[..],
            [
                (mir::StructuredExitKind::Continue, 2),
                (mir::StructuredExitKind::Normal, 1),
                (mir::StructuredExitKind::CheckedError { .. }, 1)
            ]
        ),
        "{sources:?}"
    );

    let edit = |change: &dyn Fn(&mut mir::FinalizerRegionPlan)| {
        let mut program = program.clone();
        let plan = program
            .functions
            .iter_mut()
            .flat_map(|function| &mut function.blocks)
            .flat_map(|block| &mut block.statements)
            .find_map(|statement| match statement {
                mir::Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => {
                    Some(plan)
                }
                _ => None,
            })
            .unwrap();
        change(plan);
        doriac::mir_validation::validate_program(&program)
            .expect_err("a changed exit table must be refused")
            .message
    };
    let nothing = edit(&|plan| plan.exits[0].sources.clear());
    assert!(nothing.contains("an exit nothing takes"), "{nothing}");
    let twice = edit(&|plan| {
        let source = plan.exits[0].sources[0];
        plan.exits[1].sources.push(source);
    });
    assert!(
        twice.contains("repeats a structured-exit source"),
        "{twice}"
    );
    let swapped = edit(&|plan| {
        let source = plan.exits[0].sources.pop().unwrap();
        plan.exits[1].sources.push(source);
    });
    assert!(swapped.contains("does not select"), "{swapped}");
}

#[test]
fn an_outer_catch_takes_the_error_of_an_inner_finally() {
    // The inner `catch` stands before its own `finally`, so what the `finally`
    // raises goes to the outer one, where the property has no value.
    let diagnostics = doriac::check_source(
        "outer-catch.doria",
        r#"
use Doria\Std\Io\IoError;
class Failure implements Error { function __construct(string $message) {} }
class Holder
{
    string $name;
    function __construct(bool $fail) throws Failure
    {
        try {
            try {
                echo "in";
                if ($fail) { throw new Failure("failed"); }
                $this->name = "name";
            } catch (IoError $error) {
                panic("inner");
            } finally {
                echo "finally";
            }
        } catch (IoError $error) {
        }
    }
}
function main(): void {}
"#,
    )
    .expect_err("the outer catch can finish without the property");
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0500"]
    );
}

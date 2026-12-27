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

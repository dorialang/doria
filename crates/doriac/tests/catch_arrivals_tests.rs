//! What a `catch` clause may use: the values that every place it handles
//! still holds.

#[path = "common/execution_directory.rs"]
mod execution_directory;
#[path = "common/native_execution.rs"]
mod native_execution;

use doriac::backend::{BackendTarget, NativeProfile};
use doriac::mir;

const DECLARATIONS: &str = r#"
class Odd implements Error { function __construct(string $message) {} }
class Other implements Error { function __construct(string $message) {} }
class Box { function __construct(int $size) {} }
function eat(take Box $box): void { echo "eat {$box->size};"; }
function odd(int $number): int throws Odd
{
    if ($number == 1) { throw new Odd("odd"); }
    return $number;
}
function other(int $number): int throws Other
{
    if ($number == 2) { throw new Other("other"); }
    return $number;
}
function both(int $number): void throws Odd, Other { odd($number); other($number); }
"#;

fn assert_parity(body: &str, expected: &str) {
    let source = format!("{DECLARATIONS}\n{body}");
    let program = doriac::lower_source_to_mir("catch-arrivals.doria", &source).unwrap();
    // The interpreter runs no unsafe code.
    if !body.contains("unsafe") {
        let output = doriac::mir_interpreter::interpret(&program).unwrap();
        assert_eq!(output.exit_status, 0, "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
    for &profile in NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&program, profile, expected);
    }
    let output =
        doriac::compile_source("catch-arrivals.doria", source, BackendTarget::Php).unwrap();
    let directory = native_execution::ExecutionDirectory::new();
    let path = directory.path().join("arrivals.php");
    doriac::backend::publish_output(&path, output).unwrap();
    let result = std::process::Command::new("php")
        .arg(path)
        .current_dir(directory.path())
        .output()
        .expect("PHP is required for catch parity");
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(String::from_utf8_lossy(&result.stdout), expected);
}

fn arrivals(program: &mir::Program, function: &str) -> usize {
    program
        .functions
        .iter()
        .find(|candidate| candidate.name == function)
        .unwrap()
        .structure
        .arrivals
        .len()
}

const RUN: &str = r#"
function main(): void
{
    foreach (0..<3 as int $number) { run($number); echo "\n"; }
}
"#;

#[test]
fn a_clause_uses_what_the_places_it_handles_still_hold() {
    // Writing in `eat` can fail after it took the box, which no clause here
    // handles.
    assert_parity(
        &format!(
            r#"
function run(int $number): void
{{
    let $box = new Box(1);
    try {{
        odd($number);
        eat($box);
    }} catch (Odd $error) {{
        echo "{{$error->message}};";
        eat($box);
    }}
}}
{RUN}"#
        ),
        "eat 1;\nodd;eat 1;\neat 1;\n",
    );
}

#[test]
fn each_of_several_clauses_follows_its_own_places() {
    assert_parity(
        &format!(
            r#"
function run(int $number): void
{{
    let $box = new Box(2);
    let $spare = new Box(3);
    try {{
        both($number);
        eat($box);
        other($number + 2);
        eat($spare);
    }} catch (Odd $error) {{
        echo "first {{$error->message}};";
        eat($box);
        eat($spare);
    }} catch (Other $error) {{
        echo "second;";
        eat($spare);
    }}
}}
{RUN}"#
        ),
        "eat 2;second;eat 3;\nfirst odd;eat 2;eat 3;\nsecond;eat 3;\n",
    );
}

#[test]
fn an_error_passes_an_inner_statement_to_the_clause_that_handles_it() {
    for finally in ["", "finally { echo \"finally;\"; }"] {
        let passed = if finally.is_empty() { "" } else { "finally;" };
        assert_parity(
            &format!(
                r#"
function run(int $number): void
{{
    let $box = new Box(4);
    try {{
        try {{
            odd($number);
            eat($box);
            other($number);
        }} catch (Other $error) {{
            echo "inner {{$error->message}};";
        }} {finally}
    }} catch (Odd $error) {{
        echo "outer {{$error->message}};";
        eat($box);
    }}
}}
{RUN}"#
            ),
            &format!("eat 4;{passed}\n{passed}outer odd;eat 4;\neat 4;inner other;{passed}\n"),
        );
    }
}

#[test]
fn an_error_of_a_finally_block_enters_the_clause_that_handles_it() {
    assert_parity(
        &format!(
            r#"
function run(int $number): void
{{
    let $box = new Box(5);
    try {{
        try {{
            other($number);
        }} finally {{
            odd($number);
        }}
        eat($box);
    }} catch (Odd $error) {{
        echo "odd;";
        eat($box);
    }} catch (Other $error) {{
        echo "other;";
        eat($box);
    }}
}}
{RUN}"#
        ),
        "eat 5;\nodd;eat 5;\nother;eat 5;\n",
    );
}

#[test]
fn every_kind_of_operation_enters_only_the_clauses_for_its_errors() {
    let operations = [
        "if ($number == 1) { throw new Odd(\"thrown\"); }",
        "let $sum = odd($number) + odd(0);",
        "let $made = new Made($number);",
        "let $maker = new Maker(); $maker->go($number);",
        "Goes $maker = new Maker(); $maker->go($number);",
        "let $maker = new Maker(); let $value = $maker->value;",
        "same<string>(\"value\", $number);",
        "let $call = fn(int $value) => odd($value); $call($number);",
        "let $all = [0, $number]->map(fn(int $value) => odd($value));",
        "let $text = \"value {odd($number)}\";",
        "let $chosen = $number == 1 ? odd($number) : 0;",
        "int $chosen = when ($number == 1) { return odd($number); } else { return 0; };",
        "let writable $next = 0; while (odd($next) < $number) { $next++; }",
    ];
    for operation in operations {
        assert_parity(
            &format!(
                r#"
interface Goes {{ function go(int $number): int throws Odd; }}
class Maker implements Goes
{{
    int $value {{ get throws Odd {{ return odd(1); }} }}
    function go(int $number): int throws Odd {{ return odd($number); }}
}}
class Made
{{
    int $kept;
    function __construct(parameter int $number) throws Odd {{ $this->kept = odd($number); }}
}}
function same<T>(T $value, int $number): int throws Odd {{ return odd($number); }}
function run(int $number): void
{{
    let $box = new Box(6);
    try {{
        {operation}
        eat($box);
    }} catch (Odd $error) {{
        eat($box);
    }}
}}
function main(): void {{ run(0); run(1); }}
"#
            ),
            "eat 6;eat 6;",
        );
    }
}

#[test]
fn unsafe_code_enters_the_clauses_of_the_statement_around_it() {
    assert_parity(
        r#"
function run(int $number): void
{
    let $box = new Box(9);
    try {
        unsafe { odd($number); }
        eat($box);
        unsafe { other($number); }
    } catch (Odd $error) {
        echo "odd;";
        eat($box);
    } catch (Other $error) {
        echo "other;";
    }
}
function main(): void { run(0); run(1); run(2); }
"#,
        "eat 9;odd;eat 9;eat 9;other;",
    );
}

#[test]
fn input_and_output_errors_enter_their_own_clause() {
    assert_parity(
        r#"
function run(int $number): void
{
    let $box = new Box(7);
    try {
        odd($number);
        eat($box);
        let $text = read_file("missing-file");
    } catch (Odd $error) {
        echo "odd;";
        eat($box);
    } catch (Doria\Std\Io\IoError $error) {
        echo "io;";
    }
}
function main(): void { run(0); run(1); }
"#,
        "eat 7;io;odd;eat 7;",
    );
}

#[test]
fn a_clause_cannot_use_what_one_of_its_places_gave_away() {
    let source = format!(
        r#"{DECLARATIONS}
function run(int $number): void
{{
    let $box = new Box(8);
    try {{
        odd($number);
        eat($box);
        odd($number + 1);
    }} catch (Odd $error) {{
        eat($box);
    }}
}}
function main(): void {{ run(0); }}
"#
    );
    let diagnostics = doriac::check_source("catch-arrivals.doria", source)
        .expect_err("the second call fails after the box was given away");
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0470"]
    );
}

#[test]
fn places_that_raise_the_same_errors_share_one_dispatcher() {
    let source = format!(
        r#"{DECLARATIONS}
function run(int $number): void
{{
    try {{
        odd($number); odd($number); odd($number);
        other($number); other($number);
        both($number);
    }} catch (Odd $error) {{
    }} catch (Other $error) {{
    }}
}}
function main(): void {{ run(0); }}
"#
    );
    let program = doriac::lower_source_to_mir("catch-arrivals.doria", source).unwrap();
    assert_eq!(arrivals(&program, "run"), 2);
}

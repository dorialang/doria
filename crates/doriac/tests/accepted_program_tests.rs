//! Programs the check accepts are built and run by every output.

#[path = "common/execution_directory.rs"]
mod execution_directory;
#[path = "common/native_execution.rs"]
mod native_execution;

use doriac::backend::{BackendTarget, NativeProfile};

fn assert_runs(source: &str, expected: &str) {
    let program = doriac::lower_source_to_mir("accepted.doria", source)
        .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
    let output = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(output.exit_status, 0, "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    for &profile in NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&program, profile, expected);
    }
    let output = doriac::compile_source("accepted.doria", source, BackendTarget::Php).unwrap();
    let directory = native_execution::ExecutionDirectory::new();
    let path = directory.path().join("accepted.php");
    doriac::backend::publish_output(&path, output).unwrap();
    let result = std::process::Command::new("php")
        .arg(path)
        .current_dir(directory.path())
        .output()
        .expect("PHP is required for output parity");
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(String::from_utf8_lossy(&result.stdout), expected);
}

#[test]
fn a_property_is_written_through_a_variable_a_test_narrowed() {
    assert_runs(
        r#"
class Counter
{
    writable int $value = 3;
    writable List<int> $seen = [];
}
function raise(writable ?Counter $counter): void
{
    if ($counter != null) { $counter->value = $counter->value * 3; }
}
function main(): void
{
    writable ?Counter $counter = new Counter();
    if ($counter != null) {
        $counter->value += 1;
        $counter->value++;
        $counter->seen = [7, 8];
        $counter->seen[0] = 9;
        $counter->seen->add($counter->value);
    }
    raise($counter);
    if ($counter != null) {
        echo "{$counter->value} {$counter->seen[0]} {$counter->seen->count}\n";
    }
}
"#,
        "15 9 3\n",
    );
}

#[test]
fn a_function_literal_takes_the_type_of_the_collection_that_stores_it() {
    assert_runs(
        r#"
function main(): void
{
    writable List<function once(): int> $list = [fn() => 1, fn() => 2];
    $list->add(fn() => 3);
    $list->insertAt(0, fn() => 4);
    writable Dictionary<string, function once(): int> $named = ["a" => fn() => 5];
    $named->set("b", fn() => 6);
    $named["c"] = fn() => 7;
    let $last = $list->removeAt(3);
    echo "{$last()} {$list->count} {$named->count}\n";
}
"#,
        "3 3 3\n",
    );
}

#[test]
fn one_null_starts_several_variables_of_any_nullable_type() {
    assert_runs(
        r#"
interface Shape { function area(): int; }
class Square implements Shape { function area(): int { return 4; } }
enum Message { case Text(string $text); case None; }
function main(): void
{
    writable ?Shape $first, $second = null;
    writable ?Message $left, $right = null;
    writable ?function(): int $run, $rest = null;
    $first = new Square();
    $left = Message::Text("t");
    $run = fn() => 5;
    if ($first != null) { echo $first->area(); }
    if ($run != null) { echo $run(); }
    echo " {$second == null} {$left != null} {$right == null} {$rest == null}\n";
}
"#,
        "45 true true true true\n",
    );
}

#[test]
fn a_closure_that_gives_a_captured_value_away_runs_once() {
    for body in [
        "let $moved = $values; return $moved->count;",
        "let $moved = [$values]; return $moved->count;",
        "let $moved = match (1) { 1 => $values, default => [] }; return $moved->count;",
        "writable List<int> $moved = []; $moved = $values; return $moved->count;",
    ] {
        let closure = format!("function(): int with (take $values) {{ {body} }}");
        assert_runs(
            &format!(
                "function main(): void {{ List<int> $values = [7]; let $run = {closure}; echo $run(); }}"
            ),
            "1",
        );
        let errors = doriac::check_source(
            "once.doria",
            format!(
                "function main(): void {{ List<int> $values = [7]; let $run = {closure}; echo $run(); echo $run(); }}"
            ),
        )
        .expect_err("the second call has nothing left to give");
        assert!(
            errors.iter().any(|error| error.code == "E0655"),
            "{errors:#?}"
        );
    }
}

#[test]
fn a_value_may_read_the_object_a_test_narrowed_and_it_is_stored_in() {
    let classes = r#"
class Inner { writable int $value = 2; }
open class Base {}
class Outer extends Base {
    writable int $value = 5;
    writable List<int> $seen = [1];
    writable Inner $inner = new Inner();
}
"#;
    for (declaration, test) in [
        ("writable ?Outer $o = new Outer();", "$o != null"),
        ("writable Base $o = new Outer();", "$o is Outer"),
        ("writable ?Base $o = new Outer();", "$o is Outer"),
    ] {
        assert_runs(
            &format!(
                r#"{classes}
function main(): void
{{
    {declaration}
    if ({test}) {{
        $o->value = $o->value * 3;
        $o->value += $o->value;
        $o->value++;
        $o->inner->value = $o->inner->value + $o->value;
        $o->inner->value += $o->inner->value;
        $o->seen[0] = $o->value;
        $o->seen = [$o->value, $o->inner->value];
        echo "{{$o->value}} {{$o->inner->value}} {{$o->seen[0]}} {{$o->seen[1]}}\n";
    }}
}}
"#
            ),
            "31 66 31 66\n",
        );
    }
}

#[test]
fn a_collection_method_may_read_the_object_a_test_narrowed_and_it_changes() {
    let classes = r#"
open class Base {}
class Outer extends Base {
    writable int $value = 1;
    writable List<int> $list = [4, 5, 6];
    writable Set<int> $set = Set::from([7]);
    writable Dictionary<string, int> $names = ["a" => 9];
    writable Deque<int> $deque = Deque::from([3]);
}
"#;
    for (declaration, test) in [
        ("writable ?Outer $o = new Outer();", "$o != null"),
        ("writable Base $o = new Outer();", "$o is Outer"),
        ("writable ?Base $o = new Outer();", "$o is Outer"),
    ] {
        assert_runs(
            &format!(
                r#"{classes}
function main(): void
{{
    {declaration}
    if ({test}) {{
        $o->list->add($o->value);
        $o->list->insertAt($o->value, $o->value + 3);
        let $removed = $o->list->removeAt($o->value + 1);
        $o->set->add($o->value);
        $o->names->set("b", $o->value + $removed);
        let $old = $o->names->remove("a") ?? $o->value;
        $o->deque->pushBack($o->value + $old);
        let $first = $o->deque->popFront() ?? $o->value;
        echo "{{$o->list->count}} {{$o->list[1]}} {{$removed}} {{$o->set->count}} {{$old}} {{$first}} {{$o->deque->count}}\n";
    }}
}}
"#
            ),
            "4 4 5 2 9 3 1\n",
        );
    }
}

const STORE: &str = r#"
class Part { writable int $size = 1; writable function grow(): void { $this->size++; } }
class Store
{
    writable int $value = 1;
    writable List<int> $list = [1, 5, 6];
    writable List<string> $names = ["x", "y"];
    writable List<List<int>> $rows = [[1, 2], [3]];
    writable Dictionary<string, int> $counts = ["a" => 1];
    writable Set<int> $set = Set::from([1, 2]);
    writable Deque<int> $deque = Deque::from([4]);
    writable List<Part> $parts = [new Part(), new Part()];

    function sum(): int { return $this->value + $this->list->count; }
    function key(): string { return "k{$this->counts->count}"; }
    writable function last(): int { return $this->list->removeAt($this->list->count - 1); }
}
"#;

/// A change of a collection inside an object computes its operands before it
/// begins, so they may read the collection or call the object.
#[test]
fn a_collection_in_an_object_is_changed_with_what_it_holds() {
    let mut body = String::new();
    let mut expected = String::new();
    for (change, shown, value) in [
        (
            "$s->list->add($s->list->count);",
            "{$s->list->count}{$s->list[3]}",
            "43",
        ),
        ("$s->list->add($s->sum());", "{$s->list[3]}", "4"),
        (
            "$s->list->add($s->list->count > 2 ? $s->list[1] : 0);",
            "{$s->list[3]}",
            "5",
        ),
        (
            "$s->list->insertAt($s->value, $s->list->count);",
            "{$s->list[1]}",
            "3",
        ),
        (
            "$s->list->add($s->list->removeAt(0));",
            "{$s->list->count}{$s->list[2]}",
            "31",
        ),
        ("echo $s->last();", "{$s->list->count}", "62"),
        (
            "$s->list[$s->list->count - 1] = $s->value;",
            "{$s->list[2]}",
            "1",
        ),
        ("$s->list[$s->list->count - 1] += 2;", "{$s->list[2]}", "8"),
        ("$s->list[$s->list->count - 1]++;", "{$s->list[2]}", "7"),
        ("$s->names->add($s->names[0]);", "{$s->names[2]}", "x"),
        (
            "$s->names->add(\"{$s->names->count}\");",
            "{$s->names[2]}",
            "2",
        ),
        (
            "if ($s->names->remove($s->names[0])) { echo 0; }",
            "{$s->names[0]}",
            "0y",
        ),
        (
            "$s->rows[0]->add($s->rows[1]->count);",
            "{$s->rows[0][2]}",
            "1",
        ),
        (
            "$s->rows[$s->rows->count - 1]->add(4);",
            "{$s->rows[1][1]}",
            "4",
        ),
        (
            "$s->rows[$s->rows->count - 1][$s->rows->count - 2] = 9;",
            "{$s->rows[1][0]}",
            "9",
        ),
        ("$s->rows->add([$s->rows->count]);", "{$s->rows[2][0]}", "2"),
        (
            "$s->counts->set($s->key(), $s->counts->count + 1);",
            "{$s->counts[\"k1\"]}",
            "2",
        ),
        (
            "$s->counts[\"k{$s->counts->count}\"] = 3;",
            "{$s->counts[\"k1\"]}",
            "3",
        ),
        (
            "echo $s->counts->remove(\"{$s->counts->count}\") ?? 0;",
            "{$s->counts->count}",
            "01",
        ),
        ("$s->set->remove($s->set->count);", "{$s->set->count}", "1"),
        (
            "$s->deque->pushBack($s->deque->count);",
            "{$s->deque->count}",
            "2",
        ),
        (
            "$s->parts[$s->parts->count - 1]->grow();",
            "{$s->parts[1]->size}",
            "2",
        ),
    ] {
        body += &format!("    {{ let writable $s = new Store(); {change} echo \"{shown};\"; }}\n");
        expected += &format!("{value};");
        body += &format!(
            "    {{ writable ?Store $s = new Store(); if ($s != null) {{ {change} echo \"{shown};\"; }} }}\n"
        );
        expected += &format!("{value};");
    }
    body += "    { let writable $rows = [[1], [2, 3]]; $rows[$rows->count - 2]->add($rows[1]->count); echo $rows[0][1]; }\n";
    expected += "2";
    assert_runs(
        &format!("{STORE}function main(): void\n{{\n{body}}}\n"),
        &expected,
    );
}

/// A function value also serves as a function type that asks less of it: one
/// that may be called repeatedly as `writable` or `once`, and one that raises
/// fewer errors as a type that names more.
#[test]
fn a_function_value_serves_every_function_type_it_satisfies() {
    let source = r#"
class Note { function __construct(string $text) {} }
class Refused implements Error { function __construct(string $message) {} }
class Job
{
    writable function writable(int): int $step = Job::make();
    static function make(): function(int): int { return fn(int $x) => $x + 1; }
    writable function go(): int { return ($this->step)(2); }
}
class Box
{
    function __construct(take function once(): string $read) {}
    consuming function open(): string { let $read = take $this->read; return $read(); }
}
interface Runner { function run(take function once(): int $work): int; }
class Direct implements Runner
{
    function run(take function once(): int $work): int { return $work(); }
}

function refuse(string $text): string throws Refused
{
    if ($text == "b") { throw new Refused($text); }
    return $text;
}
function reader(string $text): function(): string
{
    let $note = new Note($text);
    return function(): string with (take $note) { return $note->text; };
}
function pick(bool $present): ?function(): string { return $present ? reader("p") : null; }
function giveOnce(): function once(): string { function(): string $f = reader("g"); return $f; }
function repeat(writable function writable(): string $f): string { return $f() . $f(); }
function lend(?function writable(): string $f): int { return $f == null ? 0 : 1; }
function finish<T>(take function(): T $f): T { function once(): T $g = $f; return $g(); }

function main(): void
{
    { function(): string $f = reader("a"); function once(): string $g = $f; echo $g(); }
    { function(): string $f = reader("unused"); function once(): string $g = $f; }
    { function once(): string $g = reader("c"); echo $g(); }
    { echo giveOnce()(); }
    { writable function(): string $f = reader("r"); echo repeat($f); echo $f(); }
    { ?function(): string $f = reader("l"); echo lend($f); echo lend(null); if ($f != null) { echo $f(); } }
    {
        ?function once(): string $g = pick(true);
        ?function once(): string $h = pick(false);
        ?function once(): string $unused = pick(true);
        if ($g != null) { echo $g(); }
        echo $h == null;
    }
    {
        let writable $n = 0;
        {
            writable function writable(): int $f = function(): int with (writable $n) { $n++; return $n; };
            function once(): int $g = $f;
            echo $g();
        }
        echo $n;
    }
    {
        function(writable int): void $f = function(writable int $n): void { $n += 2; };
        writable function writable(writable int): void $g = $f;
        let writable $x = 1;
        $g($x);
        $g($x);
        echo $x;
    }
    {
        function(take Note): Note $f = fn(take Note $n) => $n;
        function once(take Note): Note $g = $f;
        echo $g(new Note("t"))->text;
    }
    {
        let $note = new Note("b");
        function(): string throws Refused $f = function(): string with (take $note) { return refuse($note->text); };
        function once(): string throws Error $g = $f;
        try { echo $g(); } catch (Error $e) { echo "!{$e->message}"; }
    }
    {
        writable List<function once(): string> $list = [];
        function(): string $f = reader("i");
        $list->add($f);
        let $first = $list->removeAt(0);
        echo $first();
    }
    {
        let $two = "xy"->length;
        function(): int $f = fn() => 1;
        function(): int $other = fn() => 2;
        function once(): int $g = $two == 2 ? $f : $other;
        echo $g();
        function(): int $h = fn() => 3;
        function once(): int $k = match ($two) { 2 => $h, default => fn() => 5 };
        echo $k();
    }
    { let writable $job = new Job(); echo $job->go(); echo $job->go(); }
    { let $box = new Box(reader("o")); echo $box->open(); }
    { Runner $runner = new Direct(); function(): int $f = fn() => 4; echo $runner->run($f); }
    { echo finish<int>(fn() => 6); echo finish<string>(reader("s")); }
}
"#;
    assert_runs(source, "acgrrr10lptrue115t!bi1333o46s");
}

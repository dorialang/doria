//! What a callable value holds is worked out from the bodies that can matter
//! to it. A build with debug assertions also works it out from every body and
//! stops where the two differ, so each program here only has to reach one of
//! the ways a value, a capture or a blocking site can come from another body.

fn check(source: &str) -> Vec<String> {
    let (_, analysis) = doriac::analyze_source_for_ide("callable-values.doria", source.to_string())
        .unwrap_or_else(|diagnostics| panic!("{source}\n{diagnostics:#?}"));
    let diagnostics = analysis.diagnostics.iter();
    diagnostics
        .map(|diagnostic| diagnostic.code.to_string())
        .collect()
}

fn accepted(source: &str) {
    assert_eq!(check(source), Vec::<String>::new(), "{source}");
}

fn refused(source: &str, code: &str) {
    assert_eq!(check(source), [code], "{source}");
}

#[test]
fn a_capture_comes_from_the_argument_of_a_call() {
    refused(
        r#"
        function same(int $v): int { return $v; }
        function make(int $by): function(int): int { return fn(int $x) with ($by) => $x * $by; }
        function main(): void
        {
            let $k = 3;
            let $f = make(same($k));
            echo "{$f(2)}\n";
        }
        "#,
        "E0658",
    );
}

#[test]
fn a_capture_comes_from_the_argument_of_a_callback() {
    refused(
        r#"
        function same(int $v): int { return $v; }
        function main(): void
        {
            let $k = 3;
            let $maker = function(int $x): function(): int { return fn() with ($x) => $x; };
            let $read = $maker(same($k));
            echo "{$read()}\n";
        }
        "#,
        "E0658",
    );
}

#[test]
fn a_capture_comes_from_the_result_of_a_callback() {
    accepted(
        r#"
        function pick(int $v): int { return $v; }
        function main(): void
        {
            let $given = 5;
            let $change = fn(int $x) => pick($x);
            let $made = $change($given);
            let $read = fn() with ($made) => $made;
            echo "{$read()}\n";
        }
        "#,
    );
}

#[test]
fn a_capture_comes_from_a_property() {
    accepted(
        r#"
        function same(int $v): int { return $v; }
        class Pair { function __construct(int $left) {} }
        function main(): void
        {
            let $k = 3;
            let $pair = new Pair(same($k));
            let $left = $pair->left;
            let $read = fn() with ($left) => $left;
            echo "{$read()}\n";
        }
        "#,
    );
}

#[test]
fn a_capture_comes_from_an_element() {
    accepted(
        r#"
        function same(int $v): int { return $v; }
        function main(): void
        {
            let $k = 3;
            let $all = [same($k), 4];
            let $one = $all[0];
            let $read = fn() with ($one) => $one;
            echo "{$read()}\n";
        }
        "#,
    );
}

#[test]
fn a_callee_puts_a_capture_into_a_lent_place() {
    accepted(
        r#"
        class Item { function __construct(int $id) {} }
        function put(writable int $place, int $value): void { $place = $value; }
        function use(function(): int $read): int { return $read(); }
        function main(): void
        {
            let $other = 4;
            let writable $slot = 1;
            put($slot, $other);
            let $read = fn() with ($slot) => $slot;
            echo "{$read()}\n";
        }
        "#,
    );
}

#[test]
fn a_callback_puts_a_capture_into_a_lent_place() {
    accepted(
        r#"
        function pick(int $v): int { return $v; }
        function main(): void
        {
            let $given = 5;
            let writable $kept = 1;
            let writable $store = function(int $x): void with (writable $kept) { $kept = pick($x); };
            $store($given);
            let $read = fn() with ($kept) => $kept;
            echo "{$read()}\n";
        }
        "#,
    );
}

#[test]
fn a_callable_passes_through_the_callers_of_a_body() {
    accepted(
        r#"
        function add(int $by): function(int): int { return fn(int $x) with (take $by) => $x + $by; }
        function pass(take function(int): int $change): function(int): int { return $change; }
        class Sum
        {
            int $base = 2;
            function(int): int $change;
            int $double { get => ($this->change)($this->base); }
            function __construct()
            {
                let $inner = pass(add(2));
                $this->change = fn(int $x) with (take $inner) => $inner($x);
            }
        }
        function main(): void { let $s = new Sum(); echo "{$s->double}\n"; }
        "#,
    );
}

#[test]
fn a_released_callable_runs_the_destructors_of_its_captures() {
    refused(
        r#"
        use Doria\Std\Io\IoError;

        class Loud
        {
            function __construct(int $id) {}
            function __destruct(): void { try { echo "gone\n"; } catch (IoError $error) {} }
        }
        function reader(): function(): int
        {
            let $loud = new Loud(1);
            return fn() with (take $loud) => $loud->id;
        }
        class Sum
        {
            int $double { get { let $read = reader(); return $read(); } }
        }
        function main(): void { let $s = new Sum(); echo "{$s->double}\n"; }
        "#,
        "E0770",
    );
}

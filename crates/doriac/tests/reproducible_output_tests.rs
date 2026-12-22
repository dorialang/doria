//! The same source gives the same output on every compilation. Hash tables get
//! a new random order each time they are created, so repeating a compilation in
//! one process shows any output that depends on that order.

const RUNS: usize = 4;

/// Uses many collection and function types, so numbering them in a random
/// order would almost never repeat.
const SOURCE: &str = r#"
class Item
{
    List<string> $tags = ["a"];
    Dictionary<string, int> $counts = ["a" => 1];

    function __construct(int $size) {}
}

function each<T>(List<T> $values, function(T): bool $keep): int
{
    writable int $count = 0;
    foreach ($values as T $value) {
        if ($keep($value)) { $count += 1; }
    }
    return $count;
}

function main(): void
{
    let $ints = [1, 2, 3];
    let $floats = [1.5, 2.5];
    let $flags = [true, false];
    let $names = ["x", "y"];
    let $nested = [[1], [2, 3]];
    let $lookup = ["one" => 1.5];
    let $byNumber = [1 => "one"];
    let $items = [new Item(1), new Item(2)];
    int[] $array = [4, 5];
    Set<string> $set = Set::from($names);
    let $isLarge = fn(int $value) => $value > 1;
    let $isLong = fn(float $value) => $value > 2.0;
    let $isSet = fn(bool $value) => $value;
    let $isNamed = fn(string $value) => $value == "x";
    let $join = fn(string $left, int $right) => "{$left}{$right}";
    echo "{each($ints, $isLarge)} {each($floats, $isLong)} {each($flags, $isSet)}\n";
    echo "{each($names, $isNamed)} {$join("n", $nested->count)} {$lookup->count}\n";
    echo "{$byNumber->count} {$items->count} {$array->length} {$set->count}\n";
}
"#;

fn mir() -> doriac::mir::Program {
    doriac::lower_source_to_mir("repeat.doria", SOURCE).unwrap_or_else(|error| panic!("{error:#?}"))
}

fn assert_repeatable<T: PartialEq>(produce: impl Fn() -> T) {
    let first = produce();
    for run in 1..RUNS {
        assert!(
            produce() == first,
            "compilation {run} gave different output"
        );
    }
}

#[test]
fn mir_is_the_same_on_every_compilation() {
    assert_repeatable(|| mir().to_string());
}

#[test]
fn fast_objects_are_the_same_on_every_compilation() {
    assert_repeatable(|| {
        doriac::codegen_cranelift::lower_mir_to_object(&mir()).expect("the program lowers")
    });
}

#[cfg(feature = "llvm-backend")]
#[test]
fn optimized_objects_are_the_same_on_every_compilation() {
    assert_repeatable(|| {
        doriac::codegen_llvm::lower_mir_to_object(&mir()).expect("the program lowers")
    });
}

#[test]
fn php_is_the_same_on_every_compilation() {
    assert_repeatable(|| {
        doriac::compile_source_to_php("repeat.doria", SOURCE)
            .unwrap_or_else(|error| panic!("{error:#?}"))
    });
}

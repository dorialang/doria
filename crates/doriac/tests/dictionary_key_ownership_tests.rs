//! `$dictionary[$key] = $value` takes its key as `set` does. Reading or
//! updating an entry only borrows the key.

const DECLARATIONS: &str = r#"
class Seat implements Hashable, Equatable<Seat>
{
    function __construct(int $number) {}
    function equals(Seat $other): bool { return $this->number == $other->number; }
    function hash(): uint64 { return 7; }
}
class Plan { writable Dictionary<Seat, int> $guests = []; }
class View implements Hashable, Equatable<View>
{
    function __construct(int $number, ArrayRegion<int> $items) {}
    function equals(View $other): bool { return $this->number == $other->number; }
    function hash(): uint64 { return 7; }
}
"#;

fn program(body: &str) -> String {
    format!(
        "{DECLARATIONS}function main(): void {{
    writable Dictionary<Seat, int> $guests = [];
    writable Dictionary<View, int> $views = [];
    writable int[] $items = [1, 2];
    let writable $plan = new Plan();
    let $seat = new Seat(1);
    {body}
}}"
    )
}

fn codes(body: &str) -> Vec<&'static str> {
    let source = program(body);
    let (_, analysis) = doriac::analyze_source_for_ide("keys.doria", &source).unwrap();
    analysis
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

#[test]
fn storing_through_an_index_gives_the_key_away_as_set_does() {
    for (indexed, method, code) in [
        (
            "$guests[$seat] = 1; echo $seat->number;",
            "$guests->set($seat, 1); echo $seat->number;",
            "E0470",
        ),
        (
            "$guests[$seat] = 1; $guests[$seat] = 2;",
            "$guests->set($seat, 1); $guests->set($seat, 2);",
            "E0470",
        ),
        (
            "$guests[$seat] = $seat->number;",
            "$guests->set($seat, $seat->number);",
            "E0470",
        ),
        (
            "($guests[$seat]) = 1; echo $seat->number;",
            "$guests->set($seat, 1); echo $seat->number;",
            "E0470",
        ),
        (
            "$plan->guests[$seat] = 1; echo $seat->number;",
            "$plan->guests->set($seat, 1); echo $seat->number;",
            "E0470",
        ),
        (
            "for (let writable $turn = 0; $turn < 2; $turn++) { $guests[$seat] = $turn; }",
            "for (let writable $turn = 0; $turn < 2; $turn++) { $guests->set($seat, $turn); }",
            "E0470",
        ),
        (
            "foreach ([new Seat(2)] as Seat $each) { $guests[$each] = 1; }",
            "foreach ([new Seat(2)] as Seat $each) { $guests->set($each, 1); }",
            "E0474",
        ),
        // A key that borrows memory keeps its source in use, and cannot
        // outlive it.
        (
            "$views[new View(1, $items->getRegion(0, 1))] = 1; $items[0] = 5; echo $views->count;",
            "$views->set(new View(1, $items->getRegion(0, 1)), 1); $items[0] = 5; echo $views->count;",
            "E0763",
        ),
        (
            "{ int[] $inner = [1]; $views[new View(1, $inner->getRegion(0, 1))] = 1; } echo $views->count;",
            "{ int[] $inner = [1]; $views->set(new View(1, $inner->getRegion(0, 1)), 1); } echo $views->count;",
            "E0762",
        ),
    ] {
        assert_eq!(codes(indexed), [code], "{indexed}");
        assert_eq!(codes(method), [code], "{method}");
    }
}

#[test]
fn reading_and_updating_through_an_index_keep_the_key() {
    for body in [
        "$guests[new Seat(1)] = 1; $guests[$seat] += 2; $guests[$seat]++; echo $guests[$seat]; echo $seat->number;",
        "$guests[new Seat(2)] = 1; foreach ([new Seat(2)] as Seat $each) { $guests[$each] *= 2; }",
        "$guests[$seat] = 1; echo $guests->count;",
        "$plan->guests[new Seat(1)] = 1; $plan->guests[$seat] -= 1; echo $seat->number;",
    ] {
        assert_eq!(codes(body), [""; 0], "{body}");
        doriac::lower_source_to_mir("keys.doria", program(body))
            .unwrap_or_else(|error| panic!("{body}\n{error:#?}"));
    }
}

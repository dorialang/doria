//! A value keeps borrowing what it borrowed when it is taken out of a
//! collection, returned through other calls, or stored through a region or a
//! loop.

#[path = "common/execution_directory.rs"]
mod execution_directory;

#[path = "common/native_execution.rs"]
mod native_execution;

#[path = "common/php_execution.rs"]
mod php_execution;

use doriac::mir::{self, CollectionExpression, Rvalue, Statement};

const DECLARATIONS: &str = r#"
class Cursor implements Iterator<int> {
    function __construct(borrow List<int> $source) {}
    function hasCurrent(): bool { return true; }
    function getCurrent(): int { return $this->source[0]; }
    writable function advance(): void {}
}
class Pair {
    writable List<Cursor> $left = [];
    writable List<Cursor> $right = [];
    writable function popRight(): ?Cursor { return $this->right->pop(); }
    consuming function intoRight(): List<Cursor> { return take $this->right; }
}
class Nest { writable Pair $pair = new Pair(); }
class Waiting { writable Deque<Cursor> $items = Deque::from([]); }
class Lookup { writable Dictionary<string, Cursor> $items = []; }
class Built { function __construct(writable take List<Cursor> $items) {} }
interface Source { writable function next(): ?Cursor; }
class Feed implements Source {
    writable List<Cursor> $items = [];
    writable function next(): ?Cursor { return $this->items->pop(); }
}
open class Keeper {
    writable List<Cursor> $spare = [];
    open writable function last(): ?Cursor { return $this->spare->pop(); }
    open function view(): List<Cursor> { return $this->spare; }
}
interface Views { List<Cursor> $all { borrowed get; } }
class Shelf extends Keeper implements Views, Source {
    writable List<Cursor> $items = [];
    List<Cursor> $all { borrowed get => $this->items; }
    override writable function last(): ?Cursor { return $this->items->pop(); }
    override function view(): List<Cursor> { return $this->items; }
    writable function next(): ?Cursor { return $this->items->pop(); }
}
class Room { writable Shelf $shelf = new Shelf(); writable Shelf $other = new Shelf(); }
enum Kept { case Held(Cursor $cursor); case None; }
enum Boxed { case Pair(Pair $pair); case None; }
enum Both { case Cursors(?Cursor $first, ?Cursor $second); case Lists(List<Cursor> $first, List<Cursor> $second); }
function popList(writable List<Cursor> $list): ?Cursor { return $list->pop(); }
function popRight(writable Pair $pair): ?Cursor { return $pair->right->pop(); }
function popNested(writable Nest $nest): ?Cursor { return popRight($nest->pair); }
function popOwned(take Pair $pair): ?Cursor {
    writable Pair $owned = $pair;
    return $owned->right->pop();
}
function popEither(writable Pair $first, writable Pair $second, bool $useFirst): ?Cursor {
    if ($useFirst) { return $first->right->pop(); }
    return $second->left->pop();
}
function popOwnedList(take List<Cursor> $list): ?Cursor {
    writable List<Cursor> $owned = $list;
    return $owned->pop();
}
function next(writable Source $source): ?Cursor { return $source->next(); }
function last(writable Keeper $keeper): ?Cursor { return $keeper->last(); }
function same(writable List<Cursor> $list): List<Cursor> { return $list; }
function popSame(writable Pair $pair): ?Cursor { return same($pair->right)->pop(); }
function fill(writable Pair $pair, List<int> $source): void {
    $pair->right->add(new Cursor($source));
}
"#;

/// Bodies of a function that has a `List<int> $kept` parameter and a local
/// `List<int> $local`, and returns a cursor over `SOURCE`.
const REMOVALS: &[(&str, &str)] = &[
    (
        "property",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return $p->right->pop();",
    ),
    (
        "local",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         let $x = $p->right->pop(); return $x;",
    ),
    (
        "assigned local",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         writable ?Cursor $x = null; $x = $p->right->pop(); return $x;",
    ),
    (
        "coalesce",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return $p->right->pop() ?? null;",
    ),
    (
        "branch",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         if ($local[0] == 1) { return $p->right->pop(); } return null;",
    ),
    (
        "loop",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         foreach (0..2 as int $i) {
             let $x = $p->right->pop(); if ($x != null) { return $x; }
         }
         return null;",
    ),
    (
        "stored in a foreach",
        "writable Pair $p = new Pair();
         foreach (0..2 as int $i) { $p->right->add(new Cursor(SOURCE)); }
         return $p->right->pop();",
    ),
    (
        "stored in a while",
        "writable List<Cursor> $l = []; writable int $i = 0;
         while ($i < 2) { $l->add(new Cursor(SOURCE)); $i++; }
         return $l->pop();",
    ),
    (
        "stored in a do while",
        "writable List<Cursor> $l = []; writable int $i = 0;
         do { $l->add(new Cursor(SOURCE)); $i++; } while ($i < 2);
         return $l->pop();",
    ),
    (
        "stored in a for",
        "writable List<Cursor> $l = [];
         for (writable int $i = 0; $i < 2; $i++) { $l->add(new Cursor(SOURCE)); }
         return $l->pop();",
    ),
    (
        "stored until a break",
        "writable List<Cursor> $l = []; writable int $i = 0;
         while (true) { if ($i == 2) { break; } $l->add(new Cursor(SOURCE)); $i++; }
         return $l->pop();",
    ),
    (
        "stored in nested loops",
        "writable List<Cursor> $l = [];
         foreach (0..2 as int $i) {
             foreach (0..2 as int $j) { if ($j == 1) { continue; } $l->add(new Cursor(SOURCE)); }
         }
         return $l->pop();",
    ),
    (
        "stored by a helper in a loop",
        "writable Pair $p = new Pair();
         foreach (0..2 as int $i) { fill($p, SOURCE); }
         return popRight($p);",
    ),
    (
        "finally",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         try { return $p->right->pop(); } finally { $p->left->clear(); }",
    ),
    (
        "object in an enum payload",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         let $k = Boxed::Pair($p);
         return match (take $k) { Boxed::Pair($q) => popOwned($q), Boxed::None => null };",
    ),
    (
        "nested object",
        "writable Nest $n = new Nest(); $n->pair->right->add(new Cursor(SOURCE));
         return $n->pair->right->pop();",
    ),
    (
        "object in a list",
        "writable List<Pair> $l = [new Pair()]; $l[0]->right->add(new Cursor(SOURCE));
         return $l[0]->right->pop();",
    ),
    (
        "writable foreach element",
        "writable List<Pair> $l = [new Pair()]; $l[0]->right->add(new Cursor(SOURCE));
         foreach ($l as writable Pair $e) { return $e->right->pop(); }
         return null;",
    ),
    (
        "deque",
        "writable Waiting $q = new Waiting(); $q->items->pushBack(new Cursor(SOURCE));
         return $q->items->popFront();",
    ),
    (
        "dictionary",
        "writable Lookup $d = new Lookup(); $d->items->set(\"a\", new Cursor(SOURCE));
         return $d->items->remove(\"a\");",
    ),
    (
        "constructor argument",
        "writable List<Cursor> $l = []; $l->add(new Cursor(SOURCE));
         writable Built $b = new Built($l); return $b->items->pop();",
    ),
    (
        "stored again",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         writable List<Cursor> $l = []; let $x = $p->right->removeAt(0); $l->add($x);
         return $l->pop();",
    ),
    (
        "enum payload",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         let $k = Kept::Held($p->right->removeAt(0));
         return match (take $k) { Kept::Held($c) => $c, Kept::None => null };",
    ),
    (
        "method",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return $p->popRight();",
    ),
    (
        "interface method",
        "writable Feed $f = new Feed(); $f->items->add(new Cursor(SOURCE));
         return next($f);",
    ),
    (
        "consuming method",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         writable List<Cursor> $l = $p->intoRight(); return $l->pop();",
    ),
    (
        "helper with the object",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return popRight($p);",
    ),
    (
        "helper with the collection",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return popList($p->right);",
    ),
    (
        "helper calling a helper",
        "writable Nest $n = new Nest(); $n->pair->right->add(new Cursor(SOURCE));
         return popNested($n);",
    ),
    (
        "helper that owns the object",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return popOwned($p);",
    ),
    (
        "helper with two objects",
        "writable Pair $a = new Pair(); writable Pair $b = new Pair();
         $b->left->add(new Cursor(SOURCE)); return popEither($a, $b, false);",
    ),
    (
        "overriding method",
        "writable Shelf $s = new Shelf(); $s->items->add(new Cursor(SOURCE));
         return last($s);",
    ),
    (
        "returned view",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return same($p->right)->pop();",
    ),
    (
        "stored through a returned view",
        "writable Pair $p = new Pair(); same($p->right)->add(new Cursor(SOURCE));
         return $p->right->pop();",
    ),
    (
        "helper with a returned view",
        "writable Pair $p = new Pair(); $p->right->add(new Cursor(SOURCE));
         return popSame($p);",
    ),
    (
        "helper that stores",
        "writable Pair $p = new Pair(); fill($p, SOURCE); return popRight($p);",
    ),
];

/// Bodies in which a sibling collection borrows `$local` and the returned
/// cursor borrows `$kept`.
const SIBLINGS: &[(&str, &str)] = &[
    ("property", "return $p->right->pop();"),
    ("local", "let $x = $p->right->pop(); return $x;"),
    ("method", "return $p->popRight();"),
    ("helper with the object", "return popRight($p);"),
    ("helper with the collection", "return popList($p->right);"),
    (
        "enum payload",
        "let $k = Both::Cursors($p->left->pop(), $p->right->pop());
         return match (take $k) { Both::Cursors($a, $b) => $b, Both::Lists($a, $b) => null };",
    ),
    (
        "list in an enum payload",
        "let $k = Both::Lists([$p->left->removeAt(0)], [$p->right->removeAt(0)]);
         return match (take $k) {
             Both::Cursors($a, $b) => $b,
             Both::Lists($a, $b) => popOwnedList($b)
         };",
    ),
    (
        "after clearing",
        "$p->left->clear(); return $p->right->pop();",
    ),
    (
        "after reading",
        "foreach ($p->left as Cursor $c) { if ($c->getCurrent() != 1) { return null; } }
         return $p->right->pop();",
    ),
];

/// Functions that lend a collection of cursors out of the owner they are given.
const VIEWS: &[(&str, &str)] = &[
    ("?Shelf", "return $owner?->items;"),
    ("Shelf", "return $owner->items;"),
    ("Shelf", "let $view = lendItems($owner); return $view;"),
    ("?Shelf", "let $view = lendOptional($owner); return $view;"),
    ("Views", "return $owner->all;"),
    ("Views", "let $view = $owner->all; return $view;"),
    ("Keeper", "return $owner->view();"),
    ("Keeper", "let $view = $owner->view(); return $view;"),
    ("Room", "return lendShelf($owner)->items;"),
    (
        "Room",
        "let $shelf = lendShelf($owner); let $view = lendItems($shelf); return $view;",
    ),
    (
        "writable Room",
        "$owner->other->items->clear(); let $shelf = lendShelf($owner); return $shelf->all;",
    ),
];

fn lower(source: &str) -> Result<mir::Program, Vec<doriac::diagnostics::Diagnostic>> {
    doriac::lower_source_to_mir("removed-element.doria", source)
}

/// One program that prints `7` for each body.
fn printing_program<'a>(bodies: impl Iterator<Item = (&'a str, String)>) -> (String, String) {
    let mut source = DECLARATIONS.to_owned();
    let mut main = "function main(): void { let $kept = [7, 8];\n".to_owned();
    let mut expected = String::new();
    for (index, (name, body)) in bodies.enumerate() {
        source.push_str(&format!(
            "function case{index}(List<int> $kept): ?Cursor {{ let $local = [1, 2]; {body} }}\n"
        ));
        main.push_str(&format!(
            "let $c{index} = case{index}($kept); echo \"{name} {{$c{index}?->getCurrent() ?? 0}}\\n\";\n"
        ));
        expected.push_str(&format!("{name} 7\n"));
    }
    (format!("{source}{main}}}\n"), expected)
}

fn assert_execution(source: &str, expected: &str) {
    let program = lower(source).unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
    doriac::mir_validation::validate_program(&program).unwrap();
    let output = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(output.exit_status, 0);
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    for &profile in doriac::backend::NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&program, profile, expected);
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
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stderr, b"");
    assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
}

#[test]
fn removed_elements_cannot_outlive_what_they_borrow() {
    for (name, body) in REMOVALS {
        let source = format!(
            "{DECLARATIONS}
             function make(List<int> $kept): ?Cursor {{ let $local = [1, 2]; {} }}
             function main(): void {{}}",
            body.replace("SOURCE", "$local")
        );
        let errors = lower(&source).expect_err(name);
        assert!(
            errors.iter().any(|error| error.code == "E0762"),
            "{name}: {errors:#?}"
        );
    }
}

#[test]
fn removed_elements_live_as_long_as_what_they_borrow() {
    let (source, expected) = printing_program(
        REMOVALS
            .iter()
            .map(|(name, body)| (*name, body.replace("SOURCE", "$kept"))),
    );
    assert_execution(&source, &expected);
}

#[test]
fn removed_elements_do_not_borrow_what_a_sibling_collection_borrows() {
    let (source, expected) = printing_program(SIBLINGS.iter().map(|(name, body)| {
        (
            *name,
            format!(
                "writable Pair $p = new Pair(); $p->left->add(new Cursor($local));
                 $p->right->add(new Cursor($kept)); {body}"
            ),
        )
    }));
    assert_execution(&source, &expected);
}

#[test]
fn views_lend_a_collection_with_what_its_elements_borrow() {
    let mut source = format!(
        "{DECLARATIONS}
         function lendItems(Shelf $shelf): List<Cursor> {{ return $shelf->items; }}
         function lendOptional(?Shelf $shelf): ?List<Cursor> {{ return $shelf?->items; }}
         function lendShelf(Room $room): Shelf {{ return $room->shelf; }}\n"
    );
    let mut main = "function main(): void {
        let $kept = [7, 8]; writable Room $room = new Room();
        $room->shelf->items->add(new Cursor($kept));
        $room->other->items->add(new Cursor($kept));\n"
        .to_owned();
    for (index, (owner, body)) in VIEWS.iter().enumerate() {
        let optional = if owner.starts_with('?') { "?" } else { "" };
        source.push_str(&format!(
            "function view{index}({owner} $owner): {optional}List<Cursor> {{ {body} }}\n"
        ));
        let argument = if owner.ends_with("Room") {
            "$room"
        } else {
            "$room->shelf"
        };
        main.push_str(&format!(
            "{{ let $view = view{index}({argument}); {} }}\n",
            if optional.is_empty() {
                "echo $view[0]->getCurrent();"
            } else {
                "if ($view != null) { echo $view[0]->getCurrent(); }"
            }
        ));
    }
    assert_execution(&format!("{source}{main}}}\n"), &"7".repeat(VIEWS.len()));
}

/// Calls that return a cursor over a list of `$numbers` or `$other`.
const FORWARDED: &[&str] = &[
    "$numbers->cursor()",
    "$numbers->again()",
    "Numbers::through($numbers)",
    "forward($numbers)",
    "make($numbers)",
    "twice($numbers)",
    "recurse($numbers, 3)",
    "either($numbers, $other, false)",
    "generic(4, $numbers)",
    "optional($numbers)",
    "conditional($numbers)",
    "taken(make($numbers))",
];

const FORWARDING: &str = r#"
open class Numbers {
    List<int> $values = [7];
    open function cursor(): Cursor { return new Cursor($this->values); }
    function again(): Cursor { return $this->cursor(); }
    function perhaps(): ?Cursor { if ($this->values->count > 0) { return $this->cursor(); } return null; }
    static function of(Numbers $numbers): Cursor { return new Cursor($numbers->values); }
    static function through(Numbers $numbers): Cursor { return Numbers::of($numbers); }
}
class More extends Numbers {
    List<int> $added = [7];
    override function cursor(): Cursor { return new Cursor($this->added); }
}
function forward(Numbers $numbers): Cursor { return $numbers->cursor(); }
function make(Numbers $numbers): Cursor { return new Cursor($numbers->values); }
function twice(Numbers $numbers): Cursor { return forward($numbers); }
function recurse(Numbers $numbers, int $left): Cursor {
    if ($left == 0) { return $numbers->cursor(); }
    return recurseBack($numbers, $left - 1);
}
function recurseBack(Numbers $numbers, int $left): Cursor { return recurse($numbers, $left); }
function either(Numbers $first, Numbers $second, bool $useFirst): Cursor {
    if ($useFirst) { return $first->cursor(); }
    return $second->cursor();
}
function generic<T>(T $value, Numbers $numbers): Cursor { return make($numbers); }
function optional(Numbers $numbers): Cursor { return $numbers->perhaps() ?? make($numbers); }
function conditional(Numbers $numbers): Cursor {
    return $numbers->values[0] == 1 ? $numbers->cursor() : make($numbers);
}
function taken(take Cursor $cursor): Cursor { return $cursor; }
"#;

#[test]
fn a_returned_call_keeps_what_its_result_borrows() {
    let mut main =
        "function main(): void { let $numbers = new More(); let $other = new Numbers();\n"
            .to_owned();
    for call in FORWARDED {
        main.push_str(&format!("echo {call}->getCurrent();\n"));
        let source = format!(
            "{DECLARATIONS}{FORWARDING}
             function escape(): Cursor {{
                 let $numbers = new More(); let $other = new Numbers(); return {call};
             }}
             function main(): void {{}}"
        );
        let errors = lower(&source).expect_err(call);
        assert!(
            errors.iter().all(|error| error.code == "E0762"),
            "{call}: {errors:#?}"
        );
    }
    assert_execution(
        &format!("{DECLARATIONS}{FORWARDING}{main}}}\n"),
        &"7".repeat(FORWARDED.len()),
    );
}

/// Stores `VALUE`, a region, into `$parts` through a region that something else
/// holds.
const HELD_REGIONS: &[(&str, &str)] = &[
    ("list element", "LIST $views[0][0] = VALUE;"),
    (
        "foreach element",
        "LIST foreach ($views as writable PARTS $view) { $view[0] = VALUE; }",
    ),
    (
        "copied elements",
        "LIST ArrayRegion<int>[] $one = [VALUE]; $views[0]->copyFrom($one->getRegion(0, 1));",
    ),
    (
        "region over the element",
        "LIST let writable $part = $views[0]->getWritableRegion(0, 1); $part[0] = VALUE;",
    ),
    (
        "removed element",
        "LIST let writable $view = $views->removeAt(0); $view[0] = VALUE;",
    ),
    (
        "dictionary entry",
        "writable Dictionary<string, PARTS> $views = [\"a\" => VIEW]; $views[\"a\"][0] = VALUE;",
    ),
    (
        "array element",
        "writable PARTS[] $views = [VIEW]; $views[0][0] = VALUE;",
    ),
    (
        "region of regions",
        "writable PARTS[] $views = [VIEW]; let writable $outer = $views->getWritableRegion(0, 1);
         $outer[0][0] = VALUE;",
    ),
    ("returned region", "view($parts)[0] = VALUE;"),
    ("call on a list", "LIST put($views, VALUE);"),
    ("nested call", "LIST putNested($views, VALUE);"),
    ("call with a loop", "LIST putEach($views, VALUE);"),
    ("call in a loop", "LIST putEachInto($views, VALUE);"),
    (
        "call with a conditional loop",
        "LIST putMatching($views, VALUE);",
    ),
    (
        "loop over a region of regions",
        "writable PARTS[] $views = [VIEW]; putEachOuter($views->getWritableRegion(0, 1), VALUE);",
    ),
    (
        "loop in a loop",
        "writable List<List<PARTS>> $groups = [[VIEW]]; putGroups($groups, VALUE);",
    ),
    ("loop over each region", "LIST replaceEach($views, VALUE);"),
    (
        "loop over each region in place",
        "LIST foreach ($views as writable PARTS $view) {
             foreach ($view as writable ArrayRegion<int> $part) { $part = VALUE; }
         }",
    ),
    ("part of a parameter", "LIST putPart($views[0], VALUE);"),
    ("part of a held region", "LIST putHeldPart($views, VALUE);"),
    (
        "part of a loop variable",
        "LIST putEachPart($views, VALUE);",
    ),
    (
        "closure",
        "LIST let $store = function(writable List<PARTS> $held, ArrayRegion<int> $value): void {
             $held[0][0] = $value;
         };
         $store($views, VALUE);",
    ),
    ("call on an element", "LIST putInto($views[0], VALUE);"),
    ("call on a consumed region", "putOwned(VIEW, VALUE);"),
    (
        "call on a consumed list",
        "LIST putOwnedList($views, VALUE);",
    ),
    (
        "call on a region of regions",
        "writable PARTS[] $views = [VIEW]; putOuter($views->getWritableRegion(0, 1), VALUE);",
    ),
];

const REGION_FUNCTIONS: &str = r#"
function view(writable ArrayRegion<int>[] $parts): PARTS { return $parts->getWritableRegion(0, 1); }
function put(writable List<PARTS> $views, ArrayRegion<int> $value): void { $views[0][0] = $value; }
function putNested(writable List<PARTS> $views, ArrayRegion<int> $value): void { put($views, $value); }
function putEach(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) { $view[0] = $value; }
}
function putEachInto(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) { putInto($view, $value); }
}
function putMatching(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) { if ($view[0][0] == 1) { $view[0] = $value; } }
}
function putEachOuter(writable WritableArrayRegion<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) { $view[0] = $value; }
}
function putGroups(writable List<List<PARTS>> $groups, ArrayRegion<int> $value): void {
    foreach ($groups as writable List<PARTS> $views) {
        foreach ($views as writable PARTS $view) { $view[0] = $value; }
    }
}
function putPart(writable PARTS $view, ArrayRegion<int> $value): void {
    writable ArrayRegion<int>[] $one = [$value];
    $view->getWritableRegion(0, 1)->copyFrom($one->getRegion(0, 1));
}
function putHeldPart(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    let writable $part = $views[0]->getWritableRegion(0, 1);
    $part[0] = $value;
}
function putEachPart(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) {
        let writable $part = $view->getWritableRegion(0, 1);
        $part[0] = $value;
    }
}
function replaceEach(writable List<PARTS> $views, ArrayRegion<int> $value): void {
    foreach ($views as writable PARTS $view) {
        foreach ($view as writable ArrayRegion<int> $part) { $part = $value; }
    }
}
function putInto(writable PARTS $view, ArrayRegion<int> $value): void { $view[0] = $value; }
function putOuter(writable WritableArrayRegion<PARTS> $views, ArrayRegion<int> $value): void {
    $views[0][0] = $value;
}
function putOwned(take PARTS $view, ArrayRegion<int> $value): void {
    let writable $owned = $view;
    $owned[0] = $value;
}
function putOwnedList(take List<PARTS> $views, ArrayRegion<int> $value): void {
    let writable $owned = $views;
    $owned[0][0] = $value;
}
"#;

fn store_through_region(form: &str, setup: &str, source: &str) -> String {
    format!(
        "int[] $kept = [1, 2]; writable ArrayRegion<int>[] $parts = [$kept->getRegion(0, 1)];
         {{ {setup} {} }} echo $parts[0][0];",
        form.replace("LIST", "writable List<PARTS> $views = [VIEW];")
            .replace("VALUE", &format!("{source}->getRegion(1, 1)")),
    )
    .replace("VIEW", "$parts->getWritableRegion(0, 1)")
    .replace("PARTS", "WritableArrayRegion<ArrayRegion<int>>")
}

/// Each form must be rejected when `$short` provides the value, and must print
/// `2` when `$kept` does.
fn assert_stored_values_live_with(
    functions: &str,
    forms: &[(&str, &str)],
    body: fn(&str, &str, &str) -> String,
) {
    for (name, form) in forms {
        let body = body(form, "int[] $short = [3, 4];", "$short");
        let errors =
            lower(&format!("{functions}function main(): void {{ {body} }}")).expect_err(name);
        assert!(
            errors.iter().all(|error| error.code == "E0762"),
            "{name}: {errors:#?}"
        );
    }
    let mut source = functions.to_owned();
    let mut main = "function main(): void {\n".to_owned();
    for (index, (_, form)) in forms.iter().enumerate() {
        let body = body(form, "", "$kept");
        source.push_str(&format!("function case{index}(): void {{ {body} }}\n"));
        main.push_str(&format!("case{index}();\n"));
    }
    assert_execution(&format!("{source}{main}}}\n"), &"2".repeat(forms.len()));
}

/// A region that a list or an object holds still views the array it was formed
/// over, so that array keeps what is stored through the region.
#[test]
fn values_stored_through_a_held_region_live_as_long_as_its_array() {
    assert_stored_values_live_with(
        &REGION_FUNCTIONS.replace("PARTS", "WritableArrayRegion<ArrayRegion<int>>"),
        HELD_REGIONS,
        store_through_region,
    );
}

/// A closure's contract does not name what the closure captured, so the closure
/// cannot store a captured borrow for its caller.
#[test]
fn a_closure_cannot_store_a_captured_borrow_through_an_argument() {
    let body = store_through_region(
        "LIST let $value = VALUE;
         let $store = function(writable List<PARTS> $held): void with ($value) {
             $held[0][0] = $value;
         };
         $store($views);",
        "",
        "$kept",
    );
    let errors = lower(&format!("function main(): void {{ {body} }}")).expect_err("captured");
    assert!(
        errors.iter().all(|error| error.code == "E0762"),
        "{errors:#?}"
    );
}

/// Replaces an element of `$items` or `$row`, whose elements are copied, with
/// `VALUE`.
const REPLACED_ELEMENTS: &[(&str, &str)] = &[
    ("index", "set($row, VALUE); $items[0] = $row[0];"),
    ("loop", "each($items, VALUE);"),
    ("conditional loop", "eachMatching($items, VALUE);"),
    ("loop that returns", "eachUntil($items, VALUE);"),
    (
        "loop that throws",
        "try { eachThrows($items, VALUE); } catch (Stop $stop) {}",
    ),
    ("restored element", "eachRestored($items, VALUE);"),
    (
        "returned list",
        "let $made = made($kept->getRegion(0, 1), VALUE); $items[0] = $made[0];",
    ),
    (
        "region",
        "eachPart($row->getWritableRegion(0, 1), VALUE); $items[0] = $row[0];",
    ),
];

const REPLACING_FUNCTIONS: &str = r#"
class Stop implements Error { function __construct(string $message) {} }
function set(writable ArrayRegion<int>[] $row, ArrayRegion<int> $value): void { $row[0] = $value; }
function each(writable List<ArrayRegion<int>> $items, ArrayRegion<int> $value): void {
    foreach ($items as writable ArrayRegion<int> $item) { $item = $value; }
}
function eachMatching(writable List<ArrayRegion<int>> $items, ArrayRegion<int> $value): void {
    foreach ($items as writable ArrayRegion<int> $item) { if ($item[0] == 1) { $item = $value; } }
}
function eachUntil(writable List<ArrayRegion<int>> $items, ArrayRegion<int> $value): void {
    foreach ($items as writable ArrayRegion<int> $item) { $item = $value; return; }
}
function eachThrows(writable List<ArrayRegion<int>> $items, ArrayRegion<int> $value): void throws Stop {
    foreach ($items as writable ArrayRegion<int> $item) { $item = $value; throw new Stop("stop"); }
}
function eachRestored(writable List<ArrayRegion<int>> $items, ArrayRegion<int> $value): void {
    foreach ($items as writable ArrayRegion<int> $item) {
        let $original = $item;
        $item = $value;
        if ($original[0] == 1) { continue; }
        $item = $original;
    }
}
function eachPart(writable WritableArrayRegion<ArrayRegion<int>> $row, ArrayRegion<int> $value): void {
    foreach ($row as writable ArrayRegion<int> $item) { $item = $value; }
}
function made(ArrayRegion<int> $first, ArrayRegion<int> $value): List<ArrayRegion<int>> {
    writable List<ArrayRegion<int>> $items = [$first, $first];
    foreach ($items as writable ArrayRegion<int> $item) { if ($item[0] == 1) { $item = $value; } }
    return $items;
}
"#;

fn replace_element(form: &str, setup: &str, source: &str) -> String {
    format!(
        "int[] $kept = [1, 2]; writable List<ArrayRegion<int>> $items = [$kept->getRegion(0, 1)];
         {{ {setup} writable ArrayRegion<int>[] $row = [$kept->getRegion(0, 1)]; {} }}
         echo $items[0][0];",
        form.replace("VALUE", &format!("{source}->getRegion(1, 1)")),
    )
}

/// A region is copied into the collection that stores it, by index as well as
/// by a loop that writes its elements back, and brings what it borrows along.
#[test]
fn a_replaced_element_keeps_what_the_new_value_borrows() {
    assert_stored_values_live_with(REPLACING_FUNCTIONS, REPLACED_ELEMENTS, replace_element);
}

/// Validation finds on its own what a function stores for its caller, so a
/// contract that leaves any of it out is rejected.
#[test]
fn malformed_contracts_reject_an_unstated_store() {
    let functions = REGION_FUNCTIONS.replace("PARTS", "WritableArrayRegion<ArrayRegion<int>>");
    for (functions, name, call) in [
        (
            functions.as_str(),
            "put",
            store_through_region("LIST put($views, VALUE);", "", "$kept"),
        ),
        (
            functions.as_str(),
            "putMatching",
            store_through_region("LIST putMatching($views, VALUE);", "", "$kept"),
        ),
        (
            functions.as_str(),
            "putOwned",
            store_through_region("putOwned(VIEW, VALUE);", "", "$kept"),
        ),
        (
            REPLACING_FUNCTIONS,
            "eachMatching",
            replace_element("eachMatching($items, VALUE);", "", "$kept"),
        ),
    ] {
        let program = lower(&format!("{functions}function main(): void {{ {call} }}")).expect(name);
        let index = program
            .functions
            .iter()
            .position(|function| function.name == name)
            .expect(name);
        let stores = |program: &mut mir::Program| {
            program.functions[index]
                .blocks
                .iter_mut()
                .flat_map(|block| &mut block.statements)
                .find_map(|statement| match statement {
                    mir::Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(
                        plan,
                    )) => Some(std::mem::take(&mut plan.stores)),
                    _ => None,
                })
                .expect(name)
        };
        let stated = stores(&mut program.clone());
        assert!(!stated.is_empty(), "{name}");
        for left_out in 0..stated.len() {
            let mut invalid = program.clone();
            stores(&mut invalid);
            let mut kept = stated.clone();
            kept.remove(left_out);
            for block in &mut invalid.functions[index].blocks {
                for statement in &mut block.statements {
                    if let mir::Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(
                        plan,
                    )) = statement
                    {
                        plan.stores.clone_from(&kept);
                    }
                }
            }
            assert!(
                doriac::mir_validation::validate_program(&invalid).is_err(),
                "{name}: {:#?}",
                stated[left_out]
            );
        }
    }
}

/// Validation finds what an element borrows from the program itself, so it
/// rejects a program that returns the wrong sibling's element.
#[test]
fn validation_rejects_a_removed_element_that_outlives_its_source() {
    let source = format!(
        "{DECLARATIONS}
         function make(List<int> $kept): ?Cursor {{
             let $local = [1, 2]; writable Pair $p = new Pair();
             $p->left->add(new Cursor($local)); $p->right->add(new Cursor($kept));
             return $p->right->pop();
         }}
         function main(): void {{ let $kept = [7, 8]; let $c = make($kept); }}"
    );
    let mut program = lower(&source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let make = program
        .functions
        .iter_mut()
        .find(|function| function.name == "make")
        .unwrap();
    let mut borrowed = make
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .filter_map(|statement| match statement {
            Statement::AssignLocal {
                value: Rvalue::Collection(CollectionExpression::Property { property, .. }),
                ..
            } => Some(property),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(borrowed.len(), 3, "two stores and one removal");
    let left = *borrowed[0];
    assert_ne!(left, *borrowed[2]);
    *borrowed[2] = left;
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("the returned element borrows a local");
    assert!(
        error
            .message
            .contains("is mutated or ended while a live value retains it"),
        "{}",
        error.message
    );
}

/// The loop holds the array its region views, and says so once.
#[test]
fn an_access_that_conflicts_with_a_loop_over_a_region_is_reported_once() {
    for (kind, element, access, code) in [
        (
            "getWritableRegion",
            "writable int",
            "echo $items[0];",
            "E0477",
        ),
        (
            "getWritableRegion",
            "writable int",
            "$items[0] = 3;",
            "E0477",
        ),
        (
            "getWritableRegion",
            "writable int",
            "$items[0] += 3;",
            "E0477",
        ),
        ("getWritableRegion", "writable int", "$items[0]++;", "E0477"),
        (
            "getWritableRegion",
            "writable int",
            "$items = [3];",
            "E0477",
        ),
        ("getRegion", "int", "$items[0] = 3;", "E0477"),
        ("getRegion", "int", "$items[0]++;", "E0763"),
    ] {
        for after in ["", "echo $region[0];"] {
            let source = format!(
                "function main(): void {{
                    writable int[] $items = [1, 2];
                    let writable $region = $items->{kind}(0, 2);
                    foreach ($region as {element} $item) {{ {access} }}
                    {after}
                }}"
            );
            let errors = lower(&source).expect_err(access);
            let codes = errors.iter().map(|error| error.code).collect::<Vec<_>>();
            assert_eq!(codes, [code], "{kind} {access} {after}: {errors:#?}");
        }
    }
}

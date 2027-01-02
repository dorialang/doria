use doriac::{mir, mir_validation};

fn program(source: &str) -> mir::Program {
    let program = doriac::lower_source_to_mir("optimizer.doria", source)
        .unwrap_or_else(|error| panic!("{source}\n{error:?}"));
    mir_validation::validate_program(&program).unwrap();
    program
}

fn function<'a>(program: &'a mir::Program, name: &str) -> &'a mir::Function {
    program
        .functions
        .iter()
        .find(|function| function.name == name)
        .unwrap()
}

#[test]
fn local_class_storage_preserves_nested_and_checked_cleanup() {
    let program = program(include_str!(
        "../../../examples/native/main_stage35a_stack_classes.doria"
    ));
    let facts = mir_validation::optimization_facts(&program);
    let exercise = function(&program, "exercise");
    assert_eq!(facts.functions[exercise.id.0].stack_classes.len(), 3);
    assert_eq!(
        doriac::mir_interpreter::interpret(&program).unwrap().stdout,
        include_bytes!("fixtures/native_io/main_stage35a_stack_classes/expected_stdout")
    );
    assert!(!doriac::codegen_cranelift::lower_mir_to_object(&program)
        .unwrap()
        .is_empty());
    #[cfg(feature = "llvm-backend")]
    {
        let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
        let body = llvm_body(&ir, exercise);
        assert_eq!(
            body.lines()
                .filter(|line| line.contains("class.stack.") && line.contains("alloca"))
                .count(),
            3,
            "{body}"
        );
        assert!(
            !body.contains("@dr_v1_class_free("),
            "stack roots cannot be freed: {body}"
        );
        assert!(!doriac::codegen_llvm::lower_mir_to_object(&program)
            .unwrap()
            .is_empty());
    }
}

#[test]
fn returned_captured_and_erased_objects_keep_heap_storage() {
    let program = program(
        r#"
interface Value { function read(): int; }
class Number implements Value {
    function __construct(int $value) {}
    function read(): int { return $this->value; }
}
function returned(): Number { let $value = new Number(1); return $value; }
function captured(): function(): int {
    let $value = new Number(2);
    return fn() with (take $value) => $value->read();
}
function erased(): Value { let $value = new Number(3); return $value; }
function main(): void {
    echo returned()->read();
    let $callback = captured(); echo $callback();
    echo erased()->read();
}
"#,
    );
    let facts = mir_validation::optimization_facts(&program);
    for name in ["returned", "captured", "erased"] {
        assert!(
            facts.functions[function(&program, name).id.0]
                .stack_classes
                .is_empty(),
            "{name}"
        );
    }
}

#[test]
fn pointer_contracts_follow_effects_and_actual_abi_not_readonly_spelling() {
    let program = program(
        r#"
class Number { writable int $value = 1; }
class Text { string $value = "value"; }
open class Base { int $value = 1; }
function read(Number $value): int { return $value->value; }
function change(writable Number $value): void { $value->value++; }
function copyText(Text $value): string { return $value->value; }
function nullable(?Number $value): void {}
function dynamic(Base $value): void {}
function replace(writable Number $value): void { $value = new Number(); }
function release(take Number $value): void {}
function main(): void {
    let writable $number = new Number();
    change($number);
    replace($number);
    release(new Number());
    echo read($number);
    echo copyText(new Text());
    nullable(null);
    dynamic(new Base());
}
"#,
    );
    let facts = mir_validation::optimization_facts(&program);
    let parameter = |name| facts.functions[function(&program, name).id.0].parameters[0];
    let read = parameter("read");
    assert!(read.readonly && read.nocapture && read.nonnull);
    assert!(!read.noalias);
    assert_eq!((read.dereferenceable, read.alignment), (8, 8));
    let change = parameter("change");
    assert!(!change.readonly && change.nocapture && change.noalias);
    // Both release the object they were called with before they return.
    assert_eq!(parameter("replace").dereferenceable, 0);
    assert_eq!(parameter("release").dereferenceable, 0);
    assert!(!parameter("copyText").readonly);
    assert_eq!(
        parameter("nullable"),
        mir_validation::ParameterFacts::default()
    );
    assert_eq!(
        parameter("dynamic"),
        mir_validation::ParameterFacts::default()
    );
    #[cfg(feature = "llvm-backend")]
    {
        let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
        let header = llvm_body(&ir, function(&program, "read"))
            .lines()
            .next()
            .unwrap();
        for attribute in [
            "nocapture",
            "nonnull",
            "readonly",
            "align 8",
            "dereferenceable(8)",
        ] {
            assert!(header.contains(attribute), "{header}");
        }
        let header = llvm_body(&ir, function(&program, "copyText"))
            .lines()
            .next()
            .unwrap();
        assert!(!header.contains("readonly"), "{header}");
    }
}

#[test]
fn stack_closure_placement_cannot_be_forged_for_an_escaping_environment() {
    for body in [
        "return fn() with (take $value) => $value;",
        "let $callback = fn() with (take $value) => $value; return $callback;",
    ] {
        let source = format!(
            r#"
function make(): function(): int {{ let $value = 7; {body} }}
function main(): void {{ let $callback = make(); echo $callback(); }}
"#
        );
        let mut program = program(&source);
        assert_eq!(
            program.closure_descriptors[0].environment_placement,
            mir::ClosureEnvironmentPlacement::Heap
        );
        program.closure_descriptors[0].environment_placement =
            mir::ClosureEnvironmentPlacement::Stack;
        assert!(mir_validation::validate_program(&program)
            .unwrap_err()
            .message
            .contains("stack closure environment escapes"));
        assert!(doriac::codegen_cranelift::lower_mir_to_object(&program).is_err());
        #[cfg(feature = "llvm-backend")]
        assert!(doriac::codegen_llvm::lower_mir_to_object(&program).is_err());
    }
}

#[test]
fn escaping_stack_environments_are_rejected_through_aggregate_and_call_paths() {
    for source in [
        r#"function make(): List<function(): int> {
            let $n = 7;
            return [fn() with (take $n) => $n];
        }
        function main(): void { let $callbacks = make(); }"#,
        r#"function main(): void {
            let $n = 7;
            writable List<function(): int> $callbacks = [];
            $callbacks->add(fn() with (take $n) => $n);
        }"#,
        r#"class Holder { function __construct(take function(): int $callback) {} }
        function main(): void { let $n = 7; let $holder = new Holder(fn() with (take $n) => $n); }"#,
        r#"function consume(take function(): int $callback): int { return $callback(); }
        function main(): void { let $n = 7; echo consume(fn() with (take $n) => $n); }"#,
        r#"function make(): mixed { let $n = 7; return fn() with (take $n) => $n; }
        function main(): void { let $value = make(); }"#,
        r#"function make(): mixed {
            let $n = 7; mixed $boxed = fn() with (take $n) => $n;
            let $moved = $boxed; return $moved;
        }
        function main(): void { let $value = make(); }"#,
        r#"function make(): ?mixed {
            let $n = 7; ?mixed $boxed = fn() with (take $n) => $n;
            let $moved = $boxed; return $moved;
        }
        function main(): void { let $value = make(); }"#,
        r#"enum Callback { case Ready(function(): int $callback); }
        function make(): Callback {
            let $n = 7; let $boxed = Callback::Ready(fn() with (take $n) => $n);
            let $moved = $boxed; return $moved;
        }
        function main(): void { let $value = make(); }"#,
        r#"enum Callback { case Ready(function(): int $callback); }
        function make(): ?Callback {
            let $n = 7; ?Callback $boxed = Callback::Ready(fn() with (take $n) => $n);
            let $moved = $boxed; return $moved;
        }
        function main(): void { let $value = make(); }"#,
    ] {
        let mut program = program(source);
        let descriptor = program
            .closure_descriptors
            .iter_mut()
            .find(|descriptor| {
                descriptor.environment_placement == mir::ClosureEnvironmentPlacement::Heap
            })
            .expect(source);
        descriptor.environment_placement = mir::ClosureEnvironmentPlacement::Stack;
        assert!(
            mir_validation::validate_program(&program).is_err(),
            "{source}"
        );
        assert!(
            doriac::codegen_cranelift::lower_mir_to_object(&program).is_err(),
            "{source}"
        );
        #[cfg(feature = "llvm-backend")]
        assert!(
            doriac::codegen_llvm::lower_mir_to_object(&program).is_err(),
            "{source}"
        );
    }
}

#[test]
fn stack_class_budget_is_cumulative_and_pointer_metadata_excludes_escaping_values() {
    let properties = (0..300)
        .map(|i| format!("int $p{i} = {i};"))
        .collect::<String>();
    let source = format!(
        r#"
class Large {{ {properties} }}
class Number {{ int $value = 1; }}
function identity(take Number $value): Number {{ return $value; }}
function main(): void {{
    let $one = new Large(); let $two = new Large(); echo $one->p0 + $two->p1;
    let $reach = function(take Number $value): void {{ let $same = identity($value); }};
}}
"#
    );
    let program = program(&source);
    let facts = mir_validation::optimization_facts(&program);
    assert_eq!(
        facts.functions[function(&program, "main").id.0]
            .stack_classes
            .len(),
        1
    );
    let identity = facts.functions[function(&program, "identity").id.0].parameters[0];
    assert!(!identity.nocapture && !identity.noalias && !identity.readonly);
}

#[test]
fn closure_storage_is_reserved_only_by_functions_that_construct_it() {
    let program = program(
        r#"
function unrelated(): int { return 4; }
function main(): void {
    let $value = unrelated(); let $callback = fn() with ($value) => $value; echo $callback();
}
"#,
    );
    let facts = mir_validation::optimization_facts(&program);
    assert!(facts.functions[function(&program, "unrelated").id.0]
        .constructed_closures
        .is_empty());
    assert_eq!(
        facts.functions[function(&program, "main").id.0]
            .constructed_closures
            .len(),
        1
    );
    #[cfg(feature = "llvm-backend")]
    {
        let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
        assert!(!llvm_body(&ir, function(&program, "unrelated")).contains("closure.environment."));
        assert!(llvm_body(&ir, function(&program, "main"))
            .lines()
            .any(|line| line.contains("closure.environment.") && line.contains(" = alloca")));
    }
}

#[test]
fn taking_parameters_classify_transferred_environments_as_owned() {
    let program = program(include_str!(
        "../../../examples/native/main_stage35a_transferred_closure.doria"
    ));
    assert_eq!(
        doriac::mir_interpreter::interpret(&program).unwrap().stdout,
        include_bytes!("fixtures/native_io/main_stage35a_transferred_closure/expected_stdout")
    );
    assert!(program
        .closure_descriptors
        .iter()
        .filter(|descriptor| descriptor.environment_layout.is_some())
        .all(
            |descriptor| descriptor.environment_placement == mir::ClosureEnvironmentPlacement::Heap
        ));
}

#[cfg(feature = "llvm-backend")]
#[test]
fn release_devirtualizes_exact_calls_but_retains_unknown_dispatch() {
    let exact = program(include_str!(
        "../../../examples/native/main_stage34_inheritance_devirtualized_exact_call.doria"
    ));
    let ir = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&exact).unwrap();
    assert!(!ir.lines().any(|line| line.contains("call i64 %")), "{ir}");

    let unknown = program(
        r#"
interface Value { function read(): int; }
class First implements Value { function read(): int { return 11; } }
class Second implements Value { function read(): int { return 29; } }
function select(bool $first): Value {
    if ($first) { return new First(); } return new Second();
}
function erased(Value $value): int { return $value->read(); }
function main(List<string> $args): void {
    let $value = select($args->count == 0); echo erased($value);
}
"#,
    );
    let raw = doriac::codegen_llvm::lower_mir_to_llvm_ir(&unknown).unwrap();
    assert!(llvm_body(&raw, function(&unknown, "erased")).contains("%interface.method.entry("));
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&unknown).unwrap();
    assert!(
        optimized
            .lines()
            .any(|line| line.contains("call i8 %interface.method.entry")),
        "{optimized}"
    );
}

#[cfg(feature = "llvm-backend")]
#[test]
fn a_captured_scalar_is_known_inside_the_loop_that_calls_the_closure() {
    // `Int::parse` gives the program both an `int` and a `?int` home, so the
    // closure has to tell them apart when it reads its capture.
    let program = program(
        r#"
function main(List<string> $args): void {
    let $count = $args->count > 0 ? Int::parse($args[0]) ?? 0 : 0;
    let $unit = 1;
    let $callback = fn() with ($unit) => $unit;
    let writable $checksum = 0;
    for (let writable $index = 0; $index < $count; $index++) {
        $checksum += $callback();
    }
    echo "{$checksum}\n";
}
"#,
    );
    let main = function(&program, "main");
    let closure = program
        .functions
        .iter()
        .find(|function| function.closure.is_some())
        .unwrap();
    let raw = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    let body = llvm_body(&raw, closure);
    assert!(body.contains("borrow.home.is-nullable"), "{body}");
    assert!(body.contains("call void @llvm.trap()"), "{body}");
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&program).unwrap();
    let body = llvm_body(&optimized, main);
    assert!(!body.contains("sadd.with.overflow"), "{body}");
}

#[test]
fn generic_and_trait_calls_remain_static_and_primitive_constraints_do_not_box() {
    for source in [
        include_str!("../../../examples/native/main_stage35_interface_structure.doria"),
        include_str!("../../../examples/native/main_stage35_trait_generic.doria"),
        include_str!("../../../examples/native/main_stage35_interface_primitive_contracts.doria"),
    ] {
        let program = program(source);
        for function in program.functions.iter().filter(|function| {
            [
                "constrained",
                "same",
                "order",
                "hashValue",
                "Numbers::",
                "Words::",
            ]
            .iter()
            .any(|name| function.name.starts_with(name))
        }) {
            assert!(
                !function.blocks.iter().any(|block| matches!(
                    block.terminator,
                    mir::Terminator::IndirectCall {
                        callee: mir::IndirectCallee::InterfaceMethod { .. },
                        ..
                    } | mir::Terminator::CheckedIndirectCall {
                        callee: mir::IndirectCallee::InterfaceMethod { .. },
                        ..
                    }
                )),
                "{function}"
            );
        }
        #[cfg(feature = "llvm-backend")]
        {
            let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
            assert!(!ir.contains("mixed_box"), "{ir}");
        }
    }
}

#[cfg(feature = "llvm-backend")]
fn llvm_body<'a>(ir: &'a str, function: &mir::Function) -> &'a str {
    let symbol = doriac::native_abi::function_symbol(function);
    ir.split("define ")
        .find(|body| {
            body.lines()
                .next()
                .is_some_and(|line| line.contains(&format!("@{symbol}(")))
        })
        .unwrap()
        .split("\n}")
        .next()
        .unwrap()
}

fn borrowed_strings(source: &str, name: &str) -> usize {
    let program = program(source);
    let facts = mir_validation::optimization_facts(&program);
    facts.functions[function(&program, name).id.0]
        .borrowed_strings
        .len()
}

#[test]
fn a_string_temporary_holds_no_reference_while_its_source_stays() {
    let source = r#"
class Names { static writable string $kept = "a"; }
function change(): string { Names::kept = Names::kept . "!"; return "b"; }
function inPlace(writable List<string> $lines, int $at): bool {
    return String::contains($lines[$at], $lines[$at + 1]);
}
function branches(writable List<string> $lines, int $at): int {
    if (String::contains($lines[$at], $lines[$at + 1])) { return 1; }
    return 2;
}
function replaced(writable List<string> $lines): bool {
    return String::contains(Names::kept, change());
}
function called(writable List<string> $lines): string {
    return keep($lines[0], change());
}
function keep(string $first, string $second): string { return $first . $second; }
function main(): void {
    writable List<string> $lines = ["ab", "b"];
    echo inPlace($lines, 0); echo branches($lines, 0);
    echo replaced($lines); echo called($lines);
}
"#;
    assert_eq!(borrowed_strings(source, "branches"), 2);
    assert_eq!(borrowed_strings(source, "replaced"), 0);
    assert_eq!(borrowed_strings(source, "called"), 0);
}

/// The named string locals a function gives up before it ends, in order, each
/// as often as the code to give it up occurs, and those it still may hold where
/// it returns.
fn given_up(source: &str, name: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let program = program(source);
    let facts = mir_validation::optimization_facts(&program);
    let function = function(&program, name);
    let mut values = facts.functions[function.id.0].local_values.clone();
    let named = |local: mir::LocalId| {
        let local = &function.locals[local.0];
        (local.binding.is_some() && local.claims_string()).then(|| local.name.clone())
    };
    let (mut early, mut held) = (Vec::new(), Vec::new());
    for block in &function.blocks {
        values.enter(block.id);
        early.extend(std::iter::from_fn(|| values.next_due()).filter_map(named));
        for statement in &block.statements {
            values.pass(statement);
            early.extend(std::iter::from_fn(|| values.next_due()).filter_map(named));
        }
        if matches!(block.terminator, mir::Terminator::Return(_)) {
            let locals = function.locals.iter().map(|local| local.id);
            let locals = locals.filter(|local| values.may_hold(*local));
            held.push(locals.filter_map(named).collect());
        }
    }
    (early, held)
}

#[test]
fn a_string_is_given_up_after_its_last_use() {
    let (early, held) = given_up(
        r#"
function work(int $size): int {
    let $first = "a{$size}";
    let $second = $first . "b";
    let $unused = "c{$size}";
    let $length = $second->byteLength;
    let $third = "d{$size}";
    if ($third == "d1") { return 1; }
    return $length;
}
function main(): void { echo work(1); }
"#,
        "work",
    );
    // `$third` is read by the branch, so both ways give it up.
    assert_eq!(early, ["first", "unused", "second", "third", "third"]);
    assert!(held.iter().all(Vec::is_empty), "{held:?}");
}

/// An operation's error exists only where the operation failed, and it leaves
/// the local it arrives in for the one the function passes on. An object
/// stays in its local while its properties change.
#[test]
fn a_function_gives_up_an_error_only_where_one_arrived() {
    let program = program(
        r#"
class Count { writable int $value = 0; }
function work(int $size): void {
    echo "a";
    writable Count $count = new Count();
    $count->value = $size;
    echo $count->value;
    if ($size > 1) { return; }
    echo "b";
}
function main(): void { work(1); }
"#,
    );
    let facts = mir_validation::optimization_facts(&program);
    let work = function(&program, "work");
    let mut values = facts.functions[work.id.0].local_values.clone();
    let owned = || work.locals.iter().filter(|local| local.owned);
    assert!(owned().count() >= 4, "three errors and an object");
    for local in owned() {
        assert!(!values.starts_empty(local.id), "{}", local.name);
    }
    let mut returns = 0;
    for block in &work.blocks {
        values.enter(block.id);
        for statement in &block.statements {
            values.pass(statement);
        }
        if matches!(block.terminator, mir::Terminator::ReturnVoid) {
            returns += 1;
            let held = owned().filter(|local| values.may_hold(local.id));
            assert_eq!(held.count(), 0);
        }
    }
    assert!(returns > 0);
}

/// Every operation of a program shares the code that builds its error.
#[test]
#[cfg(feature = "llvm-backend")]
fn an_io_operation_does_not_repeat_how_an_error_is_built() {
    let program =
        program(r#"function main(): void { echo "a"; echo "b"; write_file("x", "c"); echo "d"; }"#);
    let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    let main = llvm_body(&ir, function(&program, "main"));
    assert_eq!(main.matches("@__doria_io_error(ptr").count(), 4);
    assert_eq!(main.matches("%io.report = alloca").count(), 1);
    assert!(!main.contains("@dr_v2_class_allocate("));
}

#[test]
fn a_string_only_one_way_needs_is_given_up_where_the_ways_meet() {
    let (early, held) = given_up(
        r#"
function work(int $size): int {
    let $text = "a{$size}";
    let writable $length = 0;
    if ($size == 1) { $length = $text->byteLength; }
    else if ($size == 2) { $length = 2; }
    else if ($size == 3) { $length = 3; }
    $length += 1;
    return $length;
}
function main(): void { echo work(1); }
"#,
        "work",
    );
    assert_eq!(early, ["text", "text"]);
    assert!(held.iter().all(Vec::is_empty), "{held:?}");
}

#[test]
fn a_loop_does_not_look_for_a_string_it_never_uses() {
    let (early, held) = given_up(
        r#"
function work(int $size): int {
    let $text = "a{$size}";
    let writable $total = 0;
    if ($size > 100) { return $text->byteLength; }
    for (let writable $index = 0; $index < $size; $index++) {
        if ($index % 2 == 0) { $total += $index; }
    }
    return $total;
}
function main(): void { echo work(1); }
"#,
        "work",
    );
    assert!(early.is_empty(), "{early:?}");
    assert_eq!(held, [["text"], ["text"]]);
}

/// A region, a closure or an object can use a string that no name reads again.
#[test]
fn a_string_stays_while_something_can_point_into_it() {
    for (use_text, needs) in [
        ("let $bytes = $text->byteRegion;", "$bytes->length"),
        ("let $bytes = view($text);", "$bytes->length"),
        (
            "let $kept = new Kept($text->byteRegion);",
            "$kept->bytes->length",
        ),
        (
            "let $read = fn() with ($text) => $text->byteLength;",
            "$read()",
        ),
    ] {
        let source = format!(
            r#"
use Doria\Std\Io\ByteRegion;
class Kept {{ function __construct(ByteRegion $bytes) {{}} }}
function view(string $text): ByteRegion {{ return $text->byteRegion; }}
function work(int $size): int {{
    let $text = "a{{$size}}";
    {use_text}
    let $other = "b{{$size}}";
    return $other->byteLength + {needs};
}}
function main(): void {{ echo work(1); }}
"#
        );
        let (early, held) = given_up(&source, "work");
        assert!(
            !early.contains(&"text".to_string()),
            "{use_text}: {early:?}"
        );
        assert!(
            held[0].contains(&"text".to_string()),
            "{use_text}: {held:?}"
        );
    }
}

/// A return hands its string to the caller, and the others are gone by then.
#[test]
fn a_return_gives_up_only_the_locals_that_can_hold_a_value() {
    let (_, mut held) = given_up(
        r#"
function pick(int $size): string {
    let $early = "a{$size}";
    if ($size > 1) { return $early; }
    let writable $late = "b{$size}";
    while ($late->byteLength < $size) {
        let $other = "{$late}c";
        if ($size == 0) { return $other; }
        $late = $other;
    }
    return $late;
}
function main(): void { echo pick(1); }
"#,
        "pick",
    );
    held.sort();
    let names = |held: &[&str]| held.iter().map(|name| name.to_string()).collect::<Vec<_>>();
    assert_eq!(
        held,
        [
            names(&["early"]),
            names(&["early", "late"]),
            names(&["early", "other"])
        ]
    );
}

#[test]
fn a_parameter_holds_a_reference_only_when_the_body_keeps_or_replaces_it() {
    let source = r#"
class Kept { function __construct(string $text) {} }
class Built {
    writable string $text = "";
    function __construct(parameter string $raw, parameter string $unused) { $this->text = $raw; }
}
function reads(string $text): int { return $text->byteLength; }
function returns(string $text): string { return $text; }
function main(): void {
    let $text = "a{1 + 1}";
    echo reads($text); echo returns($text);
    echo new Kept($text)->text; echo new Built($text, $text)->text;
}
"#;
    assert_eq!(borrowed_strings(source, "reads"), 1);
    assert_eq!(borrowed_strings(source, "returns"), 1);
}

/// A shared object that nothing keeps needs no allocation and no counts, and
/// one constructed for its owner shares the owner's allocation.
#[test]
#[cfg(feature = "llvm-backend")]
fn shared_objects_allocate_once_when_kept_and_never_otherwise() {
    let program = program(include_str!(
        "../../../examples/native/main_shared_object_storage.doria"
    ));
    let built = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&program).unwrap();
    // The optimizer may inline `passes`, which leaves nothing to look for.
    let passes = function(&program, "passes");
    assert!(llvm_body(&built, passes).contains("@dr_v1_shared_allocate("));
    if optimized.contains(&format!("@__doria_fn_{}_", passes.id.0)) {
        let body = llvm_body(&optimized, passes);
        assert!(!body.contains("@dr_"), "{body}");
    }
    let outlives = llvm_body(&built, function(&program, "outlives"));
    assert_eq!(outlives.matches("allocate(").count(), 1, "{outlives}");
}

/// An object without fields still occupies a byte after its counters.
#[test]
#[cfg(feature = "llvm-backend")]
fn shared_objects_without_fields_have_storage() {
    let program = program(
        "class Token {} function make(): SharedReference<Token> { return shared new Token(); } \
         function main(): void { let $token = make(); }",
    );
    let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    let make = llvm_body(&ir, function(&program, "make"));
    let word = std::mem::size_of::<usize>();
    let size = (5 * word).next_multiple_of(2 * word) + 1;
    let call = make
        .lines()
        .find(|line| line.contains("@dr_v1_shared_allocate("))
        .unwrap();
    assert!(call.contains(&format!("i{} {size})", word * 8)), "{call}");
}

/// One storage serves every pass of a loop only while each path back to the
/// construction drops the object.
#[test]
fn loop_objects_use_stack_storage_only_when_every_pass_drops_them() {
    let program = program(include_str!(
        "../../../examples/native/main_loop_objects.doria"
    ));
    assert_eq!(
        doriac::mir_interpreter::interpret(&program).unwrap().stdout,
        include_bytes!("fixtures/native_io/main_loop_objects/expected_stdout")
    );
    let facts = mir_validation::optimization_facts(&program);
    // Each generic instance keeps one storage for each of its two objects.
    let pairs = program.functions.iter().filter(|body| body.name == "pairs");
    let objects = pairs.map(|body| facts.functions[body.id.0].stack_classes.len());
    assert_eq!(objects.collect::<Vec<_>>(), [2, 2]);
    for (name, objects) in [("continues", 1), ("fails", 1), ("nests", 2)] {
        let function = function(&program, name).id.0;
        assert_eq!(
            facts.functions[function].stack_classes.len(),
            objects,
            "{name}"
        );
        let mut returning = 0;
        for (block, statement) in drops(&program.functions[function]) {
            let mut damaged = program.clone();
            damaged.functions[function].blocks[block]
                .statements
                .remove(statement);
            let kept = mir_validation::optimization_facts(&damaged).functions[function]
                .stack_classes
                .len();
            // A drop on the way out of the loop never reaches the construction.
            returning += objects - kept;
        }
        // `continues` returns to its loop on two paths, `fails` on one, and
        // `nests` on one for each loop.
        assert_eq!(returning, if name == "fails" { 1 } else { 2 }, "{name}");
    }
}

/// A small function that calls itself holds some of its own calls, all in one
/// diagnostic frame, and calls itself from the innermost only.
#[test]
#[cfg(feature = "llvm-backend")]
fn small_recursive_functions_hold_some_of_their_own_calls() {
    let program = program(include_str!(
        "../../../examples/native/main_nested_recursion_panic.doria"
    ));
    let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    for name in [
        "fib",
        "countdown",
        "spell",
        "ackermann",
        "small",
        "Node::total",
    ] {
        let function = function(&program, name);
        let symbol = format!("@__doria_fn_{}_", function.id.0);
        let bodies = ir
            .split("\ndefine ")
            .filter(|body| body.lines().next().unwrap().contains(&symbol))
            .collect::<Vec<_>>();
        assert!(bodies.len() > 1, "{name}");
        for body in &bodies {
            let (signature, body) = body.split_once('\n').unwrap();
            let nested = signature.contains(".nested");
            // Only the function itself makes a frame.
            assert_eq!(
                body.contains("%doria.frame = alloca"),
                !nested,
                "{signature}"
            );
            let innermost = signature.contains(&format!(".nested{}", bodies.len() - 1));
            let calls = body
                .lines()
                .filter(|line| line.contains(" call ") && line.contains(&symbol));
            for call in calls {
                assert_eq!(call.contains(".nested"), !innermost, "{call}");
            }
        }
    }
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&program).unwrap();
    // Block labels keep the names of inlined bodies; symbols must not.
    let left = optimized.split('@').skip(1).find(|symbol| {
        symbol
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
            .next()
            .is_some_and(|name| name.contains(".nested"))
    });
    assert_eq!(left, None, "a nested body was not inlined");
}

/// A byte is read and written in place, after a check of its position.
#[test]
#[cfg(feature = "llvm-backend")]
fn bytes_are_accessed_without_the_runtime() {
    let program = program(
        "use Doria\\Std\\Io\\{ByteRegion, WritableByteRegion}; \
         function touch(writable Bytes $bytes, ByteRegion $region, writable WritableByteRegion $out): int { \
             $bytes[0] = $region[1]; $out[2] = $bytes[3]; return $bytes->length; } \
         function main(): void { writable Bytes $a = Bytes::allocate(4); let $b = Bytes::allocate(4); \
             writable Bytes $c = Bytes::allocate(4); let writable $out = $c->getWritableRegion(0, 4); \
             echo touch($a, $b->getRegion(0, 4), $out); }",
    );
    let ir = doriac::codegen_llvm::lower_mir_to_llvm_ir(&program).unwrap();
    let touch = llvm_body(&ir, function(&program, "touch"));
    let calls = touch.lines().filter(|line| line.contains("@dr_"));
    let calls = calls.collect::<Vec<_>>();
    assert_eq!(calls.len(), 4, "{calls:?}");
    for call in calls {
        assert!(call.contains("@dr_v2_panic_index_out_of_bounds("), "{call}");
    }
}

/// Nesting multiplies code, so a function has to be small, and long
/// expressions count.
#[test]
#[cfg(feature = "llvm-backend")]
fn large_recursive_functions_keep_their_calls() {
    let source = format!(
        "function sum(int $n): int {{ if ($n == 0) {{ return 0; }} return sum($n - 1){}; }} \
         function main(): void {{ echo sum(3); }}",
        " + 1".repeat(5_000)
    );
    // The expression is deeper than a test thread's stack holds.
    let ir = std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(move || doriac::codegen_llvm::lower_mir_to_llvm_ir(&program(&source)).unwrap())
        .unwrap()
        .join()
        .unwrap();
    assert!(!ir.contains(".nested"));
}

fn drops(function: &mir::Function) -> Vec<(usize, usize)> {
    let blocks = function.blocks.iter().enumerate();
    let statements = blocks.flat_map(|(block, body)| {
        let statements = body.statements.iter().enumerate();
        statements.map(move |(index, statement)| (block, index, statement))
    });
    statements
        .filter(|(_, _, statement)| matches!(statement, mir::Statement::DropClass { .. }))
        .map(|(block, index, _)| (block, index))
        .collect()
}

#[test]
#[cfg(feature = "llvm-backend")]
fn a_loop_over_elements_reads_the_length_once() {
    // Every step can panic, so it names its source site. Writing that name
    // must not make the loop read the length of the collection again.
    let program = program(
        r#"
function total(int[] $numbers, int $step): int {
    let writable $total = 0;
    let writable $index = 0;
    while ($index < 1000) {
        $total ^= $numbers[$index];
        $index += $step;
    }
    return $total;
}
function main(): void {
    int[] $numbers = [5; 1000];
    let $first = total($numbers, Int::parse("3") ?? 1);
    let $second = total($numbers, Int::parse("7") ?? 1);
    echo $first + $second;
}
"#,
    );
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&program).unwrap();
    let steps = optimized
        .split("\n\n")
        .filter(|block| block.contains(" xor i64 "))
        .collect::<Vec<_>>();
    assert!(!steps.is_empty(), "{optimized}");
    for block in steps {
        assert!(!block.contains("collection.length"), "{block}");
        assert!(!block.contains("doria.frame"), "{block}");
    }
}

#[cfg(feature = "llvm-backend")]
#[test]
fn a_loop_over_an_array_tests_its_checks_once() {
    // Each function has one loop. The usual path of it uses vector
    // instructions, which needs a round without a branch to a panic.
    let program = program(
        r#"
function shift(writable int[] $numbers, int $count, int $by): void {
    for (let writable $i = 0; $i < $count; $i++) { $numbers[$i] ^= $by; }
}
function scale(writable float[] $to, float[] $from, int $count): void {
    for (let writable $i = 0; $i < $count; $i++) { $to[$i] += $from[$i] * 0.25; }
}
function marked(int32[] $numbers, int $count): int32 {
    let writable $marked = Int32::from(0);
    foreach (0..<$count as int $i) {
        if ($numbers[$i] == Int32::from(7)) { $marked++; }
    }
    return $marked;
}
function total(int[] $numbers, int $count): int {
    let writable $total = 0;
    for (let writable $i = 0; $i < $count; $i++) { $total += $numbers[$i]; }
    return $total;
}
function main(): void {
    writable int[] $numbers = [5; 1000];
    int32[] $small = [Int32::from(5); 1000];
    writable float[] $to = [0.5; 1000];
    writable float[] $from = [1.5; 1000];
    shift($numbers, Int::parse("900") ?? 1, 2);
    shift($numbers, Int::parse("800") ?? 1, 3);
    scale($to, $from, Int::parse("900") ?? 1);
    scale($to, $from, Int::parse("800") ?? 1);
    let $first = marked($small, Int::parse("900") ?? 1);
    let $second = marked($small, Int::parse("800") ?? 1);
    echo $first + $second;
    echo $to[3];
    let $all = total($numbers, Int::parse("900") ?? 1);
    let $most = total($numbers, Int::parse("800") ?? 1);
    echo $all + $most;
}
"#,
    );
    let optimized = doriac::codegen_llvm::lower_mir_to_optimized_llvm_ir(&program).unwrap();
    for operation in [" = xor <", " = fmul <", " = icmp eq <", " = or <"] {
        let round = optimized
            .split("\n\n")
            .find(|block| block.contains(operation))
            .unwrap_or_else(|| panic!("{operation} has no vector form:\n{optimized}"));
        assert!(!round.contains("panic"), "{round}");
        assert!(!round.contains("doria.frame"), "{round}");
    }
}

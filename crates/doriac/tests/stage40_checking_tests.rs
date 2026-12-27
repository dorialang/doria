//! Stage 40 checking (Decision 0148): unsafe contexts, foreign declarations,
//! C-callable functions, C function pointer types and their diagnostics.

#[path = "common/interpreter_host.rs"]
mod interpreter_host;

use doriac::diagnostics::{Diagnostic, DiagnosticSeverity, FixApplicability};

/// Every finding of checking `source`: its errors, or its warnings when it
/// has no error.
fn findings(source: &str) -> Vec<Diagnostic> {
    match doriac::check_source_with_warnings("ffi.doria", source) {
        Ok((_, warnings)) => warnings,
        Err(diagnostics) => diagnostics,
    }
}

fn codes(source: &str) -> Vec<&'static str> {
    findings(source)
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

fn only(source: &str, code: &str) -> Diagnostic {
    let found = findings(source);
    assert!(
        found.iter().all(|diagnostic| diagnostic.code == code),
        "expected only {code}: {found:#?}"
    );
    found
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("expected {code}, found nothing"))
}

const ABS: &str = r#"
extern "C"
{
    /** @safety Any value is valid. */
    function abs(int32 $value): int32;
}
"#;

#[test]
fn a_foreign_call_needs_an_unsafe_context() {
    let outside = format!("{ABS}function main(): void {{ echo abs(-3); }}");
    let diagnostic = only(&outside, "E0785");
    assert_eq!(
        diagnostic.title,
        "Unsafe Operation Outside An Unsafe Context"
    );
    assert!(diagnostic.message.contains("calling `abs`"));

    for body in [
        "unsafe { echo abs(-3); }",
        "let $value = unsafe(abs(-3)); echo $value;",
        "unsafe { let $value = abs(-3); if ($value > 0) { echo abs($value); } }",
    ] {
        let source = format!("{ABS}function main(): void {{ {body} }}");
        assert!(
            codes(&source).is_empty(),
            "{body}: {:#?}",
            findings(&source)
        );
    }
}

#[test]
fn an_unsafe_context_stops_at_a_closure_body() {
    let source = format!(
        "{ABS}function main(): void {{ unsafe {{ let $call = fn(int32 $value) => abs($value); echo $call(-2); }} }}"
    );
    let found = findings(&source);
    let unsafe_call = found
        .iter()
        .find(|diagnostic| diagnostic.code == "E0785")
        .unwrap_or_else(|| panic!("closure call needs its own context: {found:#?}"));
    assert!(unsafe_call
        .notes
        .iter()
        .any(|note| note.contains("does not extend into a closure body")));
    let inner = format!(
        "{ABS}function main(): void {{ let $call = fn(int32 $value) => unsafe(abs($value)); echo $call(-2); }}"
    );
    assert!(codes(&inner).is_empty(), "{:#?}", findings(&inner));
}

#[test]
fn unused_and_nested_unsafe_contexts_warn() {
    let unused = only("function main(): void { unsafe { echo 1; } }", "E0797");
    assert_eq!(unused.severity, DiagnosticSeverity::Warning);
    assert_eq!(unused.title, "Unused Unsafe Context");

    let nested = format!("{ABS}function main(): void {{ unsafe {{ echo unsafe(abs(-1)); }} }}");
    let found = findings(&nested);
    assert_eq!(
        found
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0797"],
        "{found:#?}"
    );
    assert!(found[0].message.contains("inside another unsafe context"));
}

#[test]
fn unsafe_functions_and_methods_need_an_unsafe_context_at_every_call() {
    let source = r#"
interface Device
{
    /** @safety The device is open. */
    unsafe function reset(): void;
}

class Port implements Device
{
    function reset(): void {}

    /** @safety The port is open. */
    unsafe function flush(): void {}

    /** @safety Any address. */
    static unsafe function at(int $address): Port
    {
        return new Port();
    }
}

/** @safety Any value. */
unsafe function prepare(int $value): int
{
    return $value;
}

function restart(Device $device): void
{
    $device->reset();
}

function main(): void
{
    let $port = new Port();
    $port->reset();
    $port->flush();
    let $other = Port::at(1);
    echo prepare(3);
    unsafe {
        $port->flush();
        echo prepare(4);
    }
}
"#;
    let found = findings(source);
    let unsafe_calls = found
        .iter()
        .filter(|diagnostic| diagnostic.code == "E0785")
        .count();
    assert_eq!(
        unsafe_calls, 4,
        "the interface call, `flush`, `Port::at` and `prepare` outside a context: {found:#?}"
    );
    assert!(
        found.iter().all(|diagnostic| diagnostic.code == "E0785"),
        "a safe implementation of an unsafe requirement is valid: {found:#?}"
    );
}

#[test]
fn an_unsafe_function_body_is_an_ordinary_context() {
    let source = format!(
        "{ABS}/** @safety None. */ unsafe function wrapper(): int32 {{ return abs(-1); }} function main(): void {{ echo unsafe(wrapper()); }}"
    );
    only(&source, "E0785");
}

#[test]
fn an_override_cannot_add_unsafe() {
    let source = r#"
open class Base
{
    open function reset(): void {}
}

class Derived extends Base
{
    /** @safety Never. */
    override unsafe function reset(): void {}
}

function main(): void {}
"#;
    let diagnostic = only(source, "E0794");
    assert_eq!(diagnostic.title, "Override Cannot Add Unsafe");

    let dropping = r#"
open class Base
{
    /** @safety Never. */
    open unsafe function reset(): void {}
}

class Derived extends Base
{
    override function reset(): void {}
}

function main(): void {}
"#;
    assert!(codes(dropping).is_empty(), "{:#?}", findings(dropping));
}

#[test]
fn foreign_signatures_use_ffi_safe_types() {
    let source = r#"
extern "C"
{
    /** @safety Any text. */
    function puts(string $text): int32;
}

function main(): void {}
"#;
    let diagnostic = only(source, "E0786");
    assert_eq!(diagnostic.title, "Type Cannot Cross The C Boundary");
    assert!(
        diagnostic.helps.iter().any(|help| help.contains("CString")),
        "{diagnostic:#?}"
    );

    let safe = r#"
use Doria\Std\Ffi\{CChar, CLong, CSize, Opaque, Pointer, WritablePointer};

extern "C"
{
    /** @safety Pointers are valid for the call. */
    function copy(WritablePointer<uint8> $destination, Pointer<uint8> $source, CSize $length): ?WritablePointer<Opaque>;

    /** @safety Pointers are valid for the call. */
    function length(Pointer<CChar> $text): CLong;

    /** @safety Pointers are valid for the call. */
    function sort(WritablePointer<Opaque> $base, CSize $count, extern "C" function(Pointer<Opaque>, Pointer<Opaque>): int32 $compare): void;
}

function main(): void {}
"#;
    assert!(codes(safe).is_empty(), "{:#?}", findings(safe));

    let pointee =
        "use Doria\\Std\\Ffi\\Pointer; function main(): void { ?Pointer<string> $pointer = null; }";
    only(pointee, "E0786");
}

#[test]
fn opaque_is_only_a_pointee() {
    let diagnostic = only(
        "use Doria\\Std\\Ffi\\Opaque; function main(): void { Opaque $value = 0; }",
        "E0787",
    );
    assert_eq!(diagnostic.title, "Foreign Type Is Not Valid Here");
}

#[test]
fn c_is_the_only_abi() {
    let diagnostic = only(
        "extern \"system\" { /** @safety None. */ function tick(): void; } function main(): void {}",
        "E0788",
    );
    assert_eq!(diagnostic.fixes.len(), 1);
}

#[test]
fn foreign_signatures_have_no_effects_modes_or_type_parameters() {
    for (body, title) in [
        (
            "class Failure implements Error { function __construct(string $message) {} } extern \"C\" { /** @safety None. */ function tick(): void throws Failure; }",
            "C Function Cannot Throw",
        ),
        (
            "extern \"C\" { /** @safety None. */ function fill(writable int32 $value): void; }",
            "Foreign Parameter Has A Mode",
        ),
        (
            "extern \"C\" function compare<T>(int32 $value): int32 { return $value; }",
            "Foreign Function Cannot Be Generic",
        ),
        (
            "class Failure implements Error { function __construct(string $message) {} } extern \"C\" function callback(int32 $value): int32 throws Failure { return $value; }",
            "C Function Cannot Throw",
        ),
    ] {
        let source = format!("{body} function main(): void {{}}");
        let found = findings(&source);
        assert!(
            found
                .iter()
                .any(|diagnostic| diagnostic.code == "E0789" && diagnostic.title == title),
            "{body}: {found:#?}"
        );
    }
}

#[test]
fn foreign_symbols_follow_the_link_name_rules() {
    let printf = only(
        "use Doria\\Std\\Ffi\\{CChar, Pointer}; extern \"C\" { /** @safety None. */ function printf(Pointer<CChar> $format): int32; } function main(): void {}",
        "E0791",
    );
    assert!(printf
        .helps
        .iter()
        .any(|help| help.contains("#[LinkName(\"printf\")]")));

    only(
        "extern \"C\" { /** @safety None. */ function dr_v1_flush(): void; } function main(): void {}",
        "E0792",
    );

    let conflict = r#"
use Doria\Std\Ffi\LinkName;

extern "C"
{
    /** @safety Any value. */
    function abs(int32 $value): int32;

    /** @safety Any value. */
    #[LinkName("abs")]
    function absolute(int64 $value): int64;
}

function main(): void {}
"#;
    only(conflict, "E0790");

    let linked = r#"
use Doria\Std\Ffi\{CChar, LinkName, Opaque, Pointer};

extern "C"
{
    /** @safety Any value. */
    #[LinkName("objc_msgSend")]
    function sendNoArguments(Pointer<Opaque> $receiver, Pointer<Opaque> $selector): Pointer<Opaque>;

    /** @safety Any value. */
    #[LinkName("objc_msgSend")]
    function sendText(Pointer<Opaque> $receiver, Pointer<Opaque> $selector, Pointer<CChar> $text): Pointer<Opaque>;
}

function main(): void {}
"#;
    assert!(codes(linked).is_empty(), "{:#?}", findings(linked));
}

#[test]
fn variadic_bindings_declare_promoted_types() {
    let promoted = r#"
use Doria\Std\Ffi\{CChar, LinkName, Pointer, Variadic};

extern "C"
{
    /** @safety `$format` is a NUL-terminated format. */
    #[LinkName("printf")]
    #[Variadic(fixedParameters: 1)]
    function printSmall(Pointer<CChar> $format, int16 $value, float32 $ratio): int32;
}

function main(): void {}
"#;
    let found = findings(promoted);
    assert_eq!(
        found
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0793", "E0793"],
        "{found:#?}"
    );
    assert!(found.iter().all(|diagnostic| diagnostic.fixes.len() == 1));

    let range = r#"
use Doria\Std\Ffi\{CChar, LinkName, Pointer, Variadic};

extern "C"
{
    /** @safety `$format` is a NUL-terminated format. */
    #[LinkName("printf")]
    #[Variadic(fixedParameters: 3)]
    function printOne(Pointer<CChar> $format, int32 $value): int32;
}

function main(): void {}
"#;
    let diagnostic = only(range, "E0793");
    assert_eq!(
        diagnostic.title,
        "Variadic Fixed Parameter Count Is Out Of Range"
    );
}

#[test]
fn foreign_attributes_apply_only_to_their_targets() {
    let library = only(
        "use Doria\\Std\\Ffi\\Library; #[Library(\"zlib\")] function main(): void {}",
        "E0795",
    );
    assert_eq!(library.title, "Foreign Attribute Is Not Valid Here");
    let link_name = only(
        "use Doria\\Std\\Ffi\\LinkName; #[LinkName(\"abs\")] extern \"C\" { /** @safety None. */ function abs(int32 $value): int32; } function main(): void {}",
        "E0795",
    );
    assert!(link_name.message.contains("LinkName"));
    let placed = r#"
use Doria\Std\Ffi\{Library, NonBlocking};

#[Library("m")]
extern "C"
{
    /** @safety Any value. */
    #[NonBlocking]
    function cbrt(float64 $value): float64;
}

function main(): void {}
"#;
    assert!(codes(placed).is_empty(), "{:#?}", findings(placed));
}

#[test]
fn unsafe_and_foreign_declarations_state_their_safety_sections() {
    let missing = r#"
extern "C"
{
    function abs(int32 $value): int32;
}

unsafe function release(int $address): void {}

class Port
{
    unsafe function flush(): void {}
}

function main(): void {}
"#;
    let found = findings(missing);
    assert_eq!(
        found
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0796", "E0796", "E0796"],
        "{found:#?}"
    );
    assert!(found
        .iter()
        .all(|diagnostic| diagnostic.severity == DiagnosticSeverity::Warning));

    let shared = r#"
/** @safety Every pointer argument stays valid for the call. */
extern "C"
{
    function abs(int32 $value): int32;
    function labs(int64 $value): int64;
}

function main(): void {}
"#;
    assert!(codes(shared).is_empty(), "{:#?}", findings(shared));
}

#[test]
fn calling_a_c_function_pointer_needs_an_unsafe_context() {
    let source = r#"
use Doria\Std\Ffi\Opaque;

function invoke(extern "C" function(int32): int32 $callback, ?extern "C" function(int32): int32 $maybe): void
{
    echo $callback(1);
    echo unsafe($callback(2));
    if ($maybe != null) {
        echo unsafe($maybe(3));
    }
}

function main(): void {}
"#;
    let found = findings(source);
    assert_eq!(
        found
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        ["E0785"],
        "{found:#?}"
    );
    assert!(found[0].message.contains("C function pointer"));
}

#[test]
fn foreign_calls_build_natively_and_report_what_cannot_be_built_yet() {
    let source = format!("{ABS}function main(): void {{ echo unsafe(abs(-3)); }}");
    assert!(codes(&source).is_empty(), "{:#?}", findings(&source));
    interpreter_host::register();
    doriac::compile_source(
        "ffi.doria",
        source.clone(),
        doriac::backend::BackendTarget::Debug,
    )
    .expect("the interpreter calls C through the native companion");
    let output = doriac::compile_source("ffi.doria", source, doriac::backend::BackendTarget::Php)
        .expect("PHP output calls C through the native companion");
    assert!(
        matches!(
            output,
            doriac::backend::BackendOutput::TextWithCompanion { .. }
        ),
        "{output:?}"
    );

    let unsafe_only = "/** @safety None. */ unsafe function tick(): int { return 1; } function main(): void { echo unsafe(tick()); }";
    let output = doriac::compile_source_to_debug("tick.doria", unsafe_only)
        .expect("an unsafe function with no foreign code builds");
    assert!(!output.is_empty());
}

const COLOR: &str = r#"
extern "C" struct Color
{
    uint8 $red;
    uint8 $green;
    uint8 $blue;
    uint8 $alpha = 255;
}

extern "C" union Value
{
    int32 $number;
    float32 $ratio;
    Color $color;
}

extern "C" struct Stream;
"#;

#[test]
fn foreign_structs_are_built_from_every_field_without_a_default() {
    for body in [
        "let $color = new Color(red: 1, green: 2, blue: 3); echo $color->alpha;",
        "let $color = new Color(1, 2, 3, 4); echo $color->red;",
        "writable Color $color = new Color(red: 1, green: 2, blue: 3); $color->alpha = 9; echo $color->alpha;",
        "let $size = Color::SIZE; let $alignment = Color::ALIGNMENT; echo $size + $alignment;",
    ] {
        let source = format!("{COLOR}function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let missing = format!("{COLOR}function main(): void {{ let $color = new Color(red: 1); }}");
    assert!(!codes(&missing).is_empty(), "missing fields are reported");
    let readonly = format!(
        "{COLOR}function main(): void {{ let $color = new Color(red: 1, green: 2, blue: 3); $color->red = 4; }}"
    );
    only(&readonly, "E0479");
}

#[test]
fn a_union_is_built_zeroed_or_from_one_named_member() {
    for body in [
        "let $value = new Value();",
        "let $value = new Value(number: 3);",
        "writable Value $value = new Value(); $value->ratio = 1.5;",
        "let $value = new Value(number: 3); echo unsafe($value->number);",
    ] {
        let source = format!("{COLOR}function main(): void {{ {body} }}");
        assert!(
            codes(&source).is_empty(),
            "{body}: {:#?}",
            findings(&source)
        );
    }
    for body in [
        "let $value = new Value(number: 3, ratio: 1.5);",
        "let $value = new Value(3);",
    ] {
        let source = format!("{COLOR}function main(): void {{ {body} }}");
        let diagnostic = only(&source, "E0799");
        assert_eq!(diagnostic.title, "Union Construction Names One Member");
    }
    let read = format!(
        "{COLOR}function main(): void {{ let $value = new Value(number: 3); echo $value->number; }}"
    );
    let diagnostic = only(&read, "E0785");
    assert!(diagnostic.message.contains("union member `$number`"));
}

#[test]
fn foreign_aggregates_have_fields_and_constants_only() {
    for (body, title) in [
        (
            "let $color = new Color(red: 1, green: 2, blue: 3); echo $color->hue;",
            "Foreign Aggregate Has No Such Field",
        ),
        (
            "let $color = new Color(red: 1, green: 2, blue: 3); $color->blend();",
            "Foreign Aggregate Has No Methods",
        ),
        (
            "echo Color::COUNT;",
            "Foreign Aggregate Has No Such Constant",
        ),
    ] {
        let source = format!("{COLOR}function main(): void {{ {body} }}");
        let diagnostic = only(&source, "E0798");
        assert_eq!(diagnostic.title, title, "{body}");
    }
    for (declaration, title) in [
        (
            "extern \"C\" struct Pair { int32 $left; int32 $left; }",
            "Foreign Field Is Declared Twice",
        ),
        (
            "extern \"C\" union Either { int32 $left = 1; float32 $right; }",
            "Union Member Cannot Have A Default",
        ),
        (
            "extern \"C\" struct Empty { }",
            "Foreign Aggregate Has No Fields",
        ),
    ] {
        let source = format!("{declaration} function main(): void {{}}");
        let diagnostic = only(&source, "E0798");
        assert_eq!(diagnostic.title, title, "{declaration}");
    }
    let unsafe_field = "extern \"C\" struct Named { string $name; } function main(): void {}";
    only(unsafe_field, "E0786");
    let recursive =
        "extern \"C\" struct Node { int32 $value; Node $next; } function main(): void {}";
    only(recursive, "E0786");
}

/// `?Color` narrows with `!= null` and `is Color`, coalesces with `??` and
/// reads a field with `?->` (Decision 0148 section 6); a foreign aggregate
/// still has no methods, through `?->` as through `->`.
#[test]
fn nullable_foreign_aggregates_narrow_and_read_fields_null_safe() {
    for body in [
        "?Color $maybe = null; echo $maybe?->red ?? 0;",
        "?Color $maybe = new Color(red: 1, green: 2, blue: 3); if ($maybe is Color) { echo $maybe->green; }",
        "?Color $maybe = null; if ($maybe != null) { echo $maybe->blue; }",
        "?Color $maybe = null; let $color = $maybe ?? new Color(red: 1, green: 2, blue: 3); echo $color->alpha;",
        "let $color = new Color(red: 1, green: 2, blue: 3); echo $color is Color;",
        "?Value $value = null; unsafe { echo $value?->number ?? 0; }",
    ] {
        let source = format!("{COLOR}function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let union_read = format!(
        "{COLOR}function main(): void {{ ?Value $value = null; echo $value?->number ?? 0; }}"
    );
    only(&union_read, "E0785");
    let method =
        format!("{COLOR}function main(): void {{ ?Color $maybe = null; $maybe?->blend(); }}");
    assert!(
        codes(&method).contains(&"E0507"),
        "{:#?}",
        findings(&method)
    );
    let absent =
        format!("{COLOR}function main(): void {{ ?Color $maybe = null; echo $maybe->red; }}");
    only(&absent, "E0506");
}

#[test]
fn an_incomplete_struct_is_used_only_through_a_pointer() {
    let pointer = format!(
        "use Doria\\Std\\Ffi\\WritablePointer; {COLOR} extern \"C\" {{ /** @safety Valid streams. */ function finish(WritablePointer<Stream> $stream): int32; }} function main(): void {{}}"
    );
    assert!(codes(&pointer).is_empty(), "{:#?}", findings(&pointer));
    let by_value =
        format!("{COLOR}function consume(Stream $stream): void {{}} function main(): void {{}}");
    let diagnostic = only(&by_value, "E0787");
    assert!(diagnostic
        .helps
        .iter()
        .any(|help| help.contains("Pointer<Stream>")));
}

#[test]
fn foreign_aggregates_cross_the_c_boundary_by_value_and_by_pointer() {
    let source = format!(
        "use Doria\\Std\\Ffi\\Pointer; {COLOR} extern \"C\" {{ /** @safety Any color. */ function blend(Color $left, Pointer<Color> $right): Color; }} function main(): void {{}}"
    );
    assert!(codes(&source).is_empty(), "{:#?}", findings(&source));
}

#[test]
fn fixed_length_array_fields_read_and_are_supplied_as_regions() {
    // Decision 0148 section 6 with the amendment of 2026-11-16.
    let declaration = "extern \"C\" struct Tip { uint16[3] $text; int32 $length; }";
    for body in [
        "let $tip = new Tip(length: 0); ArrayRegion<uint16> $text = $tip->text; echo $text->length;",
        "writable Tip $tip = new Tip(length: 0); writable WritableArrayRegion<uint16> $text = $tip->text; $text[0] = UInt16::from(1); echo $tip->text[0];",
        "writable Tip $tip = new Tip(length: 0); $tip->text[1] = UInt16::from(7); $tip->text[1] += UInt16::from(1);",
        "uint16[] $letters = [72, 105, 33]; let $tip = new Tip(text: $letters->getRegion(0, 3), length: 3); echo $tip->text[2];",
        "uint16[] $letters = [72, 105, 33, 0]; let $count = 3; let $tip = new Tip(text: $letters->getRegion(0, $count), length: 3);",
        "let $first = new Tip(length: 0); let $second = new Tip(text: $first->text, length: 1);",
    ] {
        let source = format!("{declaration} function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let known = only(
        &format!("{declaration} function main(): void {{ uint16[] $letters = [72, 105, 33, 0]; let $tip = new Tip(text: $letters->getRegion(0, 4), length: 4); }}"),
        "E0803",
    );
    assert_eq!(known.title, "Array Region Length Does Not Match The Field");
    // A readonly place gives a readonly region.
    let readonly = codes(&format!(
        "{declaration} function main(): void {{ let $tip = new Tip(length: 0); $tip->text[0] = UInt16::from(1); }}"
    ));
    assert!(!readonly.is_empty());
}

#[test]
fn assigning_a_fixed_length_array_field_copies_a_region_of_its_count() {
    // Decision 0148 section 6, amended 2026-11-17.
    let declaration =
        "extern \"C\" struct Tip { uint16[3] $text; uint16[3] $other; int32 $length; }";
    for body in [
        "uint16[] $letters = [1, 2, 3]; writable Tip $tip = new Tip(length: 0); $tip->text = $letters->getRegion(0, 3);",
        "uint16[] $letters = [1, 2, 3, 4]; let $count = 3; writable Tip $tip = new Tip(length: 0); $tip->text = $letters->getRegion(1, $count);",
        "writable Tip $tip = new Tip(length: 0); $tip->text = $tip->other->getRegion(0, 3);",
        "let $source = new Tip(length: 0); writable Tip $tip = new Tip(length: 0); ($tip->text) = $source->other;",
    ] {
        let source = format!("{declaration} function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let known = only(
        &format!("{declaration} function main(): void {{ uint16[] $letters = [1, 2, 3, 4]; writable Tip $tip = new Tip(length: 0); $tip->text = $letters->getRegion(0, 4); }}"),
        "E0803",
    );
    assert_eq!(known.title, "Array Region Length Does Not Match The Field");
    // The field of a readonly place is not assigned.
    assert!(!codes(&format!("{declaration} function main(): void {{ uint16[] $letters = [1, 2, 3]; let $tip = new Tip(length: 0); $tip->text = $letters->getRegion(0, 3); }}")).is_empty());
    // A writable region, including a field of a writable place, is not a
    // readonly one, and a field is not a number.
    for body in [
        "writable uint16[] $letters = [1, 2, 3]; writable Tip $tip = new Tip(length: 0); $tip->text = $letters->getWritableRegion(0, 3);",
        "writable Tip $tip = new Tip(length: 0); $tip->text = $tip->other;",
        "writable Tip $tip = new Tip(length: 0); $tip->text += 1;",
        "uint16[] $letters = [1, 2, 3]; writable Tip $tip = new Tip(length: 0); $tip->text = $letters;",
    ] {
        let source = format!("{declaration} function main(): void {{ {body} }}");
        assert!(!codes(&source).is_empty(), "{body}");
    }
}

const POINTERS: &str = r#"
use Doria\Std\Ffi\{CChar, CLong, CSize, Opaque, Pointer, WritablePointer};

extern "C" struct Point
{
    int32 $x;
    int32 $y;
}

extern "C" struct Handle;

extern "C"
{
    /** @safety Any size. */
    function allocate(CSize $size): WritablePointer<Opaque>;
    /** @safety A handle from `openHandle`. */
    function openHandle(): WritablePointer<Handle>;
    /** @safety A valid callback. */
    function find(Pointer<CChar> $name): Pointer<Opaque>;
}
"#;

fn pointer_program(body: &str) -> String {
    format!("{POINTERS}function main(): void {{ writable int32 $value = 3; writable Point $point = new Point(x: 1, y: 2); {body} }}")
}

/// `pointer_program` with a class holding an FFI-safe property and helpers
/// that read, change and take values.
fn pin_program(body: &str) -> String {
    format!(
        "class Box {{ writable int32 $count = 0; writable int32 $other = 0; writable function reset(): void {{ $this->count = 0; }} }} function consume(take Box $box): void {{}} function show(Point $point): void {{ echo $point->x; }} function shift(writable Point $point): void {{ $point->x = 9; }} {}",
        pointer_program(body)
    )
}

#[test]
fn pointer_members_have_their_types() {
    for body in [
        "unsafe { let $pointer = WritablePointer::to($value); $pointer->write(7); int32 $read = $pointer->read(); echo $read; }",
        "unsafe { let $pointer = WritablePointer::to($value); $pointer->writeUnaligned(7); int32 $read = $pointer->readUnaligned(); echo $read; }",
        "unsafe { let $pointer = Pointer::to($value); Pointer<int32> $next = $pointer->offset(1); Pointer<int32> $byte = $pointer->byteOffset(4); echo $next == $byte; }",
        "unsafe { let $field = WritablePointer::to($point->y); $field->write(5); } unsafe { Point $copy = Pointer::to($point)->read(); echo $copy->x; }",
        "unsafe { let $pointer = WritablePointer::to($value); Pointer<uint8> $bytes = Pointer::cast($pointer); WritablePointer<uint8> $writable = WritablePointer::cast($pointer); echo $bytes->address == $writable->address; }",
        "unsafe { ?Pointer<int64> $absent = Pointer::fromAddress(0); echo $absent == null; }",
        "unsafe { let $address = find(Pointer::cast(Pointer::to($value))); extern \"C\" function(int32): int32 $callback = Pointer::toFunction($address); echo $callback(3); }",
        "unsafe { let $memory = allocate(CSize::from(8)); WritablePointer<uint8> $bytes = WritablePointer::cast($memory); let $skipped = $memory->byteOffset(4); echo $bytes->address < $skipped->address; }",
        "let $readonly = Pointer::from(unsafe(WritablePointer::to($value))); echo $readonly->address;",
        "unsafe { let $pointer = WritablePointer::to($value); let $same = WritablePointer::to($value); echo $pointer == $same; }",
    ] {
        let source = pointer_program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
}

/// `?Pointer<T>` and `?WritablePointer<T>` narrow with `is`, `??` and `?->`
/// (Decision 0148 section 3). `?->` reaches every pointer member, its
/// value is nullable, and its unsafe members still need an unsafe context.
#[test]
fn nullable_pointers_narrow_with_is_and_reach_members_null_safe() {
    for body in [
        "unsafe { ?Pointer<int32> $maybe = Pointer::to($value); ?int32 $read = $maybe?->read(); echo $read ?? 0; }",
        "unsafe { ?WritablePointer<int32> $maybe = WritablePointer::to($value); $maybe?->write(4); $maybe?->writeUnaligned(5); }",
        "unsafe { ?Pointer<int32> $maybe = Pointer::to($value); ?Pointer<int32> $next = $maybe?->offset(1)?->byteOffset(4); echo $next == null; }",
        "?Pointer<int32> $maybe = null; ?uint64 $address = $maybe?->address; echo $address ?? 0;",
        "unsafe { ?Pointer<Point> $maybe = Pointer::to($point); ?Point $copy = $maybe?->read(); echo $copy?->x ?? 0; }",
        "unsafe { ?Pointer<int32> $maybe = Pointer::to($value); if ($maybe is Pointer<int32>) { echo $maybe->read(); } }",
        "unsafe { ?WritablePointer<int32> $maybe = WritablePointer::to($value); echo $maybe is Pointer<int32>; echo $maybe is WritablePointer<int64>; }",
        "unsafe { let $pointer = Pointer::to($value); echo $pointer is Pointer<int32>; }",
    ] {
        let source = pointer_program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let read = pointer_program(
        "?Pointer<int32> $maybe = unsafe(Pointer::to($value)); echo $maybe?->read() ?? 0;",
    );
    assert!(
        only(&read, "E0785")
            .message
            .contains("reading through a pointer"),
        "{:#?}",
        findings(&read)
    );
    let write = pointer_program("?Pointer<int32> $maybe = null; $maybe?->write(1);");
    only(&write, "E0304");
    let absent = pointer_program("?Pointer<int32> $maybe = null; echo $maybe->address;");
    only(&absent, "E0506");
}
#[test]
fn pointer_operations_need_an_unsafe_context() {
    for (body, operation) in [
        ("let $pointer = Pointer::to($value);", "forming a pointer"),
        (
            "let $pointer = unsafe(Pointer::to($value)); echo $pointer->read();",
            "reading through a pointer",
        ),
        (
            "let $pointer = unsafe(WritablePointer::to($value)); $pointer->write(1);",
            "writing through a pointer",
        ),
        (
            "let $pointer = unsafe(Pointer::to($value)); let $next = $pointer->offset(1);",
            "offsetting a pointer",
        ),
        (
            "let $pointer = unsafe(Pointer::to($value)); Pointer<uint8> $bytes = Pointer::cast($pointer);",
            "converting a pointer",
        ),
        (
            "?Pointer<int32> $pointer = Pointer::fromAddress(16);",
            "converting an address to a pointer",
        ),
    ] {
        let diagnostic = only(&pointer_program(body), "E0785");
        assert!(
            diagnostic.message.contains(operation),
            "{body}: {diagnostic:#?}"
        );
    }
    let safe = pointer_program(
        "let $pointer = unsafe(WritablePointer::to($value)); echo $pointer->address; let $readonly = Pointer::from($pointer); echo $readonly == Pointer::from($pointer);",
    );
    assert!(codes(&safe).is_empty(), "{:#?}", findings(&safe));
}

#[test]
fn reading_writing_and_offsetting_need_a_pointee_with_a_size() {
    for body in [
        "unsafe { let $memory = allocate(CSize::from(8)); echo $memory->read(); }",
        "unsafe { let $memory = allocate(CSize::from(8)); let $next = $memory->offset(1); }",
        "unsafe { let $handle = openHandle(); let $copy = $handle->readUnaligned(); }",
    ] {
        let diagnostic = only(&pointer_program(body), "E0800");
        assert_eq!(
            diagnostic.title,
            "Pointer Operation Needs A Pointee With A Size"
        );
    }
    let bytes = pointer_program(
        "unsafe { let $handle = openHandle(); let $next = $handle->byteOffset(16); echo $next->address; }",
    );
    assert!(codes(&bytes).is_empty(), "{:#?}", findings(&bytes));
}

#[test]
fn a_pointer_addresses_a_place_of_an_ffi_safe_type() {
    for body in [
        "unsafe { let $pointer = Pointer::to(3); }",
        "unsafe { let $pointer = Pointer::to(Int32::from(3)); }",
    ] {
        let diagnostic = only(&pointer_program(body), "E0801");
        assert_eq!(diagnostic.title, "Pointer Source Is Not A Place");
    }
    let text =
        pointer_program("let $text = \"zlib\"; unsafe { let $pointer = Pointer::to($text); }");
    assert!(codes(&text).contains(&"E0786"), "{:#?}", findings(&text));
}

#[test]
fn a_conversion_takes_its_target_from_the_expected_type() {
    for body in [
        "unsafe { let $pointer = WritablePointer::to($value); let $bytes = Pointer::cast($pointer); }",
        "unsafe { let $pointer = WritablePointer::to($value); int $number = Pointer::cast($pointer); }",
        "unsafe { let $address = Pointer::fromAddress(16); }",
        "unsafe { let $function = Pointer::toFunction(find(Pointer::cast(Pointer::to($value)))); }",
    ] {
        let diagnostic = only(&pointer_program(body), "E0802");
        assert_eq!(diagnostic.title, "Pointer Conversion Needs A Target Type");
    }
}

#[test]
fn a_conversion_takes_a_stated_target_before_the_expected_type() {
    // Decision 0148, Amendment: Type Arguments For Handles: `cast`,
    // `fromAddress` and `toFunction` declare one type parameter, the pointee
    // or the C function pointer type.
    let accepted = pointer_program(
        "unsafe { let $pointer = WritablePointer::to($value); echo Pointer::cast<int32>($pointer)->read(); let $bytes = WritablePointer::cast<uint8>($pointer); let $untyped = WritablePointer::cast<Opaque>($pointer); let $address = Pointer::fromAddress<int32>(16); let $function = Pointer::toFunction<extern \"C\" function(Pointer<Opaque>): ?Pointer<Opaque>>(Pointer::cast<Opaque>(Pointer::to($value))); }",
    );
    assert_eq!(
        codes(&accepted),
        Vec::<&str>::new(),
        "{:#?}",
        findings(&accepted)
    );
    for (body, code) in [
        ("unsafe { let $function = Pointer::toFunction<int32>(Pointer::cast<Opaque>(Pointer::to($value))); }", "E0802"),
        ("unsafe { let $pointer = Pointer::cast<int32, int32>(Pointer::to($value)); }", "E0812"),
        // A stated pointee meets the rule a written `Pointer<T>` meets.
        ("unsafe { let $pointer = Pointer::cast<string>(Pointer::to($value)); }", "E0786"),
        ("unsafe { let $pointer = Pointer::to<int32>($value); }", "E0811"),
    ] {
        let source = pointer_program(body);
        assert!(codes(&source).contains(&code), "{body}: {:#?}", findings(&source));
    }
}

#[test]
fn pointers_have_only_their_own_members() {
    let write = only(
        &pointer_program("unsafe { let $pointer = Pointer::to($value); $pointer->write(1); }"),
        "E0304",
    );
    assert!(
        write
            .helps
            .iter()
            .any(|help| help.contains("WritablePointer<T>")),
        "{write:#?}"
    );
    let property = only(
        &pointer_program("let $pointer = unsafe(Pointer::to($value)); echo $pointer->adress;"),
        "E0303",
    );
    assert_eq!(property.title, "Unknown Property");
    let ordering = only(
        &pointer_program(
            "let $pointer = unsafe(Pointer::to($value)); let $less = $pointer < $pointer;",
        ),
        "E0441",
    );
    assert_eq!(
        ordering.title,
        "Foreign Value Has No Arithmetic Or Ordering"
    );
}

#[test]
fn a_pin_stops_moves_and_replacement_but_not_field_access() {
    // Decision 0148 section 7, amended 2026-11-16: "Pins stop moves, not
    // field access".
    let conflicting = [
        "unsafe { let $pointer = Pointer::to($value); $value = 4; }",
        "unsafe { let $pointer = WritablePointer::to($value); $value++; }",
        "unsafe { let $pointer = Pointer::to($point); $point = new Point(x: 3, y: 4); }",
        "unsafe { let $field = WritablePointer::to($point->y); $point = new Point(x: 3, y: 4); }",
        "let writable $box = new Box(); unsafe { let $field = Pointer::to($box->count); $box->reset(); }",
        "let writable $box = new Box(); unsafe { let $field = WritablePointer::to($box->count); $box->count = 2; }",
        "let writable $box = new Box(); unsafe { let $field = Pointer::to($box->count); consume($box); }",
        // A `writable` parameter lends the pinned value itself (section 7:
        // the program "cannot pass `writable` access to any of them").
        "unsafe { let $pointer = Pointer::to($point); shift($point); }",
    ];
    for body in conflicting {
        let found = findings(&pin_program(body));
        assert!(
            found.len() == 1 && found[0].code == "E0477",
            "{body}: {found:#?}"
        );
        let diagnostic = found.into_iter().next().expect("one finding");
        assert_eq!(
            diagnostic.title, "Pinned Value Cannot Be Moved Or Replaced",
            "{body}"
        );
        assert!(
            diagnostic
                .related
                .iter()
                .any(|related| related.message == "Pointer Formed Here"),
            "{body}: {diagnostic:#?}"
        );
    }
    for body in [
        "unsafe { let $pointer = WritablePointer::to($value); $pointer->write(4); } $value = 5; echo $value;",
        "unsafe { let $pointer = WritablePointer::to($value); let $again = WritablePointer::to($value); let $readonly = Pointer::to($value); }",
        "unsafe { let $pointer = Pointer::to($value); echo $value; }",
        "unsafe { let $pointer = WritablePointer::to($value); echo $value; }",
        "unsafe { let $pointer = Pointer::to($value); let $writable = WritablePointer::to($value); }",
        "writable int $round = 0; unsafe { while ($round < 2) { $round++; echo $value; let $pointer = WritablePointer::to($value); } }",
        "unsafe { let $pointer = WritablePointer::to($point); $point->x = 5; echo $point->y; $pointer->write(new Point(x: 1, y: 1)); echo $point->x; }",
        "unsafe { let $field = WritablePointer::to($point->y); $point->x = 3; echo $point->y; }",
        "unsafe { let $pointer = Pointer::to($point); show($point); }",
        "let writable $box = new Box(); unsafe { let $field = WritablePointer::to($box->count); $box->other = 2; echo $box->count; }",
    ] {
        let source = pin_program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let capture = pointer_program(
        "unsafe { let $pointer = Pointer::to($value); let $bump = function(): void with (writable $value) { $value = 1; }; }",
    );
    assert!(
        codes(&capture).contains(&"E0654"),
        "{:#?}",
        findings(&capture)
    );
    let inner = only(
        &pointer_program(
            "unsafe { { writable int32 $inner = 1; let $pointer = WritablePointer::to($inner); } }",
        ),
        "E0762",
    );
    assert_eq!(inner.title, "Value Cannot Outlive Borrowed Source");
    let readonly = only(
        &pointer_program(
            "int32 $fixed = 1; unsafe { let $pointer = WritablePointer::to($fixed); }",
        ),
        "E0479",
    );
    assert!(readonly.message.contains("$fixed"));
}

#[test]
fn an_element_pointer_pins_its_collection_and_other_places_are_rejected() {
    // Decision 0148 section 7: an element of an array, list or region is a place.
    let elements = "writable Point[] $points = [new Point(x: 1, y: 2), new Point(x: 3, y: 4)]; writable List<int32> $counts = [1, 2];";
    for body in [
        "unsafe { let $pointer = WritablePointer::to($points[0]); $points[1] = new Point(x: 5, y: 6); }",
        "unsafe { let $field = WritablePointer::to($points[0]->x); $points[0] = new Point(x: 5, y: 6); }",
        "unsafe { let $pointer = Pointer::to($counts[1]); $counts->add(3); }",
        "unsafe { let $pointer = Pointer::to($counts[0]); $counts[0] = 9; }",
        // Checking does not know which position an index names, so the
        // same field of another element may be the pinned value.
        "unsafe { let $field = WritablePointer::to($points[0]->x); $points[1]->x = 8; }",
    ] {
        let found = findings(&pin_program(&format!("{elements} {body}")));
        assert!(
            found.len() == 1
                && found[0].code == "E0477"
                && found[0].title == "Pinned Value Cannot Be Moved Or Replaced",
            "{body}: {found:#?}"
        );
    }
    for body in [
        "unsafe { let $field = WritablePointer::to($points[0]->x); $points[0]->y = 7; $points[1]->y = 8; echo $points[1]->x; }",
        "unsafe { let $pointer = WritablePointer::to($counts[0]); echo $counts[1]; let $again = Pointer::to($counts[1]); }",
        "unsafe { let $region = $points->getRegion(0, 2); let $element = Pointer::to($region[1]); }",
        "unsafe { let $pointer = WritablePointer::to($points[1]); } $points[1] = new Point(x: 0, y: 0);",
    ] {
        let source = pin_program(&format!("{elements} {body}"));
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    for body in [
        "writable Dictionary<string, int32> $named = [\"a\" => 1]; unsafe { let $pointer = Pointer::to($named[\"a\"]); }",
        "mixed $boxed = new Point(x: 1, y: 2); if ($boxed is Point) { unsafe { let $field = Pointer::to($boxed->x); } }",
    ] {
        let place = only(&pointer_program(body), "E0801");
        assert_eq!(place.title, "Pointer Source Is Not A Place", "{body}");
    }
}
fn region_program(body: &str) -> String {
    format!(
        "use Doria\\Std\\Ffi\\{{Pointer, WritablePointer}}; use Doria\\Std\\Io\\{{ByteRegion, WritableByteRegion}}; function consume(take Bytes $bytes): void {{}} function main(): void {{ writable Bytes $buffer = Bytes::allocate(8); {body} }}"
    )
}

#[test]
fn a_region_pointer_needs_an_unsafe_context_and_pins_the_storage() {
    // Decision 0148 section 7: `pointer` on both byte regions and
    // `writablePointer` with writable access to a writable one; forming
    // either pins the region's storage until the unsafe context ends.
    for body in [
        "unsafe { Pointer<uint8> $data = $buffer->getRegion(0, 4)->pointer; echo $data->read(); }",
        "let $region = $buffer->getRegion(2, 4); unsafe { let $data = $region->pointer; let $again = $region->pointer; echo $data == $again; } echo $buffer[0];",
        "writable WritableByteRegion $region = $buffer->getWritableRegion(0, 4); unsafe { WritablePointer<uint8> $data = $region->writablePointer; $data->write(UInt8::from(1)); Pointer<uint8> $read = $region->pointer; echo $read->read(); }",
        "let $text = \"Doria\"; unsafe { Pointer<uint8> $data = $text->byteRegion->pointer; echo $data->read(); }",
        "unsafe { let $data = $buffer->getRegion(0, 4)->pointer; echo $buffer[1]; }",
        "unsafe { let $data = $buffer->getRegion(0, 4)->pointer; } consume($buffer);",
    ] {
        let source = region_program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let outside = only(
        &region_program("let $region = $buffer->getRegion(0, 4); let $data = $region->pointer;"),
        "E0785",
    );
    assert!(outside.message.contains("forming a pointer to a region"));
    let readonly = only(
        &region_program(
            "let $region = $buffer->getWritableRegion(0, 4); unsafe { let $data = $region->writablePointer; }",
        ),
        "E0479",
    );
    assert!(readonly.message.contains("$region"), "{readonly:#?}");
    assert!(!codes(&region_program(
        "let $region = $buffer->getRegion(0, 4); unsafe { let $data = $region->writablePointer; }"
    ))
    .is_empty());
    let moved = only(
        &region_program(
            "unsafe { let $data = $buffer->getRegion(0, 4)->pointer; consume($buffer); }",
        ),
        "E0477",
    );
    assert_eq!(moved.title, "Pinned Value Cannot Be Moved Or Replaced");
    let replaced = only(
        &region_program(
            "unsafe { let $data = $buffer->getRegion(0, 4)->pointer; $buffer = Bytes::allocate(2); }",
        ),
        "E0477",
    );
    assert_eq!(replaced.title, "Pinned Value Cannot Be Moved Or Replaced");
    let temporary = only(
        &region_program("unsafe { let $data = Bytes::allocate(4)->getRegion(0, 4)->pointer; }"),
        "E0762",
    );
    assert_eq!(temporary.title, "Value Cannot Outlive Borrowed Source");
    let inner = only(
        &region_program(
            "unsafe { { let $local = Bytes::allocate(4); let $data = $local->getRegion(0, 4)->pointer; } }",
        ),
        "E0762",
    );
    assert_eq!(inner.title, "Value Cannot Outlive Borrowed Source");
}

#[test]
fn boundary_values_convert_explicitly_and_compare_only_for_equality() {
    for body in [
        "let $long = CLong::from(5); ?CLong $maybe = CLong::tryFrom(-1); echo $long == CLong::from(5); echo $maybe == null;",
        "let $size = CSize::from($value); int64 $length = Int64::from($size); uint8 $small = UInt8::from($size); echo $length;",
    ] {
        let source = pointer_program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let boundary = only(
        &pointer_program("let $long = CLong::from(CSize::from(1));"),
        "E0443",
    );
    assert!(
        boundary
            .helps
            .iter()
            .any(|help| help.contains("Int64::from")),
        "{boundary:#?}"
    );
    only(&pointer_program("let $long = CLong::from(1.5);"), "E0443");
    let arithmetic = only(
        &pointer_program("let $long = CLong::from(5); let $next = $long + $long;"),
        "E0441",
    );
    assert_eq!(
        arithmetic.title,
        "Foreign Value Has No Arithmetic Or Ordering"
    );
    only(
        &pointer_program("let $long = CLong::parse(\"5\");"),
        "E0304",
    );
}

#[test]
fn pointer_operations_report_that_they_cannot_be_built_yet() {
    let source = "use Doria\\Std\\Ffi\\{CLong, Pointer}; function main(): void { writable int32 $value = 1; let $pointer = unsafe(Pointer::to($value)); let $long = CLong::from(2); }";
    assert!(codes(source).is_empty(), "{:#?}", findings(source));
    // Every target builds boundary conversions and pointer operations,
    // including a pointer to a local; the interpreter runs those through
    // the native companion.
    interpreter_host::register();
    doriac::compile_source(
        "ffi.doria",
        source.to_string(),
        doriac::backend::BackendTarget::Debug,
    )
    .expect("the interpreter runs pointer operations through the companion");
    // A pointer to a class property builds for the native targets, as one
    // to a foreign struct field does (section 7, amended 2026-11-21).
    let property = "use Doria\\Std\\Ffi\\Pointer; class Box { int32 $count = 0; } function main(): void { let $box = new Box(); let $pointer = unsafe(Pointer::to($box->count)); }";
    if let Err(diagnostics) = doriac::compile_source(
        "ffi.doria",
        property.to_string(),
        doriac::backend::BackendTarget::Native,
    ) {
        panic!("a pointer to a property builds: {diagnostics:#?}");
    }
}

/// A null-safe field of a foreign struct or union in a writable place is a
/// writable region receiver, as the same field without `?->` is (Decision
/// 0148 section 6); a null-safe access is still never a write target.
#[test]
fn null_safe_fields_of_writable_places_are_writable_receivers() {
    let declarations = "extern \"C\" struct Tip { int32 $id; uint16[3] $text; } class Holder { writable ?Tip $tip = null; } function find(): ?Tip { return new Tip(id: 1); }";
    for body in [
        "let writable $holder = new Holder(); uint16[] $source = [1, 2, 3]; echo $holder->tip?->text?->copyFrom($source->getRegion(0, 3)) ?? -1;",
        "writable ?Tip $tip = find(); uint16[] $source = [1, 2, 3]; echo $tip?->text?->copyFrom($source->getRegion(0, 3)) ?? -1;",
    ] {
        let source = format!("{declarations} function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    let readonly = format!("{declarations} function main(): void {{ ?Tip $tip = find(); uint16[] $source = [1, 2, 3]; echo $tip?->text?->copyFrom($source->getRegion(0, 3)) ?? -1; }}");
    // A readonly place gives a readonly `ArrayRegion<T>`, which has no
    // `copyFrom`, with `?->` exactly as without it.
    let plain = format!("{declarations} function main(): void {{ Tip $tip = new Tip(id: 1); uint16[] $source = [1, 2, 3]; echo $tip->text->copyFrom($source->getRegion(0, 3)); }}");
    assert_eq!(codes(&plain), ["E0521"], "{:#?}", findings(&plain));
    assert_eq!(codes(&readonly), ["E0521"], "{:#?}", findings(&readonly));
    let target = format!("{declarations} function main(): void {{ let writable $holder = new Holder(); $holder->tip?->id = 5; }}");
    assert_eq!(codes(&target), ["E0511"], "{:#?}", findings(&target));
}

#[test]
fn typed_array_regions_have_the_region_members() {
    for body in [
        "int32[] $numbers = [1, 2]; ArrayRegion<int32> $region = $numbers->getRegion(0, 2); int32 $first = $region[0]; int $length = $region->length; ArrayRegion<int32> $part = $region->getRegion(1, 1); echo $first; echo $length; echo $part[0];",
        "writable int32[] $numbers = [1, 2]; writable WritableArrayRegion<int32> $region = $numbers->getWritableRegion(0, 2); $region[1] = 5; int32[] $other = [3]; int $copied = $region->copyFrom($other->getRegion(0, 1)); echo $copied;",
        "string[] $names = [\"Ada\"]; ArrayRegion<string> $region = $names->getRegion(0, 1); echo $region->length;",
        "writable int32[] $numbers = [1]; unsafe { Pointer<int32> $data = $numbers->getRegion(0, 1)->pointer; } unsafe { writable WritableArrayRegion<int32> $region = $numbers->getWritableRegion(0, 1); WritablePointer<int32> $writable = $region->writablePointer; }",
    ] {
        let source = format!("use Doria\\Std\\Ffi\\{{Pointer, WritablePointer}}; function main(): void {{ {body} }}");
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    for (body, code) in [
        // A readonly region gives no writable access.
        ("int32[] $numbers = [1]; let $region = $numbers->getRegion(0, 1); let $writable = $region->getWritableRegion(0, 1);", ""),
        ("int32[] $numbers = [1]; let $region = $numbers->getRegion(0, 1); unsafe { let $data = $region->writablePointer; }", ""),
        // `string` is not FFI-safe, so its region has no pointer.
        ("string[] $names = [\"Ada\"]; let $region = $names->getRegion(0, 1); unsafe { let $data = $region->pointer; }", ""),
        // Only byte regions move bytes inside themselves.
        ("writable int32[] $numbers = [1, 2]; writable WritableArrayRegion<int32> $region = $numbers->getWritableRegion(0, 2); $region->copyWithin(0, 1, 1);", ""),
        ("int32[] $numbers = [1]; let $region = $numbers->getRegion(0, 1); let $data = $region->pointer;", "E0785"),
    ] {
        let found = codes(&format!("use Doria\\Std\\Ffi\\{{Pointer, WritablePointer}}; function main(): void {{ {body} }}"));
        assert!(!found.is_empty(), "{body} should not check");
        if !code.is_empty() {
            assert!(found.iter().all(|found| *found == code), "{body}: {found:?}");
        }
    }
    // A pointer pins the array, so it cannot be lent as writable in the
    // same unsafe context.
    let pinned = only(
        "use Doria\\Std\\Ffi\\Pointer; function main(): void { writable int32[] $numbers = [1]; unsafe { Pointer<int32> $data = $numbers->getRegion(0, 1)->pointer; let $region = $numbers->getWritableRegion(0, 1); } }",
        "E0477",
    );
    assert_eq!(pinned.title, "Pinned Value Cannot Be Moved Or Replaced");
    // A live writable region excludes other access to its source.
    let conflict = codes("function main(): void { writable int32[] $numbers = [1, 2]; writable WritableArrayRegion<int32> $region = $numbers->getWritableRegion(0, 2); echo $numbers[0]; $region[0] = 3; }");
    assert!(!conflict.is_empty());
}

#[test]
fn array_region_copies_need_elements_that_can_be_duplicated() {
    let declarations = "class Token { function __construct(int $id) {} } class Copied implements Cloneable { function __construct(int $id) {} function clone(): self { return new Copied($this->id); } }";
    let copy = |element: &str, value: &str| {
        format!("{declarations} function main(): void {{ {element}[] $source = [{value}]; writable {element}[] $target = [{value}]; let writable $region = $target->getWritableRegion(0, 1); echo $region->copyFrom($source->getRegion(0, 1)); }}")
    };
    for (element, value) in [
        ("string", "\"Ada\""),
        ("(?string)", "null"),
        ("Copied", "new Copied(1)"),
        ("(?Copied)", "null"),
    ] {
        let source = copy(element, value);
        assert!(
            codes(&source).is_empty(),
            "{element}: {:#?}",
            findings(&source)
        );
    }
    for (element, value) in [
        ("Token", "new Token(1)"),
        ("(?Token)", "null"),
        ("SharedReference<Token>", "shared new Token(1)"),
        ("List<int>", "[1]"),
        ("mixed", "1"),
    ] {
        assert_eq!(codes(&copy(element, value)), ["E0528"], "{element}");
    }
    let generic = "function copy<T>(writable WritableArrayRegion<T> $target, ArrayRegion<T> $source): int { return $target->copyFrom($source); } function main(): void {}";
    assert_eq!(codes(generic), ["E0528"]);
}

#[test]
fn an_element_borrowed_through_an_array_region_holds_the_array() {
    let program = |body: &str| {
        format!(
            "class Leaf {{ function __construct(writable int $value) {{}} }}
            function pick(ArrayRegion<Leaf> $leaves): Leaf {{ return $leaves[0]; }}
            function part(Leaf[] $leaves): ArrayRegion<Leaf> {{ return $leaves->getRegion(0, 1); }}
            function consume(take Leaf[] $leaves): void {{}}
            function main(): void {{ writable Leaf[] $leaves = [new Leaf(1), new Leaf(2)]; {body} }}"
        )
    };
    for body in [
        "let $leaf = pick($leaves->getRegion(0, 1)); echo $leaf->value; $leaves[0] = new Leaf(3);",
        "let $leaf = $leaves->getRegion(0, 1)[0]; echo $leaf->value; consume($leaves);",
        "let $region = $leaves->getRegion(0, 2); foreach ($region as Leaf $leaf) { echo $leaves[0]->value; echo $leaf->value; } $leaves[0] = new Leaf(3);",
    ] {
        let source = program(body);
        assert!(codes(&source).is_empty(), "{body}: {:#?}", findings(&source));
    }
    for (body, code) in [
        ("let $leaf = pick($leaves->getRegion(0, 1)); consume($leaves); echo $leaf->value;", "E0763"),
        ("let $region = $leaves->getRegion(0, 1); let $leaf = $region[0]; $leaves[0] = new Leaf(4); echo $leaf->value;", "E0763"),
        ("let writable $region = $leaves->getWritableRegion(0, 2); let $leaf = $region[0]; $region[0] = new Leaf(4); echo $leaf->value;", "E0477"),
        ("let $leaf = part([new Leaf(3)])[0]; echo $leaf->value;", "E0762"),
        ("let writable $region = $leaves->getWritableRegion(0, 2); let $leaf = new Leaf(5); $region[0] = $leaf; echo $leaf->value;", "E0470"),
        ("Leaf[] $other = [new Leaf(5)]; let writable $region = $leaves->getWritableRegion(0, 2); $region[0] = $other[0];", "E0478"),
        ("foreach ($leaves->getRegion(0, 2) as Leaf $leaf) { $leaves[0] = new Leaf(9); echo $leaf->value; }", "E0477"),
        ("let writable $region = $leaves->getWritableRegion(0, 2); foreach ($region as writable Leaf $leaf) { echo $leaves[0]->value; }", "E0477"),
    ] {
        let found = codes(&program(body));
        assert!(!found.is_empty() && found.iter().all(|found| *found == code), "{body}: {found:?}");
    }
}

#[test]
fn a_borrow_stored_through_an_array_region_must_outlive_the_array() {
    let program = |body: &str| {
        format!(
            "function copy(writable WritableArrayRegion<ArrayRegion<int>> $target, ArrayRegion<ArrayRegion<int>> $source): int {{ return $target->copyFrom($source); }}
            function main(): void {{
                int[] $kept = [1, 2];
                writable ArrayRegion<int>[] $parts = [$kept->getRegion(0, 1)];
                writable List<ArrayRegion<int>>[] $lists = [[$kept->getRegion(0, 1)]];
                {{ int[] $short = [3]; {body} }}
                echo $parts[0][0]; echo $lists[0]->count;
            }}"
        )
    };
    let kept = program("let writable $region = $parts->getWritableRegion(0, 1); $region[0] = $kept->getRegion(1, 1); foreach ($region as writable ArrayRegion<int> $part) { $part = $kept->getRegion(0, 2); }");
    assert!(codes(&kept).is_empty(), "{:#?}", findings(&kept));
    // Replacing an element leaves alone what the old element borrowed.
    let replaced = program("writable ArrayRegion<int>[] $inner = [$kept->getRegion(0, 1)]; foreach ($inner as writable ArrayRegion<int> $part) { $part = $short->getRegion(0, 1); } echo $inner[0][0];");
    assert!(codes(&replaced).is_empty(), "{:#?}", findings(&replaced));
    for body in [
        "let writable $region = $parts->getWritableRegion(0, 1); $region[0] = $short->getRegion(0, 1);",
        "$parts->getWritableRegion(0, 1)[0] = $short->getRegion(0, 1);",
        "ArrayRegion<int>[] $others = [$short->getRegion(0, 1)]; let writable $region = $parts->getWritableRegion(0, 1); echo $region->copyFrom($others->getRegion(0, 1));",
        "ArrayRegion<int>[] $others = [$short->getRegion(0, 1)]; let writable $region = $parts->getWritableRegion(0, 1); echo copy($region, $others->getRegion(0, 1));",
        "let writable $region = $parts->getWritableRegion(0, 1); foreach ($region as writable ArrayRegion<int> $part) { $part = $short->getRegion(0, 1); }",
        "let writable $region = $lists->getWritableRegion(0, 1); $region[0]->add($short->getRegion(0, 1));",
        "let writable $region = $lists->getWritableRegion(0, 1); let writable $list = $region[0]; $list->add($short->getRegion(0, 1));",
        "let writable $region = $lists->getWritableRegion(0, 1); foreach ($region as writable List<ArrayRegion<int>> $list) { $list->add($short->getRegion(0, 1)); }",
        // An array's own `foreach` binding keeps the value in the array too.
        "foreach ($lists as writable List<ArrayRegion<int>> $list) { $list->add($short->getRegion(0, 1)); }",
    ] {
        assert_eq!(codes(&program(body)), ["E0762"], "{body}");
    }
}

#[test]
fn the_last_system_code_is_a_readonly_static_int() {
    // Decision 0148 section 16.
    let prelude = "use Doria\\Std\\Ffi\\ForeignCall;\n";
    let read = format!(
        "{prelude}function main(): void {{ int $code = ForeignCall::lastSystemCode; echo $code; }}"
    );
    assert!(codes(&read).is_empty(), "{:#?}", findings(&read));
    let written = format!("{prelude}function main(): void {{ ForeignCall::lastSystemCode = 1; }}");
    assert_eq!(codes(&written), ["E0202"], "{:#?}", findings(&written));
    let unknown = format!("{prelude}function main(): void {{ echo ForeignCall::lastCode; }}");
    assert_eq!(codes(&unknown), ["E0488"], "{:#?}", findings(&unknown));
}

const FOREIGN_STRINGS: &str = r#"
use Doria\Std\Ffi\{CChar, CString, Pointer, Utf16String};
"#;

#[test]
fn foreign_string_pointers_and_readers_need_an_unsafe_context() {
    let pointer = format!(
        "{FOREIGN_STRINGS}function main(): void {{ let $name = CString::from(\"x\"); Pointer<CChar> $text = $name->pointer; }}"
    );
    assert_eq!(only(&pointer, "E0785").code, "E0785");
    let reader = format!(
        "{FOREIGN_STRINGS}function read(Pointer<CChar> $text): ?string {{ return String::fromCString($text); }}"
    );
    assert_eq!(only(&reader, "E0785").code, "E0785");
    let checked = format!(
        "{FOREIGN_STRINGS}function read(Pointer<uint16> $text): ?string {{ return unsafe(String::fromUtf16($text)); }}"
    );
    assert!(findings(&checked).is_empty(), "{:#?}", findings(&checked));
}

#[test]
fn foreign_strings_are_move_values_without_equality() {
    let moved = format!(
        "{FOREIGN_STRINGS}function main(): void {{ let $name = CString::from(\"x\"); let $other = $name; let $again = $name; }}"
    );
    assert_eq!(codes(&moved), ["E0470"], "{:#?}", findings(&moved));
    let compared = format!(
        "{FOREIGN_STRINGS}function main(): void {{ let $name = CString::from(\"x\"); let $other = CString::from(\"x\"); echo $name == $other; }}"
    );
    assert!(!codes(&compared).is_empty(), "a CString has no `==`");
    let unknown = format!(
        "{FOREIGN_STRINGS}function main(): void {{ let $name = CString::fromBytes(\"x\"); }}"
    );
    assert_eq!(codes(&unknown), ["E0304"], "{:#?}", findings(&unknown));
    let argument =
        format!("{FOREIGN_STRINGS}function main(): void {{ let $name = Utf16String::from(1); }}");
    assert!(!codes(&argument).is_empty(), "the text is a string");
}

#[test]
fn a_foreign_string_stays_alive_and_in_place_while_its_pointer_is_used() {
    let temporary = format!(
        "{FOREIGN_STRINGS}function main(): void {{ unsafe {{ Pointer<CChar> $text = CString::from(\"x\")->pointer; }} }}"
    );
    assert_eq!(only(&temporary, "E0762").code, "E0762");
    let inner = format!(
        "{FOREIGN_STRINGS}function main(): void {{ unsafe {{ {{ let $name = CString::from(\"x\"); Pointer<CChar> $text = $name->pointer; }} }} }}"
    );
    assert_eq!(only(&inner, "E0762").code, "E0762");
    let given = format!(
        "{FOREIGN_STRINGS}function keep(take CString $text): void {{}}
function main(): void {{ let $name = CString::from(\"x\"); unsafe {{ Pointer<CChar> $text = $name->pointer; keep($name); }} }}"
    );
    assert_eq!(only(&given, "E0477").code, "E0477");
    let pinned = format!(
        "{FOREIGN_STRINGS}function main(): void {{ let $name = CString::from(\"x\"); unsafe {{ Pointer<CChar> $text = $name->pointer; Pointer<CChar> $again = $name->pointer; }} let $later = $name; }}"
    );
    assert!(findings(&pinned).is_empty(), "{:#?}", findings(&pinned));
}

#[test]
fn a_c_abi_function_name_is_a_c_function_pointer_value() {
    // Decision 0148 section 12: the name has the structural C function
    // pointer type of the function's signature.
    let callback = "use Doria\\Std\\Ffi\\{Opaque, Pointer};
extern \"C\" function visit(Pointer<Opaque> $item, int32 $depth): bool
{
    return $depth > 0;
}
";
    let matching = format!(
        "{callback}function main(): void {{ extern \"C\" function(Pointer<Opaque>, int32): bool $visitor = visit; ?extern \"C\" function(Pointer<Opaque>, int32): bool $maybe = visit; }}"
    );
    assert!(codes(&matching).is_empty(), "{:#?}", findings(&matching));
    let mismatched = format!(
        "{callback}function main(): void {{ extern \"C\" function(Pointer<Opaque>): bool $visitor = visit; }}"
    );
    assert!(!codes(&mismatched).is_empty(), "the signatures differ");
    // The native targets build the C entry; the interpreter takes its
    // address through the native companion library.
    interpreter_host::register();
    doriac::compile_source("ffi.doria", matching, doriac::backend::BackendTarget::Debug)
        .expect("the interpreter forms C entry addresses through the companion");
}

#[test]
fn a_c_abi_function_that_can_let_an_io_error_escape_is_a_checking_error() {
    // Decision 0148 section 12 (amendment of 2026-11-20): no checked error
    // leaves a C-callable function, the automatic I/O errors of Decision 0123
    // included, and the fix wraps the work in `try`.
    let source = "use Doria\\Std\\Ffi\\{Opaque, Pointer};
extern \"C\" function report(Pointer<Opaque> $item): void
{
    echo \"called\";
}
function main(): void {}
";
    let diagnostic = only(source, "E0631");
    assert_eq!(
        diagnostic.title,
        "C-Callable Functions Must Handle Every Checked Error"
    );
    assert!(
        diagnostic
            .message
            .contains("`Doria\\Std\\Io\\IoError` can leave `extern \"C\" function report`"),
        "{diagnostic:#?}"
    );
    let [fix] = diagnostic.fixes.as_slice() else {
        panic!("one fix: {diagnostic:#?}");
    };
    assert_eq!(fix.applicability, FixApplicability::RequiresReview);
    let [edit] = fix.edits.as_slice() else {
        panic!("one edit: {fix:#?}");
    };
    assert_eq!(
        edit.replacement,
        "{\n    try {\n        echo \"called\";\n    } catch (Doria\\Std\\Io\\IoError $error) {\n    }\n}"
    );
    let fixed = format!(
        "{}{}{}",
        &source[..edit.span.start],
        edit.replacement,
        &source[edit.span.end..]
    );
    assert!(codes(&fixed).is_empty(), "{:#?}", findings(&fixed));

    // A helper's automatic I/O reaches the C-callable function that calls it.
    // The fix for a body that returns a value is guidance: each `catch`
    // needs a `return` only the author can choose.
    let through_helper = "use Doria\\Std\\Ffi\\{Opaque, Pointer};
function note(string $text): void { echo $text; }
extern \"C\" function count(Pointer<Opaque> $item): int32
{
    note(\"counted\");
    return 1;
}
function main(): void {}
";
    let diagnostic = only(through_helper, "E0631");
    assert_eq!(
        diagnostic.fixes.first().map(|fix| fix.applicability),
        Some(FixApplicability::Informational),
        "{diagnostic:#?}"
    );
    let caught = through_helper.replace(
        "    note(\"counted\");\n    return 1;",
        "    try {\n        note(\"counted\");\n    } catch (Doria\\Std\\Io\\IoError $error) {\n        return 0;\n    }\n    return 1;",
    );
    assert!(codes(&caught).is_empty(), "{:#?}", findings(&caught));
}

const FOREIGN_MEMORY: &str = "use Doria\\Std\\Ffi\\{Pointer, WritablePointer};
use Doria\\Std\\Io\\{ByteRegion, WritableByteRegion};

class Image
{
    function __construct(WritablePointer<uint8> $pixels, int $length) {}

    function getPixels(): ByteRegion
    {
        return unsafe(ByteRegion::fromPointer($this, Pointer::from($this->pixels), $this->length));
    }
}

function image(): Image
{
    writable uint8 $byte = 0;
    return unsafe(new Image(WritablePointer::to($byte), 1));
}
";

#[test]
fn a_region_over_foreign_memory_borrows_a_place_owner_in_an_unsafe_context() {
    // Decision 0148 section 10: the constructors are unsafe, and the region
    // borrows `$owner`; a method returning it borrows `$this`.
    assert_eq!(
        codes(&format!(
            "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); echo $image->getPixels()[0]; }}"
        )),
        Vec::<&str>::new()
    );
    let outside = only(
        &format!(
            "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); let $region = ByteRegion::fromPointer($image, Pointer::from($image->pixels), 1); }}"
        ),
        "E0785",
    );
    assert!(
        outside
            .message
            .contains("forming a region over foreign memory"),
        "{outside:#?}"
    );
    let temporary = findings(&format!(
        "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); unsafe {{ let $region = ByteRegion::fromPointer(image(), Pointer::from($image->pixels), 1); }} }}"
    ));
    let owner = temporary
        .iter()
        .find(|diagnostic| diagnostic.code == "E0806")
        .unwrap_or_else(|| panic!("{temporary:#?}"));
    assert_eq!(owner.title, "Region Owner Is Not A Place");
}

#[test]
fn a_region_over_foreign_memory_takes_the_pointer_its_access_and_element_need() {
    for (call, code) in [
        // A byte region views `uint8`.
        ("ByteRegion::fromPointer($image, $values, 1)", "E0408"),
        // A writable region takes a writable pointer.
        (
            "WritableByteRegion::fromPointer($image, Pointer::from($image->pixels), 1)",
            "E0408",
        ),
        // A typed region takes its element from a pointer.
        ("ArrayRegion::fromPointer($image, 3, 1)", "E0408"),
        ("ByteRegion::fromBytes($image)", "E0304"),
    ] {
        let source = format!(
            "{FOREIGN_MEMORY}function main(): void {{ let writable $image = image(); unsafe {{ Pointer<int32> $values = Pointer::cast(Pointer::from($image->pixels)); let $region = {call}; }} }}"
        );
        assert!(
            codes(&source).contains(&code),
            "{call}: {:#?}",
            findings(&source)
        );
    }
    let typed = format!(
        "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); unsafe {{ Pointer<int32> $values = Pointer::cast(Pointer::from($image->pixels)); ArrayRegion<int32> $region = ArrayRegion::fromPointer($image, $values, 1); echo $region[0]; }} }}"
    );
    assert_eq!(codes(&typed), Vec::<&str>::new());
}

#[test]
fn a_region_over_foreign_memory_cannot_outlive_its_owner() {
    // The region borrows its owner as `getRegion` borrows its receiver.
    let returned = format!(
        "{FOREIGN_MEMORY}function leak(): ByteRegion {{ let $image = image(); return unsafe(ByteRegion::fromPointer($image, Pointer::from($image->pixels), 1)); }} function main(): void {{ echo leak()[0]; }}"
    );
    assert!(
        codes(&returned).contains(&"E0762"),
        "{:#?}",
        findings(&returned)
    );
    let moved = format!(
        "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); let $pixels = $image->getPixels(); let $other = $image; echo $pixels[0]; }}"
    );
    assert!(codes(&moved).contains(&"E0763"), "{:#?}", findings(&moved));
    let readonly = format!(
        "{FOREIGN_MEMORY}function main(): void {{ let $image = image(); unsafe {{ let writable $region = WritableByteRegion::fromPointer($image, $image->pixels, 1); $region[0] = 1; }} }}"
    );
    assert!(
        codes(&readonly).contains(&"E0204"),
        "{:#?}",
        findings(&readonly)
    );
}

const HANDLES: &str = "use Doria\\Std\\Ffi\\{Handle, Opaque, WritablePointer};

class Counter
{
    function __construct(writable int $count) {}
}

function show(Counter $counter): void
{
    echo $counter->count;
}
";

#[test]
fn handles_hold_class_values_and_take_their_type_from_the_expected_type() {
    // Decision 0148 section 11: handing a value to C (`Handle::create`,
    // `toHandle`) is safe and only `reclaim` and `borrow` need an unsafe
    // context, `Handle` holds class values, and `reclaim` and `borrow` read
    // their value type from where the result goes.
    let accepted = format!(
        "{HANDLES}function main(): void {{ WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); SharedReference<Counter> $shared = shared new Counter(2); WritablePointer<Opaque> $claim = $shared->toHandle(); unsafe {{ show(Handle::borrow($handle)); Counter $back = Handle::reclaim($handle); SharedReference<Counter> $again = SharedReference::reclaim($claim); }} }}"
    );
    assert_eq!(
        codes(&accepted),
        Vec::<&str>::new(),
        "{:#?}",
        findings(&accepted)
    );
    for (body, code, title) in [
        (
            "let $handle = Handle::create(3);",
            "E0807",
            "Handle Holds A Class Value",
        ),
        (
            "WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); unsafe { let $back = Handle::reclaim($handle); }",
            "E0808",
            "Handle Needs A Value Type",
        ),
        (
            "unsafe { Handle::release(); }",
            "E0304",
            "Unknown Method",
        ),
        (
            "WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); Counter $back = Handle::reclaim($handle);",
            "E0785",
            "Unsafe Operation Outside An Unsafe Context",
        ),
        (
            "WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); show(unsafe(Handle::borrow($handle)));",
            "E0809",
            "Borrowed Handle Value Leaves Its Unsafe Context",
        ),
        (
            "WritablePointer<Opaque> $handle = unsafe(Handle::create(new Counter(1)));",
            "E0797",
            "Unused Unsafe Context",
        ),
    ] {
        let source = format!("{HANDLES}function main(): void {{ {body} }}");
        let found = findings(&source);
        assert!(
            found
                .iter()
                .any(|diagnostic| diagnostic.code == code && diagnostic.title == title),
            "{body}: {found:#?}"
        );
    }
}

#[test]
fn a_handle_takes_its_value_and_to_handle_consumes_the_reference() {
    for body in [
        "let $counter = new Counter(1); WritablePointer<Opaque> $handle = Handle::create($counter); echo $counter->count;",
        "SharedReference<Counter> $shared = shared new Counter(1); WritablePointer<Opaque> $claim = $shared->toHandle(); echo $shared->count;",
    ] {
        let source = format!("{HANDLES}function main(): void {{ {body} }}");
        assert!(codes(&source).contains(&"E0470"), "{body}: {:#?}", findings(&source));
    }
}

#[test]
fn handle_operations_accept_a_stated_value_type() {
    // Decision 0148 section 11: each operation declares one type parameter;
    // a stated argument comes before the expected type, and E0808 and E0807
    // apply to it as they apply to the expected type.
    let accepted = format!(
        "{HANDLES}function main(): void {{ WritablePointer<Opaque> $handle = Handle::create<Counter>(new Counter(1)); SharedReference<Counter> $shared = shared new Counter(2); WritablePointer<Opaque> $claim = $shared->toHandle(); unsafe {{ let $counter = Handle::borrow<Counter>($handle); show($counter); echo Handle::borrow<Counter>($handle)->count; let $back = Handle::reclaim<Counter>($handle); let $again = SharedReference::reclaim<Counter>($claim); }} }}"
    );
    assert_eq!(
        codes(&accepted),
        Vec::<&str>::new(),
        "{:#?}",
        findings(&accepted)
    );
    for (body, code) in [
        ("WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); unsafe { let $value = Handle::borrow<int>($handle); }", "E0808"),
        ("WritablePointer<Opaque> $handle = Handle::create<int>(3);", "E0807"),
        ("WritablePointer<Opaque> $handle = Handle::create(new Counter(1)); unsafe { let $value = Handle::reclaim<Counter, Counter>($handle); }", "E0812"),
    ] {
        let source = format!("{HANDLES}function main(): void {{ {body} }}");
        assert!(codes(&source).contains(&code), "{body}: {:#?}", findings(&source));
    }
}

#[test]
fn foreach_over_regions_checks_its_bindings_and_other_sources_are_not_iterable() {
    // Decision 0148 Amendment: Iterating Regions (2026-11-20). Checking
    // classifies the iterable once; a source no family classifies is E0810.
    let accepted = "function main(): void { writable int32[] $numbers = [1, 2]; foreach ($numbers->getRegion(0, 2) as int $index => int32 $value) { echo \"{$index}{$value}\"; } let writable $view = $numbers->getWritableRegion(0, 2); foreach ($view as writable int32 $value) { $value = 3; } }";
    assert_eq!(
        codes(accepted),
        Vec::<&str>::new(),
        "{:#?}",
        findings(accepted)
    );
    for (body, code, title) in [
        (
            "writable int32[] $numbers = [1]; foreach ($numbers->getRegion(0, 1) as writable int32 $value) { $value = 2; }",
            "E0201",
            "Writable Foreach Needs A Writable Collection",
        ),
        (
            "writable int32[] $numbers = [1]; let $view = $numbers->getWritableRegion(0, 1); foreach ($view as writable int32 $value) { $value = 2; }",
            "E0201",
            "Writable Foreach Needs A Writable Collection",
        ),
        (
            "writable int32[] $numbers = [1]; foreach ($numbers->getRegion(0, 1) as int64 $value) { echo $value; }",
            "E0403",
            "Type Mismatch",
        ),
        (
            "let $count = 3; foreach ($count as int $value) { echo $value; }",
            "E0810",
            "Foreach Source Is Not Iterable",
        ),
        // A writable binding holds the region's writable borrow for the body,
        // as it holds a collection's.
        (
            "writable int32[] $numbers = [1]; let writable $view = $numbers->getWritableRegion(0, 1); foreach ($view as writable int32 $value) { echo $view[0]; }",
            "E0477",
            "Conflicting Access",
        ),
    ] {
        let source = format!("function main(): void {{ {body} }}");
        let found = findings(&source);
        assert!(
            found
                .iter()
                .any(|diagnostic| diagnostic.code == code && diagnostic.title == title),
            "{body}: {found:#?}"
        );
    }
}

/// One file with each unsafe form of Decision 0148 section 25.
const EVERY_UNSAFE_FORM: &str = r#"
use Doria\Std\Ffi\{Opaque, Pointer};

extern "C"
{
    /** @safety Any value is valid. */
    function abs(int32 $value): int32;
    /** @safety Any value is valid. */
    function labs(int64 $value): int64;
}

extern "C" struct Pair
{
    int32 $left;
    int32 $right;
}

/** @safety Any value is valid. */
unsafe function absolute(int32 $value): int32
{
    return unsafe(abs($value));
}

extern "C" function report(Pointer<Opaque> $context): int32
{
    return 0;
}

function main(): void
{
    unsafe {
        echo abs(-3);
    }
}
"#;

#[test]
fn the_unsafe_inventory_lists_every_form_in_source_order() {
    let program = doriac::parse_source("ffi.doria", EVERY_UNSAFE_FORM).unwrap();
    let forms = doriac::unsafe_policy::inventory(&program)
        .iter()
        .map(|form| (form.kind.as_str(), form.name.clone()))
        .collect::<Vec<_>>();
    let named = |kind: &'static str, name: &str| (kind, Some(name.to_string()));
    assert_eq!(
        forms,
        vec![
            ("externBlock", None),
            named("externDeclaration", "abs"),
            named("externDeclaration", "labs"),
            named("foreignAggregate", "Pair"),
            named("unsafeFunction", "absolute"),
            ("unsafeContext", None),
            named("cCallableFunction", "report"),
            ("unsafeContext", None),
        ]
    );
}

#[test]
fn metadata_schema_four_lists_each_unsafe_form_at_its_keyword() {
    let (document, _) = doriac::metadata_source_with_warnings(
        "ffi.doria",
        EVERY_UNSAFE_FORM,
        doriac::MetadataSchema::V4,
    )
    .unwrap();
    let doriac::MetadataDocument::V4(document) = document else {
        panic!("schema 4 was asked for");
    };
    assert_eq!(document.schema_version, 4);
    let forms = document
        .unsafe_forms
        .iter()
        .map(|form| {
            assert_eq!(form.location.source, form.source);
            let before = &EVERY_UNSAFE_FORM[..form.location.byte_start];
            let line = before.matches('\n').count() + 1;
            (
                form.kind.as_str(),
                form.name.as_deref(),
                &EVERY_UNSAFE_FORM[form.location.byte_start..form.location.byte_end],
                line,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        forms,
        [
            ("externDeclaration", Some("abs"), "abs", 7),
            ("externDeclaration", Some("labs"), "labs", 9),
            ("foreignAggregate", Some("Pair"), "extern", 12),
            ("unsafeFunction", Some("absolute"), "unsafe", 19),
            ("unsafeContext", None, "unsafe", 21),
            ("cCallableFunction", Some("report"), "extern", 24),
            ("unsafeContext", None, "unsafe", 31),
        ]
    );
    let mut value = serde_json::to_value(&document).unwrap();
    assert_eq!(value["unsafeForms"][0]["kind"], "externDeclaration");
    value["unexpected"] = true.into();
    assert!(
        serde_json::from_value::<doriac::attributes::AttributeMetadataDocumentV4>(value).is_err()
    );
}

#[test]
fn a_denying_file_reports_each_unsafe_form_once() {
    let source = format!("declare(unsafe: \"deny\");\n{EVERY_UNSAFE_FORM}");
    let found = findings(&source);
    assert!(
        found.iter().all(|diagnostic| diagnostic.code == "E0815"),
        "{found:#?}"
    );
    // The extern block, not each of its declarations.
    assert_eq!(found.len(), 6, "{found:#?}");
    let directive = source.find("declare").unwrap();
    for diagnostic in &found {
        assert_eq!(diagnostic.title, "Unsafe Code Denied By This File");
        assert!(diagnostic
            .message
            .starts_with("this file declares `declare(unsafe: \"deny\")`, so it may not contain "));
        assert_eq!(diagnostic.related[0].span.start, directive);
    }
    let keywords = found
        .iter()
        .map(|diagnostic| &source[diagnostic.span.start..diagnostic.span.end])
        .collect::<Vec<_>>();
    assert_eq!(
        keywords,
        ["extern", "extern", "unsafe", "unsafe", "extern", "unsafe"]
    );
}

#[test]
fn an_allowing_file_and_a_file_without_a_directive_keep_unsafe_code() {
    for prefix in ["declare(unsafe: \"allow\");\n", ""] {
        let source = format!("{prefix}{EVERY_UNSAFE_FORM}");
        assert!(
            findings(&source)
                .iter()
                .all(|diagnostic| diagnostic.severity != DiagnosticSeverity::Error),
            "{prefix}"
        );
    }
    // A denying file without unsafe code checks.
    assert!(codes("declare(unsafe: \"deny\");\nfunction main(): void { echo 1; }").is_empty());
}

#[test]
fn unknown_and_repeated_directives_are_errors() {
    let key = only(
        "declare(strict: \"yes\");\nfunction main(): void {}",
        "E0813",
    );
    assert_eq!(key.title, "Unknown Declare Directive");
    assert!(key
        .message
        .contains("`declare(strict: ...)` names no directive"));

    let value = only(
        "declare(unsafe: \"never\");\nfunction main(): void {}",
        "E0813",
    );
    assert_eq!(value.title, "Unknown Unsafe Policy");
    assert!(value
        .message
        .contains("`\"never\"` is not an unsafe policy"));

    let same = only(
        "declare(unsafe: \"deny\");\ndeclare(unsafe: \"deny\");\nfunction main(): void {}",
        "E0814",
    );
    assert_eq!(same.title, "Repeated Declare Directive");
    assert_eq!(same.related[0].span.start, 0);
    assert_eq!(
        same.fixes[0].applicability,
        FixApplicability::MachineApplicable
    );

    let different = only(
        "declare(unsafe: \"allow\");\ndeclare(unsafe: \"deny\");\nfunction main(): void {}",
        "E0814",
    );
    assert_eq!(
        different.fixes[0].applicability,
        FixApplicability::RequiresReview
    );
}

#[test]
fn a_denying_package_reports_unsafe_code_and_a_file_cannot_relax_it() {
    let context = |path: &str| doriac::names::CompilationContext {
        edition: doriac::names::Edition::Doria2026,
        package: doriac::names::PackageIdentity::Named("acme/safe".to_string()),
        source: doriac::names::SourceIdentity(path.to_string()),
        unsafe_policy: doriac::build_plan::UnsafePolicy::Deny,
    };
    let denied = doriac::check_source_with_context(
        "src/main.doria",
        EVERY_UNSAFE_FORM,
        context("src/main.doria"),
    )
    .unwrap_err();
    assert!(denied.iter().all(|diagnostic| diagnostic.code == "E0815"));
    assert_eq!(denied.len(), 6, "{denied:#?}");
    assert_eq!(denied[0].title, "Unsafe Code Denied By This Package");
    assert!(denied[0]
        .message
        .contains("package `acme/safe` sets `unsafe = \"deny\"` in `Baton.toml`"));

    let relaxed = doriac::check_source_with_context(
        "src/main.doria",
        "declare(unsafe: \"allow\");\nfunction main(): void {}",
        context("src/main.doria"),
    )
    .unwrap_err();
    assert_eq!(relaxed.len(), 1, "{relaxed:#?}");
    assert_eq!(relaxed[0].code, "E0816");
    assert_eq!(
        relaxed[0].title,
        "File Cannot Allow Unsafe Code In A Denying Package"
    );
    assert_eq!(
        relaxed[0].fixes[0].applicability,
        FixApplicability::MachineApplicable
    );
}

/// Decision 0148 sections 16 and 17: one source branches on the platform
/// constants. Every branch checks on every host; only the target's branch is
/// emitted, so the Windows-only capture builds everywhere.
const PLATFORM_BRANCHES: &str = r#"
use Doria\Std\Ffi\{Architecture, CaptureSystemCode, LinkName, OperatingSystem, Platform, SystemCodeSource};

extern "C"
{
    /** @safety Any descriptor is valid; an invalid one reports an error. */
    #[LinkName("_close")]
    #[CaptureSystemCode(SystemCodeSource::WindowsLastError)]
    function closeDescriptor(int32 $descriptor): int32;
}

function main(): void
{
    if (Platform::operatingSystem == OperatingSystem::Windows) {
        echo unsafe(closeDescriptor(-1));
    } else if (Platform::operatingSystem == OperatingSystem::MacOs) {
        echo "macOS";
    } else {
        echo "Linux";
    }
    string $bits = when (Platform::architecture == Architecture::Arm64): string {
        return " arm64";
    } else {
        return " x64";
    };
    echo $bits;
}
"#;

#[test]
fn platform_constants_emit_only_the_target_branch() {
    assert!(
        codes(PLATFORM_BRANCHES).is_empty(),
        "{:#?}",
        findings(PLATFORM_BRANCHES)
    );
    let mir = doriac::lower_source_to_mir("platform.doria", PLATFORM_BRANCHES)
        .expect("only the target's branch is emitted");
    let foreign_calls = mir
        .functions
        .iter()
        .flat_map(|function| &function.blocks)
        .flat_map(|block| &block.statements)
        .filter(|statement| matches!(statement, doriac::mir::Statement::ForeignCall { .. }))
        .count();
    assert_eq!(foreign_calls, usize::from(cfg!(windows)));
    if cfg!(windows) {
        return;
    }
    let expected = format!(
        "{}{}",
        if cfg!(target_os = "macos") {
            "macOS"
        } else {
            "Linux"
        },
        if cfg!(target_arch = "aarch64") {
            " arm64"
        } else {
            " x64"
        }
    );
    interpreter_host::register();
    let output = doriac::mir_interpreter::interpret(&mir).expect("the interpreter runs it");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    // PHP output emits neither the Windows branch nor its binding.
    let php = doriac::compile_source(
        "platform.doria",
        PLATFORM_BRANCHES,
        doriac::backend::BackendTarget::Php,
    )
    .expect("PHP output builds the target's branch");
    let doriac::backend::BackendOutput::Text { contents, .. } = php else {
        panic!("PHP output is text");
    };
    assert!(!contents.contains("closeDescriptor"), "{contents}");

    // `Platform` is not constructible, and its constants are readonly.
    let constructed = findings(
        "use Doria\\Std\\Ffi\\Platform;\nfunction main(): void { let $platform = new Platform(); }",
    );
    assert!(!constructed.is_empty());
    let assigned = findings(
        "use Doria\\Std\\Ffi\\{OperatingSystem, Platform};\nfunction main(): void { Platform::operatingSystem = OperatingSystem::Linux; }",
    );
    assert!(!assigned.is_empty());
}

#[test]
fn windows_last_error_capture_in_emitted_code_off_windows_is_an_error() {
    if cfg!(windows) {
        return;
    }
    let source = "use Doria\\Std\\Ffi\\{CaptureSystemCode, SystemCodeSource};\nextern \"C\" { /** @safety Any value. */ #[CaptureSystemCode(SystemCodeSource::WindowsLastError)] function close(int32 $descriptor): int32; }\nfunction main(): void { echo unsafe(close(-1)); }";
    assert!(codes(source).is_empty(), "{:#?}", findings(source));
    let diagnostics = doriac::lower_source_to_mir("ffi.doria", source)
        .expect_err("the capture exists only on Windows");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "E0817");
    assert_eq!(
        diagnostics[0].title,
        "Windows Error Code Captured Off Windows"
    );
    assert!(diagnostics[0].message.contains("the binding of `close`"));
    // A declaration that emitted code never calls builds.
    let unused = "use Doria\\Std\\Ffi\\{CaptureSystemCode, SystemCodeSource};\nextern \"C\" { /** @safety Any value. */ #[CaptureSystemCode(SystemCodeSource::WindowsLastError)] function close(int32 $descriptor): int32; }\nfunction main(): void {}";
    doriac::lower_source_to_mir("ffi.doria", unused).expect("nothing calls it");
}

#[test]
fn foreign_aggregate_properties_follow_the_object_path() {
    // Decision 0148 section 6: a field of a property is writable exactly
    // when the property and its object are.
    let declaration = "extern \"C\" struct Color { uint8 $red; uint8 $green; } class Holder { writable Color $color; Color $fixed; function __construct() { $this->color = new Color(red: 1, green: 2); $this->fixed = new Color(red: 3, green: 4); } }";
    let writable = format!(
        "{declaration} function main(): void {{ writable Holder $holder = new Holder(); $holder->color->red = 5; $holder->color->green += 1; $holder->color = $holder->fixed; }}"
    );
    assert!(codes(&writable).is_empty(), "{:#?}", findings(&writable));
    for (body, code) in [
        (
            "writable Holder $holder = new Holder(); $holder->fixed->red = 5;",
            "E0201",
        ),
        (
            "writable Holder $holder = new Holder(); $holder->fixed->green += 1;",
            "E0201",
        ),
        (
            "let $holder = new Holder(); $holder->color->red = 5;",
            "E0201",
        ),
        (
            "let $holder = new Holder(); $holder->color = new Color(red: 0, green: 0);",
            "E0201",
        ),
    ] {
        let source = format!("{declaration} function main(): void {{ {body} }}");
        assert!(
            codes(&source).contains(&code),
            "{body}: {:#?}",
            findings(&source)
        );
    }
    let method = format!(
        "{declaration} function paint(Holder $holder): void {{ $holder->color->red = 5; }}"
    );
    assert!(
        !codes(&method).is_empty(),
        "a readonly parameter's property field"
    );
}

#[test]
fn enum_payloads_holding_foreign_aggregates_have_no_equality() {
    // A foreign struct or union has no `==` (Decision 0148 section 6), so
    // neither has an enum whose payload holds one.
    let declaration =
        "extern \"C\" struct Color { uint8 $red; } enum Paint { case Solid(Color $color); }";
    let built = format!(
        "{declaration} function main(): void {{ let $paint = Paint::Solid(new Color(red: 1)); }}"
    );
    assert!(codes(&built).is_empty(), "{:#?}", findings(&built));
    let compared = format!(
        "{declaration} function main(): void {{ let $paint = Paint::Solid(new Color(red: 1)); echo $paint == $paint; }}"
    );
    assert!(
        !codes(&compared).is_empty(),
        "an aggregate payload has no equality"
    );
}

#[test]
fn foreign_aggregate_statics_are_constants_written_through_writable_statics() {
    // Decision 0148 section 6: a static holds a constant foreign struct or
    // union, and a field write through a static needs a writable static.
    let declaration = "extern \"C\" struct Color { uint8 $red; uint8 $green; } function pick(): uint8 { return 1; }";
    let built = format!(
        "{declaration} class Palette {{ static writable Color $current = new Color(red: 1, green: 2); static Color $fixed = new Color(red: 3, green: 4); }} function main(): void {{ Palette::current->red = 5; Palette::current->green++; Palette::current = Palette::fixed; }}"
    );
    assert!(codes(&built).is_empty(), "{:#?}", findings(&built));
    for body in [
        "function main(): void { Palette::fixed->red = 5; }",
        "function main(): void { Palette::fixed->green += 1; }",
    ] {
        let source = format!(
            "{declaration} class Palette {{ static Color $fixed = new Color(red: 3, green: 4); }} {body}"
        );
        assert!(
            codes(&source).contains(&"E0201"),
            "{body}: {:#?}",
            findings(&source)
        );
    }
    // A field that is not constant leaves the static without a constant
    // initializer.
    let runtime = format!(
        "{declaration} class Palette {{ static Color $picked = new Color(red: pick(), green: 0); }}"
    );
    assert!(
        codes(&runtime).contains(&"E0485"),
        "{:#?}",
        findings(&runtime)
    );
    // A missing field is the construction's own error, reported once.
    let missing =
        format!("{declaration} class Palette {{ static Color $partial = new Color(red: 1); }}");
    let found = codes(&missing);
    assert!(!found.is_empty(), "a missing field is reported");
    assert!(!found.contains(&"E0485"), "{:#?}", findings(&missing));
}

#[test]
fn foreign_aggregate_elements_have_no_equality_hashing_or_ordering() {
    // A foreign struct or union is a collection element and a typed array
    // region element (Decision 0148 sections 6 and 8), and has no `==`,
    // hash or order, so it is no key, set element or priority, and no
    // collection searches for one.
    let declaration = "extern \"C\" struct Color { uint8 $red; }";
    let color = "new Color(red: 1)";
    let built = format!(
        "{declaration} function main(): void {{ writable List<Color> $colors = [{color}]; writable Dictionary<string, ?Color> $named = []; writable Deque<Color> $queue = Deque::from([{color}]); writable Color[] $array = [{color}]; let $region = $array->getRegion(0, 1); echo $colors[0]->red . \" \" . $region[0]->red; }}"
    );
    assert!(codes(&built).is_empty(), "{:#?}", findings(&built));
    for (body, code) in [
        ("writable Set<Color> $set = [];", "E0523"),
        ("writable Dictionary<Color, int> $keyed = [];", "E0523"),
        (
            "writable PriorityQueue<Color> $queue = PriorityQueue::from([]);",
            "E0523",
        ),
        (
            "writable List<Color> $colors = []; echo $colors->contains(new Color(red: 1));",
            "E0524",
        ),
        (
            "writable List<Color> $colors = []; $colors->remove(new Color(red: 1));",
            "E0524",
        ),
    ] {
        let source = format!("{declaration} function main(): void {{ {body} }}");
        assert!(
            codes(&source).contains(&code),
            "{body}: {:#?}",
            findings(&source)
        );
    }
}

/// A pointee may be a type parameter, and each call checks the type it
/// supplies (Decision 0148 section 3, amendment of 2026-11-21): stated or
/// inferred, passed on through a generic caller, and through a region's
/// pointer. The error is at the call and names the type.
#[test]
fn generic_pointees_are_checked_at_each_call() {
    let source = r#"
use Doria\Std\Ffi\{Opaque, Pointer};

class Box
{
    function __construct(int $value) {}
}

/** @safety `$address` points at a `T`. */
unsafe function view<T>(Pointer<Opaque> $address): T
{
    return unsafe(Pointer::cast<T>($address)->read());
}

/** @safety `$address` points at a `U`. */
unsafe function relay<U>(Pointer<Opaque> $address): U
{
    unsafe {
        return view<U>($address);
    }
}

function firstAddress<T>(T[] $values): uint64
{
    return unsafe($values->getRegion(0, 1)->pointer->address);
}

function main(): void
{
    int32 $number = 7;
    unsafe {
        let $address = Pointer::cast<Opaque>(Pointer::to($number));
        echo view<int32>($address);
        echo relay<int32>($address);
        let $text = view<string>($address);
        let $box = relay<Box>($address);
    }
    int32[] $numbers = [1, 2];
    string[] $words = ["a"];
    echo firstAddress($numbers) > 0;
    echo firstAddress($words) > 0;
}
"#;
    let found = findings(source);
    let errors = found
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| {
            (
                diagnostic.code,
                &source[diagnostic.span.start..diagnostic.span.end],
                diagnostic.message.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        errors,
        [
            (
                "E0786",
                "view<string>($address)",
                "`string` cannot cross the C boundary as the pointee type `T` of function `view`"
            ),
            (
                "E0786",
                "relay<Box>($address)",
                "`Box` cannot cross the C boundary as the pointee type `U` of function `relay`"
            ),
            (
                "E0786",
                "firstAddress($words)",
                "`string` cannot cross the C boundary as the pointee type `T` of function `firstAddress`"
            ),
        ],
        "{found:#?}"
    );
}

/// A generic class's pointee type parameter is checked at each use of the
/// class, a use inside a generic declaration passes the check on to that
/// declaration's uses, and a supplied type that contains a type parameter
/// without being one is checked where it is supplied (Decision 0148 section
/// 3, amendment of 2026-11-21).
#[test]
fn generic_class_pointees_are_checked_at_each_use() {
    let source = r#"
use Doria\Std\Ffi\{Opaque, Pointer};

class Reader<T>
{
    function __construct(internal Pointer<T> $start) {}

    /** @safety `$pointer` points at a `T`. */
    unsafe function first(Pointer<T> $pointer): T
    {
        return unsafe($pointer->read());
    }
}

interface Source<T>
{
    /** @safety `$pointer` points at a `T`. */
    unsafe function first(Pointer<T> $pointer): T;
}

function drain(Source<string> $source): void {}

function reader<U>(Pointer<Opaque> $start): Reader<U>
{
    return new Reader<U>(unsafe(Pointer::cast<U>($start)));
}

/** @safety `$address` points at a `T`. */
unsafe function view<T>(Pointer<Opaque> $address): T
{
    return unsafe(Pointer::cast<T>($address)->read());
}

/** @safety `$address` points at a `?V`. */
unsafe function maybe<V>(Pointer<Opaque> $address): ?V
{
    unsafe {
        return view<?V>($address);
    }
}

function main(): void
{
    int32 $number = 7;
    unsafe {
        let $address = Pointer::cast<Opaque>(Pointer::to($number));
        let $numbers = reader<int32>($address);
        let $words = reader<string>($address);
        let $direct = new Reader<string>(Pointer::cast<string>($address));
        echo maybe<int32>($address) ?? 0;
    }
}
"#;
    let found = findings(source);
    let errors = found
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| {
            (
                diagnostic.code,
                &source[diagnostic.span.start..diagnostic.span.end],
                diagnostic.message.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        errors,
        [
            (
                "E0786",
                "Pointer::cast<string>($address)",
                "`string` cannot cross the C boundary as a pointee"
            ),
            (
                "E0786",
                "Source<string> $source",
                "`string` cannot cross the C boundary as the pointee type `T` of interface `Source`"
            ),
            (
                "E0786",
                "view<?V>($address)",
                "`?V` cannot cross the C boundary as the pointee type `T` of function `view`"
            ),
            (
                "E0786",
                "reader<string>($address)",
                "`string` cannot cross the C boundary as the pointee type `U` of function `reader`"
            ),
            (
                "E0786",
                "new Reader<string>(Pointer::cast<string>($address))",
                "`string` cannot cross the C boundary as the pointee type `T` of class `Reader`"
            ),
        ],
        "{found:#?}"
    );
}

#[test]
fn a_source_in_use_is_explained_by_the_value_that_needs_it_longest() {
    // `$alias` needs the array until its last use, `$holder` until it is
    // destroyed. Only ending `$holder` frees the array.
    let holder = "class Holder { function __construct(ArrayRegion<int> $items) {} }";
    for values in [
        "let $holder = new Holder($numbers->getRegion(0, 2)); let $alias = $holder->items;",
        "let $region = $numbers->getRegion(0, 2); let $alias = $region; let $holder = new Holder($region);",
    ] {
        let source = format!(
            "{holder} function main(): void {{ writable int[] $numbers = [1, 2]; {values} $numbers[0] = 7; echo $alias[0]; }}"
        );
        let found = format!("{:?}", only(&source, "E0763"));
        assert!(found.contains("when that value is destroyed"), "{found}");
    }
    let source = "function main(): void { writable int[] $numbers = [1, 2]; let $alias = $numbers->getRegion(0, 2); $numbers[0] = 7; echo $alias[0]; }";
    let found = format!("{:?}", only(source, "E0763"));
    assert!(found.contains("is used again later"), "{found}");
}

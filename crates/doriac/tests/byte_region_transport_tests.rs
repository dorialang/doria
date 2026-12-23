#[path = "common/execution_directory.rs"]
mod execution_directory;

#[path = "common/native_execution.rs"]
mod native_execution;

#[path = "common/php_execution.rs"]
mod php_execution;

use doriac::backend::NativeProfile;

const PATH: &str = "byte-region-transport.doria";
const IMPORTS: &str = "use Doria\\Std\\Io\\{ByteRegion, WritableByteRegion};\n";

fn executes(body: &str, stdout: &str) {
    let source = format!("{IMPORTS}{body}");
    let mir = doriac::lower_source_to_mir(PATH, &source)
        .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
    let result =
        doriac::mir_interpreter::interpret(&mir).unwrap_or_else(|error| panic!("{error:?}\n{mir}"));
    assert_eq!(result.stdout, stdout.as_bytes(), "{source}");
    assert_eq!(result.stderr, b"", "{source}");
    assert_eq!(result.exit_status, 0, "{source}");
    assert!(result.runtime_diagnostic.is_none());

    for &profile in NativeProfile::AVAILABLE {
        native_execution::assert_native_execution(&mir, profile, stdout);
    }

    // Lowering is checked even on a host without PHP. Only execution is skipped.
    let php = doriac::compile_source_to_php(PATH, &source)
        .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
    let Ok(version) = std::process::Command::new("php").arg("--version").output() else {
        eprintln!("PHP unavailable; byte-region transport compatibility execution skipped");
        return;
    };
    assert!(version.status.success());
    let script = format!(
        "{}\n__DoriaFunction_6d61696e();",
        php.strip_prefix("<?php").unwrap()
    );
    let output = php_execution::Script::new(&script)
        .command(&[])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{source}\n{output:?}");
    assert_eq!(output.stdout, stdout.as_bytes(), "{source}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn retained_region_return_parameters_preserve_coalesced_values_across_dispatch_forms() {
    executes(
        r#"
interface Relay {
    function identity<T>(take T $view): T;
}
class Echo implements Relay {
    function relay(ByteRegion $view): ByteRegion { return $view; }
    function generic<T>(ByteRegion $view, T $extra): ByteRegion { return $view; }
    function identity<T>(take T $view): T { return $view; }
    function borrowed<T>(T $view): T { return $view; }
}
enum Packet { case Data(int $count); case Empty; }
function relay(ByteRegion $view): ByteRegion { return $view; }
function generic<T>(ByteRegion $view, T $extra): ByteRegion { return $view; }
function identity<T>(T $view): T { return $view; }
function optional(Bytes $source): ?ByteRegion { return $source->getRegion(0, 1); }
function main(): void {
    let $bytes = Bytes::fromArray([71]);
    ?ByteRegion $missing = null;
    ?ByteRegion $present = $bytes->getRegion(0, 1);
    let $concrete = new Echo();
    Relay $erased = new Echo();
    let $a = relay($missing ?? $bytes->getRegion(0, 1));
    let $b = generic($present ?? $bytes->getRegion(0, 0), 1);
    let $c = $concrete->relay($missing ?? $bytes->getRegion(0, 1));
    let $d = $concrete->generic($present ?? $bytes->getRegion(0, 0), 1);
    let $e = $erased->identity($missing ?? $bytes->getRegion(0, 1));
    let $f = $erased->identity($present ?? $bytes->getRegion(0, 0));
    let $g = identity($missing ?? $bytes->getRegion(0, 1));
    let $h = $concrete->borrowed($missing ?? $bytes->getRegion(0, 1));
    let $i = $erased->identity(optional($bytes));
    ?Packet $missingPacket = null;
    if (identity($missingPacket ?? Packet::Data(5)) != Packet::Data(5)) { panic("free Copy payload"); }
    if ($concrete->borrowed($missingPacket ?? Packet::Data(5)) != Packet::Data(5)) { panic("method Copy payload"); }
    if ($erased->identity($missingPacket ?? Packet::Data(5)) != Packet::Data(5)) { panic("erased Copy payload"); }
    if ($i == null) { panic("missing nullable region"); }
    echo "{$a[0]} {$b[0]} {$c[0]} {$d[0]} {$e[0]} {$f[0]} {$g[0]} {$h[0]} {$i[0]}\n";
}
"#,
        "71 71 71 71 71 71 71 71 71\n",
    );
}

#[test]
fn erased_generic_owned_region_returns_use_concrete_inherited_class_facts() {
    executes(
        r#"
interface Relay { function own<T>(take T $view): T; }
open class Base<K> implements Relay {
    function __construct(take K $marker) {}
    function own<V>(take V $view): V { return $view; }
}
class Derived extends Base<int> {
    function __construct() { parent::__construct(2); }
}
function main(): void {
    let $bytes = Bytes::fromArray([71]);
    Relay $first = new Base<int>(1);
    Relay $second = new Derived();
    let $a = $first->own($bytes->getRegion(0, 1));
    let $b = $second->own($bytes->getRegion(0, 1));
    echo "{$a[0]} {$b[0]}\n";
}
"#,
        "71 71\n",
    );
}

#[test]
fn generic_owned_writable_regions_preserve_exclusive_storage_and_mutability() {
    executes(
        r#"
interface Relay { function own<T>(take T $view): T; }
class Echo implements Relay { function own<T>(take T $view): T { return $view; } }
open class Base<K> implements Relay {
    function __construct(take K $marker) {}
    function own<V>(take V $view): V { return $view; }
}
class Derived extends Base<int> { function __construct() { parent::__construct(2); } }
function own<T>(take T $view): T { return $view; }
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    let $concrete = new Echo();
    Relay $erased = new Echo();
    Relay $inherited = new Derived();
    { let writable $view = own($bytes->getWritableRegion(0, 1)); $view[0] = 71; }
    echo "{$bytes[0]} ";
    { let writable $view = $concrete->own($bytes->getWritableRegion(0, 1)); $view[0] = 72; }
    echo "{$bytes[0]} ";
    { let writable $view = $erased->own($bytes->getWritableRegion(0, 1)); $view[0] = 73; }
    echo "{$bytes[0]} ";
    { let writable $view = $inherited->own($bytes->getWritableRegion(0, 1)); $view[0] = 74; }
    echo "{$bytes[0]}\n";
}
"#,
        "71 72 73 74\n",
    );
}

#[test]
fn checked_region_returns_preserve_storage_on_success_and_error() {
    executes(
        r#"
class Failure implements Error { function __construct(string $message) {} }
function read(Bytes $source, bool $fail): ByteRegion throws Failure {
    if ($fail) { throw new Failure("read"); }
    return $source->getRegion(0, 1);
}
function write(writable Bytes $source, bool $fail): WritableByteRegion throws Failure {
    if ($fail) { throw new Failure("write"); }
    return $source->getWritableRegion(0, 1);
}
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    $bytes[0] = 21;
    try { let $view = read($bytes, false); echo "read {$view[0]}\n"; }
    catch (Failure) { echo "unexpected read failure\n"; }
    try { let $never = read($bytes, true); }
    catch (Failure $error) { echo "caught {$error->message}\n"; }
    try { let writable $view = write($bytes, false); $view[0] = 33; echo "write {$view[0]}\n"; }
    catch (Failure) { echo "unexpected write failure\n"; }
    try { let $never = write($bytes, true); }
    catch (Failure $error) { echo "caught {$error->message}\n"; }
    $bytes[0] = 44;
    echo "owner {$bytes[0]}\n";
}
"#,
        "read 21\ncaught read\nwrite 33\ncaught write\nowner 44\n",
    );
}

#[test]
fn checked_nullable_returns_distinguish_absent_from_empty_for_both_region_kinds() {
    executes(r#"
class Failure implements Error { function __construct(string $message) {} }
function read(Bytes $source, int $mode): ?ByteRegion throws Failure {
    if ($mode == 0) { return null; }
    if ($mode == 2) { throw new Failure("read"); }
    return $source->getRegion(0, 0);
}
function write(writable Bytes $source, int $mode): ?WritableByteRegion throws Failure {
    if ($mode == 0) { return null; }
    if ($mode == 2) { throw new Failure("write"); }
    return $source->getWritableRegion(0, 0);
}
function main(): void {
    writable Bytes $bytes = Bytes::allocate(0);
    try { let $view = read($bytes, 1); if ($view != null) { echo "read present {$view->length}\n"; } }
    catch (Failure) { echo "unexpected read failure\n"; }
    try { let $view = read($bytes, 0); if ($view == null) { echo "read absent\n"; } }
    catch (Failure) { echo "unexpected read failure\n"; }
    try { let $never = read($bytes, 2); }
    catch (Failure $error) { echo "caught {$error->message}\n"; }
    try { let $view = write($bytes, 1); if ($view != null) { echo "write present {$view->length}\n"; } }
    catch (Failure) { echo "unexpected write failure\n"; }
    try { let $view = write($bytes, 0); if ($view == null) { echo "write absent\n"; } }
    catch (Failure) { echo "unexpected write failure\n"; }
    try { let $never = write($bytes, 2); }
    catch (Failure $error) { echo "caught {$error->message}\n"; }
    echo "owner {$bytes->length}\n";
}
"#, "read present 0\nread absent\ncaught read\nwrite present 0\nwrite absent\ncaught write\nowner 0\n");
}

#[test]
fn structural_callbacks_transport_region_pairs_and_nullable_triples() {
    executes(
        r#"
function apply(function(ByteRegion): ByteRegion $call, ByteRegion $view): ByteRegion { return $call($view); }
function applyNullable(function(?ByteRegion): ?ByteRegion $call, ?ByteRegion $view): ?ByteRegion { return $call($view); }
function applyWritable(function(take WritableByteRegion): WritableByteRegion $call, take WritableByteRegion $view): WritableByteRegion { return $call($view); }
function applyNullableWritable(function(take ?WritableByteRegion): ?WritableByteRegion $call, take ?WritableByteRegion $view): ?WritableByteRegion { return $call($view); }
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    $bytes[0] = 17;
    {
        let $call = fn(ByteRegion $source) => $source;
        let $view = apply($call, $bytes->getRegion(0, 1));
        echo "read {$view[0]}\n";
        let $optionalCall = fn(?ByteRegion $source) => $source;
        let $present = applyNullable($optionalCall, $bytes->getRegion(1, 0));
        if ($present != null) { echo "read empty {$present->length}\n"; }
        let $absent = applyNullable($optionalCall, null);
        if ($absent == null) { echo "read absent\n"; }
    }
    {
        let $call = fn(take WritableByteRegion $source) => $source;
        let writable $view = applyWritable($call, $bytes->getWritableRegion(0, 1));
        $view[0] = 29;
        echo "write {$view[0]}\n";
    }
    {
        let $call = fn(take ?WritableByteRegion $source) => $source;
        let $present = applyNullableWritable($call, $bytes->getWritableRegion(1, 0));
        if ($present != null) { echo "write empty {$present->length}\n"; }
    }
    {
        let $call = fn(take ?WritableByteRegion $source) => $source;
        let $absent = applyNullableWritable($call, null);
        if ($absent == null) { echo "write absent\n"; }
    }
    $bytes[0] = 31;
    echo "owner {$bytes[0]}\n";
}
"#,
        "read 17\nread empty 0\nread absent\nwrite 29\nwrite empty 0\nwrite absent\nowner 31\n",
    );
}

#[test]
fn checked_structural_callbacks_transport_region_results_and_errors() {
    executes(
        r#"
class Failure implements Error { function __construct(string $message) {} }
function invoke(function(ByteRegion): ByteRegion throws Failure $call, ByteRegion $view): ByteRegion throws Failure { return $call($view); }
function invokeNullable(function(?ByteRegion): ?ByteRegion throws Failure $call, ?ByteRegion $view): ?ByteRegion throws Failure { return $call($view); }
function invokeWritable(function(take WritableByteRegion): WritableByteRegion throws Failure $call, take WritableByteRegion $view): WritableByteRegion throws Failure { return $call($view); }
function invokeNullableWritable(function(take ?WritableByteRegion): ?WritableByteRegion throws Failure $call, take ?WritableByteRegion $view): ?WritableByteRegion throws Failure { return $call($view); }
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    $bytes[0] = 19;
    {
        let $call = function (ByteRegion $source): ByteRegion {
            if ($source->length == 0) { throw new Failure("empty"); }
            return $source;
        };
        try { let $view = invoke($call, $bytes->getRegion(0, 1)); echo "read {$view[0]}\n"; }
        catch (Failure) { echo "unexpected failure\n"; }
        try { let $never = invoke($call, $bytes->getRegion(0, 0)); }
        catch (Failure $error) { echo "caught {$error->message}\n"; }
    }
    {
        let $call = function (?ByteRegion $source): ?ByteRegion {
            if ($source == null) { throw new Failure("absent"); }
            return $source;
        };
        try { let $view = invokeNullable($call, $bytes->getRegion(1, 0)); if ($view != null) { echo "present {$view->length}\n"; } }
        catch (Failure) { echo "unexpected failure\n"; }
        try { let $never = invokeNullable($call, null); }
        catch (Failure $error) { echo "caught {$error->message}\n"; }
    }
    {
        let $call = function (take WritableByteRegion $source): WritableByteRegion {
            if ($source->length == 0) { throw new Failure("empty writable"); }
            return $source;
        };
        try {
            let writable $view = invokeWritable($call, $bytes->getWritableRegion(0, 1));
            $view[0] = 31;
            echo "write {$view[0]}\n";
        } catch (Failure) { echo "unexpected failure\n"; }
        try { let $never = invokeWritable($call, $bytes->getWritableRegion(0, 0)); }
        catch (Failure $error) { echo "caught {$error->message}\n"; }
    }
    {
        let $call = function (take ?WritableByteRegion $source): ?WritableByteRegion {
            if ($source == null) { throw new Failure("absent writable"); }
            return $source;
        };
        try {
            let $view = invokeNullableWritable($call, $bytes->getWritableRegion(1, 0));
            if ($view != null) { echo "writable present {$view->length}\n"; }
        } catch (Failure) { echo "unexpected failure\n"; }
        try { let $never = invokeNullableWritable($call, null); }
        catch (Failure $error) { echo "caught {$error->message}\n"; }
    }
    $bytes[0] = 37;
    echo "owner {$bytes[0]}\n";
}
"#,
        "read 19\ncaught empty\npresent 0\ncaught absent\nwrite 31\ncaught empty writable\nwritable present 0\ncaught absent writable\nowner 37\n",
    );
}

#[test]
fn returned_readonly_callbacks_capture_regions_from_borrowed_sources() {
    executes(
        r#"
function fromBytes(Bytes $bytes): function(): uint8 {
    let $view = $bytes->getRegion(0, 1);
    return fn() with (take $view) => $view[0];
}
function fromRegion(ByteRegion $view): function(): uint8 { return fn() with (take $view) => $view[0]; }
function fromTakenRegion(take ByteRegion $view): function(): uint8 { return fn() with (take $view) => $view[0]; }
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    $bytes[0] = 41;
    { let $read = fromBytes($bytes); echo "bytes {$read()}:{$read()}\n"; }
    $bytes[0] = 43;
    { let $read = fromRegion($bytes->getRegion(0, 1)); echo "region {$read()}:{$read()}\n"; }
    $bytes[0] = 47;
    { let $read = fromTakenRegion($bytes->getRegion(0, 1)); echo "taken {$read()}:{$read()}\n"; }
    $bytes[0] = 53;
    echo "owner {$bytes[0]}\n";
}
"#,
        "bytes 41:41\nregion 43:43\ntaken 47:47\nowner 53\n",
    );
}

#[test]
fn returned_callback_owns_writable_descriptor_until_its_scope_ends() {
    executes(
        r#"
function make(take WritableByteRegion $view): function(): uint8 {
    return fn() with (take $view) => $view[0];
}
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    $bytes[0] = 61;
    { let $read = make($bytes->getWritableRegion(0, 1)); echo "captured {$read()}:{$read()}\n"; }
    $bytes[0] = 67;
    echo "owner {$bytes[0]}\n";
}
"#,
        "captured 61:61\nowner 67\n",
    );
}

#[test]
fn class_properties_hold_regions_in_every_constructor_form() {
    executes(
        r#"
trait Holds {
    ArrayRegion<int> $held;
    function first(): int { return $this->held[0]; }
}
class Mixed { uses Holds; function __construct(parameter ArrayRegion<int> $source) { $this->held = $source; } }
class Chosen {
    ArrayRegion<int> $items;
    function __construct(parameter List<ArrayRegion<int>> $all, parameter bool $last) {
        if ($last) { $this->items = $all[1]; } else { $this->items = $all[0]->getRegion(1, 1); }
    }
}
class Hooked {
    ArrayRegion<int> $raw;
    ArrayRegion<int> $tail { get { return $this->raw->getRegion(1, 1); } }
    ArrayRegion<int> $whole { get { return $this->raw; } }
    function __construct(parameter ArrayRegion<int> $source) { $this->raw = $source; }
}
class Kept<T> { function __construct(take T $value) {} }
class Taken {
    function __construct(take WritableArrayRegion<int> $items) {}
    consuming function out(): WritableArrayRegion<int> { return take $this->items; }
}
class Optional {
    function __construct(ArrayRegion<int> $items, take writable ?WritableByteRegion $bytes) {}
}
open class Base { function __construct(ArrayRegion<int> $items) {} }
class Formed extends Base {
    function __construct(parameter int[] $source) { parent::__construct($source->getRegion(1, 1)); }
}
class Lent { function __construct(borrow writable WritableArrayRegion<int> $items) {} }
function size(?WritableByteRegion $bytes): int { return $bytes?->length ?? -1; }
function show(?Optional $value): void { echo "{$value?->items?->length ?? 0} {size($value?->bytes)}\n"; }
function main(): void {
    writable int[] $numbers = [4, 5];
    let $mixed = new Mixed($numbers->getRegion(0, 2));
    echo "{$mixed->first()} {$mixed->held[1]}\n";
    let $all = [$numbers->getRegion(0, 2), $numbers->getRegion(0, 1)];
    let $chosen = new Chosen($all, true);
    let $other = new Chosen($all, false);
    echo "{$chosen->items[0]} {$other->items[0]}\n";
    let $hooked = new Hooked($numbers->getRegion(0, 2));
    echo "{$hooked->tail[0]} {$hooked->whole[0]}\n";
    let $kept = new Kept<ArrayRegion<int>>($numbers->getRegion(1, 1));
    echo "{$kept->value[0]}\n";
    writable Bytes $bytes = Bytes::allocate(3);
    show(new Optional($numbers->getRegion(0, 2), $bytes->getWritableRegion(0, 3)));
    show(new Optional($numbers->getRegion(0, 1), null));
    show(null);
    let $formed = new Formed($numbers);
    echo "{$formed->items[0]}\n";
    let $sum = fn() with ($mixed) => $mixed->held[0] + $mixed->held[1];
    echo "{$sum()}\n";
    writable int[] $counts = [1, 2];
    {
        let writable $out = (new Taken($counts->getWritableRegion(0, 2)))->out();
        $out[1] = 6;
        {
            let writable $lent = new Lent($out);
            $lent->items[0] = 8;
        }
        $out[1] += 8;
    }
    echo "{$counts[0]} {$counts[1]}\n";
}
"#,
        "4 5\n4 5\n5 4\n5\n2 3\n1 -1\n0 -1\n5\n9\n8 14\n",
    );
}

#[test]
fn regions_leave_the_owner_that_holds_them() {
    executes(
        r#"
interface Viewed { ArrayRegion<int> $items { get; } function all(): ArrayRegion<int>; }
class Direct { function __construct(ArrayRegion<int> $items) {} }
class Listed { function __construct(take List<ArrayRegion<int>> $items) {} function first(): ArrayRegion<int> { return $this->items[0]; } }
class Shown implements Viewed {
    ArrayRegion<int> $raw;
    ArrayRegion<int> $items { get { return $this->raw; } }
    function __construct(parameter ArrayRegion<int> $source) { $this->raw = $source; }
    function all(): ArrayRegion<int> { return $this->raw; }
}
function borrowed(Direct $owner): ArrayRegion<int> { return $owner->items; }
function named(Direct $owner): ArrayRegion<int> { let $items = $owner->items; return $items; }
function consumed(take Direct $owner): ArrayRegion<int> { return $owner->items; }
function element(take List<ArrayRegion<int>> $all): ArrayRegion<int> { return $all[0]; }
function viewed(Viewed $value): ArrayRegion<int> { return $value->items; }
function called(Viewed $value): ArrayRegion<int> { return $value->all(); }
function main(): void {
    int[] $numbers = [4, 5, 6];
    let $direct = new Direct($numbers->getRegion(0, 3));
    echo "{borrowed($direct)[0]} {named($direct)[1]}\n";
    echo "{consumed($direct)[2]}\n";
    let $listed = new Listed([$numbers->getRegion(1, 2)]);
    echo "{$listed->first()[0]} {element([$numbers->getRegion(2, 1)])[0]}\n";
    let $shown = new Shown($numbers->getRegion(0, 2));
    echo "{viewed($shown)[1]} {called($shown)[0]}\n";
    let $each = [$shown->items, $shown->raw];
    echo "{$each[1]->length}\n";
}
"#,
        "4 5\n6\n5 6\n5 4\n2\n",
    );
}
